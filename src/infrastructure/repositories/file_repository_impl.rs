use anyhow::{Result, bail};
use futures_util::StreamExt as _;
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, DbBackend, EntityTrait as _, FromQueryResult as _,
    QueryFilter as _, QueryOrder as _, QueryResult, QueryTrait as _, Statement, StreamTrait as _,
};
use std::pin::pin;

use crate::domain::entities::{FileListing, FileLoadFailure};
use crate::domain::queries::{BasicQuery, CompositeQuery, FileQuery};
use crate::domain::repositories::FileRepository;
use crate::infrastructure::database::{
    DatabaseConnection,
    entities::files::{Column, Entity, Model},
};

/// Implementation of `FileRepository` using `SeaORM`
pub struct FileRepositoryImpl {
    /// Database connection
    db: DatabaseConnection,
}

impl FileRepositoryImpl {
    /// Creates a new `FileRepositoryImpl`
    #[must_use]
    #[inline]
    pub const fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Fails if reading `Files` might never end
    ///
    /// A crafted backup can make `Files` a view over a recursive query that
    /// never ends, so that a search runs until it is stopped (#157). A virtual
    /// table, or a column computed each time it is read, can take as long.
    /// Reading the values that a table stores ends, as the file holds only so
    /// many. A missing `Files` is left for the search to report.
    async fn ensure_files_ends(connection: &impl ConnectionTrait) -> Result<()> {
        let kind = connection
            .query_one(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT type FROM pragma_table_list \
                 WHERE schema = 'main' AND name = 'Files' COLLATE NOCASE",
            ))
            .await?;
        let Some(kind) = kind else {
            return Ok(());
        };
        let kind: String = kind.try_get("", "type")?;
        if kind != "table" {
            bail!(
                "Files in Manifest.db is a {kind} rather than an ordinary table, so reading it \
                 might never end"
            );
        }
        let computed = connection
            .query_one(Statement::from_string(
                DbBackend::Sqlite,
                // 2 marks a generated column that is not stored.
                "SELECT name FROM pragma_table_xinfo('Files', 'main') WHERE hidden = 2",
            ))
            .await?;
        if let Some(column) = computed {
            let name: String = column.try_get("", "name")?;
            bail!(
                "Files in Manifest.db computes its column {name} each time it is read, so \
                 reading it might never end"
            );
        }
        Ok(())
    }

    fn apply_basic_query(
        query: sea_orm::Select<Entity>,
        basic_query: BasicQuery,
    ) -> sea_orm::Select<Entity> {
        match basic_query {
            BasicQuery::DomainExact(domain) => query.filter(Column::Domain.eq(domain)),
            BasicQuery::DomainContains(domain) => query.filter(Column::Domain.contains(&domain)),
            BasicQuery::PathExact(path) => query.filter(Column::RelativePath.eq(path)),
            BasicQuery::PathContains(path) => query.filter(Column::RelativePath.contains(&path)),
        }
    }

    fn apply_composite_query(
        query: sea_orm::Select<Entity>,
        composite_query: CompositeQuery,
    ) -> sea_orm::Select<Entity> {
        match composite_query {
            CompositeQuery::AnyOf(basic_queries) => {
                if basic_queries.is_empty() {
                    return query;
                }

                let mut condition = None;
                for basic_query in basic_queries {
                    let basic_condition = match basic_query {
                        BasicQuery::DomainExact(domain) => Column::Domain.eq(domain),
                        BasicQuery::DomainContains(domain) => Column::Domain.contains(&domain),
                        BasicQuery::PathExact(path) => Column::RelativePath.eq(path),
                        BasicQuery::PathContains(path) => Column::RelativePath.contains(&path),
                    };

                    condition = match condition {
                        None => Some(basic_condition),
                        Some(existing) => Some(existing.or(basic_condition)),
                    };
                }

                if let Some(final_condition) = condition {
                    query.filter(final_condition)
                } else {
                    query
                }
            }
            CompositeQuery::AllOf(basic_queries) => {
                if basic_queries.is_empty() {
                    return query;
                }

                let mut result_query = query;
                for basic_query in basic_queries {
                    let basic_condition = match basic_query {
                        BasicQuery::DomainExact(domain) => Column::Domain.eq(domain),
                        BasicQuery::DomainContains(domain) => Column::Domain.contains(&domain),
                        BasicQuery::PathExact(path) => Column::RelativePath.eq(path),
                        BasicQuery::PathContains(path) => Column::RelativePath.contains(&path),
                    };
                    result_query = result_query.filter(basic_condition);
                }
                result_query
            }
        }
    }
}

