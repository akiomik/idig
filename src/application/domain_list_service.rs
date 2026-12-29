//! Domain list service for listing the domains of a backup

use crate::{DomainListing, FileRepository};
use anyhow::Result;

/// Service for listing the domains of a backup
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct DomainListService;

impl DomainListService {
    /// Creates a new domain list service instance
    #[must_use]
    #[inline]
    pub const fn new() -> Self {
        Self
    }

    /// Lists the domains of the files in `file_repo`, with how many files
    /// each has
    ///
    /// # Errors
    ///
    /// Returns an error if the file list cannot be read
    #[allow(
        clippy::future_not_send,
        reason = "Repository trait doesn't guarantee Send futures"
    )]
    #[inline]
    pub async fn list_domains<R: FileRepository>(&self, file_repo: &R) -> Result<DomainListing> {
        file_repo.domains().await
    }
}
