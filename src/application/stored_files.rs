//! Reading a backup without following links in it
//!
//! A backup stores the data of each file at `XX/fileID`, where `XX` is the
//! first two characters of the file ID. Finder stores a regular file there,
//! in a real directory. A crafted backup could store a symbolic link to
//! another of your files instead, or make `XX` a link, to have that file
//! copied into the output (#136). Both are refused. So is a link at one of
//! the backup's own files, such as `Manifest.db`, which would have another
//! backup's file list or keys read instead (#145). The backup directory
//! itself may be a link, for example to an external drive.
//!
//! A [`BackupDir`] is the backup's directory, opened once. Its files are
//! opened through it, and the kernel refuses a link anywhere below it in the
//! same call that opens the file, so no check comes before the open that
//! could be outdated by then (#198).

use anyhow::{Context as _, Result, bail};
#[cfg(target_os = "macos")]
use rustix::fs::openat;
use rustix::fs::{CWD, FileType, Mode, OFlags, fcntl_getfl, fcntl_setfl, fstat};
#[cfg(not(target_os = "macos"))]
use rustix::fs::{ResolveFlags, openat2};
use rustix::io::Errno;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use super::confined::{RelPath, open_dir};
use crate::domain::value_objects::FileId;

/// How `BackupDir` opens a file: for reading, without waiting for a writer
/// to open a pipe, and without making a terminal the controlling one
///
/// `O_NONBLOCK` is cleared once the file is known to be a regular file, so
/// that a file system that does not ignore it for those cannot fail a read
/// with `EAGAIN`.
const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

/// Opens the file at `path` below the directory `dir` with `READ_FLAGS`,
/// failing with `ELOOP` if any part of `path` is a symbolic link
///
/// macOS enforces `O_NOFOLLOW_ANY` since macOS 11, and idig checks when it
/// starts that it does (see `system::ensure_supported`). Linux, where only
/// the tests run, does the same with `RESOLVE_NO_SYMLINKS`. One function for
/// every system, so that cargo-mutants, which CI runs on macOS, mutates the
/// code that is built there.
fn open_without_links(dir: BorrowedFd<'_>, path: &str) -> Result<OwnedFd, Errno> {
    #[cfg(target_os = "macos")]
    let opened = openat(
        dir,
        path,
        READ_FLAGS.union(OFlags::NOFOLLOW_ANY),
        Mode::empty(),
    );
    #[cfg(not(target_os = "macos"))]
    let opened = openat2(
        dir,
        path,
        READ_FLAGS,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    );
    opened
}

/// A backup's directory, open, from which its files are read
///
/// It is opened once, following links in the path you named. Everything
/// below it is reached through its descriptor, without following a link.
#[derive(Debug)]
pub struct BackupDir {
    fd: OwnedFd,
    path: PathBuf,
}