impl FileRepository for FileRepositoryImpl {
    #[inline]
    async fn search(&self, query: FileQuery) -> Result<FileListing> {
        let connection = self.db.get_connection();
        Self::ensure_files_ends(connection).await?;
        let mut db_query = Entity::find();

        // Apply query conditions
        db_query = match query {
            FileQuery::Basic(basic_query) => Self::apply_basic_query(db_query, basic_query),
            FileQuery::Composite(composite_query) => {
                Self::apply_composite_query(db_query, composite_query)
            }
        };

        // Add sorting by domain and relative path
        db_query = db_query
            .order_by_asc(Column::Domain)
            .order_by_asc(Column::RelativePath);

        // Each row is decoded and converted on its own, so that one that a
        // damaged or crafted backup holds does not hide the others (#122). An
        // error from the query itself, such as a missing table or a damaged
        // page, still fails the search: the rows after it would be missing.
        let statement = db_query.build(connection.get_database_backend());
        let mut rows = pin!(connection.stream(statement).await?);
        let mut listing = FileListing::default();
        while let Some(row) = rows.next().await {
            let row = row?;
            match Model::from_query_result(&row, "") {
                Ok(model) => {
                    let (file_id, relative_path) =
                        (model.file_id.clone(), model.relative_path.clone());
                    match model.to_domain() {
                        Ok(file) => listing.files.push(file),
                        Err(error) => listing.failures.push(FileLoadFailure::new(
                            Some(file_id),
                            Some(relative_path),
                            format!("{error:#}"),
                        )),
                    }
                }
                // For example a NULL or a number where text should be
                Err(error) => listing.failures.push(FileLoadFailure::new(
                    text(&row, "fileID"),
                    text(&row, "relativePath"),
                    error.to_string(),
                )),
            }
        }

        Ok(listing)
    }
}

