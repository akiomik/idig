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
//! Someone else who gives you a backup could also link one of your files
//! into it with a hard link, which is a regular file (#218). The data of a
//! file, which is copied into your output, is refused unless whoever owns
//! the directory that holds it owns it too. A backup's own files are refused
//! if they have other links and the backup's owner does not own them.
//!
//! Known gaps: a directory of yours in which someone else can create files,
//! such as one that grants them that through an access control list, can
//! hold a link to your file that they made. And idig opens an unencrypted
//! backup's `Manifest.db` by its path once more, to tell whether it is
//! encrypted, until #258.
//!
//! A [`BackupDir`] is the backup's directory, opened once. Its files are
//! opened through it, and the kernel refuses a link anywhere below it in the
//! same call that opens the file, so no check comes before the open that
//! could be outdated by then (#198). The data of a file is opened through
//! its directory `XX`, opened the same way, and both owners are read through
//! those descriptors, so neither can be changed for another in between.

use anyhow::{Context as _, Result, bail};
#[cfg(target_os = "macos")]
use rustix::fs::openat;
use rustix::fs::{CWD, FileType, Mode, OFlags, Stat, fcntl_getfl, fcntl_setfl, fstat};
#[cfg(not(target_os = "macos"))]
use rustix::fs::{ResolveFlags, openat2};
use rustix::io::Errno;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use super::confined::{Refusal, RelPath, Root, open_dir};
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

