use super::title::Title;
use std::{
    fs::{self, File},
    io::{self, BufWriter, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU8, Ordering},
    time::SystemTime,
};
use walkdir::WalkDir;
use zarust::{ArchiveReader, ArchiveWriter, EntryKind, NodeHandle, ROOT_NODE};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn is_archive(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zar"))
        && path.is_file()
}

// Artwork and audio use the same relative paths for directories and archives.
fn archive_member(path: &Path) -> Option<(&Path, &str)> {
    let root = path.ancestors().skip(1).find(|p| is_archive(p))?;
    Some((root, path.strip_prefix(root).ok()?.to_str()?))
}

pub fn exists(path: &Path) -> bool {
    if let Some((root, member)) = archive_member(path) {
        return ArchiveReader::open(root)
            .ok()
            .and_then(|reader| reader.lookup_kind(member, Some(EntryKind::File)))
            .is_some();
    }
    path.is_file()
}

pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    let Some((root, member)) = archive_member(path) else {
        return fs::read(path);
    };
    let mut reader = ArchiveReader::open(root).map_err(io::Error::other)?;
    let handle = reader
        .lookup_kind(member, Some(EntryKind::File))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, member.to_owned()))?;
    if reader.file_size(handle).map_err(io::Error::other)? > 128 * 1024 * 1024 {
        return Err(io::Error::other("Archived metadata is too large."));
    }
    reader.read_file_to_end(handle).map_err(io::Error::other)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Compress,
    Uncompress,
}

impl Action {
    pub fn for_title(title: &Title) -> Option<Self> {
        let path = title.app_path.as_ref().or(title.patch_path.as_ref())?;
        Some(if is_archive(path) {
            Self::Uncompress
        } else {
            Self::Compress
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Compress => "Compress to ZAR",
            Self::Uncompress => "Uncompress from ZAR",
        }
    }

    pub fn sources(self, title: &Title) -> Vec<PathBuf> {
        title
            .app_path
            .iter()
            .chain(&title.patch_path)
            .filter(|path| is_archive(path) == (self == Self::Uncompress))
            .cloned()
            .collect()
    }

    fn destination(self, source: &Path) -> PathBuf {
        match self {
            Self::Compress => {
                let mut name = source.as_os_str().to_owned();
                name.push(".zar");
                name.into()
            }
            Self::Uncompress => source.with_extension(""),
        }
    }
}

// Once publishing starts, both outputs must be committed without interruption.
#[derive(Default)]
pub struct Cancellation(AtomicU8);

impl Cancellation {
    const RUNNING: u8 = 0;
    const CANCELLED: u8 = 1;
    const PUBLISHING: u8 = 2;

    pub fn request(&self) {
        let _ = self
            .0
            .compare_exchange(Self::RUNNING, Self::CANCELLED, Ordering::Relaxed, Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed) == Self::CANCELLED
    }

    pub fn can_cancel(&self) -> bool {
        self.0.load(Ordering::Relaxed) == Self::RUNNING
    }

    fn check(&self) -> io::Result<()> {
        if self.cancelled() {
            return Err(io::Error::other("Conversion cancelled."));
        }
        Ok(())
    }

    fn begin_publish(&self) -> Result<()> {
        self.0
            .compare_exchange(Self::RUNNING, Self::PUBLISHING, Ordering::Relaxed, Ordering::Relaxed)
            .map_err(|_| "Conversion cancelled.")?;
        Ok(())
    }
}

// Integrity verification is a sequential pass inside zarust. Stop it on the next read.
struct ArchiveInput<'a> {
    file: File,
    cancel: &'a Cancellation,
}

impl Read for ArchiveInput<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.cancel.check()?;
        self.file.read(buf)
    }
}

impl Seek for ArchiveInput<'_> {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

#[derive(PartialEq)]
struct Item {
    path: PathBuf,
    size: u64,
    // Directories are tracked by path and by their children, not by their timestamps.
    file_modified: Option<SystemTime>,
}

impl Item {
    fn is_dir(&self) -> bool {
        self.file_modified.is_none()
    }
}

