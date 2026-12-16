pub mod canary;
mod install;
pub mod pre_release;

use crate::github::{Repository, github_client, github_runtime};
pub use install::{InstallProgress, PreparedInstall};
pub use install::{removable_directory, stage_removal};
use octocrab::models::repos::Release;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

const OWNER: &str = "shadps4-emu";
const REPOSITORY: &str = "shadPS4";
pub const SHADPS4: Repository = Repository {
    owner: OWNER,
    name: REPOSITORY,
};
const SHADPS4_CANARY: Repository = Repository {
    owner: OWNER,
    name: "shadPS4-canary",
};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Versions {
    pub cache: Vec<String>,
    pub installed_version: Vec<InstalledVersion>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct InstalledVersion {
    #[serde(default)]
    pub default: bool,
    pub codename: String,
    pub date: String,
    pub name: String,
    pub path: PathBuf,
    pub version_type: String,
}

impl InstalledVersion {
    pub fn display_name(&self) -> &str {
        if self.version_type == VersionType::Custom.label() {
            &self.name
        } else {
            version_label(&self.name)
        }
    }

    pub fn is_canary(&self) -> bool {
        self.version_type == VersionType::Canary.label()
    }

    pub fn same_installation(&self, other: &Self) -> bool {
        self.path == other.path && self.name == other.name && self.version_type == other.version_type
    }

    pub fn has_managed_directory(&self) -> bool {
        [VersionType::Release, VersionType::Prerelease, VersionType::Canary]
            .iter()
            .any(|kind| self.version_type == kind.label())
            && self.path.file_name().and_then(|name| name.to_str())
                == Some(install::installation_name(&self.name, &self.version_type).as_str())
    }

    fn replaces_channel(&self, other: &Self) -> bool {
        self.version_type == other.version_type
            && [VersionType::Prerelease.label(), VersionType::Canary.label()]
                .contains(&self.version_type.as_str())
    }

    pub fn executable(&self) -> io::Result<PathBuf> {
        let path = std::path::absolute(&self.path)?;
        if path.is_file() {
            return Ok(path);
        }
        find_executable(&path)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "No shadPS4 executable in the installation")
        })
    }
}

fn find_executable(directory: &Path) -> io::Result<Option<PathBuf>> {
    let mut directories = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            directories.push(entry.path());
        } else if entry.file_name().to_str().is_some_and(install::is_emulator) && entry.path().is_file() {
            return Ok(Some(entry.path()));
        }
    }
    for directory in directories {
        if let Some(executable) = find_executable(&directory)? {
            return Ok(Some(executable));
        }
    }
    Ok(None)
}

#[derive(Clone, Copy)]
pub enum VersionType {
    Release = 0,
    Prerelease = 1,
    Custom = 2,
    Canary = 3,
}

impl VersionType {
    pub fn label(self) -> &'static str {
        match self {
            Self::Release => "Release",
            Self::Prerelease => "Pre-release",
            Self::Custom => "Custom",
            Self::Canary => "Canary",
        }
    }
}

#[derive(Clone)]
pub enum Download {
    Tagged(String),
    Canary(Option<String>),
}

impl Download {
    pub fn label(&self) -> &str {
        match self {
            Self::Tagged(tag) => version_label(tag),
            Self::Canary(_) => VersionType::Canary.label(),
        }
    }
}

pub fn version_label(tag: &str) -> &str {
    let prefix = "Pre-release-shadPS4-";
    if tag
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    {
        VersionType::Prerelease.label()
    } else {
        tag
    }
}

impl Versions {
    pub fn default_installation(&self) -> Option<&InstalledVersion> {
        self.installed_version.iter().find(|version| version.default)
    }

    pub fn set_default(&mut self, index: usize) {
        for (position, version) in self.installed_version.iter_mut().enumerate() {
            version.default = position == index;
        }
    }

    pub fn custom_build(&self, name: &str, path: &str) -> Result<InstalledVersion, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Enter a build name.".into());
        }
        let path = std::path::absolute(path.trim()).map_err(|error| format!("Invalid path: {error}"))?;
        let metadata = path
            .metadata()
            .map_err(|error| format!("Cannot access the executable: {error}"))?;
        if !metadata.is_file() {
            return Err("Choose the shadPS4 executable file.".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 == 0 {
                return Err("The selected file lacks execute permission.".into());
            }
        }
        if self.installed_version.iter().any(|version| version.path == path) {
            return Err("This executable is already listed in Installed Versions.".into());
        }
        Ok(InstalledVersion {
            default: false,
            codename: String::new(),
            date: String::new(),
            name: name.into(),
            path,
            version_type: VersionType::Custom.label().into(),
        })
    }

    pub fn add_installation(&mut self, version: InstalledVersion) {
        let installed = &mut self.installed_version;
        installed.retain(|existing| !version.replaces_channel(existing));
        let index = installed
            .iter()
            .position(|existing| existing.path == version.path)
            .unwrap_or(installed.len());
        if let Some(existing) = installed.get_mut(index) {
            *existing = version;
        } else {
            installed.push(version);
        }
        self.set_default(index);
    }

    pub fn fetch() -> Result<Vec<String>, String> {
        let runtime = github_runtime()?;
        runtime.block_on(async {
            let client = github_client()?;
            tokio::time::timeout(Duration::from_secs(30), Self::fetch_tags(&client))
                .await
                .map_err(|_| "Fetching shadPS4 releases timed out. Try again.".to_owned())?
                .map_err(|error| format!("Could not fetch shadPS4 releases: {error}"))
        })
    }

    async fn fetch_tags(client: &octocrab::Octocrab) -> octocrab::Result<Vec<String>> {
        Ok(published_releases(client)
            .await?
            .into_iter()
            .map(|release| release.tag_name)
            .collect())
    }
}

async fn published_releases(client: &octocrab::Octocrab) -> octocrab::Result<Vec<Release>> {
    let first_page = client
        .repos(OWNER, REPOSITORY)
        .releases()
        .list()
        .per_page(100)
        .send()
        .await?;
    let mut releases = client.all_pages(first_page).await?;
    releases.retain(|release| !release.draft);
    Ok(releases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_build_round_trips_as_an_external_executable() {
        let path = std::env::current_exe().unwrap();
        let name = "Pre-release-shadPS4-local";
        let mut versions = Versions::default();
        let build = versions.custom_build(name, path.to_str().unwrap()).unwrap();
        versions.add_installation(build);
        let saved = serde_json::to_vec(&versions).unwrap();
        let loaded: Versions = serde_json::from_slice(&saved).unwrap();
        let build = loaded.default_installation().unwrap();
        assert_eq!(build.display_name(), name);
        assert_eq!(build.version_type, "Custom");
        assert_eq!(build.executable().unwrap(), path);
        assert!(
            removable_directory(&loaded.installed_version, 0)
                .unwrap()
                .is_none()
        );
        assert!(loaded.custom_build("Duplicate", path.to_str().unwrap()).is_err());
    }

    #[test]
    fn custom_build_requires_a_name_and_file() {
        let versions = Versions::default();
        let dir = tempfile::tempdir().unwrap();
        assert!(
            versions
                .custom_build(" ", std::env::current_exe().unwrap().to_str().unwrap())
                .is_err()
        );
        assert!(
            versions
                .custom_build("Local", dir.path().to_str().unwrap())
                .is_err()
        );
        assert!(
            versions
                .custom_build("Local", dir.path().join("missing").to_str().unwrap())
                .is_err()
        );
    }
}