impl AsFd for BackupDir {
    #[inline]
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl BackupDir {
    /// Opens the backup's directory at `path`, following links in it
    ///
    /// # Errors
    /// Returns an error if nothing is at `path`, it is not a directory, or
    /// it cannot be opened
    #[inline]
    pub fn open(path: &Path) -> Result<Self> {
        let fd = open_dir(CWD, path, OFlags::empty())
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to open the backup directory {}", path.display()))?;
        Ok(Self {
            fd,
            path: path.to_path_buf(),
        })
    }

    /// The path you named for the backup, to name it in messages
    #[must_use]
    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The path of the data that the backup holds for the file `id`, to name
    /// it in messages
    #[must_use]
    #[inline]
    pub fn path_of(&self, id: &FileId) -> PathBuf {
        self.path.join(stored_name(id))
    }

    /// Opens the backup's file at `name`, such as `Manifest.db`, for
    /// reading, or returns `None` if nothing is there
    ///
    /// Finder stores only regular files there, in real directories, so a
    /// symbolic link at `name` or at a directory on the way is refused rather
    /// than followed, and so is anything else at `name`. The file is checked
    /// through the opened descriptor, which works even where reading its
    /// attributes by its path is denied, and is what is then read.
    ///
    /// `name` must stay below the backup: one that starts with `/` or holds
    /// `..` is refused. `O_NOFOLLOW_ANY` refuses links, but not those.
    ///
    /// # Errors
    /// Returns an error if `name` leaves the backup, a symbolic link or
    /// something other than a regular file is at `name`, a link or something
    /// other than a directory is on the way, or it cannot be opened
    #[inline]
    pub fn open_file(&self, name: &str) -> Result<Option<File>> {
        RelPath::parse(name)?;
        let path = self.path.join(name);
        let fd = match open_without_links(self.fd.as_fd(), name) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => bail!(
                "{} is a symbolic link, or is reached through one, which a backup made by \
                 Finder never holds",
                path.display()
            ),
            Err(Errno::NOTDIR) => bail!(
                "{} is not a directory",
                path.parent().unwrap_or(&self.path).display()
            ),
            Err(error) => {
                return Err(io::Error::from(error))
                    .with_context(|| format!("Failed to open {}", path.display()));
            }
        };
        let stat = fstat(&fd)
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to check {}", path.display()))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            bail!("{} is not a regular file", path.display());
        }
        fcntl_getfl(&fd)
            .and_then(|flags| fcntl_setfl(&fd, flags.difference(OFlags::NONBLOCK)))
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to open {}", path.display()))?;
        Ok(Some(File::from(fd)))
    }

    /// Opens the data that the backup holds for the file `id`, or returns
    /// `None` if it holds none
    ///
    /// Opening `XX/fileID` needs only search permission on `XX`, so a
    /// directory that denies reading its attributes, for example through an
    /// inherited access control list, is read, while a link there is
    /// refused by the kernel (#149).
    ///
    /// # Errors
    /// Returns an error if the data, or the directory holding it, is a
    /// symbolic link or not what Finder stores there, or if it cannot be
    /// opened, for example because permission is denied
    #[inline]
    pub fn stored_file(&self, id: &FileId) -> Result<Option<File>> {
        self.open_file(&stored_name(id))
    }
}

/// Where a backup stores the data of the file `id`: `XX/fileID`, where `XX`
/// is the first two characters of the file ID
fn stored_name(id: &FileId) -> String {
    let id = id.to_string();
    format!("{}/{id}", id.get(..2).unwrap_or_default())
}

/// How `open_backup_file` opens a file: without following a link at it, and
/// without waiting for a writer to open a pipe
///
/// `O_NONBLOCK` stays set on the file that is returned, as it always has.
/// Reads of a regular file ignore it on the file systems that macOS comes
/// with. `BackupDir::open_file` clears it; this function goes in steps 3 and
/// 4 of #198.
const OPEN_FLAGS: libc::c_int = libc::O_NOFOLLOW | libc::O_NONBLOCK;

/// Opens the backup's file at `path` for reading, such as its `Manifest.db`,
/// or returns `None` if nothing is there
///
/// Finder stores only regular files in a backup, so a symbolic link at
/// `path` is refused rather than followed, and so is anything else. The
/// directories leading to `path` may be links. The file is checked through
/// the opened descriptor, which works even where reading its attributes by
/// its path is denied.
///
/// Use [`BackupDir::open_file`], which refuses links on the way too. This
/// is left for what still works with paths: `device backup`, until step 3
/// of #198 moves it onto a directory's descriptor, and the check before
/// SQLite opens `Manifest.db` by its path, until step 4 gives SQLite a
/// private copy.
///
/// # Errors
/// Returns an error if a symbolic link or something other than a regular
/// file is at `path`, or if it cannot be opened
#[expect(
    clippy::disallowed_methods,
    reason = "`device backup` moves onto a directory's descriptor in step 3 of #198, and SQLite's `Manifest.db` onto a private copy in step 4"
)]
pub fn open_backup_file(path: &Path) -> Result<Option<File>> {
    #[expect(
        clippy::disallowed_methods,
        reason = "`OPEN_FLAGS` include `O_NOFOLLOW`"
    )]
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_FLAGS)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        // `O_NOFOLLOW` refuses a link with `ELOOP`, which a loop in the
        // directories leading to `path` also gives.
        Err(error)
            if error.raw_os_error() == Some(libc::ELOOP)
                && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink()) =>
        {
            bail!(
                "{} is a symbolic link, which a backup made by Finder never holds",
                path.display()
            )
        }
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to open {}", path.display()));
        }
    };
    let file_metadata = file
        .metadata()
        .with_context(|| format!("Failed to check {}", path.display()))?;
    if !file_metadata.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    Ok(Some(file))
}

