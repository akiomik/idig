//! Pull service for copying files from a connected device

use crate::domain::repositories::DeviceFileSystem;
use crate::domain::value_objects::DeviceEntryKind;
use anyhow::{Context as _, Result};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process;
use unicode_normalization::UnicodeNormalization as _;

/// How many temporary names to try before giving up on a file
const PARTIAL_NAME_ATTEMPTS: u32 = 100;

/// Service for copying files and directories from a device to the host
#[non_exhaustive]
pub struct PullService;

impl PullService {
    /// Creates a new `PullService`
    #[must_use]
    #[inline]
    pub const fn new() -> Self {
        Self
    }

    /// Copies `remote_path` from the device into `output_dir`
    ///
    /// Directories are copied recursively. Each file lands at its device path
    /// under `output_dir`, so pulling `/DCIM/100APPLE` writes
    /// `<output_dir>/DCIM/100APPLE/...`. Symbolic links and special files are
    /// skipped. A failure on one entry is recorded and the rest are still copied.
    /// A file that fails part way leaves any earlier local copy untouched.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `remote_path` contains a `..` component
    /// - `remote_path` does not exist on the device
    /// - The output directory cannot be created
    #[allow(
        clippy::future_not_send,
        reason = "DeviceFileSystem trait doesn't guarantee Send futures"
    )]
    #[inline]
    pub async fn pull<F: DeviceFileSystem>(
        &self,
        file_system: &mut F,
        remote_path: &str,
        output_dir: impl AsRef<Path>,
    ) -> Result<PullResult> {
        let output_dir = output_dir.as_ref();
        let root = normalize_remote_path(remote_path)?;
        let root_kind = file_system
            .entry_kind(&root)
            .await
            .with_context(|| format!("Failed to access {root} on the device"))?;

        fs::create_dir_all(output_dir).with_context(|| {
            format!(
                "Failed to create output directory: {}",
                output_dir.display()
            )
        })?;

        let mut result = PullResult::default();
        let mut written = WrittenFiles::default();
        let mut pending = vec![(root, root_kind)];

        while let Some((path, kind)) = pending.pop() {
            match kind {
                DeviceEntryKind::File => {
                    match Self::pull_file(file_system, &path, output_dir, &mut written).await {
                        Ok(bytes) => {
                            result.pulled_count = result.pulled_count.saturating_add(1);
                            result.total_bytes = result.total_bytes.saturating_add(bytes);
                        }
                        Err(e) => result.push_error(path, &e),
                    }
                }
                DeviceEntryKind::Directory => {
                    match Self::expand_directory(file_system, &path, output_dir).await {
                        Ok((children, errors)) => {
                            // Reverse so that entries are processed in listing order.
                            pending.extend(children.into_iter().rev());
                            result.errors.extend(errors);
                        }
                        Err(e) => result.push_error(path, &e),
                    }
                }
                DeviceEntryKind::Symlink | DeviceEntryKind::Other => {
                    result.skipped_count = result.skipped_count.saturating_add(1);
                }
            }
        }

        Ok(result)
    }

    /// Copies a single file, returning the number of bytes copied
    ///
    /// The file is written to a new temporary file next to its destination and
    /// moved into place only once it is complete. A destination that already
    /// holds another file from this pull is an error: on a case-insensitive
    /// volume, device names that differ only in case map to the same file.
    async fn pull_file<F: DeviceFileSystem>(
        file_system: &mut F,
        path: &str,
        output_dir: &Path,
        written: &mut WrittenFiles,
    ) -> Result<u64> {
        let destination = local_path(output_dir, path);
        if let Some(parent) = destination.parent() {
            create_dirs_below(output_dir, parent)?;
        }
        if let Some(earlier) = written.pulled_to(&destination, path) {
            anyhow::bail!(
                "{} already holds {earlier} from this pull; the names differ only in case \
                 or in Unicode form, which this volume does not distinguish",
                destination.display()
            );
        }

        let partial = create_partial_file(&destination)?;
        let copied = match file_system.copy_file(path, &partial).await {
            // Recorded under its final name: some file systems, such as SMB
            // shares without file IDs, derive the inode from the name.
            Ok(bytes) => fs::rename(&partial, &destination)
                .with_context(|| format!("Failed to move {} into place", destination.display()))
                .map(|()| {
                    written.record(&destination, path);
                    bytes
                }),
            Err(error) => Err(error),
        };
        if copied.is_err() {
            // Best effort: this pull created the file, and a leftover is harmless.
            drop(fs::remove_file(&partial));
        }
        copied
    }

    /// Lists the directory at `path`, creates its local counterpart, and
    /// returns its children with their kinds, plus errors for children that
    /// could not be inspected
    async fn expand_directory<F: DeviceFileSystem>(
        file_system: &mut F,
        path: &str,
        output_dir: &Path,
    ) -> Result<(Vec<(String, DeviceEntryKind)>, Vec<PullError>)> {
        // List first, so a directory the device refuses to list leaves nothing behind.
        let mut names = file_system.list_dir(path).await?;
        names.sort();

        create_dirs_below(output_dir, &local_path(output_dir, path))?;

        let mut children = Vec::with_capacity(names.len());
        let mut errors = Vec::new();
        for name in names {
            let child = join_remote_path(path, &name);
            if !is_valid_entry_name(&name) {
                errors.push(PullError {
                    path: child,
                    error: "Device returned an invalid entry name".to_owned(),
                });
                continue;
            }
            match file_system.entry_kind(&child).await {
                Ok(kind) => children.push((child, kind)),
                Err(e) => errors.push(PullError {
                    path: child,
                    error: format!("{e:#}"),
                }),
            }
        }

        Ok((children, errors))
    }
}

