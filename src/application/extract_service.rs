//! Extract service for copying files from iPhone backups

use super::confined::{AtomicFile, Name, RelPath, Root};
use super::output_dir::{Output, SourceDir, WrittenFiles, apple_double_depth};
use super::stored_files::BackupDir;
use crate::SearchParams;
use crate::domain::entities::{File, FileListing};
use crate::domain::repositories::{BackupFileSource, Destination, FileRepository};
use crate::domain::value_objects::FileKind;
use anyhow::{Context as _, Result};
use std::fs;
use std::io;
use std::os::fd::{AsFd as _, BorrowedFd};
use std::path::Path;

/// Service for extracting files from iPhone backups
#[non_exhaustive]
pub struct ExtractService;

impl ExtractService {
    /// Creates a new `ExtractService`
    #[must_use]
    #[inline]
    pub const fn new() -> Self {
        Self
    }

    /// Extracts files based on search parameters, telling `progress` how far
    /// it has come before each file and as one is written
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Search fails
    /// - The output directory cannot be created, or already exists where a
    ///   new one is asked for
    /// - The output directory is `backup`, or inside it
    ///
    /// A file that cannot be extracted is among the errors of the result
    /// instead.
    #[allow(
        clippy::future_not_send,
        reason = "Repository trait doesn't guarantee Send futures"
    )]
    #[inline]
    pub async fn extract<R: FileRepository, P: FnMut(ExtractProgress)>(
        &self,
        repository: &R,
        backup: &BackupDir,
        output: Output<'_>,
        params: SearchParams,
        progress: P,
    ) -> Result<ExtractResult> {
        let source = UnencryptedBackupFiles { backup };
        self.extract_from(repository, &source, output, params, progress)
            .await
    }

    /// Extracts files based on search parameters, reading their contents from
    /// `source`, and telling `progress` how far it has come before each file
    /// and as one is written
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Search fails
    /// - The output directory cannot be created, or already exists where a
    ///   new one is asked for
    /// - The output directory is the backup that `source` reads, or inside it
    ///
    /// A file that cannot be extracted is among the errors of the result
    /// instead.
    #[allow(
        clippy::future_not_send,
        reason = "Repository trait doesn't guarantee Send futures"
    )]
    #[inline]
    pub async fn extract_from<R: FileRepository, S: BackupFileSource, P: FnMut(ExtractProgress)>(
        &self,
        repository: &R,
        source: &S,
        output: Output<'_>,
        params: SearchParams,
        mut progress: P,
    ) -> Result<ExtractResult> {
        // Search for files matching the criteria
        let query = params.build_query()?;
        let FileListing {
            mut files,
            failures,
        } = repository
            .search(query)
            .await
            .context("Failed to search for files")?;
        // Rows that hold no valid file are reported, and the other files
        // still extracted (#122). Like other paths, the path is printed as
        // stored (#147).
        let errors = failures
            .into_iter()
            .map(|failure| ExtractError {
                file_id: failure.file_id.unwrap_or_default(),
                relative_path: failure.relative_path.unwrap_or_default(),
                error: format!("Invalid row in Manifest.db: {}", failure.error),
            })
            .collect();

        let mut result = ExtractResult {
            extracted_count: 0,
            skipped_count: 0,
            errors,
        };
        // Nothing is created or written in the backup, which the output
        // directory may hold (#159). The output directory is created, or one
        // that exists refused, also when no file matches.
        let (backup_fd, backup_path) = source.backup_dir();
        let backup = SourceDir::through(backup_fd, backup_path)?;
        let root = backup.create_output_dir(output)?;
        if files.is_empty() {
            return Ok(result);
        }

        // Where macOS keeps a file's extended attributes in `._name`, the
        // file comes before `._name`, so that `._name` is the one refused.
        // The sort keeps the order of the backup's paths among the others,
        // and among names that a volume may not tell apart; see
        // `apple_double_depth` for what it can change (#154).
        files.sort_by_key(|file| {
            let path = file.relative_path().value();
            apple_double_depth(path.rsplit('/').next().unwrap_or(path))
        });
        let mut written = WrittenFiles::default();
        let sizes: Vec<u64> = files
            .iter()
            .map(|file| expected_size(repository, file))
            .collect();
        let mut so_far = ExtractProgress {
            done: 0,
            total: files.len(),
            bytes: 0,
            total_bytes: sizes.iter().copied().fold(0, u64::saturating_add),
        };
        for (file, size) in files.into_iter().zip(sizes) {
            progress(so_far);
            let before = so_far;
            let mut written_bytes = |count: u64| {
                // Never past the size expected, which a damaged or crafted
                // backup may have wrong
                so_far.bytes = so_far
                    .bytes
                    .saturating_add(count)
                    .min(before.bytes.saturating_add(size));
                progress(so_far);
            };
            let outcome = Self::extract_single_file(
                &file,
                repository,
                source,
                &root,
                &backup,
                &mut written,
                &mut written_bytes,
            );
            so_far.bytes = before.bytes.saturating_add(size);
            so_far.done = so_far.done.saturating_add(1);
            match outcome {
                Ok(true) => {
                    result.extracted_count = result.extracted_count.saturating_add(1);
                }
                Ok(false) => {
                    result.skipped_count = result.skipped_count.saturating_add(1);
                }
                Err(e) => result.errors.push(ExtractError {
                    file_id: file.id().to_string(),
                    relative_path: file.relative_path().to_string(),
                    // With the causes, such as "Permission denied"
                    error: format!("{e:#}"),
                }),
            }
        }

        Ok(result)
    }

    /// Extracts a single file to `<output>/<domain>/<path>`
    ///
    /// Each domain's files are in a directory named after the domain, so the
    /// same path in two domains is two files (#152). Before 0.5.0, files
    /// were written at their path alone, and an app's file could take the
    /// place of a system file with the same path.
    ///
    /// A destination that already holds another file from this run is an
    /// error, and keeps that file (#138). On a volume that does not tell
    /// apart names that differ only in case or in Unicode form, such names
    /// lead to the same file.
    ///
    /// A file that the backup holds no data for is skipped if it is empty,
    /// and an error otherwise (#178).
    ///
    /// `written_bytes` is told how many bytes were written, at each write.
    ///
    /// Returns Ok(true) if extracted, Ok(false) if skipped, Err if failed
    fn extract_single_file<R: FileRepository, S: BackupFileSource>(
        file: &File,
        repository: &R,
        source: &S,
        root: &Root,
        backup: &SourceDir,
        written: &mut WrittenFiles,
        written_bytes: &mut dyn FnMut(u64),
    ) -> Result<bool> {
        // Skip files the backup holds no data for. A directory or symbolic
        // link never has any (a link's target is in Manifest.db), so its data
        // is not looked for, which could fail. A domain's root is such a
        // directory, with an empty path that `RelPath::parse_file` would
        // refuse. Flags that name no kind, or several, are reported, so that
        // a crafted row cannot pass for a directory (#178).
        let flags = file.flags();
        match flags.kind() {
            Some(FileKind::RegularFile) => {}
            Some(FileKind::Directory | FileKind::SymbolicLink) => return Ok(false),
            None => anyhow::bail!(
                "The backup lists this entry with the flags {}, which name no kind of file, \
                 or several",
                flags.bits()
            ),
        }
        let Some(data) = source.open_data(file)? else {
            ensure_empty(repository, file)?;
            return Ok(false);
        };
        // The path and the domain come from the backup's Manifest.db, which
        // a crafted backup controls. `RelativePath` already refuses a leading
        // `/`, so that the search reports such a row (#122), and `RelPath`
        // refuses it again, with `..`. The domain must be one name, not `..`
        // or a path.
        let domain = Name::parse(file.domain().value())
            .context("The domain cannot be the name of a directory")?;
        let (dirs, name) = RelPath::parse_file(file.relative_path().value())?;
        let dirs = dirs.below(domain);

        // The output directory may hold links that someone else placed, for
        // example when it overlaps the backup, so none are followed (#133).
        // Nor is the backup itself entered (#159).
        let dir = root.create_dirs(&dirs, |dir| backup.ensure_not(dir))?;
        if let Some(earlier) = written.written_to(&dir, &name)? {
            anyhow::bail!(
                "{} already holds {earlier} from this extraction; the paths are the same, \
                 or differ only in case or in Unicode form, which this volume does not \
                 distinguish",
                dir.path_of(&name).display()
            );
        }
        written.ensure_apart_from_attributes(&dir, &name, "extraction")?;
        let mut output = AtomicFile::create(&dir, &name)?;
        let mut destination = Destination::new(output.file(), written_bytes);
        match source.write_file(file, data, &mut destination) {
            Ok(()) => output.commit()?,
            Err(error) => return Err(output.discard(error)),
        }
        written.record(
            &dir,
            &name,
            &format!("{} in {}", file.relative_path(), file.domain()),
        );
        Ok(true)
    }
}

/// Returns how many bytes extracting `file` is expected to write, as the
/// backup's metadata records it, to show how far the extraction has come
///
/// It is 0 where the metadata has no length, or cannot be read, which
/// extracting the file reports where it matters.
fn expected_size<R: FileRepository>(repository: &R, file: &File) -> u64 {
    if file.flags().kind() != Some(FileKind::RegularFile) {
        return 0;
    }
    repository
        .recorded_size(file)
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Checks that `file`, which the backup holds no data for, is empty, as the
/// backup's metadata records it
///
/// A backup holds no data for an empty file. One that records a length
/// above 0 lost the data, or was crafted, so the file is reported rather
/// than skipped, and the extraction is known to be incomplete (#178). So is
/// a file whose length cannot be read: both kinds of backup record it.
///
/// # Errors
///
/// Returns an error if the metadata records a length above 0, records none,
/// or cannot be read
fn ensure_empty<R: FileRepository>(repository: &R, file: &File) -> Result<()> {
    let size = repository
        .recorded_size(file)
        .context("The backup holds no data for this file, and its length cannot be read")?;
    match size {
        Some(0) => Ok(()),
        Some(size) => anyhow::bail!(
            "The backup holds no data for this file, although it records the file as {size} bytes"
        ),
        None => {
            anyhow::bail!("The backup holds no data for this file, and records no length for it")
        }
    }
}

/// The files of an unencrypted backup, stored as they are in `XX/fileID`,
/// where `XX` is the first two characters of the file ID
struct UnencryptedBackupFiles<'backup> {
    backup: &'backup BackupDir,
}

