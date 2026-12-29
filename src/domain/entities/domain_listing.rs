use crate::domain::entities::FileLoadFailure;
use crate::domain::value_objects::Domain;

/// Domains found in a backup's file list
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DomainListing {
    /// The domains of the files that were read, sorted byte by byte
    pub domains: Vec<DomainSummary>,
    /// Rows of the file list that do not hold a valid file
    pub failures: Vec<FileLoadFailure>,
}

impl DomainListing {
    /// Creates a new `DomainListing`
    #[must_use]
    #[inline]
    pub const fn new(domains: Vec<DomainSummary>, failures: Vec<FileLoadFailure>) -> Self {
        Self { domains, failures }
    }
}

/// A domain of a backup, and how much of the file list is in it
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DomainSummary {
    /// The domain
    pub domain: Domain,
    /// How many files a search for exactly this domain finds, directories
    /// and links included
    pub file_count: u64,
}

impl DomainSummary {
    /// Creates a new `DomainSummary`
    #[must_use]
    #[inline]
    pub const fn new(domain: Domain, file_count: u64) -> Self {
        Self { domain, file_count }
    }
}
