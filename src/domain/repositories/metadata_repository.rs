use anyhow::Result;

use crate::domain::entities::MetadataListing;

/// Repository trait for `Metadata` operations
///
/// This trait defines the contract for loading backup metadata from various sources,
/// following the Repository pattern in Domain-Driven Design.
pub trait MetadataRepository {
    /// Lists all available backup metadata
    ///
    /// A backup whose metadata cannot be loaded is reported in
    /// [`MetadataListing::failures`] instead of failing the whole listing.
    ///
    /// # Returns
    /// * `Result<MetadataListing>` - The backups found, or an error
    ///
    /// # Errors
    /// Returns an error if there's an issue accessing the data source
    async fn find_all(&self) -> Result<MetadataListing>;
}
