use anyhow::{Context as _, Result};
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{BufReader, ErrorKind};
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
    /// Returns an error if `Manifest.plist` cannot be opened for a reason other
    /// than not existing, is not a regular file, or cannot be read or parsed.
    /// Non-regular files are not opened, because opening a pipe can block.
    #[inline]
    pub fn load(backup_dir: &Path) -> Result<Option<Self>> {
        let path = backup_dir.join("Manifest.plist");
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to open {}", path.display()));
            }
        };
        if !metadata.is_file() {
            return Err(anyhow::anyhow!("{} is not a regular file", path.display()));
        }
        let file =
            File::open(&path).with_context(|| format!("Failed to open {}", path.display()))?;
        let manifest = plist::from_reader(BufReader::new(file))
            .with_context(|| format!("Failed to read {}", path.display()))?;
        Ok(Some(manifest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn test_load_does_not_open_pipes() -> Result<()> {
        let dir = TempDir::new()?;
        let pipe = dir.path().join("Manifest.plist");
        assert!(Command::new("mkfifo").arg(&pipe).status()?.success());

        // Opening a pipe without a writer would block forever.
        assert!(BackupManifest::load(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn test_load_invalid_file() -> Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.plist").write_str("not a plist")?;

        assert!(BackupManifest::load(dir.path()).is_err());
        Ok(())
    }
}
