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

use anyhow::{Context as _, Result, bail};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::domain::value_objects::FileId;

/// Returns the path of the data that the backup in `backup_dir` holds for
/// the file `id`, or `None` if it holds none
///
/// # Errors
/// Returns an error if the data, or the directory holding it, is a symbolic
/// link or not what Finder stores there, or if it cannot be checked, for
/// example because permission is denied
pub fn stored_file(backup_dir: &Path, id: &FileId) -> Result<Option<PathBuf>> {
    let id = id.to_string();
    let dir = backup_dir.join(id.get(..2).unwrap_or_default());
    if !is_real_dir(&dir)? {
        return Ok(None);
    }
    let path = dir.join(&id);
    let Some(file_metadata) = metadata(&path)? else {
        return Ok(None);
    };
    if !file_metadata.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    Ok(Some(path))
}

/// How `open_backup_file` opens a file: without following a link at it, and
/// without waiting for a writer to open a pipe
///
/// `O_NONBLOCK` stays set on the file that is returned. Reads of a regular
/// file ignore it on the file systems that macOS comes with, and clearing it
/// would need `fcntl`, which is unsafe to call.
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
/// # Errors
/// Returns an error if a symbolic link or something other than a regular
/// file is at `path`, or if it cannot be opened
#[expect(
    clippy::disallowed_methods,
    reason = "reading the backup moves onto `Root` in step 2 of #198"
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

/// Copies the data of the backup's file at `path`, which `stored_file`
/// returned, to a new file at `destination` that only you can read and write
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

/// Copies the data of the backup's file at `path`, which `stored_file`
/// returned, into `destination`, a new file that the caller created
///
/// Only the data is copied, as with [`copy_stored_file`].
///
/// # Errors
/// Returns an error if `path` is no longer a regular file, or copying fails
pub fn copy_stored_file_to(path: &Path, destination: &mut File) -> Result<()> {
    let mut source = reopen_stored_file(path)?;
    io::copy(&mut source, destination)
        .with_context(|| format!("Failed to copy {}", path.display()))?;
    Ok(())
}

/// Opens the backup's file at `path`, which `stored_file` returned, again
///
/// `stored_file` checked what is at `path`, but it may have been replaced
/// since.
///
/// # Errors
/// Returns an error if `path` is no longer a regular file, or cannot be
/// opened
fn reopen_stored_file(path: &Path) -> Result<File> {
    open_backup_file(path)?.with_context(|| format!("{} is no longer there", path.display()))
}

/// Returns whether something that is not a symbolic link is at `path`, to
/// look up files in
///
/// Reading a directory's attributes can be denied, for example by an
/// inherited access control list, while its files can still be read. Such a
/// directory is still read: `readlink` tells that it is not a link, which
/// macOS answers even when reading the attributes is denied. Its type is
/// then unknown, so `true` is returned for anything that is not a link; a
/// file or pipe fails the lookup of a file in it with "Not a directory",
/// before anything is opened. A link whose attributes are denied is still
/// refused, with the error that reading them gave. Some file systems, such
/// as SMB, also answer `EINVAL` for a link they cannot read, which a lookup
/// through it then fails on too; a check that does not rely on `EINVAL` is
/// #149.
///
/// # Errors
/// Returns an error if `path` is a symbolic link, or is known not to be a
/// directory, or cannot be checked
fn is_real_dir(path: &Path) -> Result<bool> {
    match metadata(path) {
        Ok(Some(metadata)) if metadata.is_dir() => Ok(true),
        Ok(Some(_)) => bail!("{} is not a directory", path.display()),
        Ok(None) => Ok(false),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|cause| cause.kind() == ErrorKind::PermissionDenied)
                && fs::read_link(path)
                    .is_err_and(|link_error| link_error.kind() == ErrorKind::InvalidInput) =>
        {
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

/// Reads the metadata of `path` itself, or `None` if nothing is there
///
/// # Errors
/// Returns an error if `path` is a symbolic link or cannot be checked
#[expect(
    clippy::disallowed_methods,
    reason = "reading the backup moves onto `Root` in step 2 of #198"
)]
fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => bail!(
            "{} is a symbolic link, which a backup made by Finder never holds",
            path.display()
        ),
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Failed to check {}", path.display())),
    }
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

    fn find(backup_dir: &Path) -> Result<Option<PathBuf>> {
        stored_file(backup_dir, &FileId::new(ID)?)
    }

    fn error_of<T>(result: Result<T>) -> String {
        result.err().map_or_default(|error| format!("{error:#}"))
    }

    #[test]
    fn test_finds_a_regular_file() -> Result<()> {
        let backup = TempDir::new()?;
        backup.child("da").child(ID).write_str("data")?;

        assert_eq!(
            find(backup.path())?,
            Some(backup.path().join("da").join(ID))
        );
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

        assert_eq!(find(link.path())?, Some(link.path().join("da").join(ID)));
        Ok(())
    }

    /// A directory that holds data may deny reading its attributes, for
    /// example through an inherited access control list, while its files can
    /// still be read. It is read as it was before links were checked for.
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
        let missing = stored_file(
            backup.path(),
            &FileId::new("da4b9237bacccdf19c0760cab7aec4a8359010b0")?,
        );
        let allowed = Command::new("chmod").arg("-N").arg(dir.path()).status()?;
        assert!(allowed.success());

        assert_eq!(found?, Some(dir.path().join(ID)));
        assert_eq!(missing?, None);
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
        // Whether it is a link cannot be told then, so it is refused with
        // the error that reading its attributes gave.
        assert!(denied_check.is_err());
        let message = error_of(result);
        assert!(message.contains("Permission denied"), "{message}");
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