impl BackupFileSource for UnencryptedBackupFiles<'_> {
    fn backup_dir(&self) -> (BorrowedFd<'_>, &Path) {
        (self.backup.as_fd(), self.backup.path())
    }

    fn open_data(&self, file: &File) -> Result<Option<fs::File>> {
        self.backup.stored_file(file.id())
    }

    /// Copies only the data, which `data` opened, as for an encrypted
    /// backup's files (#146)
    fn write_file(
        &self,
        file: &File,
        mut data: fs::File,
        destination: &mut Destination<'_>,
    ) -> Result<()> {
        io::copy(&mut data, destination).with_context(|| {
            format!(
                "Failed to copy {}",
                self.backup.path_of(file.id()).display()
            )
        })?;
        Ok(())
    }
}

impl Default for ExtractService {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// How far an extraction has come
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExtractProgress {
    /// Number of entries done: extracted, skipped or failed
    pub done: usize,
    /// Number of entries that match the search
    pub total: usize,
    /// Number of bytes written, with the whole length of each entry done
    pub bytes: u64,
    /// Number of bytes that the entries have, as the backup records them
    pub total_bytes: u64,
}

/// Result of an extraction operation
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExtractResult {
    /// Number of files successfully extracted
    pub extracted_count: usize,
    /// Number of entries skipped, as the backup holds no data for them:
    /// directories, symbolic links and empty files
    pub skipped_count: usize,
    /// Errors encountered during extraction
    pub errors: Vec<ExtractError>,
}

/// Error information for a failed file extraction
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExtractError {
    /// File ID that failed to extract
    pub file_id: String,
    /// Relative path of the file
    pub relative_path: String,
    /// Error message
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entities::{DomainListing, File, FileLoadFailure};
    use crate::domain::queries::FileQuery;
    use crate::domain::repositories::FileRepository;
    use crate::domain::value_objects::{Domain, FileFlags, FileId, RelativePath};
    use crate::test_file_size;
    use anyhow::Result;
    use assert_fs::TempDir;
    use assert_fs::fixture::ChildPath;
    use assert_fs::prelude::*;
    use predicates::path;
    use pretty_assertions::assert_eq;
    use std::cell::RefCell;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    /// What `MockFileRepository` answers for the length of every file
    #[derive(Debug, Clone, Copy)]
    enum RecordedSize {
        Length(u64),
        NoLength,
        Unreadable,
    }

    // Mock repository for testing
    struct MockFileRepository {
        listing: FileListing,
        should_fail: bool,
        size: RecordedSize,
    }

    impl MockFileRepository {
        const fn new(files: Vec<File>) -> Self {
            Self::with_failures(files, vec![])
        }

        const fn with_failures(files: Vec<File>, failures: Vec<FileLoadFailure>) -> Self {
            Self {
                listing: FileListing::new(files, failures),
                should_fail: false,
                size: RecordedSize::Length(0),
            }
        }

        const fn new_failing() -> Self {
            Self {
                listing: FileListing::new(vec![], vec![]),
                should_fail: true,
                size: RecordedSize::Length(0),
            }
        }

        /// Answers `size` for the length of every file
        const fn with_size(mut self, size: RecordedSize) -> Self {
            self.size = size;
            self
        }
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "a test double answers at once, as the trait allows"
    )]
    impl FileRepository for MockFileRepository {
        async fn search(&self, _query: FileQuery) -> Result<FileListing> {
            if self.should_fail {
                return Err(anyhow::anyhow!("Mock repository failure"));
            }
            Ok(self.listing.clone())
        }

        async fn domains(&self) -> Result<DomainListing> {
            anyhow::bail!("extract does not list domains")
        }

        fn recorded_size(&self, _file: &File) -> Result<Option<u64>> {
            match self.size {
                RecordedSize::Length(length) => Ok(Some(length)),
                RecordedSize::NoLength => Ok(None),
                RecordedSize::Unreadable => anyhow::bail!("Mock metadata that cannot be read"),
            }
        }
    }

    fn create_test_file() -> Result<File> {
        let file_id = FileId::new("da39a3ee5e6b4b0d3255bfef95601890afd80709")?;
        let domain = Domain::new("AppDomain-com.apple.test".to_owned())?;
        let relative_path = RelativePath::new("Documents/test.txt".to_owned())?;
        let flags = FileFlags::REGULAR_FILE;
        let metadata = b"test metadata".to_vec();

        Ok(File::new(file_id, domain, relative_path, flags, metadata))
    }

    fn create_test_file_with_params(
        file_id_str: &str,
        domain_str: &str,
        relative_path_str: &str,
    ) -> Result<File> {
        let file_id = FileId::new(file_id_str)?;
        let domain = Domain::new(domain_str.to_owned())?;
        let relative_path = RelativePath::new(relative_path_str.to_owned())?;
        let flags = FileFlags::REGULAR_FILE;
        let metadata = b"test metadata".to_vec();

        Ok(File::new(file_id, domain, relative_path, flags, metadata))
    }

    #[tokio::test]
    async fn test_extract_service_new() {
        let service = ExtractService::new();
        let service2 = ExtractService::default();

        // Both should be unit structs and create successfully
        // We can't directly compare unit structs, but we can test that they behave the same
        assert!(matches!(service, ExtractService));
        assert!(matches!(service2, ExtractService));
    }

    #[tokio::test]
    async fn test_extract_service_no_files() -> Result<()> {
        let service = ExtractService::new();
        let repo = MockFileRepository::new(vec![]);
        let params = SearchParams::new(Some("test.domain".to_owned()), None, None, None, false);

        let temp_backup = TempDir::new()?;
        let temp_output = TempDir::new()?;

        let result = service
            .extract(
                &repo,
                &BackupDir::open(temp_backup.path())?,
                Output::Existing(temp_output.path()),
                params,
                |_| {},
            )
            .await?;

        assert_eq!(result.extracted_count, 0);
        assert_eq!(result.skipped_count, 0);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        Ok(())
    }

    /// A row of Manifest.db that holds no valid file is reported, and the
    /// other files are still extracted (#122)
    #[tokio::test]
    async fn test_extract_reports_rows_that_hold_no_valid_file() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let output = temp.child("out");
        let failures = vec![
            FileLoadFailure::new(
                Some("not a file ID".to_owned()),
                Some("/notes.txt".to_owned()),
                "Invalid FileId".to_owned(),
            ),
            FileLoadFailure::new(None, None, "unexpected null".to_owned()),
        ];
        let file = create_test_file_with_params(LINK_TEST_ID, "HomeDomain", "notes.txt")?;
        let params = SearchParams::new(Some("HomeDomain".to_owned()), None, None, None, false);

        let with_files = ExtractService::new()
            .extract(
                &MockFileRepository::with_failures(vec![file], failures.clone()),
                &BackupDir::open(backup.path())?,
                Output::Existing(output.path()),
                params.clone(),
                |_| {},
            )
            .await?;
        let without_files = ExtractService::new()
            .extract(
                &MockFileRepository::with_failures(vec![], failures),
                &BackupDir::open(backup.path())?,
                Output::Existing(output.path()),
                params,
                |_| {},
            )
            .await?;

