use std::path::PathBuf;

use crate::domain::entities::Metadata;

/// Backups found in a backups root
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MetadataListing {
    /// Backups whose metadata was loaded
    pub backups: Vec<Metadata>,
    /// Backups whose metadata could not be loaded
    pub failures: Vec<MetadataLoadFailure>,
}

/// A backup whose metadata could not be loaded
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MetadataLoadFailure {
    /// The backup's folder
    pub path: PathBuf,
    /// Why its metadata could not be loaded
    pub error: String,
}

impl MetadataLoadFailure {
    /// Creates a new `MetadataLoadFailure`
    #[must_use]
    #[inline]
    pub const fn new(path: PathBuf, error: String) -> Self {
        Self { path, error }
    }
}