/// Opens the directory at `path` below the directory `dir`, for reading or,
/// if that is denied, only to search it, failing with `ELOOP` if any part
/// of `path` is a symbolic link
///
/// Linux, where only the tests run, opens it only to search it, which needs
/// no permission and still gives its attributes.
fn open_dir_without_links(dir: BorrowedFd<'_>, path: &str) -> Result<OwnedFd, Errno> {
    #[cfg(target_os = "macos")]
    let opened = open_dir(dir, path, OFlags::NOFOLLOW_ANY);
    #[cfg(not(target_os = "macos"))]
    let opened = openat2(
        dir,
        path,
        OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC),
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
    /// The user ID that owns the directory, if its attributes can be read,
    /// against which the backup's own files with other links are checked
    ///
    /// An access control list can deny reading them, even to its owner, and
    /// the backup is still read then (#159).
    owner: Option<u32>,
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
        Ok(Self::new(fd, path))
    }

    /// The directory that `dir` holds open, read as a backup: `device
    /// backup` reads the device's earlier backup through the directory it
    /// writes the new one into
    ///
    /// # Errors
    /// Returns an error if the descriptor cannot be duplicated
    #[inline]
    pub fn of(dir: &Root) -> Result<Self> {
        let fd = dir
            .as_fd()
            .try_clone_to_owned()
            .with_context(|| format!("Failed to open {}", dir.path().display()))?;
        Ok(Self::new(fd, dir.path()))
    }

    /// Another handle on the same directory, to read from it for as long as
    /// the handle is kept
    ///
    /// # Errors
    /// Returns an error if the descriptor cannot be duplicated
    #[inline]
    pub fn try_clone(&self) -> Result<Self> {
        let fd = self
            .fd
            .try_clone()
            .with_context(|| format!("Failed to open {}", self.path.display()))?;
        Ok(Self {
            fd,
            path: self.path.clone(),
            owner: self.owner,
        })
    }

    /// The backup directory open as `fd`, which you named `path`, with the
    /// user ID that owns it if it can be read
    fn new(fd: OwnedFd, path: &Path) -> Self {
        let owner = fstat(&fd).ok().map(|stat| stat.st_uid);
        Self {
            fd,
            path: path.to_path_buf(),
            owner,
        }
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
    /// other than a directory is on the way, or it cannot be opened. So is a
    /// file with other hard links that the backup's owner does not own.
    #[inline]
    pub fn open_file(&self, name: &str) -> Result<Option<File>> {
        RelPath::parse(name)?;
        let path = self.path.join(name);
        let Some((fd, stat)) = self.open_regular(self.fd.as_fd(), name, &path)? else {
            return Ok(None);
        };
        // The backup's own files are read to list and decrypt its files, and
        // are not copied into your output, so only a file with other links
        // is checked: someone else who gives you a backup could link one of
        // your files into it (#218). One is still read if the backup's owner
        // owns it, as in a copy of a backup that its owner made with hard
        // links. Where the backup's owner cannot be read, as when it denies
        // reading its attributes, it is refused, and a file without other
        // links is read as before (#159).
        if stat.st_nlink > 1 && self.owner != Some(stat.st_uid) {
            let whose = if self.owner.is_some() {
                "that the backup's owner does not own"
            } else {
                "whose owner cannot be compared with the backup's, as the attributes of the \
                 backup directory cannot be read"
            };
            return Err(Refusal::error(format!(
                "{} is a hard link to a file {whose}, which a backup made by Finder never holds",
                path.display()
            )));
        }
        into_file(fd, &path).map(Some)
    }

    /// Opens the data that the backup holds for the file `id`, or returns
    /// `None` if it holds none
    ///
    /// `XX` is opened for reading, which a directory that denies reading its
    /// attributes, for example through an inherited access control list,
    /// still allows, and its owner is read through it (#149). One that also
    /// denies listing it is opened only to search it, which gives no owner,
    /// so its data is refused (#218). A link there is refused by the kernel.
    ///
    /// # Errors
    /// Returns an error if the data, or the directory holding it, is a
    /// symbolic link or not what Finder stores there, or if it cannot be
    /// opened, for example because permission is denied. So is data that the
    /// owner of the directory holding it does not own, or whose directory's
    /// owner cannot be read.
    #[inline]
    pub fn stored_file(&self, id: &FileId) -> Result<Option<File>> {
        let id = id.to_string();
        self.open_data(stored_dir(&id), &id)
    }

    /// Opens the data at `name` in the backup's directory `dir`
    fn open_data(&self, dir: &str, name: &str) -> Result<Option<File>> {
        let relative = format!("{dir}/{name}");
        RelPath::parse(&relative)?;
        let path = self.path.join(&relative);
        let dir_path = self.path.join(dir);
        let Some(dir_fd) = opened(
            open_dir_without_links(self.fd.as_fd(), dir),
            &path,
            &self.path,
        )?
        else {
            return Ok(None);
        };
        let holder = match fstat(&dir_fd) {
            Ok(stat) => Some(stat.st_uid),
            Err(Errno::ACCESS) => None,
            Err(error) => {
                return Err(io::Error::from(error))
                    .with_context(|| format!("Failed to check {}", dir_path.display()));
            }
        };
        let Some((fd, stat)) = self.open_regular(dir_fd.as_fd(), name, &path)? else {
            return Ok(None);
        };
        // The data is what is copied into your output. Someone else could
        // link one of your files into a backup of theirs, which needs no
        // permission to read it, and their link stays when you delete the
        // file or replace it, as many programs do when they save one, so it
        // may be its only link (#218). No one else can make a file or a
        // directory that you own, so the data must be owned by whoever owns
        // the directory that holds it, whatever its links. A copy of a backup
        // made with hard links by the owner of its files is still read.
        // Whoever made the backup can deny reading the attributes of that
        // directory, so the data is refused where its owner cannot be read.
        match holder {
            Some(owner) if owner == stat.st_uid => into_file(fd, &path).map(Some),
            Some(_) => Err(Refusal::error(format!(
                "{} and the directory that holds it are owned by different users, which a \
                 backup made by Finder never holds, but a hard link to someone else's file does",
                path.display()
            ))),
            None => Err(Refusal::error(format!(
                "The owner of {} cannot be read, so it cannot be checked that the same user owns \
                 {}",
                dir_path.display(),
                path.display()
            ))),
        }
    }

    /// Opens the regular file at `name` below the directory `dir`, whose
    /// path is `path`, with its attributes, or returns `None` if nothing is
    /// there
    fn open_regular(
        &self,
        dir: BorrowedFd<'_>,
        name: &str,
        path: &Path,
    ) -> Result<Option<(OwnedFd, Stat)>> {
        let Some(fd) = opened(open_without_links(dir, name), path, &self.path)? else {
            return Ok(None);
        };
        let stat = fstat(&fd)
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to check {}", path.display()))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(Refusal::error(format!(
                "{} is not a regular file",
                path.display()
            )));
        }
        Ok(Some((fd, stat)))
    }
}

