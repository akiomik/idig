//! Search service for handling file search operations

use crate::{FileListing, FileQuery, FileRepository};
use anyhow::Result;

/// Service for handling file search operations
#[non_exhaustive]
pub struct SearchService;

/// Search parameters for file queries
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SearchParams {
    pub domain_exact: Option<String>,
    pub domain_contains: Option<String>,
    pub path_exact: Option<String>,
    pub path_contains: Option<String>,
    pub use_or: bool,
}

impl SearchParams {
    /// Create new search parameters
    #[must_use]
    #[inline]
    pub const fn new(
        domain_exact: Option<String>,
        domain_contains: Option<String>,
        path_exact: Option<String>,
        path_contains: Option<String>,
        use_or: bool,
    ) -> Self {
        Self {
            domain_exact,
            domain_contains,
            path_exact,
            path_contains,
            use_or,
        }
    }

    /// Build a `FileQuery` from search parameters
    ///
    /// # Errors
    ///
    /// Returns an error if no search conditions are provided
    #[inline]
    pub fn build_query(self) -> Result<FileQuery, anyhow::Error> {
        use crate::domain::queries::{BasicQuery, FileQuery};

        let mut conditions = Vec::new();

        if let Some(domain) = self.domain_exact {
            conditions.push(BasicQuery::DomainExact(domain));
        }

        if let Some(domain) = self.domain_contains {
            conditions.push(BasicQuery::DomainContains(domain));
        }

        if let Some(path) = self.path_exact {
            conditions.push(BasicQuery::PathExact(path));
        }

        if let Some(path) = self.path_contains {
            conditions.push(BasicQuery::PathContains(path));
        }

        if conditions.is_empty() {
            return Err(anyhow::anyhow!(
                "At least one search condition must be specified"
            ));
        }

        // Build query based on logic type
        let query = if conditions.len() == 1 {
            // Single condition - use Basic query
            // We know conditions has exactly one element at this point
            if let Some(condition) = conditions.into_iter().next() {
                FileQuery::Basic(condition)
            } else {
                return Err(anyhow::anyhow!(
                    "Internal error: expected exactly one condition"
                ));
            }
        } else if self.use_or {
            // Multiple conditions with OR logic
            FileQuery::any_of(conditions)
        } else {
            // Multiple conditions with AND logic (default)
            FileQuery::all_of(conditions)
        };

        Ok(query)
    }
}

impl SearchService {
    /// Create a new search service instance
    #[must_use]
    #[inline]
    pub const fn new() -> Self {
        Self
    }

    /// Execute a search with the given parameters
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - No search conditions are provided
    /// - The repository operation fails
    #[allow(
        clippy::future_not_send,
        reason = "Repository trait doesn't guarantee Send futures"
    )]
    #[inline]
    pub async fn search<R: FileRepository>(
        &self,
        file_repo: &R,
        params: SearchParams,
    ) -> Result<FileListing> {
        let query = params.build_query()?;
        file_repo.search(query).await
    }
}

impl Default for SearchService {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BasicQuery, FileQuery};

    /// Parameters with every condition set.
    fn every_option(use_or: bool) -> SearchParams {
        SearchParams::new(
            Some("AppDomain-com.example".to_owned()),
            Some("example".to_owned()),
            Some("Documents/notes.txt".to_owned()),
            Some("notes".to_owned()),
            use_or,
        )
    }

    /// The conditions that [`every_option`] asks for.
    fn every_condition() -> Vec<BasicQuery> {
        vec![
            BasicQuery::DomainExact("AppDomain-com.example".to_owned()),
            BasicQuery::DomainContains("example".to_owned()),
            BasicQuery::PathExact("Documents/notes.txt".to_owned()),
            BasicQuery::PathContains("notes".to_owned()),
        ]
    }

    #[test]
    fn test_build_query_single_condition() {
        let params = SearchParams::new(Some("com.apple.test".to_owned()), None, None, None, false);

        let result = params.build_query();
        assert!(result.is_ok());

        if let Ok(FileQuery::Basic(BasicQuery::DomainExact(domain))) = result {
            assert_eq!(domain, "com.apple.test");
        } else {
            panic!("Expected Basic query with DomainExact");
        }
    }

    #[test]
    fn test_build_query_multiple_conditions_and() -> Result<()> {
        assert_eq!(
            every_option(false).build_query()?,
            FileQuery::all_of(every_condition())
        );
        Ok(())
    }

    #[test]
    fn test_build_query_no_conditions() {
        let params = SearchParams::new(None, None, None, None, false);

        let result = params.build_query();

        assert!(result.is_err());
        if let Some(err) = result.err() {
            assert!(err.to_string().contains("At least one search condition"));
        }
    }

    #[test]
    fn test_build_query_multiple_conditions_or() -> Result<()> {
        assert_eq!(
            every_option(true).build_query()?,
            FileQuery::any_of(every_condition())
        );
        Ok(())
    }
}
