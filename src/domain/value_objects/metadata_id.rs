use std::fmt;

/// `MetadataId` - Value Object identifying a backup by the name of its folder
///
/// Finder names a backup folder after the device's UDID, and adds a date to
/// the name of an archived backup. Copies can have any name. The folder name
/// is kept as is, because it is what identifies the backup within the
/// backups root.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MetadataId(String);

impl MetadataId {
    /// Creates a new `MetadataId`
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The string is empty
    /// - The string is `.` or `..`
    /// - The string contains a path separator (`/`)
    #[inline]
    pub fn new(id: &str) -> anyhow::Result<Self> {
        if id.is_empty() {
            return Err(anyhow::anyhow!("MetadataId cannot be empty"));
        }

        if id == "." || id == ".." {
            return Err(anyhow::anyhow!("MetadataId must name a folder: {id}"));
        }

        if id.contains('/') {
            return Err(anyhow::anyhow!(
                "MetadataId must not contain a path separator: {id}"
            ));
        }

        Ok(Self(id.to_owned()))
    }

    /// Returns the string value of the `MetadataId`
    #[must_use]
    #[inline]
    pub fn value(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MetadataId {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<MetadataId> for String {
    #[inline]
    fn from(metadata_id: MetadataId) -> Self {
        metadata_id.0
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::*;

    #[test]
    fn test_metadata_id_creation() -> Result<()> {
        let metadata_id = MetadataId::new("00008110-000A1B2C3D4E801E")?;

        assert_eq!(metadata_id.value(), "00008110-000A1B2C3D4E801E");

        Ok(())
    }

    #[test]
    fn test_metadata_id_accepts_any_folder_name() -> Result<()> {
        for name in [
            "0123456789abcdef0123456789abcdef01234567",
            "00008110-000A1B2C3D4E801E-20260101-120000",
            "My backup copy",
        ] {
            assert_eq!(MetadataId::new(name)?.value(), name);
        }

        Ok(())
    }

    #[test]
    fn test_metadata_id_keeps_case() -> Result<()> {
        let metadata_id = MetadataId::new("A1B2c3d4")?;

        assert_eq!(metadata_id.value(), "A1B2c3d4");

        Ok(())
    }

    #[test]
    fn test_metadata_id_rejects_paths() {
        assert!(MetadataId::new(".").is_err());
        assert!(MetadataId::new("..").is_err());
        assert!(MetadataId::new("backups/a1b2").is_err());
    }

    #[test]
    fn test_metadata_id_empty() {
        let empty_id = "";

        assert!(MetadataId::new(empty_id).is_err());
    }
}
