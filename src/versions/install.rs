use super::{
    Download, InstalledVersion, SHADPS4, SHADPS4_CANARY, VersionType, canary, github_client, github_runtime,
};
use crate::github::Repository;
use http_body_util::BodyExt;
use octocrab::models::repos::{Asset, Release};
use ring::digest;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const MAX_DOWNLOAD_SIZE: u64 = 512 * 1024 * 1024;
const MAX_INSTALL_SIZE: u64 = 2 * 1024 * 1024 * 1024;

pub struct PreparedInstall {
    staging: TempDir,
    record: InstalledVersion,
}

pub enum InstallProgress {
    Downloading { received: u64, total: u64 },
    Extracting,
}

impl PreparedInstall {
    pub fn download(
        download: Download,
        directory: &Path,
        mut progress: impl FnMut(InstallProgress),
    ) -> Result<Self, String> {
        github_runtime()?.block_on(async {
            let client = github_client()?;
            tokio::time::timeout(
                Duration::from_secs(600),
                Self::prepare(&client, download, directory, &mut progress),
            )
            .await
            .map_err(|_| "The release download timed out. Try again.".to_owned())?
        })
    }

    async fn prepare(
        client: &octocrab::Octocrab,
        download: Download,
        directory: &Path,
        progress: &mut impl FnMut(InstallProgress),
    ) -> Result<Self, String> {
        let (repository, release) = match download {
            Download::Tagged(tag) => (SHADPS4, tagged_release(client, SHADPS4, &tag).await?),
            Download::Canary(Some(tag)) => {
                if canary::build_number(&tag).is_none() {
                    return Err("Invalid shadPS4 Canary tag.".into());
                }
                (SHADPS4_CANARY, tagged_release(client, SHADPS4_CANARY, &tag).await?)
            }
            Download::Canary(None) => (SHADPS4_CANARY, canary::latest_release(client).await?),
        };
        let version_type = if repository.name == SHADPS4_CANARY.name {
            VersionType::Canary
        } else if release.prerelease {
            VersionType::Prerelease
        } else {
            VersionType::Release
        };
        fs::create_dir_all(directory)
            .map_err(|error| format!("Could not create the versions directory: {error}"))?;
        let directory = directory
            .canonicalize()
            .map_err(|error| format!("Could not open the versions directory: {error}"))?;
        let path = directory.join(installation_name(&release.tag_name, version_type.label()));
        destination_exists(&path)?;
        let staging = tempfile::Builder::new()
            .prefix(".shadps4-install-")
            .tempdir_in(&directory)
            .map_err(|error| format!("Could not prepare the installation: {error}"))?;
        let mut archive = tempfile::tempfile_in(staging.path())
            .map_err(|error| format!("Could not create the download file: {error}"))?;

        let asset = platform_asset(&release.assets)?;
        download_release(client, repository, &release.tag_name, asset, &mut archive, progress).await?;
        progress(InstallProgress::Extracting);
        extract_build(archive, &staging.path().join("build"))?;
        let codename = match version_type {
            VersionType::Canary => canary::archive_commit(&asset.name),
            VersionType::Prerelease => release
                .name
                .as_deref()
                .and_then(|name| name.rsplit_once('-'))
                .map(|(_, revision)| revision),
            VersionType::Release => release
                .name
                .as_deref()
                .and_then(|name| name.split_once(" - codename "))
                .map(|(_, codename)| codename),
            VersionType::Custom => None,
        }
        .unwrap_or_default()
        .to_owned();
        let date = release
            .published_at
            .or(release.created_at)
            .map(|date| date.strftime("%Y-%m-%d").to_string())
            .unwrap_or_default();
        Ok(Self {
            staging,
            record: InstalledVersion {
                default: false,
                codename,
                date,
                name: release.tag_name,
                path,
                version_type: version_type.label().into(),
            },
        })
    }

