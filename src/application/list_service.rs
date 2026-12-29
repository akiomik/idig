use crate::domain::entities::MetadataListing;
use crate::domain::repositories::MetadataRepository;
use anyhow::Result;
use std::sync::Arc;

/// Application service for listing backup metadata
///
/// This service handles the discovery and loading of backup metadata.
/// It delegates the actual metadata loading to the repository implementation.
#[derive(Debug)]
pub struct ListService<R: MetadataRepository> {
    repository: Arc<R>,
}

impl<R: MetadataRepository> ListService<R> {
    /// Creates a new `ListService` with the given repository
    #[inline]
    pub const fn new(repository: Arc<R>) -> Self {
        Self { repository }
    }

    /// Lists all available backups using the repository
    ///
    /// # Returns
    /// * `Result<MetadataListing>` - The backups found, including those whose
    ///   metadata could not be loaded, or an error
    ///
    /// # Errors
    /// Returns an error if the repository cannot access the data source
    #[inline]
    pub async fn list_backups(&self) -> Result<MetadataListing>
    where
        R: Send + Sync,
    {
        self.repository.find_all().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entities::Metadata;
    use crate::domain::value_objects::MetadataId;
    use anyhow::Result;
    use chrono::{DateTime, Utc};

    /// Mock implementation of `MetadataRepository` for unit testing
    #[derive(Debug, Clone)]
    struct MockMetadataRepository {
        /// List of all metadata for `find_all`
        all_metadata: Vec<Metadata>,
        /// Whether to simulate errors
        should_error: bool,
        /// Error message to return
        error_message: String,
    }

    impl MockMetadataRepository {
        /// Creates a new mock repository
        fn new() -> Self {
            Self {
                all_metadata: Vec::new(),
                should_error: false,
                error_message: String::new(),
            }
        }

        /// Sets the list of all metadata
        fn with_all_metadata(mut self, metadata_list: Vec<Metadata>) -> Self {
            self.all_metadata = metadata_list;
            self
        }

        /// Makes the repository return errors
        fn with_error(mut self, error_message: &str) -> Self {
            self.should_error = true;
            self.error_message = error_message.to_owned();
            self
        }
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "a test double answers at once, as the trait allows"
    )]
    impl MetadataRepository for MockMetadataRepository {
        async fn find_all(&self) -> Result<MetadataListing> {
            if self.should_error {
                return Err(anyhow::anyhow!("{}", self.error_message));
            }

            Ok(MetadataListing {
                backups: self.all_metadata.clone(),
                failures: Vec::new(),
            })
        }
    }

    /// Helper function to create test metadata
    fn create_test_metadata(id: &str, device_name: &str, product_name: &str) -> Result<Metadata> {
        let metadata_id = MetadataId::new(id)?;
        let last_backup_date =
            DateTime::parse_from_rfc3339("2024-01-15T10:30:00Z")?.with_timezone(&Utc);

        Ok(Metadata::new(
            metadata_id,
            id.to_owned(),
            device_name.to_owned(),
            product_name.to_owned(),
            last_backup_date,
        ))
    }

    // Pure unit tests (no file system dependencies)

    #[tokio::test]
    async fn test_list_backups_success() -> Result<()> {
        // Create test metadata
        let metadata1 = create_test_metadata("a1b2c3d4e5f67890123456789", "iPhone 15", "iPhone")?;
        let metadata2 = create_test_metadata("b2c3d4e5f6789012345678901", "iPad Pro", "iPad")?;
        let metadata3 = create_test_metadata("c3d4e5f6789012345678901ab", "iPhone 14", "iPhone")?;

        let all_metadata = vec![metadata1.clone(), metadata2.clone(), metadata3.clone()];

        // Set up mock repository
        let mock_repo = MockMetadataRepository::new().with_all_metadata(all_metadata);

        let service = ListService::new(Arc::new(mock_repo));

        // Test the service
        let results = service.list_backups().await?;

        // Verify results
        assert_eq!(results.backups.len(), 3);

        // Check that all expected metadata is present
        let device_names: Vec<&str> = results.backups.iter().map(Metadata::device_name).collect();
        assert!(device_names.contains(&"iPhone 15"));
        assert!(device_names.contains(&"iPad Pro"));
        assert!(device_names.contains(&"iPhone 14"));

        Ok(())
    }

    #[tokio::test]
    async fn test_list_backups_empty() -> Result<()> {
        // Set up mock repository with no metadata
        let mock_repo = MockMetadataRepository::new().with_all_metadata(vec![]);

        let service = ListService::new(Arc::new(mock_repo));

        // Test the service
        let results = service.list_backups().await?;

        // Verify results
        assert!(results.backups.is_empty(), "{:?}", results.backups);

        Ok(())
    }

    #[tokio::test]
    async fn test_list_backups_error() -> Result<()> {
        // Set up mock repository to return error
        let mock_repo = MockMetadataRepository::new().with_error("Database connection failed");

        let service = ListService::new(Arc::new(mock_repo));

        // Test the service
        let result = service.list_backups().await;

        // Verify error
        assert!(result.is_err());
        if let Err(error) = result {
            assert!(error.to_string().contains("Database connection failed"));
        }

        Ok(())
    }
}
