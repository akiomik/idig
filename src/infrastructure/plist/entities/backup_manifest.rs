use crate::application::stored_files::BackupDir;
use crate::infrastructure::plist::bounded;
use anyhow::{Context as _, Result};
use serde::Deserialize;

/// Represents the parts of a backup's `Manifest.plist` that idig uses
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct BackupManifest {
    /// Whether the backup is encrypted, in which case `Manifest.db` and every
    /// backed-up file are encrypted too
    #[serde(rename = "IsEncrypted", default)]
    pub is_encrypted: bool,
}

impl BackupManifest {
    /// Loads `Manifest.plist` from `backup`, or returns `None` if the backup
    /// has none
    ///
    /// # Errors
    /// Returns an error if `Manifest.plist` is a symbolic link or not a
    /// regular file, or cannot be opened, read or parsed, or is larger than
    /// [`bounded::FILE_SIZE_LIMIT`]
    #[inline]
    pub fn load(backup: &BackupDir) -> Result<Option<Self>> {
        let Some(file) = backup.open_file("Manifest.plist")? else {
            return Ok(None);
        };
        let manifest = bounded::from_file(file).with_context(|| {
            format!(
                "Failed to read {}",
                backup.path().join("Manifest.plist").display()
            )
        })?;
        Ok(Some(manifest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::application::stored_files::tests::without_blocking;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;
    use pretty_assertions::assert_eq;
    use std::path::Path;
    #[cfg(unix)]
    use std::process::Command;

    /// Loads `Manifest.plist` from the backup in `dir`
    fn load(dir: &Path) -> Result<Option<BackupManifest>> {
        BackupManifest::load(&BackupDir::open(dir)?)
    }

    fn manifest_plist(body: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>{body}</dict></plist>"#
        )
    }

    #[test]
    fn test_load_encrypted() -> Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.plist")
            .write_str(&manifest_plist("<key>IsEncrypted</key><true/>"))?;

        let manifest = load(dir.path())?;

        assert_eq!(manifest.map(|m| m.is_encrypted), Some(true));
        Ok(())
    }

    #[test]
    fn test_load_unencrypted() -> Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.plist")
            .write_str(&manifest_plist("<key>IsEncrypted</key><false/>"))?;

        let manifest = load(dir.path())?;

        assert_eq!(manifest.map(|m| m.is_encrypted), Some(false));
        Ok(())
    }

    #[test]
    fn test_load_without_encryption_key() -> Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.plist")
            .write_str(&manifest_plist("<key>Version</key><string>10.0</string>"))?;

        let manifest = load(dir.path())?;

        assert_eq!(manifest.map(|m| m.is_encrypted), Some(false));
        Ok(())
    }

    #[test]
    fn test_load_missing_file() -> Result<()> {
        let dir = TempDir::new()?;

        assert_eq!(load(dir.path())?, None);
        Ok(())
    }

    #[test]
    fn test_load_reports_open_errors() -> Result<()> {
        let dir = TempDir::new()?;
        // The backup "directory" is a file, so opening Manifest.plist inside it
        // fails with an error other than NotFound.
        let not_a_directory = dir.child("backup");
        not_a_directory.write_str("not a directory")?;

        assert!(load(not_a_directory.path()).is_err());
        Ok(())
    }

    #[test]
    fn test_load_rejects_directory() -> Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.plist").create_dir_all()?;

        assert!(load(dir.path()).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_load_does_not_block_on_pipes() -> Result<()> {
        let dir = TempDir::new()?;
        let pipe = dir.path().join("Manifest.plist");
        assert!(Command::new("mkfifo").arg(&pipe).status()?.success());

        // Opening a pipe without a writer would block forever.
        let backup_dir = dir.path().to_path_buf();
        assert!(without_blocking(move || load(&backup_dir).is_err())?);
        Ok(())
    }

    /// A crafted backup could store a link to another of your files at
    /// `Manifest.plist`. It is refused, not read (#145).
    #[cfg(unix)]
    #[test]
    fn test_load_refuses_links() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new()?;
        dir.child("elsewhere.plist")
            .write_str(&manifest_plist("<key>IsEncrypted</key><true/>"))?;
        let backup = dir.child("backup");
        backup.create_dir_all()?;
        symlink(
            dir.path().join("elsewhere.plist"),
            backup.path().join("Manifest.plist"),
        )?;

        let message = load(backup.path())
            .err()
            .map_or_default(|error| format!("{error:#}"));
        assert!(message.contains("is a symbolic link"), "{message}");
        Ok(())
    }

    #[test]
    fn test_load_invalid_file() -> Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.plist").write_str("not a plist")?;

        assert!(load(dir.path()).is_err());
        Ok(())
    }

    /// A property list that expands far beyond its size is refused (#170)
    #[test]
    fn test_load_refuses_a_list_that_expands() -> Result<()> {
        use crate::infrastructure::plist::bounded::tests::{expanding, refuses_expansion};
        let dir = TempDir::new()?;
        dir.child("Manifest.plist").write_binary(&expanding(20)?)?;

        let error = load(dir.path()).err();

        assert!(error.as_ref().is_some_and(refuses_expansion), "{error:?}");
        Ok(())
    }
}