// Compare the ordered inventories again before deleting any originals.
fn inventory(root: &Path, cancel: &Cancellation) -> Result<Vec<Item>> {
    WalkDir::new(root)
        .follow_root_links(false)
        .sort_by_file_name()
        .into_iter()
        .map(|entry| {
            cancel.check()?;
            let path = entry?.into_path();
            // On Windows DirEntry::metadata uses cached directory enumeration data.
            // Query the path directly on every pass without following links.
            let meta = walkdir::symlink_metadata(&path)?;
            if !meta.is_dir() && !meta.is_file() {
                return Err(format!("Unsupported link or special file: {}", path.display()).into());
            }
            Ok(Item {
                path,
                size: if meta.is_file() { meta.len() } else { 0 },
                file_modified: if meta.is_file() {
                    Some(meta.modified()?)
                } else {
                    None
                },
            })
        })
        .collect()
}

pub struct Converted {
    pub source: PathBuf,
    pub destination: PathBuf,
    original: Vec<Item>,
    output: Vec<Item>,
}

pub fn apply_paths(title: &mut Title, files: &[Converted]) {
    for path in title.app_path.iter_mut().chain(&mut title.patch_path) {
        if let Some(file) = files.iter().find(|file| file.source == *path) {
            path.clone_from(&file.destination);
        }
    }
}

pub fn delete_originals(files: &[Converted]) -> Result<()> {
    let cleanup = Cancellation::default();
    for file in files {
        if inventory(&file.source, &cleanup)? != file.original
            || inventory(&file.destination, &cleanup)? != file.output
        {
            return Err(format!(
                "Files changed since conversion. Kept the originals for {}.",
                file.source.display()
            )
            .into());
        }
    }
    for file in files {
        // Remove only inventoried entries, never newly added files.
        for item in file.original.iter().rev() {
            if item.is_dir() {
                fs::remove_dir(&item.path)?;
            } else {
                fs::remove_file(&item.path)?;
            }
        }
    }
    Ok(())
}

fn ensure_free(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
        Ok(_) => Err(format!("{} already exists. Move it before converting.", path.display()).into()),
    }
}

pub fn convert(
    sources: &[PathBuf],
    action: Action,
    cancel: &Cancellation,
    mut progress: impl FnMut(&Path, &str, f32),
) -> Result<Vec<Converted>> {
    let mut jobs = Vec::new();
    for source in sources {
        if is_archive(source) != (action == Action::Uncompress) {
            return Err(format!("The source changed: {}", source.display()).into());
        }
        let destination = action.destination(source);
        ensure_free(&destination)?;
        let original = inventory(source, cancel)?;
        if original[0].is_dir() != (action == Action::Compress) {
            return Err(format!("Unexpected source type: {}", source.display()).into());
        }
        jobs.push(Converted {
            source: source.clone(),
            destination,
            original,
            output: Vec::new(),
        });
    }
    if jobs.is_empty() {
        return Err("The game path changed. Refresh titles and try again.".into());
    }
    // Stage both outputs beside their sources. A failed patch must not leave a
    // partial game archive visible to the scanner.
    let mut staged = Vec::new();
    let size = |job: &Converted| job.original.iter().map(|item| item.size).sum::<u64>().max(1);
    let total = jobs.iter().map(size).sum::<u64>();
    let mut completed = 0u64;
    for job in &jobs {
        cancel.check()?;
        let bytes = size(job);
        let dir = tempfile::tempdir_in(job.source.parent().ok_or("Missing parent folder.")?)?;
        let output = dir.path().join("content");
        let mut report = |stage: &str, fraction: f32| {
            progress(&job.source, stage, (completed as f32 + fraction * bytes as f32) / total as f32);
        };
        match action {
            Action::Compress => {
                pack(job, &output, cancel, |p| report("Compressing", p * 0.9))?;
                verified(&output, cancel, |p| report("Verifying", 0.9 + p * 0.1))?;
            }
            Action::Uncompress => {
                let mut reader = verified(&job.source, cancel, |p| report("Verifying", p * 0.1))?;
                unpack(&mut reader, &output, cancel, |p| report("Extracting", 0.1 + p * 0.9))?;
            }
        }
        if inventory(&job.source, cancel)? != job.original {
            return Err(format!("{} changed during conversion.", job.source.display()).into());
        }
        staged.push(dir);
        completed += bytes;
    }
    cancel.begin_publish()?;
    for (job, dir) in jobs.iter_mut().zip(staged) {
        ensure_free(&job.destination)?;
        fs::rename(dir.path().join("content"), &job.destination)?;
        job.output = inventory(&job.destination, cancel)?;
    }
    Ok(jobs)
}

