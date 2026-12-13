use crate::application::stored_files::open_backup_file;
use crate::infrastructure::plist::bounded;
use anyhow::{Context as _, Result};
use serde::Deserialize;
use std::io::BufReader;
use std::path::Path;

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
    /// Loads `Manifest.plist` from `backup_dir`, or returns `None` if the
    /// backup has none
    ///
    /// # Errors
    /// Returns an error if `Manifest.plist` is a symbolic link or not a
    /// regular file, or cannot be opened, read or parsed
    #[inline]
    pub fn load(backup_dir: &Path) -> Result<Option<Self>> {
        let path = backup_dir.join("Manifest.plist");
        let Some(file) = open_backup_file(&path)? else {
            return Ok(None);
        };
        let manifest = bounded::from_reader(BufReader::new(file))
            .with_context(|| format!("Failed to read {}", path.display()))?;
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
    #[cfg(unix)]
    use std::process::Command;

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

        let manifest = BackupManifest::load(dir.path())?;

        assert_eq!(manifest.map(|m| m.is_encrypted), Some(true));
        Ok(())
    }

    #[test]
    fn test_load_unencrypted() -> Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.plist")
            .write_str(&manifest_plist("<key>IsEncrypted</key><false/>"))?;

        let manifest = BackupManifest::load(dir.path())?;

        assert_eq!(manifest.map(|m| m.is_encrypted), Some(false));
        Ok(())
    }

    #[test]
    fn test_load_without_encryption_key() -> Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.plist")
            .write_str(&manifest_plist("<key>Version</key><string>10.0</string>"))?;

        let manifest = BackupManifest::load(dir.path())?;

        assert_eq!(manifest.map(|m| m.is_encrypted), Some(false));
        Ok(())
    }

    #[test]
    fn test_load_missing_file() -> Result<()> {
        let dir = TempDir::new()?;

        assert_eq!(BackupManifest::load(dir.path())?, None);
        Ok(())
    }

    #[test]
    fn test_load_reports_open_errors() -> Result<()> {
        let dir = TempDir::new()?;
        // The backup "directory" is a file, so opening Manifest.plist inside it
        // fails with an error other than NotFound.
        let not_a_directory = dir.child("backup");
        not_a_directory.write_str("not a directory")?;

        assert!(BackupManifest::load(not_a_directory.path()).is_err());
        Ok(())
    }

    #[test]
    fn test_load_rejects_directory() -> Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.plist").create_dir_all()?;

        assert!(BackupManifest::load(dir.path()).is_err());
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
        assert!(without_blocking(
            move || BackupManifest::load(&backup_dir).is_err()
        )?);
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

        let message = BackupManifest::load(backup.path())
            .err()
            .map(|error| format!("{error:#}"))
            .unwrap_or_default();
        assert!(message.contains("is a symbolic link"), "{message}");
        Ok(())
    }

    #[test]
    fn test_load_invalid_file() -> Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.plist").write_str("not a plist")?;

        assert!(BackupManifest::load(dir.path()).is_err());
        Ok(())
    }

    /// A property list that expands far beyond its size is refused (#170)
    #[test]
    fn test_load_refuses_a_list_that_expands() -> Result<()> {
        use crate::infrastructure::plist::bounded::tests::{expanding, refuses_expansion};
        let dir = TempDir::new()?;
        dir.child("Manifest.plist").write_binary(&expanding(20)?)?;

        let error = BackupManifest::load(dir.path()).err();

        assert!(error.as_ref().is_some_and(refuses_expansion), "{error:?}");
        Ok(())
    }
}
