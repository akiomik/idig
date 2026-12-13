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
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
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

    fn error_of(result: Result<Option<PathBuf>>) -> String {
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