/// What opening the backup's file at `path`, or a directory on the way to
/// it, gave: the descriptor, or `None` if nothing is there
///
/// `backup` is the backup's path, named if `path` has no directory that
/// `ENOTDIR` could be about.
///
/// # Errors
/// Returns a refusal for a symbolic link or something other than a
/// directory on the way, and an error for anything else that failed
fn opened(result: Result<OwnedFd, Errno>, path: &Path, backup: &Path) -> Result<Option<OwnedFd>> {
    match result {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP) => Err(Refusal::error(format!(
            "{} is a symbolic link, or is reached through one, which a backup made by Finder \
             never holds",
            path.display()
        ))),
        Err(Errno::NOTDIR) => Err(Refusal::error(format!(
            "{} is not a directory",
            path.parent().unwrap_or(backup).display()
        ))),
        Err(error) => Err(io::Error::from(error))
            .with_context(|| format!("Failed to open {}", path.display())),
    }
}

/// The regular file open as `fd`, whose path is `path`, to be read as
/// usual
///
/// `O_NONBLOCK` is cleared, so that a file system that does not ignore it
/// for regular files cannot fail a read with `EAGAIN`.
fn into_file(fd: OwnedFd, path: &Path) -> Result<File> {
    fcntl_getfl(&fd)
        .and_then(|flags| fcntl_setfl(&fd, flags.difference(OFlags::NONBLOCK)))
        .map_err(io::Error::from)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    Ok(File::from(fd))
}

/// Where a backup stores the data of the file `id`: `XX/fileID`, where `XX`
/// is the first two characters of the file ID
fn stored_name(id: &FileId) -> String {
    let id = id.to_string();
    format!("{}/{id}", stored_dir(&id))
}

/// The directory `XX` in which a backup stores the data of the file `id`
fn stored_dir(id: &str) -> &str {
    id.get(..2).unwrap_or_default()
}

/// How `open_backup_file` opens a file: without following a link at it, and
/// without waiting for a writer to open a pipe
///
/// `O_NONBLOCK` stays set on the file that is returned, as it always has.
/// Reads of a regular file ignore it on the file systems that macOS comes
/// with. `BackupDir::open_file` clears it; this function goes in #258.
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
/// is left for the check of whether a backup's `Manifest.db` is encrypted,
/// and for the decrypted copy of an encrypted backup's, until #258.
///
/// # Errors
/// Returns an error if a symbolic link or something other than a regular
/// file is at `path`, or if it cannot be opened
#[expect(
    clippy::disallowed_methods,
    reason = "the check for an encrypted `Manifest.db`, and its decrypted copy, open it by its path until #258"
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

#[cfg(test)]
pub mod tests {
    use super::*;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;
    use rustix::process::geteuid;
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::symlink;
    use std::process;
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

