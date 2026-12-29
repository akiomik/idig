/// File query for searching files based on various criteria
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileQuery {
    /// Files that match at least one of the conditions
    AnyOf(Vec<BasicQuery>),
    /// Files that match every condition
    AllOf(Vec<BasicQuery>),
}

/// Basic query conditions for file search
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BasicQuery {
    DomainExact(String),
    DomainContains(String),
    PathExact(String),
    PathContains(String),
}