/// The permission bits of a copy of a backup's file: readable and writable
/// only by you, as for a file decrypted from an encrypted backup
const COPY_MODE: u32 = 0o600;

/// Copies the data of the backup's file at `path` to a new file at
/// `destination` that only you can read and write
///
/// `device backup` copies the files of the earlier backup with this, until
/// step 3 of #198 moves it onto a directory's descriptor.
///
/// Only the data is copied, as for an encrypted backup's files. A crafted
/// backup could store a file that anyone may write, and `fs::copy` would
/// keep its permission bits, extended attributes and flags, and where it
/// cannot clone the file, its access control list (#146). On APFS,
/// `fs::copy` clones the file, which shares its data with the backup's. A
/// clone would also start with the backup file's permission bits, which
/// another user could open it with before they were changed, and keep its
/// flags, which can keep it from being changed or removed (#139). Cloning
/// safely is <https://github.com/akiomik/idig/issues/158>.
///
/// The new file is created with mode 0600, less any bits that the umask
/// removes.
///
/// # Errors
/// Returns an error if `path` is no longer a regular file, something is at
/// `destination`, or copying fails
pub fn copy_stored_file(path: &Path, destination: &Path) -> Result<()> {
    let mut source = reopen_stored_file(path)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "`create_new` refuses whatever is at the path, a link included"
    )]
    let mut copy = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(COPY_MODE)
        .open(destination)
        .with_context(|| format!("Failed to create {}", destination.display()))?;
    io::copy(&mut source, &mut copy)
        .with_context(|| format!("Failed to copy data to {}", destination.display()))?;
    Ok(())
}