fn verified<'a>(
    path: &Path,
    cancel: &'a Cancellation,
    mut progress: impl FnMut(f32),
) -> Result<ArchiveReader<ArchiveInput<'a>>> {
    let mut reader = ArchiveReader::new(ArchiveInput {
        file: File::open(path)?,
        cancel,
    })?;
    let total = reader.archive_size();
    let mut done = 0;
    if !reader.verify_integrity_with(|bytes| {
        done += bytes;
        progress(done as f32 / total as f32);
    })? {
        return Err(format!("Archive integrity check failed for {}.", path.display()).into());
    }
    Ok(reader)
}

fn pack(job: &Converted, output: &Path, cancel: &Cancellation, mut progress: impl FnMut(f32)) -> Result<()> {
    let mut writer = ArchiveWriter::new(BufWriter::with_capacity(1024 * 1024, File::create_new(output)?));
    let total = job.original.iter().map(|item| item.size).sum::<u64>().max(1);
    let mut done = 0u64;
    let mut buffer = vec![0; 1024 * 1024];
    for item in job.original.iter().skip(1) {
        cancel.check()?;
        let path = item
            .path
            .strip_prefix(&job.source)?
            .to_str()
            .ok_or("Invalid UTF-8 filename.")?;
        let name = item
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("Invalid filename.")?;
        if !super::safe_component(name) {
            return Err(format!("Unsupported filename: {path}").into());
        }
        if item.is_dir() {
            writer.make_dir(path, false)?;
            continue;
        }
        writer.start_file(path)?;
        let mut input = File::open(&item.path)?;
        let start = done;
        loop {
            cancel.check()?;
            let n = input.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            writer.append_data(&buffer[..n])?;
            done += n as u64;
            progress(done as f32 / total as f32);
        }
        if done - start != item.size {
            return Err(format!("{} changed during compression.", item.path.display()).into());
        }
    }
    cancel.check()?;
    let mut output = writer.finish()?;
    output.flush()?;
    output.get_ref().sync_all()?;
    Ok(())
}

fn archive_files(
    reader: &ArchiveReader<ArchiveInput<'_>>,
    output: &Path,
    cancel: &Cancellation,
) -> Result<Vec<(PathBuf, NodeHandle, u64)>> {
    let mut dirs = vec![(output.to_owned(), ROOT_NODE)];
    let mut files = Vec::new();
    while let Some((parent, handle)) = dirs.pop() {
        cancel.check()?;
        fs::create_dir(&parent)?;
        for entry in reader.directory_entries(handle)? {
            cancel.check()?;
            let name = std::str::from_utf8(entry.name)?;
            if !super::safe_component(name) {
                return Err(format!("Unsafe archive filename: {name:?}").into());
            }
            let path = parent.join(name);
            if entry.is_directory() {
                dirs.push((path, entry.handle));
            } else {
                files.push((path, entry.handle, entry.size));
            }
        }
    }
    Ok(files)
}

