use crate::domain::entities::{File, FileListing};
use crate::domain::queries::FileQuery;
use anyhow::Result;

/// `FileRepository` trait - Interface for file repository operations
#[allow(
    async_fn_in_trait,
    reason = "Using native async fn in trait for better ergonomics"
)]
pub trait FileRepository: Send + Sync {
    /// Searches the backup's file list
    ///
    /// A row that does not hold a valid file, as in a damaged or crafted
    /// backup, is returned among the failures, so the other rows can still be
    /// used.
    ///
    /// # Errors
    /// Returns an error if the file list cannot be searched at all
    async fn search(&self, query: FileQuery) -> Result<FileListing>;

    /// Returns the length that the backup records for `file`, in the
    /// metadata that its row of the file list holds, or `None` if it records
    /// none
    ///
    /// # Errors
    /// Returns an error if the metadata cannot be read, as in a damaged or
    /// crafted backup
    fn recorded_size(&self, file: &File) -> Result<Option<u64>>;
}