    pub fn finish(
        self,
        installed: &[InstalledVersion],
        save: impl FnOnce(InstalledVersion) -> io::Result<()>,
    ) -> Result<(), String> {
        let Self { staging, record } = self;
        let path = record.path.clone();
        let staged_build = staging.path().join("build");
        let mut previous_builds = Vec::new();
        let failure = match stage_previous_builds(&record, installed, &mut previous_builds) {
            Ok(()) => match fs::rename(&staged_build, &path) {
                Ok(()) => match save(record) {
                    Ok(()) => return Ok(()),
                    Err(error) => {
                        let mut message = format!("Could not save the installation: {error}");
                        if let Err(rollback) = fs::rename(&path, &staged_build) {
                            message.push_str(&format!(
                                ". The new build remains at {}: {rollback}",
                                path.display()
                            ));
                        }
                        message
                    }
                },
                Err(error) => format!("Could not install to {}: {error}", path.display()),
            },
            Err(error) => error,
        };

        let mut message = failure;
        for (original, backup) in previous_builds.into_iter().rev() {
            if let Err(error) = fs::rename(backup.path().join("build"), &original) {
                let backup = backup.keep().join("build");
                message.push_str(&format!(
                    ". Could not restore {} from {}: {error}",
                    original.display(),
                    backup.display()
                ));
            }
        }
        Err(message)
    }
}

fn stage_previous_builds(
    record: &InstalledVersion,
    installed: &[InstalledVersion],
    previous_builds: &mut Vec<(PathBuf, TempDir)>,
) -> Result<(), String> {
    let mut paths = vec![record.path.clone()];
    for old in installed.iter().filter(|old| record.replaces_channel(old)) {
        // Only move directories with the name assigned by the GitHub installer.
        let expected = installation_name(&old.name, &old.version_type);
        if old.path.file_name().and_then(|name| name.to_str()) != Some(expected.as_str())
            || installed
                .iter()
                .any(|other| !record.replaces_channel(other) && other.path == old.path)
            || !destination_exists(&old.path)?
        {
            continue;
        }
        let path = old.path.canonicalize().map_err(|error| {
            format!("Could not open the previous installation at {}: {error}", old.path.display())
        })?;
        if !paths.contains(&path) {
            paths.push(path);
        }
    }

    for path in &paths {
        if paths.iter().any(|other| other != path && other.starts_with(path)) {
            return Err(format!("Installation directories overlap at {}.", path.display()));
        }
    }
    for path in paths {
        if destination_exists(&path)? {
            // Stage on the same filesystem even if the versions directory has changed.
            let backup = tempfile::Builder::new()
                .prefix(".shadps4-previous-")
                .tempdir_in(path.parent().unwrap())
                .map_err(|error| format!("Could not prepare to replace {}: {error}", path.display()))?;
            fs::rename(&path, backup.path().join("build")).map_err(|error| {
                format!("Could not move the previous installation at {}: {error}", path.display())
            })?;
            previous_builds.push((path, backup));
        }
    }
    Ok(())
}

pub fn installation_name(tag: &str, version_type: &str) -> String {
    let prefix = if version_type == VersionType::Canary.label() {
        "shadps4_"
    } else {
        "shadps4-"
    };
    format!("{prefix}{tag}")
}

pub fn stage_removal(installed: &[InstalledVersion], index: usize) -> io::Result<Option<(PathBuf, TempDir)>> {
    let Some(path) = removable_directory(installed, index)? else {
        return Ok(None);
    };
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("The installation has no parent directory"))?;
    let staged = tempfile::Builder::new()
        .prefix(".shadps4-removed-")
        .tempdir_in(parent)?;
    fs::rename(&path, staged.path().join("build"))?;
    Ok(Some((path, staged)))
}

pub fn removable_directory(installed: &[InstalledVersion], index: usize) -> io::Result<Option<PathBuf>> {
    let version = &installed[index];
    if !version.has_managed_directory() {
        return Ok(None);
    }

    let path: PathBuf = version.path.components().collect();
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let path = path.canonicalize()?;
    let shared = installed.iter().enumerate().any(|(other_index, other)| {
        other_index != index
            && other
                .path
                .canonicalize()
                .is_ok_and(|other_path| path.starts_with(&other_path) || other_path.starts_with(&path))
    });
    Ok((!shared).then_some(path))
}

fn destination_exists(path: &Path) -> Result<bool, String> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(format!("The installation path {} is not a directory.", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Could not check {}: {error}", path.display())),
    }
}

pub async fn tagged_release(
    client: &octocrab::Octocrab,
    repository: Repository,
    tag: &str,
) -> Result<Release, String> {
    if tag.is_empty()
        || tag.len() > 180
        || tag.ends_with('.')
        || !tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        return Err("The release tag cannot be used as an installation directory name.".into());
    }
    let release = client
        .repos(repository.owner, repository.name)
        .releases()
        .get_by_tag(tag)
        .await
        .map_err(|error| format!("Could not find release {tag} on GitHub: {error}"))?;
    if release.draft || release.tag_name != tag {
        return Err("GitHub did not return the requested published release.".into());
    }
    Ok(release)
}