fn unpack(
    reader: &mut ArchiveReader<ArchiveInput<'_>>,
    output: &Path,
    cancel: &Cancellation,
    mut progress: impl FnMut(f32),
) -> Result<()> {
    let files = archive_files(reader, output, cancel)?;
    let total = files
        .iter()
        .try_fold(0u64, |sum, (_, _, size)| sum.checked_add(*size))
        .ok_or("Archive contents exceed the supported size.")?
        .max(1);
    let mut done = 0;
    let mut buffer = vec![0; 1024 * 1024];
    for (path, handle, size) in files {
        cancel.check()?;
        let mut file = File::create_new(path)?;
        let mut offset = 0;
        while offset < size {
            cancel.check()?;
            let n = reader.read_file(handle, offset, &mut buffer)?;
            if n == 0 {
                return Err("Truncated archive file.".into());
            }
            file.write_all(&buffer[..n])?;
            offset += n as u64;
            done += n as u64;
            progress(done as f32 / total as f32);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(
        title: &Title,
        action: Action,
        cancel: &Cancellation,
        progress: impl FnMut(&Path, &str, f32),
    ) -> Result<Vec<Converted>> {
        super::convert(&action.sources(title), action, cancel, progress)
    }

    fn game(root: &Path) -> io::Result<Title> {
        let app = root.join("Game.v1");
        let patch = root.join("Game.v1-patch");
        for path in [&app, &patch] {
            fs::create_dir_all(path.join("sce_sys/empty"))?;
            fs::write(path.join("sce_sys/param.sfo"), b"metadata")?;
            fs::write(path.join("empty.bin"), b"")?;
        }
        fs::write(app.join("eboot.bin"), vec![7; 1_100_000])?;
        fs::write(patch.join("eboot.bin"), b"patched")?;
        Ok(Title {
            app_path: Some(app),
            patch_path: Some(patch),
            ..Title::default()
        })
    }

    #[test]
    fn converts_app_and_patch_and_only_deletes_on_request() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let title = game(temp.path())?;
        let mut last = 0.0;
        let files = convert(&title, Action::Compress, &Cancellation::default(), |_, _, p| {
            assert!(p >= last && p <= 1.0);
            last = p;
        })?;
        assert_eq!(last, 1.0);
        assert_eq!(files.len(), 2);
        let app = temp.path().join("Game.v1.zar");
        let patch = temp.path().join("Game.v1-patch.zar");
        assert_eq!(read(&app.join("sce_sys/param.sfo"))?, b"metadata");
        assert_eq!(read(&patch.join("eboot.bin"))?, b"patched");
        assert!(files.iter().all(|file| file.source.is_dir()));
        let mut archived = title.clone();
        apply_paths(&mut archived, &files);
        assert_eq!(archived.app_path, Some(app));
        assert_eq!(archived.patch_path, Some(patch));
        assert!(Action::for_title(&archived) == Some(Action::Uncompress));
        assert!(convert(&archived, Action::Uncompress, &Cancellation::default(), |_, _, _| {}).is_err());
        delete_originals(&files)?;
        let extracted = convert(&archived, Action::Uncompress, &Cancellation::default(), |_, _, _| {})?;
        apply_paths(&mut archived, &extracted);
        assert_eq!(archived.app_path, title.app_path);
        assert_eq!(archived.patch_path, title.patch_path);
        assert_eq!(fs::read(temp.path().join("Game.v1/eboot.bin"))?, vec![7; 1_100_000]);
        assert_eq!(fs::read(temp.path().join("Game.v1-patch/eboot.bin"))?, b"patched");
        assert!(temp.path().join("Game.v1/sce_sys/empty").is_dir());
        assert_eq!(fs::metadata(temp.path().join("Game.v1/empty.bin"))?.len(), 0);
        assert!(extracted.iter().all(|f| f.source.is_file()));
        Ok(())
    }

    #[test]
    fn cancellation_discards_staged_outputs_and_keeps_both_sources() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let title = game(temp.path())?;
        for stage in ["Compressing", "Verifying"] {
            let cancel = Cancellation::default();
            let result = convert(&title, Action::Compress, &cancel, |source, current, fraction| {
                if Some(source) == title.patch_path.as_deref() && current == stage {
                    // The patch is tiny relative to the app.
                    assert!(fraction > 0.95);
                    cancel.request();
                }
            });
            assert!(result.is_err() && cancel.cancelled());
            assert_eq!(fs::read_dir(temp.path())?.count(), 2);
            assert!(title.app_path.as_ref().unwrap().join("eboot.bin").is_file());
            assert!(title.patch_path.as_ref().unwrap().join("eboot.bin").is_file());
        }
        Ok(())
    }

    #[test]
    fn cancelled_extraction_preserves_the_archives() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let title = game(temp.path())?;
        let files = convert(&title, Action::Compress, &Cancellation::default(), |_, _, _| {})?;
        delete_originals(&files)?;
        let archived = Title {
            app_path: Some(files[0].destination.clone()),
            patch_path: Some(files[1].destination.clone()),
            ..Title::default()
        };
        let cancel = Cancellation::default();
        let result = convert(&archived, Action::Uncompress, &cancel, |_, stage, _| {
            if stage == "Extracting" {
                cancel.request();
            }
        });
        assert!(result.is_err() && cancel.cancelled());
        assert_eq!(fs::read_dir(temp.path())?.count(), 2);
        assert!(files.iter().all(|file| file.destination.is_file()));
        Ok(())
    }

    #[test]
    fn existing_patch_stops_the_whole_conversion() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let title = game(temp.path())?;
        let patch = temp.path().join("Game.v1-patch.zar");
        fs::write(&patch, b"existing")?;
        assert!(convert(&title, Action::Compress, &Cancellation::default(), |_, _, _| {}).is_err());
        assert_eq!(fs::read(patch)?, b"existing");
        assert!(!temp.path().join("Game.v1.zar").exists());
        Ok(())
    }

    #[test]
    fn directory_timestamp_changes_do_not_invalidate_the_inventory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let title = game(temp.path())?;
        let app = title.app_path.unwrap();
        let cancel = Cancellation::default();
        let before = inventory(&app, &cancel)?;
        let folder = app.join("sce_sys");
        #[cfg(unix)]
        File::open(&folder)?
            .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))?;
        #[cfg(not(unix))]
        {
            let transient = folder.join("transient");
            fs::write(&transient, b"")?;
            fs::remove_file(transient)?;
        }
        assert!(inventory(&app, &cancel)? == before);
        Ok(())
    }

    #[test]
    fn same_size_edit_during_compression_keeps_the_sources() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let title = game(temp.path())?;
        let file = title.patch_path.as_ref().unwrap().join("eboot.bin");
        let mut edited = false;
        let result = convert(&title, Action::Compress, &Cancellation::default(), |_, _, _| {
            if !edited {
                fs::write(&file, b"changed").unwrap();
                File::options()
                    .write(true)
                    .open(&file)
                    .unwrap()
                    .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
                    .unwrap();
                edited = true;
            }
        });
        assert!(edited && result.is_err());
        assert_eq!(fs::read(file)?, b"changed");
        assert!(!temp.path().join("Game.v1.zar").exists());
        Ok(())
    }

    #[test]
    fn refuses_cleanup_if_either_source_changed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let title = game(temp.path())?;
        let files = convert(&title, Action::Compress, &Cancellation::default(), |_, _, _| {})?;
        fs::write(files[1].source.join("new"), b"do not delete")?;
        assert!(delete_originals(&files).is_err());
        assert!(files[0].source.join("eboot.bin").exists());
        assert!(files[1].source.join("new").exists());
        Ok(())
    }

    #[test]
    fn corrupt_archive_never_creates_a_game_folder() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let title = game(temp.path())?;
        let files = convert(&title, Action::Compress, &Cancellation::default(), |_, _, _| {})?;
        let mut bytes = fs::read(&files[0].destination)?;
        bytes[0] ^= 1;
        let bad = temp.path().join("bad.zar");
        fs::write(&bad, bytes)?;
        let archived = Title {
            app_path: Some(bad),
            ..Title::default()
        };
        assert!(convert(&archived, Action::Uncompress, &Cancellation::default(), |_, _, _| {}).is_err());
        assert!(!temp.path().join("bad").exists());
        fs::write(&files[0].destination, b"changed")?;
        assert!(delete_originals(&files).is_err());
        Ok(())
    }
}