impl Default for PullService {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// Result of a pull operation
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PullResult {
    /// Number of files copied
    pub pulled_count: usize,
    /// Number of entries skipped (symbolic links and special files)
    pub skipped_count: usize,
    /// Total number of bytes copied
    pub total_bytes: u64,
    /// Errors encountered while pulling
    pub errors: Vec<PullError>,
}

impl PullResult {
    fn push_error(&mut self, path: String, error: &anyhow::Error) {
        self.errors.push(PullError {
            path,
            error: format!("{error:#}"),
        });
    }
}

/// Error information for an entry that could not be pulled
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PullError {
    /// Device path of the entry
    pub path: String,
    /// Error message
    pub error: String,
}

/// Normalizes a user-supplied device path to an absolute path without
/// empty or `.` components
fn normalize_remote_path(path: &str) -> Result<String> {
    let mut components = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                return Err(anyhow::anyhow!("Device path must not contain '..': {path}"));
            }
            other => components.push(other),
        }
    }
    Ok(format!("/{}", components.join("/")))
}

/// Joins a directory path on the device with an entry name
fn join_remote_path(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Returns whether `name` is a single, safe path component
fn is_valid_entry_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

/// Creates `dir` and its missing parents below `output_dir`, one at a time
///
/// Symbolic links below `output_dir` are refused rather than followed, so a
/// link placed in a reused output directory cannot redirect writes outside
/// it. `output_dir` itself may be a link.
fn create_dirs_below(output_dir: &Path, dir: &Path) -> Result<()> {
    let relative = dir
        .strip_prefix(output_dir)
        .with_context(|| format!("{} is outside {}", dir.display(), output_dir.display()))?;
    let mut current = output_dir.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => ensure_real_dir(&current, &metadata)?,
            Err(error) if error.kind() == ErrorKind::NotFound => match fs::create_dir(&current) {
                Ok(()) => {}
                // Another pull into the same output created it in the meantime.
                Err(create_error) if create_error.kind() == ErrorKind::AlreadyExists => {
                    let metadata = fs::symlink_metadata(&current)
                        .with_context(|| format!("Failed to check {}", current.display()))?;
                    ensure_real_dir(&current, &metadata)?;
                }
                Err(create_error) => {
                    return Err(create_error).with_context(|| {
                        format!("Failed to create directory: {}", current.display())
                    });
                }
            },
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to check {}", current.display()));
            }
        }
    }
    Ok(())
}