        assert_eq!(with_files.extracted_count, 1);
        output
            .child("HomeDomain/notes.txt")
            .assert("from the backup");
        for result in [&with_files, &without_files] {
            let errors: Vec<(&str, &str, &str)> = result
                .errors
                .iter()
                .map(|error| {
                    (
                        error.file_id.as_str(),
                        error.relative_path.as_str(),
                        error.error.as_str(),
                    )
                })
                .collect();
            assert_eq!(
                errors,
                [
                    (
                        "not a file ID",
                        "/notes.txt",
                        "Invalid row in Manifest.db: Invalid FileId"
                    ),
                    ("", "", "Invalid row in Manifest.db: unexpected null"),
                ]
            );
        }
        Ok(())
    }

    /// The progress counts every entry, also one that is skipped or fails,
    /// and the bytes of each while it is written, but none past the length
    /// that the backup records
    #[tokio::test]
    async fn test_extract_tells_its_progress() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let directory = File::new(
            FileId::new("1111111111111111111111111111111111111111")?,
            Domain::new("HomeDomain".to_owned())?,
            RelativePath::new("Library".to_owned())?,
            FileFlags::DIRECTORY,
            vec![],
        );
        let files = vec![
            create_test_file_with_params(LINK_TEST_ID, "HomeDomain", "../refused.txt")?,
            directory,
            create_test_file_with_params(LINK_TEST_ID, "HomeDomain", "notes.txt")?,
        ];
        let params = SearchParams::new(Some("HomeDomain".to_owned()), None, None, None, false);

        // The file holds 15 bytes.
        for (size, written) in [(20, 15), (10, 10)] {
            let output = temp.child(format!("out-{size}"));
            let mut told = Vec::new();

            let result = ExtractService::new()
                .extract(
                    &MockFileRepository::new(files.clone()).with_size(RecordedSize::Length(size)),
                    &BackupDir::open(backup.path())?,
                    Output::Existing(output.path()),
                    params.clone(),
                    |progress| told.push(progress),
                )
                .await?;

            assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
            assert_eq!((result.extracted_count, result.skipped_count), (1, 1));
            let expected = [
                (0, 0),
                (1, size),
                (2, size),
                (2, size.saturating_add(written)),
            ]
            .map(|(done, bytes)| ExtractProgress {
                done,
                total: 3,
                bytes,
                total_bytes: size.saturating_mul(2),
            });
            assert_eq!(told, expected);
            output
                .child("HomeDomain/notes.txt")
                .assert("from the backup");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_extract_service_repository_error() -> Result<()> {
        let service = ExtractService::new();
        let repo = MockFileRepository::new_failing();
        let params = SearchParams::new(Some("test.domain".to_owned()), None, None, None, false);

        let temp_backup = TempDir::new()?;
        let temp_output = TempDir::new()?;

        let result = service
            .extract(
                &repo,
                &BackupDir::open(temp_backup.path())?,
                Output::Existing(temp_output.path()),
                params,
                |_| {},
            )
            .await;

        assert!(result.is_err());
        if let Err(error) = result {
            let error_message = error.to_string();
            assert!(error_message.contains("Failed to search for files"));
        }
        Ok(())
    }

    /// A path with `..` is refused, whether it would leave its domain's
    /// directory or the output directory, and nothing is written (#152)
    #[tokio::test]
    async fn test_extract_refuses_paths_that_leave_the_output() -> Result<()> {
        let id = "da39a3ee5e6b4b0d3255bfef95601890afd80709";
        let temp = TempDir::new()?;
        let backup = temp.child("backup");
        backup
            .child("da")
            .child(id)
            .write_str("from a crafted backup")?;
        let output = temp.child("out");
        output.create_dir_all()?;
        let service = ExtractService::new();

        for relative_path in [
            "../escaped.txt",
            "../../escaped.txt",
            "Library/../../escaped.txt",
            "Library/../../../escaped.txt",
            "..",
        ] {
            let repo = MockFileRepository::new(vec![create_test_file_with_params(
                id,
                "HomeDomain",
                relative_path,
            )?]);
            let params = SearchParams::new(Some("HomeDomain".to_owned()), None, None, None, false);

            let result = service
                .extract(
                    &repo,
                    &BackupDir::open(backup.path())?,
                    Output::Existing(output.path()),
                    params,
                    |_| {},
                )
                .await?;

            assert_eq!(result.extracted_count, 0, "{relative_path}");
            assert_eq!(result.errors.len(), 1, "{relative_path}");
            assert!(!temp.child("escaped.txt").exists(), "{relative_path}");
            assert_eq!(fs::read_dir(output.path())?.count(), 0, "{relative_path}");
        }
        Ok(())
    }

    /// A domain from a crafted backup that is not one name, such as `..` or
    /// a path, is refused, even with a path that would be fine. Nothing is
    /// written outside the output directory, nor at the path alone (#152).
    #[tokio::test]
    async fn test_extract_refuses_domains_that_are_not_one_name() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let output = temp.child("out");
        output.create_dir_all()?;
        let absolute = temp.path().join("escaped").display().to_string();

        for domain in ["..", ".", "a/b", "../out", &absolute, "HomeDomain/", "a\0b"] {
            let result =
                extract_in_domain(backup.path(), domain, "notes.txt", output.path()).await?;

            assert_eq!(result.extracted_count, 0, "{domain:?}");
            let messages = error_messages(&result);
            assert_eq!(messages.len(), 1, "{domain:?}");
            assert!(
                messages.iter().all(|message| message
                    .starts_with("The domain cannot be the name of a directory: Refusing ")),
                "{domain:?}: {messages:?}"
            );
            assert_eq!(
                result
                    .errors
                    .iter()
                    .map(|error| error.relative_path.as_str())
                    .collect::<Vec<_>>(),
                ["notes.txt"],
                "{domain:?}"
            );
            assert_eq!(fs::read_dir(output.path())?.count(), 0, "{domain:?}");
            let mut names = fs::read_dir(temp.path())?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<Result<Vec<_>, _>>()?;
            names.sort();
            assert_eq!(names, ["backup", "out"], "{domain:?}");
        }
        Ok(())
    }

    /// Replacing an earlier extraction gives a file with the permission bits
    /// `0600`, whatever the earlier copy had. Its bits are not carried over,
    /// not even narrower ones.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_replaces_an_earlier_copy_with_mode_0600() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        for permissions in [0o644, 0o600, 0o400] {
            let output = temp.child(format!("out-{permissions:o}"));
            let destination = output.child("HomeDomain/notes.txt");
            destination.write_str("earlier copy")?;
            fs::set_permissions(destination.path(), fs::Permissions::from_mode(permissions))?;

            let result = extract_to(backup.path(), "notes.txt", output.path()).await?;

            assert_eq!(error_messages(&result), Vec::<&str>::new());
            destination.assert("from the backup");
            let mode = fs::metadata(destination.path())?.permissions().mode() & 0o7777;
            assert_eq!(mode, 0o600, "{permissions:o}");
        }
        Ok(())
    }

    /// A crafted backup could store a file that anyone may write. Its copy is
    /// readable and writable only by you, as for an encrypted backup (#146).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_writes_files_only_you_can_access() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        fs::set_permissions(
            backup.child("da").child(LINK_TEST_ID).path(),
            fs::Permissions::from_mode(0o777),
        )?;
        let output = temp.child("out");

        let result = extract_to(backup.path(), "notes.txt", output.path()).await?;

        assert_eq!(error_messages(&result), Vec::<&str>::new());
        let destination = output.child("HomeDomain/notes.txt");
        destination.assert("from the backup");
        let mode = fs::metadata(destination.path())?.permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600);
        Ok(())
    }

    /// By default, `extract` creates its output directory, and refuses one
    /// that exists before writing anything into it (#200)
    #[tokio::test]
    async fn test_extract_into_a_new_output_directory() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let output = temp.child("out");
        let repo = MockFileRepository::new(vec![create_test_file_with_params(
            LINK_TEST_ID,
            "HomeDomain",
            "notes.txt",
        )?]);
        let params = || SearchParams::new(Some("HomeDomain".to_owned()), None, None, None, false);

        let result = ExtractService::new()
            .extract(
                &repo,
                &BackupDir::open(backup.path())?,
                Output::New(output.path()),
                params(),
                |_| {},
            )
            .await?;

        assert_eq!(error_messages(&result), Vec::<&str>::new());
        output
            .child("HomeDomain/notes.txt")
            .assert("from the backup");

        output.child("HomeDomain/notes.txt").write_str("earlier")?;
        let again = ExtractService::new()
            .extract(
                &repo,
                &BackupDir::open(backup.path())?,
                Output::New(output.path()),
                params(),
                |_| {},
            )
            .await;

        assert_eq!(
            again.err().map(|error| format!("{error:#}")),
            Some(format!(
                "Output directory already exists: {}; name a new one, or pass \
                 --into-existing to write into it",
                output.path().display()
            ))
        );
        output.child("HomeDomain/notes.txt").assert("earlier");
        Ok(())
    }

    /// The output directory is created, and one that exists is refused,
    /// also when no file matches
    #[tokio::test]
    async fn test_extract_into_a_new_output_directory_when_nothing_matches() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let output = temp.child("out");
        let repo = MockFileRepository::new(vec![]);
        let params = || SearchParams::new(Some("HomeDomain".to_owned()), None, None, None, false);

        let result = ExtractService::new()
            .extract(
                &repo,
                &BackupDir::open(backup.path())?,
                Output::New(output.path()),
                params(),
                |_| {},
            )
            .await?;
        assert_eq!(result.extracted_count, 0);
        output.assert(path::is_dir());

        let again = ExtractService::new()
            .extract(
                &repo,
                &BackupDir::open(backup.path())?,
                Output::New(output.path()),
                params(),
                |_| {},
            )
            .await;
        assert_eq!(
            again.err().map(|error| format!("{error:#}")),
            Some(format!(
                "Output directory already exists: {}; name a new one, or pass \
                 --into-existing to write into it",
                output.path().display()
            ))
        );
        Ok(())
    }

    /// A backup in a new temporary directory that holds one file, `data`,
    /// which it gives as the data of every file
    struct TestBackup {
        _temp: TempDir,
        dir: BackupDir,
    }

    impl TestBackup {
        fn new() -> Result<Self> {
            let temp = TempDir::new()?;
            temp.child("data").write_str("data")?;
            let dir = BackupDir::open(temp.path())?;
            Ok(Self { _temp: temp, dir })
        }

        fn backup_dir(&self) -> (BorrowedFd<'_>, &Path) {
            (self.dir.as_fd(), self.dir.path())
        }

        fn open_data(&self) -> Result<Option<fs::File>> {
            self.dir.open_file("data")
        }
    }

    /// A source that records how long the file it was given was, then writes
    /// to it
    struct RecordingSource {
        backup: TestBackup,
        found: RefCell<Vec<u64>>,
    }

    impl BackupFileSource for RecordingSource {
        fn backup_dir(&self) -> (BorrowedFd<'_>, &Path) {
            self.backup.backup_dir()
        }

        fn open_data(&self, _file: &File) -> Result<Option<fs::File>> {
            self.backup.open_data()
        }

        fn write_file(
            &self,
            _file: &File,
            _data: fs::File,
            destination: &mut Destination<'_>,
        ) -> Result<()> {
            use std::io::Write as _;
            let file = fs::File::from(destination.as_fd().try_clone_to_owned()?);
            self.found.borrow_mut().push(file.metadata()?.len());
            destination.write_all(b"from the backup")?;
            Ok(())
        }
    }

    /// Each writer is given a new, empty file, not an earlier copy to write
    /// into
    #[tokio::test]
    async fn test_extract_gives_writers_a_new_file() -> Result<()> {
        let output = TempDir::new()?;
        output
            .child("HomeDomain/notes.txt")
            .write_str("earlier copy")?;
        let source = RecordingSource {
            backup: TestBackup::new()?,
            found: RefCell::default(),
        };
        let repo = MockFileRepository::new(vec![
            create_test_file_with_params(LINK_TEST_ID, "HomeDomain", "notes.txt")?,
            create_test_file_with_params(LINK_TEST_ID, "HomeDomain", "new.txt")?,
        ]);
        let params = SearchParams::new(Some("HomeDomain".to_owned()), None, None, None, false);

        let result = ExtractService::new()
            .extract_from(
                &repo,
                &source,
                Output::Existing(output.path()),
                params,
                |_| {},
            )
            .await?;

        assert_eq!(result.extracted_count, 2);
        assert_eq!(*source.found.borrow(), vec![0, 0]);
        output
            .child("HomeDomain/notes.txt")
            .assert("from the backup");
        Ok(())
    }

    /// A source that makes `dir` read-only and then fails, so that the
    /// temporary file it was given cannot be removed
    #[cfg(unix)]
    struct LockingSource {
        backup: TestBackup,
        dir: PathBuf,
    }

    #[cfg(unix)]
    impl BackupFileSource for LockingSource {
        fn backup_dir(&self) -> (BorrowedFd<'_>, &Path) {
            self.backup.backup_dir()
        }

        fn open_data(&self, _file: &File) -> Result<Option<fs::File>> {
            self.backup.open_data()
        }

        fn write_file(
            &self,
            _file: &File,
            _data: fs::File,
            destination: &mut Destination<'_>,
        ) -> Result<()> {
            use std::io::Write as _;
            use std::os::unix::fs::PermissionsExt as _;
            destination.write_all(b"part of the data")?;
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o500))?;
            anyhow::bail!("decryption failed")
        }
    }

    /// A temporary file left behind is reported, since it may hold decrypted
    /// data
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_reports_a_temporary_file_it_cannot_remove() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let output = TempDir::new()?;
        // The directory the file goes into, which exists by the time the
        // source writes to it
        let dir = output.path().join("HomeDomain");
        let source = LockingSource {
            backup: TestBackup::new()?,
            dir: dir.clone(),
        };
        let repo = MockFileRepository::new(vec![create_test_file_with_params(
            LINK_TEST_ID,
            "HomeDomain",
            "notes.txt",
        )?]);
        let params = SearchParams::new(Some("HomeDomain".to_owned()), None, None, None, false);

        let result = ExtractService::new()
            .extract_from(
                &repo,
                &source,
                Output::Existing(output.path()),
                params,
                |_| {},
            )
            .await;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;

        let result = result?;
        let messages = error_messages(&result);
        assert_eq!(messages.len(), 1);
        assert!(
            messages
                .iter()
                .all(|m| m.contains("decryption failed") && m.contains("could not be removed")),
            "{messages:?}"
        );
        Ok(())
    }

    const LINK_TEST_ID: &str = "da39a3ee5e6b4b0d3255bfef95601890afd80709";

    /// Extracts the file `LINK_TEST_ID` of the backup at `backup`, at
    /// `relative_path` in `HomeDomain`, so to `HomeDomain/<relative_path>`
    /// under `output`
    async fn extract_to(
        backup: &Path,
        relative_path: &str,
        output: &Path,
    ) -> Result<ExtractResult> {
        extract_in_domain(backup, "HomeDomain", relative_path, output).await
    }

    /// Extracts the file `LINK_TEST_ID` of the backup at `backup`, at
    /// `relative_path` in `domain`, so to `<domain>/<relative_path>` under
    /// `output`
    async fn extract_in_domain(
        backup: &Path,
        domain: &str,
        relative_path: &str,
        output: &Path,
    ) -> Result<ExtractResult> {
        let repo = MockFileRepository::new(vec![create_test_file_with_params(
            LINK_TEST_ID,
            domain,
            relative_path,
        )?]);
        let params = SearchParams::new(Some(domain.to_owned()), None, None, None, false);
        ExtractService::new()
            .extract(
                &repo,
                &BackupDir::open(backup)?,
                Output::Existing(output),
                params,
                |_| {},
            )
            .await
    }

    /// Creates a backup in `temp` whose file `LINK_TEST_ID` holds "from the
    /// backup"
    fn backup_in(temp: &TempDir) -> Result<ChildPath> {
        let backup = temp.child("backup");
        backup
            .child("da")
            .child(LINK_TEST_ID)
            .write_str("from the backup")?;
        Ok(backup)
    }

    /// Extracting into the backup being read, or into a folder inside it, is
    /// refused before anything is created, so that a crafted domain and path
    /// cannot replace one of the backup's own files (#159). The same holds
    /// when the output directory is a link to the backup, or below one, or
    /// reaches the backup through `..`.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_refuses_an_output_inside_the_backup() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let link = temp.child("link");
        symlink(backup.path(), link.path())?;
        let stored_inode = inode_of(backup.child("da").child(LINK_TEST_ID).path())?;

        for output in [
            backup.path().to_path_buf(),
            backup.path().join("da"),
            backup.path().join("new"),
            backup.path().join("new/deeper"),
            link.path().to_path_buf(),
            link.path().join("new"),
            temp.path().join("other/../backup/new"),
        ] {
            // In the backup itself, the domain `da` and this path lead to
            // the file's own data.
            let result = extract_in_domain(backup.path(), "da", LINK_TEST_ID, &output).await;

            let error = result.err().map(|error| format!("{error:#}"));
            assert!(
                error.as_deref().is_some_and(
                    |error| error.contains("Refusing to extract into the backup being read")
                ),
                "{}: {error:?}",
                output.display()
            );
            assert_eq!(
                inode_of(backup.child("da").child(LINK_TEST_ID).path())?,
                stored_inode,
                "{}",
                output.display()
            );
            backup.child("new").assert(path::missing());
        }
        assert_eq!(
            fs::read_dir(backup.child("da").path())?.count(),
            1,
            "no temporary file is left in the backup"
        );
        Ok(())
    }

    /// The inode of the file at `path`, which a rename onto it would change
    #[cfg(unix)]
    fn inode_of(path: &Path) -> Result<u64> {
        use std::os::unix::fs::MetadataExt as _;
        Ok(fs::metadata(path)?.ino())
    }

    /// When the output directory holds the backup, a domain and path that
    /// lead into the backup are refused, and nothing is created below it
    /// (#159). Here the backup's directory has the name of a domain, so the
    /// files of that domain go into it (#152). Other files are still
    /// extracted.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_refuses_paths_into_a_backup_inside_the_output() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let stored_inode = inode_of(backup.child("da").child(LINK_TEST_ID).path())?;
        let repo = MockFileRepository::new(vec![
            create_test_file_with_params(LINK_TEST_ID, "backup", &format!("da/{LINK_TEST_ID}"))?,
            create_test_file_with_params(LINK_TEST_ID, "backup", "new/notes.txt")?,
            create_test_file_with_params(LINK_TEST_ID, "backup", "./notes.txt")?,
            create_test_file_with_params(LINK_TEST_ID, "HomeDomain", "backup/notes.txt")?,
        ]);
        let params = SearchParams::new(None, Some("o".to_owned()), None, None, false);

        let result = ExtractService::new()
            .extract(
                &repo,
                &BackupDir::open(backup.path())?,
                Output::Existing(temp.path()),
                params,
                |_| {},
            )
            .await?;

        assert_eq!(result.extracted_count, 1);
        let refused: Vec<&str> = result
            .errors
            .iter()
            .filter(|error| {
                error
                    .error
                    .contains("Refusing to write into the backup being read")
            })
            .map(|error| error.relative_path.as_str())
            .collect();
        assert_eq!(
            refused,
            [
                format!("da/{LINK_TEST_ID}").as_str(),
                "new/notes.txt",
                "./notes.txt",
            ],
            "{:?}",
            result.errors
        );
        assert_eq!(
            inode_of(backup.child("da").child(LINK_TEST_ID).path())?,
            stored_inode
        );
        backup.child("new").assert(path::missing());
        backup.child("notes.txt").assert(path::missing());
        temp.child("HomeDomain/backup/notes.txt")
            .assert("from the backup");
        Ok(())
    }

    /// On a volume that does not tell apart names that differ only in case,
    /// such as APFS by default, a domain with another case of the backup's
    /// name leads into it too, and is refused (#159, #152)
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_refuses_the_backup_under_another_case() -> Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let other_case = temp.child("BACKUP");
        let same_dir = fs::metadata(other_case.path()).is_ok_and(|metadata| {
            metadata.ino() == fs::metadata(backup.path()).map_or(0, |m| m.ino())
        });

        let result = extract_in_domain(backup.path(), "BACKUP", "notes.txt", temp.path()).await?;

        if same_dir {
            assert_eq!(result.extracted_count, 0);
            assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
            assert!(
                error_messages(&result)
                    .iter()
                    .all(|error| error.contains("Refusing to write into the backup being read")),
                "{:?}",
                result.errors
            );
            backup.child("notes.txt").assert(path::missing());
        } else {
            assert_eq!(error_messages(&result), Vec::<&str>::new());
            other_case.child("notes.txt").assert("from the backup");
        }
        Ok(())
    }

    fn error_messages(result: &ExtractResult) -> Vec<&str> {
        result
            .errors
            .iter()
            .map(|error| error.error.as_str())
            .collect()
    }

    /// A backup made by Finder stores each file's data as a regular file. A
    /// crafted one could store a link to another of your files instead, or
    /// make the directory holding it a link, to have that file copied into
    /// the output (#136).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_refuses_links_in_the_backup() -> Result<()> {
        let temp = TempDir::new()?;
        let secret = temp.child("secret.txt");
        secret.write_str("private")?;
        let elsewhere = temp.child("elsewhere");
        elsewhere.child(LINK_TEST_ID).write_str("private")?;
        let cases = [
            (format!("da/{LINK_TEST_ID}"), secret.path()),
            ("da".to_owned(), elsewhere.path()),
        ];

        for (index, (link, target)) in cases.iter().enumerate() {
            let backup = temp.child(format!("backup-{index}"));
            let link = backup.child(link);
            fs::create_dir_all(link.path().parent().unwrap_or_else(|| backup.path()))?;
            symlink(target, link.path())?;
            let output = temp.child(format!("out-{index}"));

            let result = extract_to(backup.path(), "notes.txt", output.path()).await?;

            let messages = error_messages(&result);
            assert_eq!(result.extracted_count, 0, "{messages:?}");
            assert_eq!(messages.len(), 1, "{messages:?}");
            assert!(
                messages.iter().all(|m| m.contains("symbolic link")),
                "{messages:?}"
            );
            output.child("HomeDomain/notes.txt").assert(path::missing());
        }
        Ok(())
    }

    /// Nor is the data a hard link to a file that the owner of its directory
    /// does not own, such as one that someone else linked into a backup of
    /// theirs (#218). Here the file is root's, and the backup is yours.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_extract_refuses_a_hard_link_to_a_file_of_another_user() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = temp.child("backup");
        backup.child("da").create_dir_all()?;
        fs::hard_link(
            "/private/etc/hosts",
            backup.child("da").child(LINK_TEST_ID).path(),
        )?;
        let output = temp.child("out");

        let result = extract_to(backup.path(), "notes.txt", output.path()).await?;

        let messages = error_messages(&result);
        assert_eq!(result.extracted_count, 0, "{messages:?}");
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages
                .iter()
                .all(|m| m.contains("owned by different users")),
            "{messages:?}"
        );
        output.child("HomeDomain/notes.txt").assert(path::missing());
        Ok(())
    }

    /// A link that someone placed in the output directory, for example one
    /// that a backup extracted into its own directory ships, must not
    /// redirect a write outside it (#133). Nor may one in place of a domain's
    /// directory (#152).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_refuses_symbolic_links_in_the_output() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        for (index, name) in ["HomeDomain", "HomeDomain/Library"].into_iter().enumerate() {
            let outside = temp.child(format!("outside-{index}"));
            outside.create_dir_all()?;
            let output = temp.child(format!("out-{index}"));
            let link = output.child(name);
            fs::create_dir_all(link.path().parent().unwrap_or_else(|| output.path()))?;
            symlink(outside.path(), link.path())?;

            let result =
                extract_to(backup.path(), "Library/Preferences/x.plist", output.path()).await?;

            assert_eq!(result.extracted_count, 0, "{name}");
            let messages = error_messages(&result);
            assert_eq!(messages.len(), 1, "{name}");
            assert!(
                messages
                    .iter()
                    .all(|message| message.contains("symbolic link")),
                "{name}: {messages:?}"
            );
            assert_eq!(fs::read_dir(outside.path())?.count(), 0, "{name}");
        }
        Ok(())
    }

    /// A link where the file itself goes is replaced, not written through
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_replaces_a_linked_file_without_following_it() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let outside = temp.child("outside.txt");
        outside.write_str("not from the backup")?;
        let output = temp.child("out");
        let destination = output.child("HomeDomain/notes.txt");
        output.child("HomeDomain").create_dir_all()?;
        symlink(outside.path(), destination.path())?;

        let result = extract_to(backup.path(), "notes.txt", output.path()).await?;

        assert_eq!(error_messages(&result), Vec::<&str>::new());
        assert_eq!(result.extracted_count, 1);
        outside.assert("not from the backup");
        destination.assert("from the backup");
        assert!(
            !fs::symlink_metadata(destination.path())?
                .file_type()
                .is_symlink()
        );
        Ok(())
    }

    /// A hard link where the file goes is replaced, not written through
    #[tokio::test]
    async fn test_extract_replaces_a_hard_linked_file_without_writing_through_it() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let outside = temp.child("outside.txt");
        outside.write_str("not from the backup")?;
        let output = temp.child("out");
        let destination = output.child("HomeDomain/notes.txt");
        output.child("HomeDomain").create_dir_all()?;
        fs::hard_link(outside.path(), destination.path())?;

        let result = extract_to(backup.path(), "notes.txt", output.path()).await?;

        assert_eq!(result.extracted_count, 1);
        outside.assert("not from the backup");
        destination.assert("from the backup");
        Ok(())
    }

    /// The output directory itself may be a link, as `--output` is the
    /// user's choice
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_accepts_a_linked_output_directory() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let real_output = temp.child("real-out");
        real_output.create_dir_all()?;
        let output = temp.child("out");
        symlink(real_output.path(), output.path())?;

        let result = extract_to(backup.path(), "Documents/notes.txt", output.path()).await?;

        assert_eq!(error_messages(&result), Vec::<&str>::new());
        assert_eq!(result.extracted_count, 1);
        real_output
            .child("HomeDomain/Documents/notes.txt")
            .assert("from the backup");
        Ok(())
    }

    /// A file is extracted however long its path is, even beyond what the
    /// system allows for a path, as nothing below the output directory is
    /// reached by its path (#142)
    #[tokio::test]
    async fn test_extract_accepts_a_path_longer_than_the_system_allows() -> Result<()> {
        use rustix::fs::{Mode, OFlags, openat};
        use std::io::Read as _;
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let output = temp.child("out");
        // 30 levels of 201 bytes each are longer than the 1024 bytes that
        // macOS allows, and the 4096 bytes that Linux allows.
        let dirs = vec!["a".repeat(200); 30].join("/");

        let result = extract_to(backup.path(), &format!("{dirs}/notes.txt"), output.path()).await?;

        assert_eq!(error_messages(&result), Vec::<&str>::new());
        assert_eq!(result.extracted_count, 1);
        let dir = Root::open_ambient(output.path())?
            .create_dirs(&RelPath::parse(&format!("HomeDomain/{dirs}"))?, |_| Ok(()))?;
        let mut contents = String::new();
        fs::File::from(openat(&dir, "notes.txt", OFlags::RDONLY, Mode::empty())?)
            .read_to_string(&mut contents)?;
        assert_eq!(contents, "from the backup");
        Ok(())
    }

    /// A file that fails to extract keeps an earlier copy and leaves no
    /// temporary file behind
    ///
    /// Here the data cannot be opened, so it fails before the new file is
    /// created. `test_extract_write_failure_leaves_nothing_behind` fails
    /// after.
    #[tokio::test]
    async fn test_extract_failure_keeps_earlier_copy_and_leaves_nothing_behind() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = temp.child("backup");
        // The data exists, but as a directory, so opening it fails.
        backup.child("da").child(LINK_TEST_ID).create_dir_all()?;
        let output = temp.child("out");
        let domain = output.child("HomeDomain");
        domain.child("notes.txt").write_str("earlier copy")?;

        let result = extract_to(backup.path(), "notes.txt", output.path()).await?;

        assert_eq!(result.extracted_count, 0);
        assert_eq!(error_messages(&result).len(), 1);
        domain.child("notes.txt").assert("earlier copy");
        let names: Vec<_> = fs::read_dir(domain.path())?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<_, _>>()?;
        assert_eq!(names, vec!["notes.txt"]);
        Ok(())
    }

    /// A file whose writing fails partway, here because it grows past the
    /// size that files may have, keeps an earlier copy or leaves nothing at
    /// its name, and leaves no temporary file behind (#192)
    #[tokio::test]
    async fn test_extract_write_failure_leaves_nothing_behind() -> Result<()> {
        if !test_file_size::in_child(
            module_path!(),
            "test_extract_write_failure_leaves_nothing_behind",
        )? {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let backup = temp.child("backup");
        backup
            .child("da")
            .child(LINK_TEST_ID)
            .write_binary(&[b'x'; 8192])?;
        let output = temp.child("out");
        let domain = output.child("HomeDomain");
        domain.child("notes.txt").write_str("earlier copy")?;

        let limit = test_file_size::limit(4096)?;
        let replacing = extract_to(backup.path(), "notes.txt", output.path()).await?;
        let new = extract_to(backup.path(), "new.txt", output.path()).await?;
        drop(limit);

        for result in [&replacing, &new] {
            assert_eq!(result.extracted_count, 0);
            let messages = error_messages(result);
            assert_eq!(messages.len(), 1);
            assert!(messages[0].contains("File too large"), "{messages:?}");
        }
        domain.child("notes.txt").assert("earlier copy");
        let names: Vec<_> = fs::read_dir(domain.path())?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<_, _>>()?;
        assert_eq!(names, vec!["notes.txt"]);
        Ok(())
    }

    /// An empty file, which a backup holds no data for, is skipped
    #[tokio::test]
    async fn test_extract_service_file_not_found_skipped() -> Result<()> {
        let service = ExtractService::new();
        let test_file = create_test_file()?;
        let repo = MockFileRepository::new(vec![test_file]).with_size(RecordedSize::Length(0));
        let params = SearchParams::new(Some("test.domain".to_owned()), None, None, None, false);

        let temp_backup = TempDir::new()?;
        let temp_output = TempDir::new()?;

        // Don't create the source file - it should be skipped

        let result = service
            .extract(
                &repo,
                &BackupDir::open(temp_backup.path())?,
                Output::Existing(temp_output.path()),
                params,
                |_| {},
            )
            .await?;

        assert_eq!(result.extracted_count, 0);
        assert_eq!(result.skipped_count, 1);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        Ok(())
    }

    /// A file that the backup holds no data for is reported, not skipped,
    /// unless the backup records it as empty (#178)
    #[tokio::test]
    async fn test_extract_service_reports_missing_data() -> Result<()> {
        let cases = [
            (
                RecordedSize::Length(5),
                "The backup holds no data for this file, although it records the file as 5 bytes",
            ),
            (
                RecordedSize::NoLength,
                "The backup holds no data for this file, and records no length for it",
            ),
            (
                RecordedSize::Unreadable,
                "The backup holds no data for this file, and its length cannot be read: \
                 Mock metadata that cannot be read",
            ),
        ];
        for (size, message) in cases {
            let test_file = create_test_file()?;
            let repo = MockFileRepository::new(vec![test_file]).with_size(size);
            let params = SearchParams::new(Some("test.domain".to_owned()), None, None, None, false);
            let temp_backup = TempDir::new()?;
            let temp_output = TempDir::new()?;

            let result = ExtractService::new()
                .extract(
                    &repo,
                    &BackupDir::open(temp_backup.path())?,
                    Output::Existing(temp_output.path()),
                    params,
                    |_| {},
                )
                .await?;

            assert_eq!(result.extracted_count, 0, "{size:?}");
            assert_eq!(result.skipped_count, 0, "{size:?}");
            let messages: Vec<&str> = result.errors.iter().map(|e| e.error.as_str()).collect();
            assert_eq!(messages, vec![message], "{size:?}");
        }
        Ok(())
    }

    /// A file whose data cannot be checked is reported, not skipped as if
    /// the backup held no data for it
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_service_reports_unreadable_backup_data() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let service = ExtractService::new();
        let test_file = create_test_file()?;
        let repo = MockFileRepository::new(vec![test_file.clone()]);
        let params = SearchParams::new(Some("test.domain".to_owned()), None, None, None, false);
        let temp_backup = TempDir::new()?;
        let temp_output = TempDir::new()?;
        let file_id = test_file.id().to_string();
        let prefix = temp_backup.child(file_id.get(..2).unwrap_or_default());
        prefix.child(&file_id).write_str("test file content")?;
        // Without search permission, the file in it cannot be checked.
        fs::set_permissions(prefix.path(), fs::Permissions::from_mode(0o600))?;

        let result = service
            .extract(
                &repo,
                &BackupDir::open(temp_backup.path())?,
                Output::Existing(temp_output.path()),
                params,
                |_| {},
            )
            .await;
        fs::set_permissions(prefix.path(), fs::Permissions::from_mode(0o700))?;

        let result = result?;
        assert_eq!(result.extracted_count, 0);
        assert_eq!(result.skipped_count, 0);
        let messages: Vec<&str> = result.errors.iter().map(|e| e.error.as_str()).collect();
        assert_eq!(messages.len(), 1);
        // The cause, not only what failed
        assert!(
            messages.iter().all(|m| m.contains("Permission denied")),
            "{messages:?}"
        );
        Ok(())
    }

    /// A directory or symbolic link has no data in a backup (a link's target
    /// is in Manifest.db), so it is skipped without looking for any, even
    /// where that lookup would fail
    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_service_skips_directories_and_links_without_checking_data() -> Result<()>
    {
        use std::os::unix::fs::PermissionsExt as _;
        let id = "da39a3ee5e6b4b0d3255bfef95601890afd80709";
        for flags in [FileFlags::DIRECTORY, FileFlags::SYMBOLIC_LINK] {
            // The second is a domain's root, whose relative path is empty.
            let entries = ["Library/entry", ""]
                .into_iter()
                .map(|path| {
                    Ok(File::new(
                        FileId::new(id)?,
                        Domain::new("HomeDomain".to_owned())?,
                        RelativePath::new(path.to_owned())?,
                        flags.clone(),
                        Vec::new(),
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            let repo = MockFileRepository::new(entries);
            let params = SearchParams::new(Some("HomeDomain".to_owned()), None, None, None, false);
            let temp_backup = TempDir::new()?;
            let temp_output = TempDir::new()?;
            let prefix = temp_backup.child("da");
            prefix.create_dir_all()?;
            fs::set_permissions(prefix.path(), fs::Permissions::from_mode(0o600))?;

            let result = ExtractService::new()
                .extract(
                    &repo,
                    &BackupDir::open(temp_backup.path())?,
                    Output::Existing(temp_output.path()),
                    params,
                    |_| {},
                )
                .await;
            fs::set_permissions(prefix.path(), fs::Permissions::from_mode(0o700))?;

            let result = result?;
            assert_eq!(result.errors, Vec::new(), "{flags:?}");
            assert_eq!(result.skipped_count, 2, "{flags:?}");
        }
        Ok(())
    }

    /// An entry whose flags name no kind of file, or several, as only a
    /// crafted backup's do, is reported rather than taken for a directory
    /// and skipped, even with data missing that its metadata records (#178)
    #[tokio::test]
    async fn test_extract_service_reports_entries_of_no_kind_or_several() -> Result<()> {
        for flags in [
            FileFlags::empty(),
            FileFlags::REGULAR_FILE | FileFlags::DIRECTORY,
            FileFlags::REGULAR_FILE | FileFlags::SYMBOLIC_LINK,
            FileFlags::DIRECTORY | FileFlags::SYMBOLIC_LINK,
            FileFlags::from_bits_retain(8),
        ] {
            let entry = File::new(
                FileId::new("da39a3ee5e6b4b0d3255bfef95601890afd80709")?,
                Domain::new("HomeDomain".to_owned())?,
                RelativePath::new("Library/entry".to_owned())?,
                flags.clone(),
                Vec::new(),
            );
            let repo = MockFileRepository::new(vec![entry]).with_size(RecordedSize::Length(5));
            let params = SearchParams::new(Some("HomeDomain".to_owned()), None, None, None, false);
            let temp_backup = TempDir::new()?;
            let temp_output = TempDir::new()?;

            let result = ExtractService::new()
                .extract(
                    &repo,
                    &BackupDir::open(temp_backup.path())?,
                    Output::Existing(temp_output.path()),
                    params,
                    |_| {},
                )
                .await?;

            assert_eq!(result.skipped_count, 0, "{flags:?}");
            let messages: Vec<&str> = result.errors.iter().map(|e| e.error.as_str()).collect();
            assert_eq!(
                messages,
                vec![format!(
                    "The backup lists this entry with the flags {}, which name no kind of \
                     file, or several",
                    flags.bits()
                )],
                "{flags:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_extract_service_successful_extraction() -> Result<()> {
        let service = ExtractService::new();
        let test_file = create_test_file()?;
        let repo = MockFileRepository::new(vec![test_file.clone()]);
        let params = SearchParams::new(Some("test.domain".to_owned()), None, None, None, false);

        let temp_backup = TempDir::new()?;
        let temp_output = TempDir::new()?;

        // Create the source file in backup directory structure
        let file_id_str = test_file.id().to_string();
        let prefix = &file_id_str[0..2];
        temp_backup
            .child(prefix)
            .child(&file_id_str)
            .write_str("test file content")?;

        let result = service
            .extract(
                &repo,
                &BackupDir::open(temp_backup.path())?,
                Output::Existing(temp_output.path()),
                params,
                |_| {},
            )
            .await?;

        assert_eq!(result.extracted_count, 1);
        assert_eq!(result.skipped_count, 0);
        assert!(result.errors.is_empty(), "{:?}", result.errors);

        // Verify the file was copied to its path in its domain's directory
        temp_output
            .child("AppDomain-com.apple.test")
            .child("Documents")
            .child("test.txt")
            .assert("test file content");

        Ok(())
    }

    #[tokio::test]
    async fn test_extract_service_multiple_files_mixed_results() -> Result<()> {
        let service = ExtractService::new();

        // Create multiple test files
        let file1 = create_test_file_with_params(
            "da39a3ee5e6b4b0d3255bfef95601890afd80709",
            "AppDomain-com.apple.test1",
            "Documents/file1.txt",
        )?;
        let file2 = create_test_file_with_params(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4",
            "AppDomain-com.apple.test2",
            "Photos/image.jpg",
        )?;
        let file3 = create_test_file_with_params(
            "356a192b7913b04c54574d18c28d46e6395428ab",
            "AppDomain-com.apple.test3",
            "Music/song.mp3",
        )?;

        let repo = MockFileRepository::new(vec![file1.clone(), file2.clone(), file3.clone()]);
        let params = SearchParams::new(Some("test.domain".to_owned()), None, None, None, false);

        let temp_backup = TempDir::new()?;
        let temp_output = TempDir::new()?;

        // Create source files for file1 and file3 only (file2 will be skipped)
        for file in [&file1, &file3] {
            let file_id_str = file.id().to_string();
            let prefix = &file_id_str[0..2];
            temp_backup
                .child(prefix)
                .child(&file_id_str)
                .write_str(&format!("content for {file_id_str}"))?;
        }

        let result = service
            .extract(
                &repo,
                &BackupDir::open(temp_backup.path())?,
                Output::Existing(temp_output.path()),
                params,
                |_| {},
            )
            .await?;

        assert_eq!(result.extracted_count, 2);
        assert_eq!(result.skipped_count, 1);
        assert!(result.errors.is_empty(), "{:?}", result.errors);

        // Verify the extracted files exist, each in its domain's directory
        temp_output
            .child("AppDomain-com.apple.test1/Documents/file1.txt")
            .assert(path::exists());
        temp_output
            .child("AppDomain-com.apple.test3/Music/song.mp3")
            .assert(path::exists());
        temp_output
            .child("AppDomain-com.apple.test2")
            .assert(path::missing());

        Ok(())
    }

    #[tokio::test]
    async fn test_extract_service_nested_directory_structure() -> Result<()> {
        let service = ExtractService::new();
        let test_file = create_test_file_with_params(
            "da627651e4e11a916ba8a9cd3f235e9a25a3b58e",
            "AppDomain-com.apple.test",
            "Documents/Projects/MyApp/src/main.rs",
        )?;
        let repo = MockFileRepository::new(vec![test_file.clone()]);
        let params = SearchParams::new(Some("test.domain".to_owned()), None, None, None, false);

        let temp_backup = TempDir::new()?;
        let temp_output = TempDir::new()?;

        // Create the source file
        let file_id_str = test_file.id().to_string();
        let prefix = &file_id_str[0..2];
        temp_backup
            .child(prefix)
            .child(&file_id_str)
            .write_str("fn main() { println!(\"Hello!\"); }")?;

        let result = service
            .extract(
                &repo,
                &BackupDir::open(temp_backup.path())?,
                Output::Existing(temp_output.path()),
                params,
                |_| {},
            )
            .await?;

        assert_eq!(result.extracted_count, 1);
        assert_eq!(result.skipped_count, 0);
        assert!(result.errors.is_empty(), "{:?}", result.errors);

        // Verify nested directory structure is created correctly
        temp_output
            .child("AppDomain-com.apple.test")
            .child("Documents")
            .child("Projects")
            .child("MyApp")
            .child("src")
            .child("main.rs")
            .assert("fn main() { println!(\"Hello!\"); }");

        Ok(())
    }

    #[test]
    fn test_extract_result_equality() {
        let result1 = ExtractResult {
            extracted_count: 1,
            skipped_count: 2,
            errors: vec![ExtractError {
                file_id: "test123".to_owned(),
                relative_path: "test/path.txt".to_owned(),
                error: "Test error".to_owned(),
            }],
        };

        let result2 = ExtractResult {
            extracted_count: 1,
            skipped_count: 2,
            errors: vec![ExtractError {
                file_id: "test123".to_owned(),
                relative_path: "test/path.txt".to_owned(),
                error: "Test error".to_owned(),
            }],
        };

        assert_eq!(result1, result2);

        // Test Clone
        let cloned = result1;
        assert_eq!(cloned, result2);
    }

    #[test]
    fn test_extract_error_equality() {
        let error1 = ExtractError {
            file_id: "abc123".to_owned(),
            relative_path: "Documents/test.txt".to_owned(),
            error: "Permission denied".to_owned(),
        };

        let error2 = ExtractError {
            file_id: "abc123".to_owned(),
            relative_path: "Documents/test.txt".to_owned(),
            error: "Permission denied".to_owned(),
        };

        assert_eq!(error1, error2);

        // Test Clone
        let cloned = error1;
        assert_eq!(cloned, error2);
    }

    const FIRST_ID: &str = "356a192b7913b04c54574d18c28d46e6395428ab";
    const SECOND_ID: &str = "da4b9237bacccdf19c0760cab7aec4a8359010b0";

    /// Extracts two files whose data is "first" and "second", listed in that
    /// order with `first` and `second` as their domains and paths
    async fn extract_pair(
        first: (&str, &str),
        second: (&str, &str),
        output: &Path,
    ) -> Result<ExtractResult> {
        let backup = TempDir::new()?;
        backup.child("35").child(FIRST_ID).write_str("first")?;
        backup.child("da").child(SECOND_ID).write_str("second")?;
        let repo = MockFileRepository::new(vec![
            create_test_file_with_params(FIRST_ID, first.0, first.1)?,
            create_test_file_with_params(SECOND_ID, second.0, second.1)?,
        ]);
        let params = SearchParams::new(None, Some("Domain".to_owned()), None, None, false);
        ExtractService::new()
            .extract(
                &repo,
                &BackupDir::open(backup.path())?,
                Output::Existing(output),
                params,
                |_| {},
            )
            .await
    }

    /// Where a file goes, as its domain and path, given a name in it
    type Place = fn(&str) -> (String, String);

    /// Paths that a volume may not tell apart: differing in case, in Unicode
    /// form, and in a case pair that plain lowercasing misses. The second
    /// file must not silently replace the first (#138). The names may be
    /// those of files in one domain, or of two domains, whose directories
    /// then meet (#152).
    #[tokio::test]
    async fn test_extract_never_silently_overwrites_name_variants() -> Result<()> {
        use std::io::ErrorKind;
        let pairs = [
            ("Report.pdf", "report.pdf"),
            ("\u{e9}.txt", "e\u{301}.txt"),
            ("\u{3a3}.txt", "\u{3c2}.txt"),
        ];
        // Each with the directory that holds the name that varies
        let placements: [(Place, &str); 2] = [
            (
                |name| ("HomeDomain".to_owned(), format!("Docs/{name}")),
                "HomeDomain/Docs",
            ),
            (|name| (name.to_owned(), "Docs/notes.txt".to_owned()), "."),
        ];
        for (first, second) in pairs {
            // Probed separately, so a wrong result cannot pick the branch
            // that accepts it.
            let probe = TempDir::new()?;
            probe.child(first).touch()?;
            let distinct = fs::symlink_metadata(probe.path().join(second))
                .is_err_and(|error| error.kind() == ErrorKind::NotFound);

            for (place, parent) in placements {
                let output = TempDir::new()?;
                let (first_domain, first_path) = place(first);
                let (second_domain, second_path) = place(second);

                let result = extract_pair(
                    (&first_domain, &first_path),
                    (&second_domain, &second_path),
                    output.path(),
                )
                .await?;

                let entries = fs::read_dir(output.path().join(parent))?.count();
                let failed: Vec<&str> = result
                    .errors
                    .iter()
                    .map(|error| error.file_id.as_str())
                    .collect();
                if distinct {
                    assert_eq!(entries, 2, "{first_domain}/{first_path}");
                    assert_eq!(result.extracted_count, 2, "{first_domain}/{first_path}");
                    assert!(failed.is_empty(), "{first_domain}/{first_path}: {failed:?}");
                    output
                        .child(format!("{second_domain}/{second_path}"))
                        .assert("second");
                } else {
                    // The second file is reported, and the first one is kept.
                    assert_eq!(entries, 1, "{first_domain}/{first_path}");
                    assert_eq!(result.extracted_count, 1, "{first_domain}/{first_path}");
                    assert_eq!(failed, vec![SECOND_ID], "{first_domain}/{first_path}");
                }
                output
                    .child(format!("{first_domain}/{first_path}"))
                    .assert("first");
            }
        }
        Ok(())
    }

    /// On a volume that cannot store extended attributes with a file, such
    /// as exFAT or FAT, macOS keeps them in `._name` beside it, and moving a
    /// file into place moves that file too. Writing `report.pdf` replaced an
    /// extracted `._report.pdf`, and both were counted as extracted (#154).
    /// Here the backup lists `._report.pdf` first, as the order of paths
    /// does: `report.pdf` is written first all the same, and `._report.pdf`
    /// refused. The same holds for `._report.pdf` and `._._report.pdf`. On
    /// APFS, all are written.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_extract_does_not_write_where_macos_keeps_extended_attributes() -> Result<()> {
        use crate::application::test_disk_image::DiskImage;
        let apfs = TempDir::new()?;
        let exfat = DiskImage::attach("ExFAT")?;
        let fat = DiskImage::attach("MS-DOS")?;
        let volumes = [
            (apfs.path(), true),
            (exfat.mount.as_path(), false),
            (fat.mount.as_path(), false),
        ];
        // The last pair differs in case, which exFAT and FAT do not tell apart.
        let pairs = [
            ("._report.pdf", "report.pdf"),
            ("._._report.pdf", "._report.pdf"),
            ("._REPORT.PDF", "report.pdf"),
        ];
        for (volume, stores_attributes) in volumes {
            for (index, (attributes, file)) in pairs.into_iter().enumerate() {
                let output = volume.join(format!("out-{index}"));
                fs::create_dir(&output)?;

                let result = extract_pair(
                    ("HomeDomain", &format!("Docs/{attributes}")),
                    ("HomeDomain", &format!("Docs/{file}")),
                    &output,
                )
                .await?;

                let docs = output.join("HomeDomain/Docs");
                let shown = docs.join(attributes);
                let shown = shown.display();
                assert_eq!(fs::read_to_string(docs.join(file))?, "second", "{shown}");
                let kept = fs::read_to_string(docs.join(attributes)).ok();
                let messages = error_messages(&result);
                if stores_attributes {
                    assert_eq!(result.extracted_count, 2, "{shown}: {messages:?}");
                    assert!(messages.is_empty(), "{shown}: {messages:?}");
                    assert_eq!(kept.as_deref(), Some("first"), "{shown}");
                } else {
                    assert_eq!(result.extracted_count, 1, "{shown}: {messages:?}");
                    let failed: Vec<&str> = result
                        .errors
                        .iter()
                        .map(|error| error.file_id.as_str())
                        .collect();
                    assert_eq!(failed, vec![FIRST_ID], "{shown}");
                    assert!(
                        messages.iter().all(|m| m.contains("extended attributes")),
                        "{shown}: {messages:?}"
                    );
                    assert_ne!(kept.as_deref(), Some("first"), "{shown}");
                    assert!(
                        fs::symlink_metadata(docs.join(format!("._{attributes}"))).is_err(),
                        "{shown}"
                    );
                }
            }
        }
        Ok(())
    }

    /// On APFS, which stores extended attributes with each file, `._report.pdf`
    /// has nothing to do with `report.pdf`, so it is written even where an
    /// earlier `report.pdf` in the output directory cannot be checked (#154)
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_extract_does_not_look_at_the_file_of_attributes_on_apfs() -> Result<()> {
        use crate::application::test_acl;
        let output = TempDir::new()?;
        let earlier = output.child("HomeDomain/Docs/report.pdf");
        earlier.write_str("earlier")?;
        let _denials = test_acl::Denials(output.path());
        test_acl::deny(earlier.path(), "read,readattr")?;

        let result = extract_pair(
            ("HomeDomain", "Docs/._report.pdf"),
            ("HomeDomain", "Docs/notes.txt"),
            output.path(),
        )
        .await?;

        let messages = error_messages(&result);
        assert_eq!(result.extracted_count, 2, "{messages:?}");
        output.child("HomeDomain/Docs/._report.pdf").assert("first");
        Ok(())
    }

    /// A file whose name is that of a temporary file with `._` in front is
    /// kept: on a volume such as exFAT, macOS keeps the extended attributes of
    /// that temporary file there, so a later file is written through another
    /// temporary file. A file named `._notes.txt`, whose `notes.txt` is not in
    /// the backup, is written on such a volume too (#154).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_extract_keeps_files_named_like_attributes_of_temporary_files() -> Result<()> {
        use crate::application::confined::partial_name;
        use crate::application::test_disk_image::DiskImage;
        use std::process;
        let apfs = TempDir::new()?;
        let exfat = DiskImage::attach("ExFAT")?;
        let first = format!("._{}", partial_name(process::id(), 0));
        for volume in [apfs.path(), exfat.mount.as_path()] {
            let output = volume.join("out");
            fs::create_dir(&output)?;

            let result = extract_pair(
                ("HomeDomain", &format!("Docs/{first}")),
                ("HomeDomain", "Docs/._notes.txt"),
                &output,
            )
            .await?;

            let docs = output.join("HomeDomain/Docs");
            let shown = docs.display();
            let messages = error_messages(&result);
            assert_eq!(result.extracted_count, 2, "{shown}: {messages:?}");
            assert_eq!(fs::read_to_string(docs.join(&first))?, "first", "{shown}");
            assert_eq!(
                fs::read_to_string(docs.join("._notes.txt"))?,
                "second",
                "{shown}"
            );
        }
        Ok(())
    }

    /// Files are written in order of the `._` in front of their names, so a
    /// file can come before a file and directory whose name a volume does not
    /// tell apart from its directory's: here `leaf` is written, and `._Bundle`
    /// reported, where before it was the other way round. Neither replaces
    /// the other (#154).
    #[tokio::test]
    async fn test_extract_orders_files_by_their_names_not_their_directories() -> Result<()> {
        use std::io::ErrorKind;
        let probe = TempDir::new()?;
        probe.child("._Bundle").touch()?;
        let distinct = fs::symlink_metadata(probe.path().join("._bundle"))
            .is_err_and(|error| error.kind() == ErrorKind::NotFound);
        let output = TempDir::new()?;

        let result = extract_pair(
            ("HomeDomain", "Docs/._Bundle"),
            ("HomeDomain", "Docs/._bundle/leaf"),
            output.path(),
        )
        .await?;

        let docs = output.child("HomeDomain/Docs");
        docs.child("._bundle/leaf").assert("second");
        let messages = error_messages(&result);
        if distinct {
            assert_eq!(result.extracted_count, 2, "{messages:?}");
            docs.child("._Bundle").assert("first");
        } else {
            assert_eq!(result.extracted_count, 1, "{messages:?}");
            let failed: Vec<&str> = result
                .errors
                .iter()
                .map(|error| error.file_id.as_str())
                .collect();
            assert_eq!(failed, vec![FIRST_ID]);
        }
        Ok(())
    }

    /// The same path in two domains is two files, each in its domain's
    /// directory, so neither takes the place of the other (#152). Before,
    /// both were written at their path alone, and the second was reported.
    #[tokio::test]
    async fn test_extract_writes_the_same_path_in_two_domains_to_two_files() -> Result<()> {
        let output = TempDir::new()?;

        let result = extract_pair(
            ("AppDomain-com.example.one", "Documents/notes.txt"),
            ("HomeDomain", "Documents/notes.txt"),
            output.path(),
        )
        .await?;

        assert_eq!(error_messages(&result), Vec::<&str>::new());
        assert_eq!(result.extracted_count, 2);
        output
            .child("AppDomain-com.example.one/Documents/notes.txt")
            .assert("first");
        output
            .child("HomeDomain/Documents/notes.txt")
            .assert("second");
        output.child("Documents").assert(path::missing());
        Ok(())
    }

    /// A directory above the output directory that denies reading its
    /// attributes by its path, as an access control list can, is still
    /// identified, through a descriptor. So extracting below it works, as it
    /// did before the check for the backup (#159).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_extract_below_a_directory_whose_attributes_are_denied() -> Result<()> {
        use std::process::Command;
        let temp = TempDir::new()?;
        let backup = backup_in(&temp)?;
        let parent = temp.child("parent");
        let existing = parent.child("existing");
        existing.create_dir_all()?;
        let denied = Command::new("chmod")
            .args(["+a", "everyone deny readattr"])
            .arg(parent.path())
            .status()?;
        assert!(denied.success());

        let into_existing = extract_to(backup.path(), "notes.txt", existing.path()).await;
        let into_new = extract_to(backup.path(), "notes.txt", &parent.path().join("new")).await;
        let allowed = Command::new("chmod")
            .args(["-R", "-N"])
            .arg(temp.path())
            .status()?;
        assert!(allowed.success());

        assert_eq!(error_messages(&into_existing?), Vec::<&str>::new());
        assert_eq!(error_messages(&into_new?), Vec::<&str>::new());
        existing
            .child("HomeDomain/notes.txt")
            .assert("from the backup");
        parent
            .child("new/HomeDomain/notes.txt")
            .assert("from the backup");
        Ok(())
    }

    /// Files whose attributes cannot be read, for example because an
    /// inherited access control list denies it, are still checked: the second
    /// file with the same domain and path, as a crafted backup can list, is
    /// reported, while a file from an earlier run is replaced
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_extract_checks_files_whose_attributes_are_denied() -> Result<()> {
        use std::process::Command;
        let output = TempDir::new()?;
        let documents = output.child("HomeDomain/Documents");
        documents.create_dir_all()?;
        // Files created in Documents deny reading their attributes, even to
        // their owner. Documents itself stays readable.
        let denied = Command::new("chmod")
            .args(["+a", "everyone deny readattr,file_inherit,only_inherit"])
            .arg(documents.path())
            .status()?;
        assert!(denied.success());

        let mut results = Vec::new();
        for _ in 0..2 {
            results.push(
                extract_pair(
                    ("HomeDomain", "Documents/notes.txt"),
                    ("HomeDomain", "Documents/notes.txt"),
                    output.path(),
                )
                .await,
            );
        }
        let allowed = Command::new("chmod")
            .args(["-R", "-N"])
            .arg(output.path())
            .status()?;
        assert!(allowed.success());

        // Each run extracts the first file, replacing the earlier run's
        // copy, and reports the second.
        for result in results {
            let result = result?;
            assert_eq!(result.extracted_count, 1);
            let failed: Vec<&str> = result
                .errors
                .iter()
                .map(|error| error.file_id.as_str())
                .collect();
            assert_eq!(failed, vec![SECOND_ID]);
        }
        documents.child("notes.txt").assert("first");
        Ok(())
    }

    /// Something at a destination that can be identified neither by its path
    /// nor through a descriptor may be a file from this run, so it is not
    /// replaced: the file meant for it is reported instead
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_extract_refuses_destinations_it_cannot_identify() -> Result<()> {
        use std::process::Command;
        let output = TempDir::new()?;
        let documents = output.child("HomeDomain/Documents");
        documents.create_dir_all()?;
        // Files created in Documents deny reading them and their attributes,
        // even to their owner, who can still write them.
        let denied = Command::new("chmod")
            .args([
                "+a",
                "everyone deny read,readattr,file_inherit,only_inherit",
            ])
            .arg(documents.path())
            .status()?;
        assert!(denied.success());

        let mut results = Vec::new();
        for _ in 0..2 {
            results.push(
                extract_pair(
                    ("HomeDomain", "Documents/notes.txt"),
                    ("HomeDomain", "Documents/notes.txt"),
                    output.path(),
                )
                .await,
            );
        }
        let allowed = Command::new("chmod")
            .args(["-R", "-N"])
            .arg(output.path())
            .status()?;
        assert!(allowed.success());

        // The first run writes the first file and reports the second. The
        // second run cannot tell the first run's file from one of its own, so
        // it reports both.
        let outcomes = results
            .into_iter()
            .map(|result| {
                result.map(|result| {
                    let failed: Vec<(String, bool)> = result
                        .errors
                        .iter()
                        .map(|error| {
                            let unchecked = error.error.contains("Failed to check whether");
                            (error.file_id.clone(), unchecked)
                        })
                        .collect();
                    (result.extracted_count, failed)
                })
            })
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            outcomes,
            vec![
                (1, vec![(SECOND_ID.to_owned(), true)]),
                (
                    0,
                    vec![(FIRST_ID.to_owned(), true), (SECOND_ID.to_owned(), true)]
                ),
            ]
        );
        documents.child("notes.txt").assert("first");
        Ok(())
    }
}