    /// A pipe at `XX`, which is opened by itself to read its owner, is
    /// refused without waiting for a writer (#218)
    #[test]
    fn test_refuses_a_pipe_for_the_directory_of_data() -> Result<()> {
        use std::process::Command;
        let backup = TempDir::new()?;
        let pipe = backup.child("da");
        anyhow::ensure!(Command::new("mkfifo").arg(pipe.path()).status()?.success());

        let dir = backup.path().to_path_buf();
        let message = without_blocking(move || error_of(find(&dir)))?;

        assert!(message.contains("is not a directory"), "{message}");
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

    /// `BackupDir` at `path`, as if someone whose user ID is `owner` owned
    /// that directory
    fn owned_by(path: &Path, owner: u32) -> Result<BackupDir> {
        Ok(BackupDir {
            owner: Some(owner),
            ..BackupDir::open(path)?
        })
    }

    /// The system's directory for temporary files, as a directory that root
    /// owns, in which anyone can create a file or directory of their own,
    /// and the directory that root owns which holds it
    fn system_tmp() -> (&'static Path, &'static Path) {
        if cfg!(target_os = "macos") {
            (Path::new("/private/tmp"), Path::new("/private"))
        } else {
            (Path::new("/tmp"), Path::new("/"))
        }
    }

    /// A file, at a path that no other test uses, removed when dropped
    struct Removed(PathBuf);

    impl Removed {
        /// Creates the file `name` of this test in `dir`, holding `contents`
        fn create(dir: &Path, name: &str, contents: &str) -> Result<Self> {
            let path = dir.join(format!("idig-test-{}-{name}", process::id()));
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?
                .write_all(contents.as_bytes())?;
            Ok(Self(path))
        }

        fn name(&self) -> &str {
            self.0
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
        }
    }

    impl Drop for Removed {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_file(&self.0) {
                eprintln!("{}: {error}", self.0.display());
            }
        }
    }

    /// The data of a file is refused if the owner of the directory that
    /// holds it does not own it, whatever its links. Someone else could link
    /// one of your files into a backup of theirs, and that link is the last
    /// one once you delete the file or replace it, as many programs do when
    /// they save a file (#218). Here the data is a file of yours, without
    /// other links, in a directory of root's.
    #[test]
    fn test_refuses_data_that_the_owner_of_its_directory_does_not_own() -> Result<()> {
        assert_ne!(
            geteuid().as_raw(),
            0,
            "run the tests as a user other than root"
        );
        let (tmp, system) = system_tmp();
        let yours = Removed::create(tmp, "data-of-another-directory", "yours")?;

        let message = error_of(BackupDir::open(system)?.open_data("tmp", yours.name()));

        assert!(message.contains("owned by different users"), "{message}");
        Ok(())
    }

    /// What decides is the owner of the directory that holds the data, not
    /// that of the backup directory: here the backup directory is root's,
    /// and the directory that holds the data is yours, as is the data
    #[test]
    fn test_reads_data_that_the_owner_of_its_directory_owns() -> Result<()> {
        let (tmp, _) = system_tmp();
        let yours = TempDir::new_in(tmp)?;
        yours.child(ID).write_str("data")?;
        let dir = yours
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();

        let data = BackupDir::open(tmp)?.open_data(dir, ID)?;

        assert_eq!(read_all(data)?, Some("data".to_owned()));
        Ok(())
    }

    /// The same with a file that is not yours: here the backup is yours,
    /// and the file is root's. The system's `/private/etc` is on the same
    /// volume as the temporary directory on macOS, so no one needs to be
    /// root to link it.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_refuses_a_hard_link_to_a_file_of_another_user() -> Result<()> {
        let backup = TempDir::new()?;
        backup.child("da").create_dir_all()?;
        fs::hard_link("/private/etc/hosts", backup.child("da").child(ID).path())?;

        let message = error_of(find(backup.path()));