/// Fails unless `metadata`, read without following links, is a directory's
fn ensure_real_dir(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    if metadata.file_type().is_symlink() {
        anyhow::bail!(
            "Refusing to follow a symbolic link in the output directory: {}",
            path.display()
        );
    }
    if !metadata.is_dir() {
        anyhow::bail!("Not a directory: {}", path.display());
    }
    Ok(())
}

/// The local files written by one pull, by file identity, with the device
/// paths written to each
///
/// The checks are best effort. A file whose attributes cannot be read is
/// neither recorded nor checked, so it is copied as it was before these
/// checks existed. A match also needs the device paths to differ only in case
/// or Unicode form, because a file identity is not always unique: SMB shares
/// without file IDs derive the inode from the names along the path.
#[derive(Default)]
struct WrittenFiles {
    paths: HashMap<FileIdentity, Vec<String>>,
}

impl WrittenFiles {
    /// Records that `local` now holds the device file `remote_path`
    fn record(&mut self, local: &Path, remote_path: &str) {
        if let Some(identity) = FileIdentity::of(local) {
            self.insert(identity, remote_path);
        }
    }

    fn insert(&mut self, identity: FileIdentity, remote_path: &str) {
        self.paths
            .entry(identity)
            .or_default()
            .push(remote_path.to_owned());
    }

    /// Returns the device path of a file this pull already wrote to `local`,
    /// if `local` exists and that path differs from `remote_path` only in case
    /// or Unicode form
    fn pulled_to(&self, local: &Path, remote_path: &str) -> Option<&str> {
        FileIdentity::of(local).and_then(|identity| self.earlier(identity, remote_path))
    }

    fn earlier(&self, identity: FileIdentity, remote_path: &str) -> Option<&str> {
        self.paths
            .get(&identity)?
            .iter()
            .map(String::as_str)
            .find(|earlier| folded(earlier).eq(folded(remote_path)))
    }
}

/// `name` with case and Unicode form removed, to compare names the way
/// case-insensitive APFS and HFS+ volumes do
///
/// This is an approximation. Names that it keeps apart but the volume treats
/// as one are not reported as collisions, so the later file replaces the
/// earlier one, as it did before these checks existed.
fn folded(name: &str) -> impl Iterator<Item = char> + '_ {
    name.nfd().flat_map(char::to_lowercase).nfd()
}

/// Identifies a local file independently of the name used to reach it
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

impl FileIdentity {
    /// The identity of the file at `path`, or `None` if it does not exist or
    /// its attributes cannot be read
    fn of(path: &Path) -> Option<Self> {
        let metadata = fs::symlink_metadata(path).ok()?;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

/// Creates an empty temporary file next to `destination` and returns its path
///
/// The file is created exclusively, so it never replaces an existing file,
/// and only this pull writes to it.
fn create_partial_file(destination: &Path) -> Result<PathBuf> {
    let pid = process::id();
    for attempt in 0..PARTIAL_NAME_ATTEMPTS {
        let path = partial_path(destination, pid, attempt);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to create temporary file: {}", path.display())
                });
            }
        }
    }
    Err(anyhow::anyhow!(
        "Failed to find a free temporary name next to {}",
        destination.display()
    ))
}

/// Returns a temporary path next to `destination`, unique to process `pid`
/// and `attempt`
///
/// The name is short, so it fits wherever the destination's name fits.
fn partial_path(destination: &Path, pid: u32, attempt: u32) -> PathBuf {
    destination.with_file_name(format!(".idig-partial-{pid}-{attempt}"))
}