async fn download_release(
    client: &octocrab::Octocrab,
    repository: Repository,
    tag: &str,
    asset: &Asset,
    file: &mut File,
    progress: &mut impl FnMut(InstallProgress),
) -> Result<(), String> {
    let size = u64::try_from(asset.size)
        .ok()
        .filter(|size| *size > 0 && *size <= MAX_DOWNLOAD_SIZE)
        .ok_or("The release archive has an invalid download size.")?;
    let expected_digest = asset
        .digest
        .as_deref()
        .filter(|digest| !digest.is_empty())
        .map(|digest| {
            digest
                .strip_prefix("sha256:")
                .filter(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .ok_or("GitHub returned an invalid release checksum.")
        })
        .transpose()?;

    let url = &asset.browser_download_url;
    let release_path = format!("/{}/{}/releases/download/{tag}/", repository.owner, repository.name);
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || !url.path().starts_with(&release_path)
    {
        return Err("The archive URL does not belong to the shadPS4 release repository.".into());
    }
    progress(InstallProgress::Downloading {
        received: 0,
        total: size,
    });
    let mut response = client
        ._get(url.as_str())
        .await
        .map_err(|error| format!("Could not download {}: {error}", asset.name))?;
    if !response.status().is_success() {
        return Err(format!("Could not download {}: GitHub returned {}.", asset.name, response.status()));
    }
    let mut received = 0;
    let mut last_update = Instant::now();
    let mut hash = digest::Context::new(&digest::SHA256);
    while let Some(frame) = response.body_mut().frame().await {
        let frame = frame.map_err(|error| format!("Download interrupted: {error}"))?;
        let Ok(chunk) = frame.into_data() else { continue };
        received += chunk.len() as u64;
        if received > size {
            return Err("The archive exceeds its expected download size.".into());
        }
        hash.update(&chunk);
        file.write_all(&chunk)
            .map_err(|error| format!("Could not write the download: {error}"))?;
        if received == size || last_update.elapsed() >= Duration::from_millis(100) {
            progress(InstallProgress::Downloading {
                received,
                total: size,
            });
            last_update = Instant::now();
        }
    }
    if received != size {
        return Err("The archive download was incomplete. Try again.".into());
    }
    if let Some(expected) = expected_digest {
        let actual: String = hash
            .finish()
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if !actual.eq_ignore_ascii_case(expected) {
            return Err("The archive did not match its SHA-256 checksum.".into());
        }
    }
    Ok(())
}

pub(super) fn platform_asset(assets: &[Asset]) -> Result<&Asset, String> {
    let prefixes: &[&str] = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => &["shadps4-linux-sdl-", "shadps4-ubuntu64-", "shadps4-linux-"],
        ("windows", "x86_64") => &["shadps4-win64-sdl-", "shadps4-win64-"],
        ("macos", "aarch64") => &["shadps4-macos-sdl-", "shadps4-macos-"],
        _ => return Err("No shadPS4 build is available for this operating system and architecture.".into()),
    };
    prefixes
        .iter()
        .find_map(|prefix| {
            assets.iter().find(|asset| {
                let name = asset.name.to_ascii_lowercase();
                name.starts_with(prefix) && name.ends_with(".zip")
            })
        })
        .ok_or_else(|| "This release has no shadPS4 archive for this platform.".into())
}

fn extract_build(mut file: File, directory: &Path) -> Result<(), String> {
    use std::io::Seek;
    file.rewind()
        .map_err(|error| format!("Could not read the downloaded archive: {error}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|error| format!("Could not open the release archive: {error}"))?;
    // Streaming ZIP writers store sizes in data descriptors. The ZIP library
    // declines its aggregate size check for those archives, so verify their entries here.
    let verify_entry_sizes = archive.decompressed_size().is_none();
    let mut total_size = 0u64;
    let mut binary = None;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| format!("Invalid archive entry: {error}"))?;
        let path = entry
            .enclosed_name()
            .ok_or("The release archive has an invalid file path.")?;
        let size = entry.size();
        total_size = total_size.saturating_add(size);
        if total_size > MAX_INSTALL_SIZE {
            return Err("The extracted release exceeds the installation size limit.".into());
        }
        if entry.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_emulator)
        {
            binary = Some(path.to_path_buf());
        }
        if verify_entry_sizes && !entry.is_dir() {
            let actual = io::copy(&mut entry.take(size + 1), &mut io::sink())
                .map_err(|error| format!("Could not verify the release archive: {error}"))?;
            if actual != size {
                return Err("The release archive contains an incorrect entry size.".into());
            }
        }
    }
    let binary = binary.ok_or("The release archive does not contain a shadPS4 executable.")?;
    archive
        .extract_with_options(
            directory,
            zip::read::ExtractOptions::default().enforce_header_consistency(true),
        )
        .map_err(|error| format!("Could not extract the release archive: {error}"))?;
    let binary_path = directory.join(binary);
    if !binary_path.is_file() {
        return Err("The extracted shadPS4 executable is missing.".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = binary_path
            .metadata()
            .map_err(|error| error.to_string())?
            .permissions();
        permissions.set_mode(permissions.mode() | 0o111);
        fs::set_permissions(binary_path, permissions)
            .map_err(|error| format!("Could not make the shadPS4 build executable: {error}"))?;
    }
    Ok(())
}

