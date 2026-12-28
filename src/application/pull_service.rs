//! Pull service for copying files from a connected device

use super::confined::{AtomicFile, RelPath, Root};
use super::output_dir::{Output, WrittenFiles, apple_double_depth};
use crate::domain::repositories::DeviceFileSystem;
use crate::domain::value_objects::DeviceEntryKind;
use anyhow::{Context as _, Result};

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

    /// Copies `remote_path` from the device into the output directory
    ///
    /// Directories are copied recursively. Each file lands at its device path
    /// under the output directory, so pulling `/DCIM/100APPLE` writes
    /// `<output>/DCIM/100APPLE/...`. Symbolic links and special files are
    /// skipped. A failure on one entry is recorded and the rest are still copied.
    /// A file that fails part way leaves any earlier local copy untouched.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `remote_path` contains a `..` component
    /// - `remote_path` does not exist on the device
    /// - The output directory cannot be created or opened, or, for a new
    ///   one, something is already there
    #[allow(
        clippy::future_not_send,
        reason = "DeviceFileSystem trait doesn't guarantee Send futures"
    )]
    #[inline]
    pub async fn pull<F: DeviceFileSystem>(
        &self,
        file_system: &mut F,
        remote_path: &str,
        output: Output<'_>,
    ) -> Result<PullResult> {
        let root = normalize_remote_path(remote_path)?;
        let root_kind = file_system
            .entry_kind(&root)
            .await
            .with_context(|| format!("Failed to access {root} on the device"))?;

        let output = output.open(|_| Ok(()))?;

        let mut result = PullResult::default();
        let mut written = WrittenFiles::default();
        let mut pending = vec![(root, root_kind)];

        while let Some((path, kind)) = pending.pop() {
            match kind {
                DeviceEntryKind::File => {
                    match Self::pull_file(file_system, &path, &output, &mut written).await {
                        Ok(bytes) => {
                            result.pulled_count = result.pulled_count.saturating_add(1);
                            result.total_bytes = result.total_bytes.saturating_add(bytes);
                        }
                        Err(e) => result.push_error(path, &e),
                    }
                }
                DeviceEntryKind::Directory => {
                    match Self::expand_directory(file_system, &path, &output).await {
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
        root: &Root,
        written: &mut WrittenFiles,
    ) -> Result<u64> {
        let (dirs, name) = RelPath::parse_file(local_path(path))?;
        // The output directory may hold links that someone else placed, so
        // none are followed.
        let dir = root.create_dirs(&dirs, |_| Ok(()))?;
        if let Some(earlier) = written.written_to(&dir, &name)? {
            anyhow::bail!(
                "{} already holds {earlier} from this pull; the names differ only in case \
                 or in Unicode form, which this volume does not distinguish",
                dir.path_of(&name).display()
            );
        }
        written.ensure_apart_from_attributes(&dir, &name, "pull")?;

        let mut output = AtomicFile::create(&dir, &name)?;
        match file_system.copy_file(path, output.file()).await {
            Ok(bytes) => {
                output.commit()?;
                // Recorded under its final name: some file systems, such as
                // SMB shares without file IDs, derive the inode from the name.
                written.record(&dir, &name, path);
                Ok(bytes)
            }
            Err(error) => Err(output.discard(error)),
        }
    }

    /// Lists the directory at `path`, creates its local counterpart, and
    /// returns its children with their kinds, plus errors for children that
    /// could not be inspected
    async fn expand_directory<F: DeviceFileSystem>(
        file_system: &mut F,
        path: &str,
        root: &Root,
    ) -> Result<(Vec<(String, DeviceEntryKind)>, Vec<PullError>)> {
        // List first, so a directory the device refuses to list leaves nothing behind.
        let mut names = file_system.list_dir(path).await?;
        // A name before the same name with `._` in front, where macOS keeps
        // the extended attributes of the first, so that the second is the
        // one refused (#154). Names that a volume may not tell apart sort
        // among themselves as before.
        names.sort_by(|a, b| {
            apple_double_depth(a)
                .cmp(&apple_double_depth(b))
                .then_with(|| a.cmp(b))
        });

        root.create_dirs(&RelPath::parse(local_path(path))?, |_| Ok(()))?;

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
            if has_control_character(&name) {
                errors.push(PullError {
                    path: child,
                    error: "Device returned a name with control characters".to_owned(),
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

/// Returns whether `name` has a C0 or C1 control character or DEL
///
/// Such a name is not pulled. idevice prints the path of a file it fails to
/// close as it is, so the name could send escape sequences to the terminal
/// (#162). Other characters that idig escapes when it shows a name, such as a
/// right-to-left mark, cannot control a terminal and can be part of an
/// ordinary name, so they are pulled.
fn has_control_character(name: &str) -> bool {
    name.chars().any(char::is_control)
}

/// Maps a normalized device path to its path below the output directory
fn local_path(remote_path: &str) -> &str {
    remote_path.strip_prefix('/').unwrap_or(remote_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::output_dir::partial_path;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;
    use predicates::path;
    use pretty_assertions::assert_eq;
    use std::collections::{BTreeMap, HashSet};
    use std::fs;
    use std::io::ErrorKind;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::path::Path;
    use std::process;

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
        /// Every path passed to `entry_kind`, `list_dir` or `copy_file`
        used: Vec<String>,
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
                used: Vec::new(),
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

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "a test double answers at once, as the trait allows"
    )]
    impl DeviceFileSystem for MockFileSystem {
        async fn entry_kind(&mut self, path: &str) -> Result<DeviceEntryKind> {
            self.used.push(path.to_owned());
            match self.entries.get(path) {
                Some(MockEntry::File(_)) => Ok(DeviceEntryKind::File),
                Some(MockEntry::Directory) => Ok(DeviceEntryKind::Directory),
                Some(MockEntry::Symlink) => Ok(DeviceEntryKind::Symlink),
                None => Err(anyhow::anyhow!("No such file: {path}")),
            }
        }

        async fn list_dir(&mut self, path: &str) -> Result<Vec<String>> {
            self.used.push(path.to_owned());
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

        async fn copy_file(&mut self, path: &str, destination: &mut fs::File) -> Result<u64> {
            use std::io::Write as _;
            self.used.push(path.to_owned());
            if self.failing_reads.contains(path) {
                return Err(anyhow::anyhow!("Permission denied"));
            }
            let Some(MockEntry::File(content)) = self.entries.get(path) else {
                return Err(anyhow::anyhow!("Not a file: {path}"));
            };
            if self.interrupted_reads.contains(path) {
                destination.write_all(content.get(..1).unwrap_or_default())?;
                return Err(anyhow::anyhow!("Connection lost"));
            }
            destination.write_all(content)?;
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
            .pull(&mut file_system, "/DCIM", Output::Existing(output.path()))
            .await?;

        assert_eq!(result.pulled_count, 3);
        assert_eq!(result.skipped_count, 0);
        assert_eq!(result.total_bytes, 17);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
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
            .pull(
                &mut file_system,
                "Downloads/report.pdf",
                Output::Existing(output.path()),
            )
            .await?;

        assert_eq!(result.pulled_count, 1);
        assert_eq!(result.total_bytes, 3);
        output.child("Downloads/report.pdf").assert("pdf");
        Ok(())
    }

    /// A file whose attributes cannot be read by its path is checked through a
    /// descriptor instead, so a later pull still replaces it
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
                    .pull(
                        &mut file_system,
                        "Downloads/report.pdf",
                        Output::Existing(output.path()),
                    )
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
            .pull(&mut file_system, "/", Output::Existing(output.path()))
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
            .pull(
                &mut file_system,
                "/Recordings",
                Output::Existing(output.path()),
            )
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
            .pull(&mut file_system, "/Media", Output::Existing(output.path()))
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
            .pull(&mut file_system, "/Media", Output::Existing(output.path()))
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
            .pull(&mut file_system, "/Media", Output::Existing(output.path()))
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
            .pull(&mut file_system, "/Media", Output::Existing(output.path()))
            .await?;

        assert_eq!(result.pulled_count, 1);
        output.child("Media/movie.mov").assert("new contents");
        assert_eq!(
            partial_files(&output.path().join("Media"))?,
            Vec::<String>::new()
        );
        Ok(())
    }

    /// Pulled files get the permission bits `0600`, as extracted files do,
    /// whatever an earlier copy had. Neither an earlier copy's permission
    /// bits nor its access control list is carried over (#203).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_pull_creates_files_with_mode_0600() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/new.mov", "new contents")
            .file("/Media/open.mov", "new contents")
            .file("/Media/narrower.mov", "new contents");
        let output = TempDir::new()?;
        let media = output.child("Media");
        for (file_name, permissions) in [("open.mov", 0o644), ("narrower.mov", 0o400)] {
            media.child(file_name).write_str("old contents")?;
            fs::set_permissions(
                media.child(file_name).path(),
                fs::Permissions::from_mode(permissions),
            )?;
        }

        let result = PullService::new()
            .pull(&mut file_system, "/Media", Output::Existing(output.path()))
            .await?;

        assert_eq!(result.pulled_count, 3);
        for file_name in ["new.mov", "open.mov", "narrower.mov"] {
            media.child(file_name).assert("new contents");
            let mode = fs::metadata(media.child(file_name).path())?
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(mode, 0o600, "{file_name}");
        }
        Ok(())
    }

    /// An earlier copy that an access control list, not its permission
    /// bits, made private is replaced by a copy whose bits give others no
    /// access. Before, the new copy got the earlier copy's `0644`, and the list
    /// was not carried over, so others could read it (#203).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_pull_replaces_a_copy_made_private_by_an_access_control_list() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        use std::process::Command;
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/movie.mov", "new contents");
        let output = TempDir::new()?;
        let earlier = output.child("Media/movie.mov");
        earlier.write_str("old contents")?;
        fs::set_permissions(earlier.path(), fs::Permissions::from_mode(0o644))?;
        // Its attributes stay readable, so its bits could be matched.
        let denied = Command::new("chmod")
            .args(["+a", "everyone deny read"])
            .arg(earlier.path())
            .status()?;
        anyhow::ensure!(denied.success(), "chmod failed");

        let result = PullService::new()
            .pull(&mut file_system, "/Media", Output::Existing(output.path()))
            .await?;

        assert_eq!(result.pulled_count, 1);
        earlier.assert("new contents");
        let mode = fs::metadata(earlier.path())?.permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600);
        Ok(())
    }

    /// By default, `device pull` creates its output directory, and refuses
    /// one that exists, before writing anything into it (#200)
    #[tokio::test]
    async fn test_pull_into_a_new_output_directory() -> Result<()> {
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/movie.mov", "new contents");
        let temp = TempDir::new()?;
        let output = temp.path().join("pulled");

        let result = PullService::new()
            .pull(&mut file_system, "/Media", Output::New(&output))
            .await?;

        assert_eq!(result.pulled_count, 1);
        assert_eq!(
            fs::read_to_string(output.join("Media/movie.mov"))?,
            "new contents"
        );

        let again = PullService::new()
            .pull(&mut file_system, "/Media", Output::New(&output))
            .await;

        assert_eq!(
            again.err().map(|error| format!("{error:#}")),
            Some(format!(
                "Output directory already exists: {}; name a new one, or pass \
                 --into-existing to write into it",
                output.display()
            ))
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
            .pull(&mut file_system, "/Media", Output::Existing(output.path()))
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
            .pull(&mut file_system, "/Media", Output::Existing(output.path()))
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
            .pull(&mut file_system, "/Media", Output::Existing(&output))
            .await?;

        assert_eq!(result.pulled_count, 1);
        real.child("Media/a.txt").assert("a");
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_file_with_longest_name() -> Result<()> {
        let output = TempDir::new()?;
        pull_longest_name(output.path()).await
    }

    /// On exFAT, which keeps extended attributes in `._name` files, the name
    /// with `._` in front is too long for any file to have, so no file of
    /// this run is there (#154)
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_pull_file_with_longest_name_on_exfat() -> Result<()> {
        use crate::application::test_disk_image::DiskImage;
        let volume = DiskImage::attach("ExFAT")?;
        let output = volume.mount.join("out");
        fs::create_dir(&output)?;
        pull_longest_name(&output).await
    }

    /// Pulls a file whose name is as long as a volume allows into `output`
    async fn pull_longest_name(output: &Path) -> Result<()> {
        let name = format!("{}.txt", "a".repeat(251));
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file(&format!("/Media/{name}"), "long");

        let result = PullService::new()
            .pull(&mut file_system, "/Media", Output::Existing(output))
            .await?;

        let failed: Vec<&str> = result.errors.iter().map(|e| e.error.as_str()).collect();
        assert_eq!(result.pulled_count, 1, "{failed:?}");
        assert_eq!(
            fs::read_to_string(output.join("Media").join(&name))?,
            "long"
        );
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
            .pull(
                &mut file_system,
                "/Container",
                Output::Existing(output.path()),
            )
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
            .pull(&mut file_system, "/Media", Output::Existing(output.path()))
            .await?;

        assert_eq!(result.pulled_count, 1);
        // The message tells this check from the ones that come after it,
        // which would refuse the name too
        assert_eq!(
            result.errors,
            [PullError {
                path: "/Media/..".to_owned(),
                error: "Device returned an invalid entry name".to_owned(),
            }]
        );
        Ok(())
    }

    /// Names of every file and folder under `dir`, at any depth
    fn names_below(dir: &Path) -> Result<Vec<String>> {
        let mut names = Vec::new();
        let mut pending = vec![dir.to_owned()];
        while let Some(current) = pending.pop() {
            for entry in fs::read_dir(current)? {
                let entry = entry?;
                names.push(entry.file_name().to_string_lossy().into_owned());
                if entry.file_type()?.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        Ok(names)
    }

    /// A name with a control character never reaches the device's file
    /// functions, because idevice prints the path of a file it fails to close
    /// as it is (#162). A right-to-left mark cannot control a terminal, and
    /// can be part of an ordinary name, so it is pulled.
    #[tokio::test]
    async fn test_pull_refuses_names_with_control_characters() -> Result<()> {
        let title = "/Media/\u{1b}]0;title\u{7}.txt";
        let line = "/Media/a\nb.txt";
        let erase = "/Media/\u{9b}2J";
        let deleted = "/Media/x\u{7f}.txt";
        let mut file_system = MockFileSystem::new()
            .dir("/Media")
            .file("/Media/ok.txt", "ok")
            .file("/Media/\u{200f}name.txt", "right to left")
            .file(title, "x")
            .file(line, "x")
            .file(deleted, "x")
            .dir(erase)
            .file(&format!("{erase}/inner.txt"), "x");
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(&mut file_system, "/Media", Output::Existing(output.path()))
            .await?;

        assert_eq!(result.pulled_count, 2);
        let mut refused: Vec<(&str, &str)> = result
            .errors
            .iter()
            .map(|error| (error.path.as_str(), error.error.as_str()))
            .collect();
        refused.sort_unstable();
        let message = "Device returned a name with control characters";
        let mut expected = vec![
            (title, message),
            (line, message),
            (deleted, message),
            (erase, message),
        ];
        expected.sort_unstable();
        assert_eq!(refused, expected);
        let reached: Vec<&String> = file_system
            .used
            .iter()
            .filter(|path| path.chars().any(char::is_control))
            .collect();
        assert_eq!(reached, Vec::<&String>::new());
        let mut written = names_below(output.path())?;
        written.sort_unstable();
        assert_eq!(written, ["Media", "ok.txt", "\u{200f}name.txt"]);
        Ok(())
    }

    #[tokio::test]
    async fn test_pull_missing_path_is_an_error() -> Result<()> {
        let mut file_system = MockFileSystem::new();
        let output = TempDir::new()?;

        let result = PullService::new()
            .pull(
                &mut file_system,
                "/NoSuchDir",
                Output::Existing(output.path()),
            )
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
            .pull(
                &mut file_system,
                "/DCIM/../..",
                Output::Existing(output.path()),
            )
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
    fn test_local_path() {
        assert_eq!(local_path("/"), "");
        assert_eq!(local_path("/DCIM/100APPLE/a.jpg"), "DCIM/100APPLE/a.jpg");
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
            .pull(&mut file_system, "/", Output::Existing(output.path()))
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
                Output::Existing(output.path()),
            )
            .await?;

        assert_eq!(result.pulled_count, 0);
        let failed: Vec<&str> = result.errors.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(failed, vec!["/DCIM/100APPLE/IMG_0001.HEIC"]);
        assert_eq!(fs::read_dir(elsewhere.path())?.count(), 0);
        Ok(())
    }

    /// Two directories on the device whose names differ only in case are one
    /// on a volume such as exFAT, and each is sorted by itself, so
    /// `._REPORT.PDF` can come first. `report.pdf` is then the one refused,
    /// rather than written over it (#154).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_pull_refuses_a_file_whose_attributes_it_wrote_first() -> Result<()> {
        use crate::application::test_disk_image::DiskImage;
        let apfs = TempDir::new()?;
        let exfat = DiskImage::attach("ExFAT")?;
        for (volume, stores_attributes) in [(apfs.path(), true), (exfat.mount.as_path(), false)] {
            let mut file_system = MockFileSystem::new()
                .dir("/Top")
                .dir("/Top/Docs")
                .dir("/Top/docs")
                // Its case differs too, which exFAT does not tell apart.
                .file("/Top/Docs/._REPORT.PDF", "attributes")
                .file("/Top/docs/report.pdf", "report");
            let output = volume.join("out");
            fs::create_dir(&output)?;
            let distinct = fs::create_dir(output.join("probe"))
                .and_then(|()| fs::create_dir(output.join("PROBE")))
                .is_ok();
            // exFAT does not tell apart names that differ only in case.
            assert!(stores_attributes || !distinct, "{}", output.display());

            let result = PullService::new()
                .pull(&mut file_system, "/Top", Output::Existing(&output))
                .await?;

            let shown = output.display();
            let failed: Vec<&str> = result.errors.iter().map(|e| e.path.as_str()).collect();
            if distinct || stores_attributes {
                assert_eq!(result.pulled_count, 2, "{shown}: {failed:?}");
                assert!(failed.is_empty(), "{shown}: {failed:?}");
            } else {
                assert_eq!(result.pulled_count, 1, "{shown}");
                assert_eq!(failed, vec!["/Top/docs/report.pdf"], "{shown}");
                assert!(
                    result
                        .errors
                        .iter()
                        .all(|e| e.error.contains("extended attributes")),
                    "{shown}"
                );
                assert_eq!(
                    fs::read_to_string(output.join("Top/Docs/._REPORT.PDF"))?,
                    "attributes",
                    "{shown}"
                );
            }
        }
        Ok(())
    }

    /// As `extract` does, `device pull` writes `report.pdf` before
    /// `._report.pdf`, where a volume such as exFAT keeps the extended
    /// attributes of `report.pdf`, and refuses `._report.pdf` there (#154)
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_pull_does_not_write_where_macos_keeps_extended_attributes() -> Result<()> {
        use crate::application::test_disk_image::DiskImage;
        let apfs = TempDir::new()?;
        let exfat = DiskImage::attach("ExFAT")?;
        for (volume, stores_attributes) in [(apfs.path(), true), (exfat.mount.as_path(), false)] {
            let mut file_system = MockFileSystem::new()
                .dir("/Docs")
                .file("/Docs/._report.pdf", "attributes")
                .file("/Docs/report.pdf", "report");
            let output = volume.join("out");
            fs::create_dir(&output)?;

            let result = PullService::new()
                .pull(&mut file_system, "/Docs", Output::Existing(&output))
                .await?;

            let docs = output.join("Docs");
            let shown = docs.display();
            assert_eq!(
                fs::read_to_string(docs.join("report.pdf"))?,
                "report",
                "{shown}"
            );
            let kept = fs::read_to_string(docs.join("._report.pdf")).ok();
            let failed: Vec<&str> = result.errors.iter().map(|e| e.path.as_str()).collect();
            if stores_attributes {
                assert_eq!(result.pulled_count, 2, "{shown}");
                assert!(failed.is_empty(), "{shown}: {failed:?}");
                assert_eq!(kept.as_deref(), Some("attributes"), "{shown}");
            } else {
                assert_eq!(result.pulled_count, 1, "{shown}");
                assert_eq!(failed, vec!["/Docs/._report.pdf"], "{shown}");
                assert!(
                    result
                        .errors
                        .iter()
                        .all(|e| e.error.contains("extended attributes")),
                    "{shown}"
                );
                assert_ne!(kept.as_deref(), Some("attributes"), "{shown}");
            }
        }
        Ok(())
    }

    /// Device names that a volume may not tell apart: differing in case, in
    /// Unicode form, and in a case pair that plain lowercasing misses
    #[tokio::test]
    async fn test_pull_never_silently_overwrites_name_variants() -> Result<()> {
        let pairs = [
            ("Report.pdf", "report.pdf"),
            ("\u{e9}.txt", "e\u{301}.txt"),
            ("\u{3a3}.txt", "\u{3c2}.txt"),
        ];
        for (one, other) in pairs {
            // The device lists names in byte order, so `first` is pulled first.
            let (first, second) = if one < other {
                (one, other)
            } else {
                (other, one)
            };
            let mut file_system = MockFileSystem::new()
                .dir("/Docs")
                .file(&format!("/Docs/{first}"), "first")
                .file(&format!("/Docs/{second}"), "second");
            let output = TempDir::new()?;
            // Probed separately, so a wrong result cannot pick the branch
            // that accepts it.
            output.child(first).touch()?;
            let distinct = fs::symlink_metadata(output.path().join(second))
                .is_err_and(|error| error.kind() == ErrorKind::NotFound);

            let result = PullService::new()
                .pull(&mut file_system, "/Docs", Output::Existing(output.path()))
                .await?;

            let entries = fs::read_dir(output.path().join("Docs"))?.count();
            let failed: Vec<&str> = result.errors.iter().map(|e| e.path.as_str()).collect();
            if distinct {
                assert_eq!(entries, 2, "{first}");
                assert_eq!(result.pulled_count, 2, "{first}");
                assert!(failed.is_empty(), "{first}: {failed:?}");
                output.child(format!("Docs/{second}")).assert("second");
            } else {
                // The second file is reported, and the first one is kept.
                assert_eq!(entries, 1, "{first}");
                assert_eq!(result.pulled_count, 1, "{first}");
                assert_eq!(failed, vec![format!("/Docs/{second}")], "{first}");
            }
            output.child(format!("Docs/{first}")).assert("first");
        }
        Ok(())
    }
}