/// Opens the backup's file at `path`, which was found there before
///
/// What was found at `path` may have been replaced since.
///
/// # Errors
/// Returns an error if `path` is no longer a regular file, or cannot be
/// opened
fn reopen_stored_file(path: &Path) -> Result<File> {
    open_backup_file(path)?.with_context(|| format!("{} is no longer there", path.display()))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;
    use std::io::Read as _;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    /// Runs `check` on another thread and returns its result, or fails if it
    /// takes more than a few seconds, as opening a pipe without a writer
    /// would: a test then fails rather than hangs
    pub fn without_blocking<T: Send + 'static>(
        check: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(check()));
        Ok(receiver.recv_timeout(Duration::from_secs(10))?)
    }

    const ID: &str = "da39a3ee5e6b4b0d3255bfef95601890afd80709";

    /// Reads what `stored_file` opens for the file `ID` in `backup_dir`
    fn find(backup_dir: &Path) -> Result<Option<String>> {
        read_all(BackupDir::open(backup_dir)?.stored_file(&FileId::new(ID)?)?)
    }

    fn read_all(file: Option<File>) -> Result<Option<String>> {
        let Some(mut file) = file else {
            return Ok(None);
        };
        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        Ok(Some(contents))
    }

    fn error_of<T>(result: Result<T>) -> String {
        result.err().map_or_default(|error| format!("{error:#}"))
    }

    #[test]
    fn test_finds_a_regular_file() -> Result<()> {
        let backup = TempDir::new()?;
        backup.child("da").child(ID).write_str("data")?;

        assert_eq!(find(backup.path())?, Some("data".to_owned()));
        Ok(())
    }

    /// Backups are often kept on an external drive, with a link to them
    #[test]
    fn test_follows_a_link_to_the_backup_itself() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = temp.child("backup");
        backup.child("da").child(ID).write_str("data")?;
        let link = temp.child("link");
        symlink(backup.path(), link.path())?;

        assert_eq!(find(link.path())?, Some("data".to_owned()));
        Ok(())
    }

    /// A directory that holds data may deny reading its attributes, for
    /// example through an inherited access control list, while its files can
    /// still be read. It is read as it was before links were checked for:
    /// opening a file in it needs only search permission (#149).
    #[cfg(target_os = "macos")]
    #[test]
    fn test_reads_a_directory_whose_attributes_are_denied() -> Result<()> {
        use std::process::Command;
        let backup = TempDir::new()?;
        let dir = backup.child("da");
        dir.child(ID).write_str("data")?;
        let denied = Command::new("chmod")
            .args(["+a", "everyone deny readattr"])
            .arg(dir.path())
            .status()?;
        assert!(denied.success());

        let found = find(backup.path());
        let missing = BackupDir::open(backup.path())?
            .stored_file(&FileId::new("da4b9237bacccdf19c0760cab7aec4a8359010b0")?);
        let allowed = Command::new("chmod").arg("-N").arg(dir.path()).status()?;
        assert!(allowed.success());

        assert_eq!(found?, Some("data".to_owned()));
        assert!(missing?.is_none());
        Ok(())
    }

    /// A link at `XX` whose attributes cannot be read is still refused
    #[cfg(target_os = "macos")]
    #[test]
    fn test_refuses_a_link_whose_attributes_are_denied() -> Result<()> {
        use std::process::Command;
        let temp = TempDir::new()?;
        let elsewhere = temp.child("elsewhere");
        elsewhere.child(ID).write_str("private")?;
        let backup = temp.child("backup");
        backup.create_dir_all()?;
        let link = backup.child("da");
        symlink(elsewhere.path(), link.path())?;
        let denied = Command::new("chmod")
            .args(["-h", "+a", "everyone deny readattr"])
            .arg(link.path())
            .status()?;
        assert!(denied.success());
        let denied_check = fs::symlink_metadata(link.path());

        let result = find(backup.path());
        let allowed = Command::new("chmod")
            .args(["-h", "-N"])
            .arg(link.path())
            .status()?;
        assert!(allowed.success());

        // The test only means something if the link's attributes were denied.
        // The kernel refuses the link while it looks up the file, which needs
        // none of them (#149).
        assert!(denied_check.is_err());
        let message = error_of(result);
        assert!(message.contains("is a symbolic link"), "{message}");
        Ok(())
    }

    #[test]
    fn test_reports_missing_data_as_none() -> Result<()> {
        let backup = TempDir::new()?;
        let without_dir = find(backup.path())?;
        backup.child("da").create_dir_all()?;
        let without_file = find(backup.path())?;

        assert_eq!(without_dir, None);
        assert_eq!(without_file, None);
        Ok(())
    }

    /// A link at `XX/fileID`, or at `XX`, is refused, whether or not it
    /// leads anywhere, and nothing is read through it (#136)
    #[test]
    fn test_refuses_a_link_at_the_data_or_above_it() -> Result<()> {
        let temp = TempDir::new()?;
        let elsewhere = temp.child("elsewhere");
        elsewhere.child(ID).write_str("private")?;
        let at_data = temp.child("at-data");
        at_data.child("da").create_dir_all()?;
        symlink(
            elsewhere.path().join(ID),
            at_data.path().join("da").join(ID),
        )?;
        let at_dir = temp.child("at-dir");
        at_dir.create_dir_all()?;
        symlink(elsewhere.path(), at_dir.path().join("da"))?;
        let dangling = temp.child("dangling");
        dangling.create_dir_all()?;
        symlink(temp.path().join("missing"), dangling.path().join("da"))?;

        for backup in [&at_data, &at_dir, &dangling] {
            let message = error_of(find(backup.path()));
            assert!(
                message.contains("is a symbolic link, or is reached through one"),
                "{message}"
            );
        }
        Ok(())
    }

    /// A pipe at `XX/fileID` is refused, without waiting for a writer
    #[test]
    fn test_refuses_a_pipe_for_data() -> Result<()> {
        use std::process::Command;
        let backup = TempDir::new()?;
        backup.child("da").create_dir_all()?;
        let pipe = backup.child("da").child(ID);
        anyhow::ensure!(Command::new("mkfifo").arg(pipe.path()).status()?.success());

        let dir = backup.path().to_path_buf();
        let message = without_blocking(move || error_of(find(&dir)))?;

        assert!(message.contains("is not a regular file"), "{message}");
        Ok(())
    }

    /// The backup's own files are opened through it too: through a link to
    /// the backup, but not through a link at the file
    #[test]
    fn test_opens_a_backup_file_through_the_backup_dir() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = temp.child("backup");
        backup.child("Manifest.plist").write_str("plist")?;
        temp.child("elsewhere.db").write_str("private")?;
        symlink(
            temp.path().join("elsewhere.db"),
            backup.path().join("Manifest.db"),
        )?;
        let link = temp.child("link");
        symlink(backup.path(), link.path())?;

        let through_link = BackupDir::open(link.path())?;

        assert_eq!(through_link.path(), link.path());
        assert_eq!(
            read_all(through_link.open_file("Manifest.plist")?)?,
            Some("plist".to_owned())
        );
        assert!(through_link.open_file("Info.plist")?.is_none());
        let message = error_of(through_link.open_file("Manifest.db"));
        assert!(message.contains("is a symbolic link"), "{message}");
        Ok(())
    }

    /// A name that leaves the backup is refused, though no link is on its
    /// way, which is all that `O_NOFOLLOW_ANY` refuses
    #[test]
    fn test_refuses_names_that_leave_the_backup() -> Result<()> {
        let temp = TempDir::new()?;
        temp.child("outside").write_str("private")?;
        let backup = temp.child("backup");
        backup.child("da").create_dir_all()?;
        let outside = temp.path().join("outside");
        let absolute = outside.to_str().context("not UTF-8")?.to_owned();
        let dir = BackupDir::open(backup.path())?;

        for name in ["../outside", "da/../../outside", "..", absolute.as_str()] {
            let message = error_of(dir.open_file(name));
            assert!(
                message.starts_with("Refusing a path that leaves the directory it is in"),
                "{name}: {message}"
            );
        }
        Ok(())
    }

    /// A backup directory that is missing, or not a directory, is refused
    /// when it is opened, and a loop on the way is reported as it is
    #[test]
    fn test_refuses_a_backup_dir_that_cannot_be_opened() -> Result<()> {
        let temp = TempDir::new()?;
        temp.child("file").write_str("not a directory")?;
        let looping = temp.path().join("loop");
        symlink(&looping, &looping)?;

        for path in [
            temp.path().join("missing"),
            temp.path().join("file"),
            looping,
        ] {
            let message = error_of(BackupDir::open(&path));
            assert!(
                message.starts_with(&format!(
                    "Failed to open the backup directory {}",
                    path.display()
                )),
                "{message}"
            );
        }
        Ok(())
    }

    /// A file is returned for reading as usual: `O_NONBLOCK`, which kept
    /// opening a pipe from waiting, is cleared once it is known to be a
    /// regular file
    #[test]
    fn test_returns_a_file_that_blocks_as_usual() -> Result<()> {
        let backup = TempDir::new()?;
        backup.child("Manifest.db").write_str("database")?;

        let file = BackupDir::open(backup.path())?
            .open_file("Manifest.db")?
            .context("missing")?;

        assert!(!fcntl_getfl(&file)?.contains(OFlags::NONBLOCK));
        Ok(())
    }

    /// Messages name the data where the backup holds it
    #[test]
    fn test_names_where_the_data_is() -> Result<()> {
        let backup = TempDir::new()?;

        let path = BackupDir::open(backup.path())?.path_of(&FileId::new(ID)?);

        assert_eq!(path, backup.path().join("da").join(ID));
        Ok(())
    }

    /// Reads the backup's file that `open_backup_file` opens at `path`
    fn read_backup(path: &Path) -> Result<Option<String>> {
        let Some(mut file) = open_backup_file(path)? else {
            return Ok(None);
        };
        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        Ok(Some(contents))
    }

    /// A backup's own files, such as `Manifest.db`, are read where Finder
    /// stores them, also through a link to the backup itself
    #[test]
    fn test_opens_a_backup_file() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = temp.child("backup");
        backup.child("Manifest.plist").write_str("plist")?;
        let link = temp.child("link");
        symlink(backup.path(), link.path())?;

        let through_link = read_backup(&link.path().join("Manifest.plist"))?;
        assert_eq!(
            read_backup(&backup.path().join("Manifest.plist"))?,
            Some("plist".to_owned())
        );
        assert_eq!(through_link, Some("plist".to_owned()));
        assert_eq!(read_backup(&backup.path().join("Manifest.db"))?, None);
        Ok(())
    }

    /// A crafted backup could store a link to another of your files at one
    /// of its own files. It is refused, whether or not it leads anywhere
    /// (#145).
    #[test]
    fn test_refuses_a_link_at_a_backup_file() -> Result<()> {
        let temp = TempDir::new()?;
        temp.child("elsewhere.db").write_str("private")?;
        let backup = temp.child("backup");
        backup.create_dir_all()?;
        symlink(
            temp.path().join("elsewhere.db"),
            backup.path().join("Manifest.db"),
        )?;
        symlink(
            temp.path().join("missing.plist"),
            backup.path().join("Manifest.plist"),
        )?;

        for name in ["Manifest.db", "Manifest.plist"] {
            let message = error_of(open_backup_file(&backup.path().join(name)));
            assert!(message.contains("is a symbolic link"), "{name}: {message}");
        }
        Ok(())
    }

    /// A loop in the directories leading to a backup's file is not taken for
    /// a link at the file itself, though both fail with `ELOOP`
    #[test]
    fn test_reports_a_loop_above_a_backup_file_as_it_is() -> Result<()> {
        let temp = TempDir::new()?;
        let looping = temp.path().join("loop");
        symlink(&looping, &looping)?;

        let message = error_of(open_backup_file(&looping.join("Manifest.plist")));

        assert!(message.starts_with("Failed to open"), "{message}");
        assert!(!message.contains("is a symbolic link"), "{message}");
        Ok(())
    }

    /// Anything else that Finder does not store is refused too, and opening
    /// a pipe does not wait for a writer
    #[test]
    fn test_refuses_a_backup_file_that_is_not_a_regular_file() -> Result<()> {
        use std::process::Command;
        let backup = TempDir::new()?;
        backup.child("Manifest.db").create_dir_all()?;
        let pipe = backup.path().join("Manifest.plist");
        anyhow::ensure!(Command::new("mkfifo").arg(&pipe).status()?.success());

        let dir = backup.path().to_path_buf();
        let messages = without_blocking(move || {
            ["Manifest.db", "Manifest.plist"]
                .map(|name| error_of(open_backup_file(&dir.join(name))))
        })?;

        for message in messages {
            assert!(message.contains("is not a regular file"), "{message}");
        }
        Ok(())
    }

    /// A backup's file whose attributes cannot be read by its path, for
    /// example because of an inherited access control list, is still read
    /// through its descriptor
    #[cfg(target_os = "macos")]
    #[test]
    fn test_opens_a_backup_file_whose_attributes_are_denied() -> Result<()> {
        use std::process::Command;
        let backup = TempDir::new()?;
        let file = backup.child("Manifest.db");
        file.write_str("database")?;
        let denied = Command::new("chmod")
            .args(["+a", "everyone deny readattr"])
            .arg(file.path())
            .status()?;
        assert!(denied.success());
        let denied_check = fs::symlink_metadata(file.path());

        let read = read_backup(file.path());
        let allowed = Command::new("chmod").arg("-N").arg(file.path()).status()?;
        assert!(allowed.success());

        assert!(denied_check.is_err());
        assert_eq!(read?, Some("database".to_owned()));
        Ok(())
    }

    /// The permission bits of the file at `path`
    fn mode_of(path: &Path) -> Result<u32> {
        use std::os::unix::fs::PermissionsExt as _;
        Ok(fs::metadata(path)?.permissions().mode() & 0o7777)
    }

    /// The copy is readable and writable only by you, whatever the backup's
    /// file allowed (#146)
    #[test]
    fn test_copies_a_stored_file_privately() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = TempDir::new()?;
        let stored = temp.child("stored");
        stored.write_str("data")?;
        fs::set_permissions(stored.path(), fs::Permissions::from_mode(0o777))?;
        let copy = temp.path().join("copy");

        copy_stored_file(stored.path(), &copy)?;

        assert_eq!(fs::read_to_string(&copy)?, "data");
        assert_eq!(mode_of(&copy)?, 0o600);
        Ok(())
    }

    /// Only the data is copied, not the extended attributes, which a crafted
    /// backup could set too
    #[cfg(target_os = "macos")]
    #[test]
    fn test_copies_no_extended_attributes() -> Result<()> {
        use std::process::Command;
        let has_attribute = |path: &Path| -> Result<bool> {
            let output = Command::new("xattr").arg("-l").arg(path).output()?;
            anyhow::ensure!(output.status.success(), "xattr failed");
            Ok(String::from_utf8_lossy(&output.stdout).contains("com.example.crafted"))
        };
        let temp = TempDir::new()?;
        let stored = temp.child("stored");
        stored.write_str("data")?;
        let written = Command::new("xattr")
            .args(["-w", "com.example.crafted", "value"])
            .arg(stored.path())
            .status()?;
        assert!(written.success());
        let copy = temp.path().join("copy");

        copy_stored_file(stored.path(), &copy)?;

        assert!(has_attribute(stored.path())?);
        assert!(!has_attribute(&copy)?);
        Ok(())
    }

    /// Nor are its flags, such as append-only, which would keep the copy
    /// from being changed or removed (#139)
    #[cfg(target_os = "macos")]
    #[test]
    fn test_copies_no_flags() -> Result<()> {
        use std::os::macos::fs::MetadataExt as _;
        use std::process::Command;
        let temp = TempDir::new()?;
        let stored = temp.child("stored");
        stored.write_str("data")?;
        let copy = temp.path().join("copy");
        let flagged = Command::new("chflags")
            .arg("uappnd")
            .arg(stored.path())
            .status()?;
        assert!(flagged.success());

        let result = copy_stored_file(stored.path(), &copy);
        let flags = fs::symlink_metadata(&copy).map(|metadata| metadata.st_flags());
        let cleared = Command::new("chflags")
            .args(["-R", "0"])
            .arg(temp.path())
            .status()?;

        assert!(cleared.success());
        result?;
        assert_eq!(flags?, 0);
        Ok(())
    }

    /// `stored_file` checked what is at `path`, but what is opened is
    /// checked again, as `fs::copy` did, in case it was replaced since
    #[test]
    fn test_copies_only_regular_files() -> Result<()> {
        let temp = TempDir::new()?;
        let stored = temp.child("stored");
        stored.child("inside").write_str("data")?;
        let copy = temp.path().join("copy");

        let message = error_of(copy_stored_file(stored.path(), &copy));

        assert!(message.contains("is not a regular file"), "{message}");
        assert!(fs::symlink_metadata(&copy).is_err());
        Ok(())
    }

    /// A link swapped in since `stored_file` checked is refused too, and a
    /// file that is gone is reported, rather than copied as empty
    #[test]
    fn test_copies_only_what_is_still_there() -> Result<()> {
        let temp = TempDir::new()?;
        let elsewhere = temp.child("elsewhere");
        elsewhere.write_str("private")?;
        let linked = temp.path().join("linked");
        symlink(elsewhere.path(), &linked)?;

        let link_message = error_of(copy_stored_file(&linked, &temp.path().join("copy")));
        let gone_message = error_of(copy_stored_file(
            &temp.path().join("gone"),
            &temp.path().join("other"),
        ));

        assert!(
            link_message.contains("is a symbolic link"),
            "{link_message}"
        );
        assert!(
            gone_message.contains("is no longer there"),
            "{gone_message}"
        );
        assert!(fs::symlink_metadata(temp.path().join("copy")).is_err());
        assert!(fs::symlink_metadata(temp.path().join("other")).is_err());
        Ok(())
    }

    /// Nothing at the destination is replaced
    #[test]
    fn test_copies_never_replace_anything() -> Result<()> {
        let temp = TempDir::new()?;
        let stored = temp.child("stored");
        stored.write_str("data")?;
        let earlier = temp.child("earlier");
        earlier.write_str("earlier")?;

        let message = error_of(copy_stored_file(stored.path(), earlier.path()));

        assert!(message.starts_with("Failed to create"), "{message}");
        earlier.assert("earlier");
        Ok(())
    }

    #[test]
    fn test_refuses_what_finder_does_not_store() -> Result<()> {
        let with_dir_for_data = TempDir::new()?;
        with_dir_for_data.child("da").child(ID).create_dir_all()?;
        let with_file_for_dir = TempDir::new()?;
        with_file_for_dir.child("da").write_str("not a directory")?;

        let dir_for_data = error_of(find(with_dir_for_data.path()));
        let file_for_dir = error_of(find(with_file_for_dir.path()));

        assert!(
            dir_for_data.contains("is not a regular file"),
            "{dir_for_data}"
        );
        assert!(
            file_for_dir.contains("is not a directory"),
            "{file_for_dir}"
        );
        Ok(())
    }
}