/// Returns the text in `column` of `row`, if it holds text
fn text(row: &QueryResult, column: &str) -> Option<String> {
    row.try_get::<Option<String>>("", column).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::queries::BasicQuery;
    use crate::infrastructure::database::entities::files::ActiveModel;
    use anyhow::Context as _;
    use sea_orm::{ActiveModelTrait as _, Database, Set};

    async fn setup_test_db() -> Result<DatabaseConnection> {
        // Use in-memory SQLite database for testing
        let db = Database::connect("sqlite::memory:").await?;

        // Create table
        let schema = sea_orm::Schema::new(sea_orm::DatabaseBackend::Sqlite);
        let stmt = schema.create_table_from_entity(Entity);
        db.execute(db.get_database_backend().build(&stmt)).await?;

        Ok(DatabaseConnection::new_from_connection(db))
    }

    async fn insert_test_data(db: &DatabaseConnection) -> Result<()> {
        // Insert test data (using valid 40-character SHA1 hashes)
        let test_files = vec![
            ActiveModel {
                file_id: Set("356a192b7913b04c54574d18c28d46e6395428ab".to_owned()),
                domain: Set("com.apple.news".to_owned()),
                relative_path: Set("Documents/news.txt".to_owned()),
                flags: Set(1),
                file: Set(b"news content".to_vec()),
            },
            ActiveModel {
                file_id: Set("da4b9237bacccdf19c0760cab7aec4a8359010b0".to_owned()),
                domain: Set("com.apple.photos".to_owned()),
                relative_path: Set("Pictures/photo.jpg".to_owned()),
                flags: Set(2),
                file: Set(b"photo content".to_vec()),
            },
            ActiveModel {
                file_id: Set("77de68daecd823babbb58edb1c8e14d7106e83bb".to_owned()),
                domain: Set("com.example.app".to_owned()),
                relative_path: Set("Documents/example.txt".to_owned()),
                flags: Set(3),
                file: Set(b"example content".to_vec()),
            },
        ];

        for file in test_files {
            file.insert(db.get_connection()).await?;
        }

        Ok(())
    }

    /// A row that holds no valid file, as in a damaged or crafted backup,
    /// is returned among the failures, and the other rows are still read
    /// (#122)
    #[tokio::test]
    async fn test_search_reports_rows_that_hold_no_valid_file() -> Result<()> {
        let db = Database::connect("sqlite::memory:").await?;
        // The table as Manifest.db defines it, which allows NULL
        db.execute_unprepared(
            "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, \
             flags INTEGER, file BLOB);
             INSERT INTO Files VALUES
             ('356a192b7913b04c54574d18c28d46e6395428ab', 'HomeDomain', 'Documents/keep.txt', 1, x''),
             ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'HomeDomain', '/notes.txt', 1, x''),
             ('not a file ID', 'HomeDomain', 'Documents/bad-id.txt', 1, x''),
             ('77de68daecd823babbb58edb1c8e14d7106e83bb', 'HomeDomain', NULL, 1, x''),
             ('1b6453892473a467d07372d45eb05abc2031647a', 'HomeDomain', 'Documents/later.txt', 1, x'');",
        )
        .await?;
        let repo = FileRepositoryImpl::new(DatabaseConnection::new_from_connection(db));

        let listing = repo.search(FileQuery::domain_exact("HomeDomain")).await?;

        let paths: Vec<&str> = listing
            .files
            .iter()
            .map(|file| file.relative_path().value())
            .collect();
        assert_eq!(paths, ["Documents/keep.txt", "Documents/later.txt"]);
        // Sorted by path, where NULL comes first
        let failures: Vec<(Option<&str>, Option<&str>)> = listing
            .failures
            .iter()
            .map(|failure| (failure.file_id.as_deref(), failure.relative_path.as_deref()))
            .collect();
        assert_eq!(
            failures,
            [
                (Some("77de68daecd823babbb58edb1c8e14d7106e83bb"), None),
                (
                    Some("da4b9237bacccdf19c0760cab7aec4a8359010b0"),
                    Some("/notes.txt")
                ),
                (Some("not a file ID"), Some("Documents/bad-id.txt")),
            ]
        );
        let errors: Vec<&str> = listing
            .failures
            .iter()
            .map(|failure| failure.error.as_str())
            .collect();
        assert!(errors[0].contains("relativePath"), "{errors:?}");
        assert!(errors[1].contains("Invalid RelativePath"), "{errors:?}");
        assert!(errors[2].contains("Invalid FileId"), "{errors:?}");
        Ok(())
    }

    /// An error about the whole file list, rather than one row, fails the
    /// search, so that a partial result is never taken for a complete one
    #[tokio::test]
    async fn test_search_fails_when_the_file_list_cannot_be_read() -> Result<()> {
        // No `Files` table at all
        let without_table = Database::connect("sqlite::memory:").await?;
        // A `Files` view that fails partway through, as a damaged page would.
        // The index lets SQLite read the rows in order rather than sort them
        // first, so `a.txt` comes before the failure on `b.txt`.
        let failing = Database::connect("sqlite::memory:").await?;
        failing
            .execute_unprepared(
                "CREATE TABLE stored (fileID TEXT, domain TEXT, relativePath TEXT, \
                 flags INTEGER, file BLOB);
                 CREATE INDEX stored_order ON stored (domain, relativePath);
                 INSERT INTO stored VALUES
                 ('356a192b7913b04c54574d18c28d46e6395428ab', 'HomeDomain', 'a.txt', 1, x''),
                 ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'HomeDomain', 'b.txt', 1, NULL),
                 ('77de68daecd823babbb58edb1c8e14d7106e83bb', 'HomeDomain', 'c.txt', 1, x'');
                 CREATE VIEW Files AS SELECT fileID, domain, relativePath, flags,
                 CASE WHEN file IS NULL THEN abs(-9223372036854775808) ELSE file END AS file
                 FROM stored;",
            )
            .await?;

        for db in [without_table, failing] {
            let repo = FileRepositoryImpl::new(DatabaseConnection::new_from_connection(db));
            let result = repo.search(FileQuery::domain_exact("HomeDomain")).await;
            assert!(result.is_err(), "{result:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_search_domain_exact() -> Result<()> {
        let db = setup_test_db().await?;
        insert_test_data(&db).await?;
        let repo = FileRepositoryImpl::new(db);

        let query = FileQuery::domain_exact("com.apple.news");
        let results = repo.search(query).await?.files;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].domain().value(), "com.apple.news");
        assert_eq!(results[0].relative_path().value(), "Documents/news.txt");

        Ok(())
    }

    #[tokio::test]
    async fn test_search_domain_contains() -> Result<()> {
        let db = setup_test_db().await?;
        insert_test_data(&db).await?;
        let repo = FileRepositoryImpl::new(db);

        let query = FileQuery::domain_contains("apple");
        let results = repo.search(query).await?.files;

        assert_eq!(results.len(), 2);
        // Results should contain both apple.news and apple.photos
        let domains: Vec<&str> = results.iter().map(|f| f.domain().value()).collect();
        assert!(domains.contains(&"com.apple.news"));
        assert!(domains.contains(&"com.apple.photos"));

        Ok(())
    }

    #[tokio::test]
    async fn test_search_path_exact() -> Result<()> {
        let db = setup_test_db().await?;
        insert_test_data(&db).await?;
        let repo = FileRepositoryImpl::new(db);

        let query = FileQuery::path_exact("Documents/news.txt");
        let results = repo.search(query).await?.files;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].relative_path().value(), "Documents/news.txt");
        assert_eq!(results[0].domain().value(), "com.apple.news");

        Ok(())
    }

    #[tokio::test]
    async fn test_search_path_contains() -> Result<()> {
        let db = setup_test_db().await?;
        insert_test_data(&db).await?;
        let repo = FileRepositoryImpl::new(db);

        let query = FileQuery::path_contains("Documents");
        let results = repo.search(query).await?.files;

        assert_eq!(results.len(), 2);
        // Should find both files in Documents folder
        let paths: Vec<&str> = results.iter().map(|f| f.relative_path().value()).collect();
        assert!(paths.contains(&"Documents/news.txt"));
        assert!(paths.contains(&"Documents/example.txt"));

        Ok(())
    }

    #[tokio::test]
    async fn test_search_any_of() -> Result<()> {
        let db = setup_test_db().await?;
        insert_test_data(&db).await?;
        let repo = FileRepositoryImpl::new(db);

        let query = FileQuery::any_of(vec![
            BasicQuery::DomainExact("com.apple.news".to_owned()),
            BasicQuery::PathContains("Pictures".to_owned()),
        ]);
        let results = repo.search(query).await?.files;

        assert_eq!(results.len(), 2);
        // Should find news file (by domain) and photo file (by path)
        let file_ids: Vec<&str> = results.iter().map(|f| f.id().value()).collect();
        assert!(file_ids.contains(&"356a192b7913b04c54574d18c28d46e6395428ab"));
        assert!(file_ids.contains(&"da4b9237bacccdf19c0760cab7aec4a8359010b0"));

        Ok(())
    }

    #[tokio::test]
    async fn test_search_no_results() -> Result<()> {
        let db = setup_test_db().await?;
        insert_test_data(&db).await?;
        let repo = FileRepositoryImpl::new(db);

        let query = FileQuery::domain_exact("com.nonexistent.app");
        let results = repo.search(query).await?.files;

        assert_eq!(results.len(), 0);

        Ok(())
    }

    #[tokio::test]
    async fn test_search_empty_any_of() -> Result<()> {
        let db = setup_test_db().await?;
        insert_test_data(&db).await?;
        let repo = FileRepositoryImpl::new(db);

        let query = FileQuery::any_of(vec![]);
        let results = repo.search(query).await?.files;

        // Empty AnyOf should return all records
        assert_eq!(results.len(), 3);

        Ok(())
    }

    #[tokio::test]
    async fn test_search_with_empty_relative_paths() -> Result<()> {
        let db = setup_test_db().await?;

        // Insert test data including records with empty relative paths
        let test_files = vec![
            ActiveModel {
                file_id: Set("356a192b7913b04c54574d18c28d46e6395428ab".to_owned()),
                domain: Set("com.apple.news".to_owned()),
                relative_path: Set("Documents/news.txt".to_owned()),
                flags: Set(1),
                file: Set(b"news content".to_vec()),
            },
            // File with empty relative path (common in iPhone backups)
            ActiveModel {
                file_id: Set("da4b9237bacccdf19c0760cab7aec4a8359010b0".to_owned()),
                domain: Set("AppDomain-com.apple.photos".to_owned()),
                relative_path: Set(String::new()), // Empty path
                flags: Set(2),
                file: Set(b"photo content".to_vec()),
            },
        ];

        for file in test_files {
            file.insert(db.get_connection()).await?;
        }

        let repo = FileRepositoryImpl::new(db);

        // Search for domains containing "apple" - should include file with empty path
        let query = FileQuery::domain_contains("apple");
        let results = repo.search(query).await?.files;

        assert_eq!(results.len(), 2);

        // Find the file that originally had empty path
        let empty_path_file = results
            .iter()
            .find(|f| f.domain().value() == "AppDomain-com.apple.photos")
            .context("Should find the file with originally empty path")?;

        // Verify that empty path remains empty
        assert_eq!(empty_path_file.relative_path().value(), "");

        Ok(())
    }

    #[tokio::test]
    async fn test_search_exact_domain_with_empty_path() -> Result<()> {
        let db = setup_test_db().await?;

        // Insert file with empty relative path
        let test_file = ActiveModel {
            file_id: Set("da4b9237bacccdf19c0760cab7aec4a8359010b0".to_owned()),
            domain: Set("AppDomain-com.apple.photos".to_owned()),
            relative_path: Set(String::new()), // Empty path
            flags: Set(2),
            file: Set(b"photo content".to_vec()),
        };
        test_file.insert(db.get_connection()).await?;

        let repo = FileRepositoryImpl::new(db);

        // Search for exact domain that has empty path
        let query = FileQuery::domain_exact("AppDomain-com.apple.photos");
        let results = repo.search(query).await?.files;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].domain().value(), "AppDomain-com.apple.photos");
        assert_eq!(results[0].relative_path().value(), ""); // Empty path remains empty

        Ok(())
    }

    #[tokio::test]
    async fn test_search_path_exact_empty() -> Result<()> {
        let db = setup_test_db().await?;

        // Insert file with empty relative path
        let test_file = ActiveModel {
            file_id: Set("da4b9237bacccdf19c0760cab7aec4a8359010b0".to_owned()),
            domain: Set("AppDomain-com.apple.photos".to_owned()),
            relative_path: Set(String::new()), // Empty path
            flags: Set(2),
            file: Set(b"photo content".to_vec()),
        };
        test_file.insert(db.get_connection()).await?;

        let repo = FileRepositoryImpl::new(db);

        // Search for exact empty path
        let query = FileQuery::path_exact("");
        let results = repo.search(query).await?.files;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].domain().value(), "AppDomain-com.apple.photos");
        assert_eq!(results[0].relative_path().value(), ""); // Empty path

        Ok(())
    }

    #[tokio::test]
    async fn test_search_sorting_order() -> Result<()> {
        let db = setup_test_db().await?;

        // Insert test data with different domains and paths to test sorting
        let test_files = vec![
            ActiveModel {
                file_id: Set("356a192b7913b04c54574d18c28d46e6395428ab".to_owned()),
                domain: Set("com.example.app".to_owned()),
                relative_path: Set("Documents/file2.txt".to_owned()),
                flags: Set(1),
                file: Set(b"content".to_vec()),
            },
            ActiveModel {
                file_id: Set("da4b9237bacccdf19c0760cab7aec4a8359010b0".to_owned()),
                domain: Set("com.apple.photos".to_owned()),
                relative_path: Set("Pictures/photo.jpg".to_owned()),
                flags: Set(2),
                file: Set(b"content".to_vec()),
            },
            ActiveModel {
                file_id: Set("77de68daecd823babbb58edb1c8e14d7106e83bb".to_owned()),
                domain: Set("com.apple.photos".to_owned()),
                relative_path: Set("Documents/file1.txt".to_owned()),
                flags: Set(3),
                file: Set(b"content".to_vec()),
            },
            ActiveModel {
                file_id: Set("629e88b8f2b2f0c8b6f8c8f2b2f0c8b6f8c8f2b2".to_owned()),
                domain: Set("com.apple.news".to_owned()),
                relative_path: Set(String::new()), // Empty path should come first
                flags: Set(4),
                file: Set(b"content".to_vec()),
            },
        ];

        for file in test_files {
            file.insert(db.get_connection()).await?;
        }

        let repo = FileRepositoryImpl::new(db);

        // Search for all files containing "com" to get multiple results
        let query = FileQuery::domain_contains("com");
        let results = repo.search(query).await?.files;

        assert_eq!(results.len(), 4);

        // Verify sorting: first by domain (ascending), then by relative path (ascending)
        // Expected order:
        // 1. com.apple.news, "" (empty path)
        // 2. com.apple.photos, "Documents/file1.txt"
        // 3. com.apple.photos, "Pictures/photo.jpg"
        // 4. com.example.app, "Documents/file2.txt"

        assert_eq!(results[0].domain().value(), "com.apple.news");
        assert_eq!(results[0].relative_path().value(), "");

        assert_eq!(results[1].domain().value(), "com.apple.photos");
        assert_eq!(results[1].relative_path().value(), "Documents/file1.txt");

        assert_eq!(results[2].domain().value(), "com.apple.photos");
        assert_eq!(results[2].relative_path().value(), "Pictures/photo.jpg");

        assert_eq!(results[3].domain().value(), "com.example.app");
        assert_eq!(results[3].relative_path().value(), "Documents/file2.txt");

        Ok(())
    }

    /// Searches a database that `sql` sets up, giving up after ten seconds
    /// rather than running until it is stopped
    async fn search_in(sql: &str) -> Result<Result<FileListing, String>> {
        use std::time::Duration;
        use tokio::time::timeout;
        let db = Database::connect("sqlite::memory:").await?;
        db.execute_unprepared(sql).await?;
        let repo = FileRepositoryImpl::new(DatabaseConnection::new_from_connection(db));
        let search = repo.search(FileQuery::domain_contains("Home"));
        let result = timeout(Duration::from_secs(10), search).await?;
        Ok(result.map_err(|error| format!("{error:#}")))
    }

    /// The columns of Manifest.db's `Files`, as a view selects them from a
    /// recursive query that never ends
    const ENDLESS: &str = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) \
         SELECT printf('%040d', i) AS fileID, 'HomeDomain' AS domain, \
         'notes.txt' AS relativePath, 1 AS flags, x'' AS file FROM n";

    /// A `Files` that reading might never end, as a crafted backup can hold,
    /// is refused before it is read (#157)
    #[tokio::test]
    async fn test_search_refuses_files_that_might_never_end() -> Result<()> {
        let view = search_in(&format!("CREATE VIEW Files AS {ENDLESS}")).await?;
        let lowercase = search_in(&format!("CREATE VIEW files AS {ENDLESS}")).await?;
        let computed = search_in(
            "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, \
             relativePath TEXT GENERATED ALWAYS AS (printf('%.*c', 1000, 'x')) VIRTUAL, \
             flags INTEGER, file BLOB)",
        )
        .await?;

        for result in [view, lowercase] {
            assert_eq!(
                result.err().as_deref(),
                Some(
                    "Files in Manifest.db is a view rather than an ordinary table, so reading \
                     it might never end"
                )
            );
        }
        assert_eq!(
            computed.err().as_deref(),
            Some(
                "Files in Manifest.db computes its column relativePath each time it is read, \
                 so reading it might never end"
            )
        );
        Ok(())
    }

    /// A virtual table is refused too, as its module decides what reading it
    /// does (#157)
    #[tokio::test]
    async fn test_search_refuses_a_virtual_files_table() -> Result<()> {
        let virtual_table = search_in(
            "CREATE VIRTUAL TABLE Files USING fts5(fileID, domain, relativePath, flags, file)",
        )
        .await?;

        assert_eq!(
            virtual_table.err().as_deref(),
            Some(
                "Files in Manifest.db is a virtual rather than an ordinary table, so reading it \
                 might never end"
            )
        );
        Ok(())
    }

    /// A table whose computed column is stored is only read, and a missing
    /// `Files` is reported by the search, as before (#157)
    #[tokio::test]
    async fn test_search_reads_stored_values_and_reports_a_missing_table() -> Result<()> {
        let stored = search_in(
            "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, \
             relativePath TEXT GENERATED ALWAYS AS ('notes.txt') STORED, flags INTEGER, \
             file BLOB);
             INSERT INTO Files (fileID, domain, flags, file)
             VALUES ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'HomeDomain', 1, x'');",
        )
        .await?;
        let missing = search_in("CREATE TABLE Other (id INTEGER)").await?;

        let stored = stored.map_err(anyhow::Error::msg)?;
        assert_eq!(stored.files.len(), 1, "{:?}", stored.failures);
        let missing = missing.err();
        assert!(
            missing
                .as_deref()
                .is_some_and(|error| error.contains("no such table: Files")),
            "{missing:?}"
        );
        Ok(())
    }
}