/// Maps a normalized device path to its location under `output_dir`
fn local_path(output_dir: &Path, remote_path: &str) -> PathBuf {
    remote_path
        .split('/')
        .filter(|component| !component.is_empty())
        .fold(output_dir.to_path_buf(), |path, component| {
            path.join(component)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;
    use predicates::path;
    use pretty_assertions::assert_eq;
    use std::collections::{BTreeMap, HashSet};
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    enum MockEntry {
        File(Vec<u8>),
        Directory,
        Symlink,
    }

    /// In-memory device file system keyed by absolute path
    struct MockFileSystem {
        entries: BTreeMap<String, MockEntry>,
        failing_reads: HashSet<String>,
        interrupted_reads: HashSet<String>,
        failing_lists: HashSet<String>,
        extra_names: BTreeMap<String, Vec<String>>,
    }

    impl MockFileSystem {
        fn new() -> Self {
            let mut entries = BTreeMap::new();
            entries.insert("/".to_owned(), MockEntry::Directory);
            Self {
                entries,
                failing_reads: HashSet::new(),
                interrupted_reads: HashSet::new(),
                failing_lists: HashSet::new(),
                extra_names: BTreeMap::new(),
            }
        }

        fn dir(mut self, path: &str) -> Self {
            self.entries.insert(path.to_owned(), MockEntry::Directory);
            self
        }

        fn file(mut self, path: &str, content: &str) -> Self {
            self.entries.insert(
                path.to_owned(),
                MockEntry::File(content.as_bytes().to_vec()),
            );
            self
        }

        fn symlink(mut self, path: &str) -> Self {
            self.entries.insert(path.to_owned(), MockEntry::Symlink);
            self
        }

        fn failing_read(mut self, path: &str) -> Self {
            self.failing_reads.insert(path.to_owned());
            self
        }

        /// Makes `copy_file(path)` write part of the file and then fail
        fn interrupted_read(mut self, path: &str) -> Self {
            self.interrupted_reads.insert(path.to_owned());
            self
        }

        fn failing_list(mut self, path: &str) -> Self {
            self.failing_lists.insert(path.to_owned());
            self
        }

        /// Makes `list_dir(dir)` also return `name`, which has no entry of its own
        fn extra_name(mut self, dir: &str, name: &str) -> Self {
            self.extra_names
                .entry(dir.to_owned())
                .or_default()
                .push(name.to_owned());
            self
        }
    }

    impl DeviceFileSystem for MockFileSystem {
        async fn entry_kind(&mut self, path: &str) -> Result<DeviceEntryKind> {
            match self.entries.get(path) {
                Some(MockEntry::File(_)) => Ok(DeviceEntryKind::File),
                Some(MockEntry::Directory) => Ok(DeviceEntryKind::Directory),
                Some(MockEntry::Symlink) => Ok(DeviceEntryKind::Symlink),
                None => Err(anyhow::anyhow!("No such file: {path}")),
            }
        }

        async fn list_dir(&mut self, path: &str) -> Result<Vec<String>> {
            if self.failing_lists.contains(path) {
                return Err(anyhow::anyhow!("Permission denied"));
            }
            let prefix = if path == "/" {
                "/".to_owned()
            } else {
                format!("{path}/")
            };
            let mut names: Vec<String> = self
                .entries
                .keys()
                .filter_map(|key| key.strip_prefix(&prefix))
                .filter(|rest| !rest.is_empty() && !rest.contains('/'))
                .map(ToOwned::to_owned)
                .collect();
            if let Some(extra) = self.extra_names.get(path) {
                names.extend(extra.iter().cloned());
            }
            Ok(names)
        }

        async fn copy_file(&mut self, path: &str, destination: &Path) -> Result<u64> {
            if self.failing_reads.contains(path) {
                return Err(anyhow::anyhow!("Permission denied"));
            }
            let Some(MockEntry::File(content)) = self.entries.get(path) else {
                return Err(anyhow::anyhow!("Not a file: {path}"));
            };
            if self.interrupted_reads.contains(path) {
                fs::write(destination, content.get(..1).unwrap_or_default())?;
                return Err(anyhow::anyhow!("Connection lost"));
            }
            fs::write(destination, content)?;
            Ok(u64::try_from(content.len())?)
        }
    }

    #[tokio::test]
    async fn test_pull_directory_recursively() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/DCIM")
            .dir("/DCIM/100APPLE")
            .file("/DCIM/100APPLE/IMG_0001.HEIC", "photo1")
            .file("/DCIM/100APPLE/IMG_0002.MOV", "video")
            .dir("/DCIM/101APPLE")
            .file("/DCIM/101APPLE/IMG_0100.HEIC", "photo2")
            .file("/Downloads/other.txt", "not pulled");
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "/DCIM", output.path())
            .await?;

        assert_eq!(result.pulled_count, 3);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.total_bytes, 17);
        assert!(result.errors.is_empty());
        output.child("DCIM/100APPLE/IMG_0001.HEIC").assert("photo1");
        output.child("DCIM/100APPLE/IMG_0002.MOV").assert("video");
        output.child("DCIM/101APPLE/IMG_0100.HEIC").assert("photo2");
        output.child("Downloads").assert(path::missing());
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_single_file() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Downloads")
            .file("/Downloads/report.pdf", "pdf");
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "Downloads/report.pdf", output.path())
            .await?;

        assert_eq!(result.pulled_count, 1);
        assert_eq!(result.total_bytes, 3);
        output.child("Downloads/report.pdf").assert("pdf");
        Ok(())
    }

    /// Collision checks are best effort: a file whose attributes cannot be
    /// read is still pulled, as it was before the checks existed
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_pull_copes_with_unreadable_file_attributes() -> Result<()> {
        use std::process::Command;
        let mut file_system = MockFileSystem::new()
            .dir("/Downloads")
            .file("/Downloads/report.pdf", "pdf");
        let output = TempDir::new()?;
        let downloads = output.child("Downloads");
        downloads.create_dir_all()?;
        // Files created in Downloads deny reading their attributes, even to
        // their owner. Downloads itself stays readable.
        let denied = Command::new("chmod")
            .args(["+a", "everyone deny readattr,file_inherit,only_inherit"])
            .arg(downloads.path())
            .status()?;
        assert!(denied.success());

        let mut results = Vec::new();
        for _ in 0..2 {
            results.push(
                PullService::new()
                    .pull(&mut file_system, "Downloads/report.pdf", output.path())
                    .await,
            );
        }
        let allowed = Command::new("chmod")
            .args(["-R", "-N"])
            .arg(output.path())
            .status()?;
        assert!(allowed.success());

        for result in results {
            let result = result?;
            assert_eq!(result.errors, Vec::new());
            assert_eq!(result.pulled_count, 1);
        }
        downloads.child("report.pdf").assert("pdf");
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_root() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Books")
            .file("/Books/a.epub", "book")
            .file("/top.txt", "top");
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "/", output.path())
            .await?;

        assert_eq!(result.pulled_count, 2);
        output.child("Books/a.epub").assert("book");
        output.child("top.txt").assert("top");
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_preserves_empty_directories() -> Result<()> {
        let mut file_system = MockFileSystem::new().dir("/Recordings");
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "/Recordings", output.path())
            .await?;

        assert_eq!(result.pulled_count, 0);
        output.child("Recordings").assert(path::is_dir());
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_skips_symlinks() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/a.txt", "a")
            .symlink("/Media/link");
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "/Media", output.path())
            .await?;

        assert_eq!(result.pulled_count, 1);
        assert_eq!(result.skipped_count, 1);
        output.child("Media/link").assert(path::missing());
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_records_errors_and_continues() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/locked.txt", "secret")
            .file("/Media/open.txt", "ok")
            .failing_read("/Media/locked.txt");
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "/Media", output.path())
            .await?;

        assert_eq!(result.pulled_count, 1);
        assert_eq!(
            result.errors,
            vec![PullError {
                path: "/Media/locked.txt".to_owned(),
                error: "Permission denied".to_owned(),
            }]
        );
        output.child("Media/open.txt").assert("ok");
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_interrupted_file_keeps_earlier_copy() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/movie.mov", "new contents")
            .file("/Media/new.mov", "fresh")
            .interrupted_read("/Media/movie.mov")
            .interrupted_read("/Media/new.mov");
        let output = TempDir::new()?;
        output.child("Media/movie.mov").write_str("old contents")?;

        let result = PullService::new()
            .pull(&mut file_system, "/Media", output.path())
            .await?;

        assert_eq!(result.pulled_count, 0);
        assert_eq!(result.errors.len(), 2);
        output.child("Media/movie.mov").assert("old contents");
        output.child("Media/new.mov").assert(path::missing());
        assert_eq!(
            partial_files(&output.path().join("Media"))?,
            Vec::<String>::new()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_replaces_earlier_copy() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/movie.mov", "new contents");
        let output = TempDir::new()?;
        output.child("Media/movie.mov").write_str("old contents")?;

        let result = PullService::new()
            .pull(&mut file_system, "/Media", output.path())
            .await?;

        assert_eq!(result.pulled_count, 1);
        output.child("Media/movie.mov").assert("new contents");
        assert_eq!(
            partial_files(&output.path().join("Media"))?,
            Vec::<String>::new()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_leaves_existing_temporary_names_alone() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/movie.mov", "new contents")
            .file("/Media/other.mov", "other")
            .failing_read("/Media/other.mov");
        let output = TempDir::new()?;
        let taken = partial_path(&output.path().join("Media/movie.mov"), process::id(), 0);
        output.child("Media").create_dir_all()?;
        fs::write(&taken, "unrelated")?;

        let result = PullService::new()
            .pull(&mut file_system, "/Media", output.path())
            .await?;

        assert_eq!(result.pulled_count, 1);
        output.child("Media/movie.mov").assert("new contents");
        assert_eq!(fs::read_to_string(&taken)?, "unrelated");
        assert_eq!(partial_files(&output.path().join("Media"))?.len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_pull_replaces_linked_file_without_following_it() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/a.txt", "new");
        let output = TempDir::new()?;
        let elsewhere = TempDir::new()?;
        let target = elsewhere.child("important.txt");
        target.write_str("important")?;
        output.child("Media").create_dir_all()?;
        symlink(target.path(), output.path().join("Media/a.txt"))?;

        let result = PullService::new()
            .pull(&mut file_system, "/Media", output.path())
            .await?;

        assert_eq!(result.pulled_count, 1);
        target.assert("important");
        let pulled = output.path().join("Media/a.txt");
        assert!(fs::symlink_metadata(&pulled)?.is_file());
        assert_eq!(fs::read_to_string(pulled)?, "new");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_pull_accepts_linked_output_root() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/a.txt", "a");
        let real = TempDir::new()?;
        let links = TempDir::new()?;
        let output = links.path().join("out");
        symlink(real.path(), &output)?;

        let result = PullService::new()
            .pull(&mut file_system, "/Media", &output)
            .await?;

        assert_eq!(result.pulled_count, 1);
        real.child("Media/a.txt").assert("a");
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_file_with_longest_name() -> Result<()> {
        let name = format!("{}.txt", "a".repeat(251));
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file(&format!("/Media/{name}"), "long");
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "/Media", output.path())
            .await?;

        assert_eq!(result.pulled_count, 1);
        output.child(format!("Media/{name}")).assert("long");
        Ok(())
    }

    /// Names of the temporary files left in `dir`
    fn partial_files(dir: &Path) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with(".idig-partial-") {
                names.push(name);
            }
        }
        Ok(names)
    }

    #[tokio::test]
    async fn test_pull_unlistable_directory_leaves_nothing_behind() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Container")
            .dir("/Container/Library")
            .dir("/Container/Documents")
            .file("/Container/Documents/a.txt", "a")
            .failing_list("/Container/Library");
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "/Container", output.path())
            .await?;

        assert_eq!(result.pulled_count, 1);
        assert_eq!(
            result.errors,
            vec![PullError {
                path: "/Container/Library".to_owned(),
                error: "Permission denied".to_owned(),
            }]
        );
        output.child("Container/Documents/a.txt").assert("a");
        output.child("Container/Library").assert(path::missing());
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_rejects_unsafe_names_from_device() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/ok.txt", "ok")
            .extra_name("/Media", "..");
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "/Media", output.path())
            .await?;

        assert_eq!(result.pulled_count, 1);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(
            result.errors.first().map(|e| e.path.as_str()),
            Some("/Media/..")
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_missing_path_is_an_error() -> Result<()> {
        let mut file_system = MockFileSystem::new();
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "/NoSuchDir", output.path())
            .await;

        assert!(result.is_err());
        if let Err(error) = result {
            assert!(error.to_string().contains("/NoSuchDir"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_rejects_parent_components() -> Result<()> {
        let mut file_system = MockFileSystem::new();
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "/DCIM/../..", output.path())
            .await;

        assert!(result.is_err());
        Ok(())
    }

    #[test]
    fn test_normalize_remote_path() -> Result<()> {
        assert_eq!(normalize_remote_path("")?, "/");
        assert_eq!(normalize_remote_path("/")?, "/");
        assert_eq!(normalize_remote_path("DCIM")?, "/DCIM");
        assert_eq!(normalize_remote_path("/DCIM/")?, "/DCIM");
        assert_eq!(
            normalize_remote_path("//DCIM/./100APPLE")?,
            "/DCIM/100APPLE"
        );
        assert!(normalize_remote_path("/DCIM/..").is_err());
        Ok(())
    }

    #[test]
    fn test_join_remote_path() {
        assert_eq!(join_remote_path("/", "DCIM"), "/DCIM");
        assert_eq!(join_remote_path("/DCIM", "100APPLE"), "/DCIM/100APPLE");
    }

    #[test]
    fn test_partial_path() {
        assert_eq!(
            partial_path(Path::new("/tmp/out/DCIM/IMG_0001.HEIC"), 42, 3),
            PathBuf::from("/tmp/out/DCIM/.idig-partial-42-3")
        );
    }

    #[test]
    fn test_local_path() {
        let output = Path::new("/tmp/out");
        assert_eq!(local_path(output, "/"), PathBuf::from("/tmp/out"));
        assert_eq!(
            local_path(output, "/DCIM/100APPLE/a.jpg"),
            PathBuf::from("/tmp/out/DCIM/100APPLE/a.jpg")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_pull_refuses_linked_directory_in_output() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/DCIM")
            .file("/DCIM/IMG_0001.HEIC", "photo")
            .dir("/Books")
            .file("/Books/a.epub", "book");
        let output = TempDir::new()?;
        let elsewhere = TempDir::new()?;
        symlink(elsewhere.path(), output.path().join("DCIM"))?;

        let result = PullService::new()
            .pull(&mut file_system, "/", output.path())
            .await?;

        assert_eq!(result.pulled_count, 1);
        output.child("Books/a.epub").assert("book");
        let failed: Vec<&str> = result.errors.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(failed, vec!["/DCIM"]);
        assert_eq!(fs::read_dir(elsewhere.path())?.count(), 0);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_pull_file_refuses_linked_parent_in_output() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/DCIM")
            .dir("/DCIM/100APPLE")
            .file("/DCIM/100APPLE/IMG_0001.HEIC", "photo");
        let output = TempDir::new()?;
        let elsewhere = TempDir::new()?;
        output.child("DCIM").create_dir_all()?;
        symlink(elsewhere.path(), output.path().join("DCIM/100APPLE"))?;

        let result = PullService::new()
            .pull(
                &mut file_system,
                "/DCIM/100APPLE/IMG_0001.HEIC",
                output.path(),
            )
            .await?;

        assert_eq!(result.pulled_count, 0);
        let failed: Vec<&str> = result.errors.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(failed, vec!["/DCIM/100APPLE/IMG_0001.HEIC"]);
        assert_eq!(fs::read_dir(elsewhere.path())?.count(), 0);
        Ok(())
    }

    /// Two pulls into the same output may create the same new directory at
    /// once; neither may fail because the other got there first
    #[test]
    fn test_create_dirs_below_tolerates_a_concurrent_creator() -> Result<()> {
        use std::sync::{Arc, Barrier};
        use std::thread;
        let output = TempDir::new()?;
        for round in 0..200 {
            let dir = output.path().join(format!("round-{round}/DCIM/100APPLE"));
            let barrier = Arc::new(Barrier::new(2));
            let workers: Vec<_> = (0..2)
                .map(|_| {
                    let (output, dir, barrier) = (
                        output.path().to_path_buf(),
                        dir.clone(),
                        Arc::clone(&barrier),
                    );
                    thread::spawn(move || {
                        barrier.wait();
                        create_dirs_below(&output, &dir).map_err(|error| format!("{error:#}"))
                    })
                })
                .collect();
            for worker in workers {
                let created = worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("worker panicked"))?;
                assert_eq!(created, Ok(()), "round {round}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_never_silently_overwrites_case_variants() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Docs")
            .file("/Docs/Report.pdf", "upper")
            .file("/Docs/report.pdf", "lower");
        let output = TempDir::new()?;
        // Probed separately, so a wrong result cannot pick the branch that
        // accepts it.
        output.child("case-probe").touch()?;
        let case_sensitive = fs::symlink_metadata(output.path().join("CASE-PROBE"))
            .is_err_and(|error| error.kind() == ErrorKind::NotFound);

        let result = PullService::new()
            .pull(&mut file_system, "/Docs", output.path())
            .await?;

        let entries = fs::read_dir(output.path().join("Docs"))?.count();
        if case_sensitive {
            // Case-sensitive volume: both files are kept.
            assert_eq!(result.pulled_count, 2);
            assert!(result.errors.is_empty());
            output.child("Docs/Report.pdf").assert("upper");
            output.child("Docs/report.pdf").assert("lower");
        } else {
            // Case-insensitive volume: the second file is reported, and the
            // first one is kept.
            assert_eq!(entries, 1);
            assert_eq!(result.pulled_count, 1);
            let failed: Vec<&str> = result.errors.iter().map(|e| e.path.as_str()).collect();
            assert_eq!(failed, vec!["/Docs/report.pdf"]);
            output.child("Docs/Report.pdf").assert("upper");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_never_silently_overwrites_unicode_variants() -> Result<()> {
        let composed = "/Docs/\u{e9}.txt";
        let decomposed = "/Docs/e\u{301}.txt";
        let mut file_system = MockFileSystem::new()
            .dir("/Docs")
            .file(composed, "composed")
            .file(decomposed, "decomposed");
        let output = TempDir::new()?;
        // Probed separately, so a wrong result cannot pick the branch that
        // accepts it.
        output.child("\u{e9}").touch()?;
        let form_sensitive = fs::symlink_metadata(output.path().join("e\u{301}"))
            .is_err_and(|error| error.kind() == ErrorKind::NotFound);

        let result = PullService::new()
            .pull(&mut file_system, "/Docs", output.path())
            .await?;

        let entries = fs::read_dir(output.path().join("Docs"))?.count();
        if form_sensitive {
            assert_eq!(entries, 2);
            assert_eq!(result.pulled_count, 2);
            assert!(result.errors.is_empty());
        } else {
            // The device lists the decomposed name first, as it sorts first.
            assert_eq!(entries, 1);
            assert_eq!(result.pulled_count, 1);
            let failed: Vec<&str> = result.errors.iter().map(|e| e.path.as_str()).collect();
            assert_eq!(failed, vec![composed]);
            output.child("Docs/e\u{301}.txt").assert("decomposed");
        }
        Ok(())
    }

    #[test]
    fn test_written_files_match_only_names_that_differ_in_case_or_form() {
        let photo = FileIdentity {
            device: 1,
            inode: 42,
        };
        let accented = FileIdentity {
            device: 1,
            inode: 43,
        };
        let mut written = WrittenFiles::default();
        written.insert(photo, "/A/B/Photo.jpg");
        written.insert(accented, "/\u{e9}.txt");

        assert_eq!(
            written.earlier(photo, "/a/b/PHOTO.JPG"),
            Some("/A/B/Photo.jpg")
        );
        assert_eq!(
            written.earlier(accented, "/E\u{301}.TXT"),
            Some("/\u{e9}.txt")
        );
        // SMB shares without file IDs derive the inode from the names along
        // the path, so these distinct files can share one.
        assert_eq!(written.earlier(photo, "/B/A/Photo.jpg"), None);
        assert_eq!(written.earlier(photo, "/A/B/Photo.jpeg"), None);
    }
}
