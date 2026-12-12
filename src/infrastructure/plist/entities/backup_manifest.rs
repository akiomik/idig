use anyhow::{Context as _, Result};
use serde::Deserialize;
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
    /// Returns an error if `Manifest.plist` exists but cannot be read or parsed
    #[inline]
    pub fn load(backup_dir: &Path) -> Result<Option<Self>> {
        let path = backup_dir.join("Manifest.plist");
        if !path.exists() {
            return Ok(None);
        }
        let manifest = plist::from_file(&path)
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
    fn test_load_invalid_file() -> Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.plist").write_str("not a plist")?;

        assert!(BackupManifest::load(dir.path()).is_err());
        Ok(())
    }
}
