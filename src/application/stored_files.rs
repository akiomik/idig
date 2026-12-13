//! Finding a file's data in a backup without following links in it
//!
//! A backup stores the data of each file at `XX/fileID`, where `XX` is the
//! first two characters of the file ID. Finder stores a regular file there,
//! in a real directory. A crafted backup could store a symbolic link to
//! another of your files instead, or make `XX` a link, to have that file
//! copied into the output (#136). Both are refused. The backup directory
//! itself may be a link, for example to an external drive. Links at the
//! backup's own files, such as `Manifest.db`, are not checked here (#145).

use anyhow::{Context as _, Result, bail};
use rustix::fs::{AtFlags, CWD, CloneFlags, Mode, chmodat, fclonefileat};
use rustix::io::Errno;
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

/// The permission bits of a copy of a backup's file: readable and writable
/// only by you, as for a file decrypted from an encrypted backup
const COPY_MODE: Mode = Mode::RUSR.union(Mode::WUSR);

/// Copies the backup's file at `path`, which `stored_file` returned, to a new
/// file at `destination` that only you can read and write
///
/// A crafted backup could store a file that anyone may write, and
/// `fs::copy` would keep its permission bits, access control list, extended
/// attributes and flags (#146). On the same APFS volume, the file is cloned,
/// which shares its data with the backup's until either changes, and its
/// permission bits are then set. A clone keeps the extended attributes and
/// the flags (#139), but no access control list. Elsewhere, such as on
/// another volume or on exFAT, only the data is copied.
///
/// # Errors
/// Returns an error if something is at `destination`, or copying fails
pub fn copy_stored_file(path: &Path, destination: &Path) -> Result<()> {
    let source = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    // Without `NOOWNERCOPY`, a clone made with sudo would keep the owner of
    // the backup's file, who could then write it.
    match fclonefileat(&source, CWD, destination, CloneFlags::NOOWNERCOPY) {
        // Set by path: an access control list that the clone inherits may
        // deny opening it.
        Ok(()) => chmodat(CWD, destination, COPY_MODE, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to set the permissions of {}", destination.display())),
        Err(error) if copies_instead_of_cloning(error) => copy_data(source, destination),
        Err(error) => Err(io::Error::from(error)).with_context(|| {
            format!(
                "Failed to copy {} to {}",
                path.display(),
                destination.display()
            )
        }),
    }
}

/// Returns whether `fclonefileat` failed with `error` only because it cannot
/// clone there, such as on another volume or a file system other than APFS,
/// so that the data is to be copied instead
fn copies_instead_of_cloning(error: Errno) -> bool {
    error == Errno::NOTSUP || error == Errno::XDEV
}

/// Copies the data of `source`, and nothing else, to a new file at
/// `destination` that only you can read and write
fn copy_data(mut source: File, destination: &Path) -> Result<()> {
    let mut copy = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(COPY_MODE.bits().into())
        .open(destination)
        .with_context(|| format!("Failed to create {}", destination.display()))?;
    io::copy(&mut source, &mut copy)
        .with_context(|| format!("Failed to copy data to {}", destination.display()))?;
    Ok(())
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
mod tests {
    use super::*;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;
    use std::os::unix::fs::symlink;

    const ID: &str = "da39a3ee5e6b4b0d3255bfef95601890afd80709";

    fn find(backup_dir: &Path) -> Result<Option<PathBuf>> {
        stored_file(backup_dir, &FileId::new(ID)?)
    }

    fn error_of<T>(result: Result<T>) -> String {
        result
            .err()
            .map(|error| format!("{error:#}"))
            .unwrap_or_default()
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

    /// Whether the file at `path` has the extended attribute `name`
    fn has_attribute(path: &Path, name: &str) -> Result<bool> {
        use std::process::Command;
        let output = Command::new("xattr").arg("-l").arg(path).output()?;
        anyhow::ensure!(output.status.success(), "xattr failed");
        Ok(String::from_utf8_lossy(&output.stdout).contains(name))
    }

    /// Gives the file at `path` permission bits that let anyone write it,
    /// and an extended attribute, as a crafted backup could
    fn make_writable_by_anyone(path: &Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        use std::process::Command;
        fs::set_permissions(path, fs::Permissions::from_mode(0o777))?;
        let status = Command::new("xattr")
            .args(["-w", "com.example.crafted", "value"])
            .arg(path)
            .status()?;
        anyhow::ensure!(status.success(), "xattr failed");
        Ok(())
    }

    fn mode_of(path: &Path) -> Result<u32> {
        use std::os::unix::fs::PermissionsExt as _;
        Ok(fs::metadata(path)?.permissions().mode() & 0o7777)
    }

    /// A copy is readable and writable only by you, whatever the backup's
    /// file allowed (#146). On APFS, these test files are cloned.
    #[test]
    fn test_copies_a_stored_file_privately() -> Result<()> {
        let temp = TempDir::new()?;
        let stored = temp.child("stored");
        stored.write_str("data")?;
        make_writable_by_anyone(stored.path())?;
        let copy = temp.path().join("copy");

        copy_stored_file(stored.path(), &copy)?;

        assert_eq!(fs::read_to_string(&copy)?, "data");
        assert_eq!(mode_of(&copy)?, 0o600);
        Ok(())
    }

    /// Where the file cannot be cloned, as on another volume or on exFAT,
    /// only its data is copied: not its permission bits, nor its extended
    /// attributes
    #[test]
    fn test_copies_only_the_data_where_it_cannot_clone() -> Result<()> {
        let temp = TempDir::new()?;
        let stored = temp.child("stored");
        stored.write_str("data")?;
        make_writable_by_anyone(stored.path())?;
        let copy = temp.path().join("copy");

        copy_data(File::open(stored.path())?, &copy)?;

        assert_eq!(fs::read_to_string(&copy)?, "data");
        assert_eq!(mode_of(&copy)?, 0o600);
        assert!(has_attribute(stored.path(), "com.example.crafted")?);
        assert!(!has_attribute(&copy, "com.example.crafted")?);
        Ok(())
    }

    /// Cloning that is not possible here falls back to copying the data, and
    /// any other failure is reported
    #[test]
    fn test_copies_instead_of_cloning_only_where_it_cannot_clone() {
        use rustix::io::Errno;
        assert!(copies_instead_of_cloning(Errno::NOTSUP));
        assert!(copies_instead_of_cloning(Errno::XDEV));
        assert!(!copies_instead_of_cloning(Errno::EXIST));
        assert!(!copies_instead_of_cloning(Errno::ACCESS));
    }

    /// Nothing at the destination is replaced, whichever way the file is
    /// copied. A clone that fails for such a reason is reported as it is,
    /// rather than tried again as a copy of the data.
    #[test]
    fn test_copies_never_replace_anything() -> Result<()> {
        let temp = TempDir::new()?;
        let stored = temp.child("stored");
        stored.write_str("data")?;
        let earlier = temp.child("earlier");
        earlier.write_str("earlier")?;

        let cloned = error_of(copy_stored_file(stored.path(), earlier.path()));
        let copied = error_of(copy_data(File::open(stored.path())?, earlier.path()));

        assert!(cloned.starts_with("Failed to copy"), "{cloned}");
        assert!(copied.starts_with("Failed to create"), "{copied}");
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