        assert!(message.contains("owned by different users"), "{message}");
        Ok(())
    }

    /// Where the attributes of the directory that holds the data cannot be
    /// read, its owner is not known, so the data is refused (#218)
    #[cfg(target_os = "macos")]
    #[test]
    fn test_refuses_data_in_a_directory_whose_owner_cannot_be_read() -> Result<()> {
        use crate::application::test_acl;
        let temp = TempDir::new()?;
        let backup = temp.child("backup");
        backup.child("da").child(ID).write_str("data")?;
        let _denials = test_acl::Denials(temp.path());
        test_acl::deny(backup.child("da").path(), "list,readattr")?;

        let message = error_of(find(backup.path()));

        assert!(message.contains("cannot be read"), "{message}");
        Ok(())
    }

    /// A backup's own files, such as `Manifest.plist`, are only read to list
    /// and decrypt its files, not copied into your output. One with other
    /// hard links is refused if the owner of the backup directory does not
    /// own it (#218).
    #[test]
    fn test_refuses_a_backup_file_with_links_that_the_backups_owner_does_not_own() -> Result<()> {
        let temp = TempDir::new()?;
        let yours = temp.child("yours");
        yours.write_str("yours")?;
        let backup = temp.child("backup");
        backup.create_dir_all()?;
        fs::hard_link(yours.path(), backup.child("Manifest.plist").path())?;
        let someone_else = geteuid().as_raw().wrapping_add(1);

        let message = error_of(owned_by(backup.path(), someone_else)?.open_file("Manifest.plist"));

        assert!(message.contains("a hard link to a file"), "{message}");
        Ok(())
    }

    /// The owner of the backup directory is read from it: here it is root's,
    /// and the backup's file with other links is yours
    #[test]
    fn test_refuses_a_backup_file_with_links_in_a_directory_of_another_user() -> Result<()> {
        assert_ne!(
            geteuid().as_raw(),
            0,
            "run the tests as a user other than root"
        );
        let (tmp, _) = system_tmp();
        let original = Removed::create(tmp, "original", "yours")?;
        let link = Removed(original.0.with_extension("link"));
        fs::hard_link(&original.0, &link.0)?;

        let message = error_of(BackupDir::open(tmp)?.open_file(link.name()));

        assert!(message.contains("a hard link to a file"), "{message}");
        Ok(())
    }

    /// Where the attributes of the backup directory cannot be read, its
    /// owner is not known: a backup file with other links is refused, and
    /// one without is read, as is data in a directory whose owner can be
    /// read (#149, #159, #218)
    #[cfg(target_os = "macos")]
    #[test]
    fn test_refuses_backup_files_with_links_where_the_backups_owner_is_unknown() -> Result<()> {
        use crate::application::test_acl;
        let temp = TempDir::new()?;
        let backup = temp.child("backup");
        backup.child("da").child(ID).write_str("data")?;
        backup.child("Info.plist").write_str("info")?;
        backup.child("Manifest.plist").write_str("list")?;
        fs::hard_link(
            backup.child("Manifest.plist").path(),
            temp.child("copy").path(),
        )?;
        let _denials = test_acl::Denials(temp.path());
        test_acl::deny(backup.path(), "list,readattr")?;

        let data = find(backup.path());
        let dir = BackupDir::open(backup.path())?;
        let unlinked = read_all(dir.open_file("Info.plist")?);
        let linked = dir.open_file("Manifest.plist").map(|_| ());

        assert_eq!(data?, Some("data".to_owned()));
        assert_eq!(unlinked?, Some("info".to_owned()));
        let message = error_of(linked);
        assert!(message.contains("cannot be compared"), "{message}");
        Ok(())
    }

    /// A copy of a backup made with hard links, as `cp -al` and
    /// `rsync --link-dest` make, is read if whoever made it owns the
    /// backup's files. A backup's own file without other links is read
    /// whoever owns it, as it was before #218.
    #[test]
    fn test_reads_a_copy_made_with_hard_links_by_the_backups_owner() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = temp.child("backup");
        backup.child("da").child(ID).write_str("data")?;
        backup.child("Manifest.plist").write_str("list")?;
        let copy = temp.child("copy");
        copy.child("da").create_dir_all()?;
        for name in [format!("da/{ID}"), "Manifest.plist".to_owned()] {
            fs::hard_link(backup.child(&name).path(), copy.child(&name).path())?;
        }
        let unlinked = temp.child("unlinked");
        unlinked.child("Info.plist").write_str("info")?;
        let someone_else = geteuid().as_raw().wrapping_add(1);

        let copied = BackupDir::open(copy.path())?;
        assert_eq!(find(copy.path())?, Some("data".to_owned()));
        assert_eq!(
            read_all(copied.open_file("Manifest.plist")?)?,
            Some("list".to_owned())
        );
        assert_eq!(
            read_all(owned_by(unlinked.path(), someone_else)?.open_file("Info.plist")?)?,
            Some("info".to_owned())
        );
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