pub fn is_emulator(name: &str) -> bool {
    if cfg!(windows) {
        name.eq_ignore_ascii_case("shadps4.exe")
    } else {
        name.eq_ignore_ascii_case("shadps4")
            || name.eq_ignore_ascii_case("shadps4-sdl.appimage")
            || name.eq_ignore_ascii_case("shadps4-qt.appimage")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::versions::Versions;

    fn build(root: &Path, tag: &str, version_type: VersionType) -> InstalledVersion {
        let path = root.join(installation_name(tag, version_type.label()));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("marker"), tag).unwrap();
        InstalledVersion {
            default: false,
            codename: String::new(),
            date: String::new(),
            name: tag.into(),
            path,
            version_type: version_type.label().into(),
        }
    }

    #[test]
    fn prerelease_replaces_previous_builds_after_save() {
        replaces_previous_builds_after_save(VersionType::Prerelease, VersionType::Canary);
    }

    #[test]
    fn canary_replaces_previous_builds_after_save() {
        replaces_previous_builds_after_save(VersionType::Canary, VersionType::Prerelease);
    }

    #[test]
    fn removing_an_installation_preserves_files_used_by_another_version() {
        let root = tempfile::tempdir().unwrap();
        let managed = build(root.path(), "canary-31", VersionType::Canary);
        let mut custom = managed.clone();
        custom.name = "Custom executable".into();
        custom.path = managed.path.join("marker");
        custom.version_type = VersionType::Custom.label().into();
        let installed = [managed, custom];

        assert!(stage_removal(&installed, 0).unwrap().is_none());
        assert!(stage_removal(&installed, 1).unwrap().is_none());
        assert!(installed[1].path.is_file());

        let (original, staged) = stage_removal(&installed[..1], 0).unwrap().unwrap();
        assert!(!original.exists());
        assert!(staged.path().join("build/marker").is_file());
    }

    fn replaces_previous_builds_after_save(channel: VersionType, other_channel: VersionType) {
        let old_root = tempfile::tempdir().unwrap();
        let new_root = tempfile::tempdir().unwrap();
        let old = build(old_root.path(), "old", channel);
        let older = build(old_root.path(), "older", channel);
        let other = build(old_root.path(), "other", other_channel);
        let stable = build(old_root.path(), "stable", VersionType::Release);
        let mut versions = Versions::default();
        versions.installed_version = vec![old.clone(), older.clone(), other.clone(), stable.clone()];

        let staging = tempfile::tempdir_in(new_root.path()).unwrap();
        let mut record = build(staging.path(), "new", channel);
        fs::rename(&record.path, staging.path().join("build")).unwrap();
        record.path = new_root
            .path()
            .join(installation_name(&record.name, &record.version_type));

        let installed = versions.installed_version.clone();
        let result = PreparedInstall {
            staging,
            record: record.clone(),
        }
        .finish(&installed, |_| Err(io::Error::other("save failed")));
        assert!(result.is_err());
        assert!(old.path.join("marker").is_file());
        assert!(older.path.join("marker").is_file());
        assert!(!record.path.exists());

        let staging = tempfile::tempdir_in(new_root.path()).unwrap();
        fs::create_dir(staging.path().join("build")).unwrap();
        PreparedInstall {
            staging,
            record: record.clone(),
        }
        .finish(&installed, |version| {
            versions.add_installation(version);
            Ok(())
        })
        .unwrap();

        assert!(!old.path.exists());
        assert!(!older.path.exists());
        assert!(other.path.join("marker").is_file());
        assert!(stable.path.join("marker").is_file());
        assert!(record.path.is_dir());
        assert_eq!(versions.installed_version.len(), 3);
        assert_eq!(versions.default_installation().unwrap().path, record.path);
    }
}
