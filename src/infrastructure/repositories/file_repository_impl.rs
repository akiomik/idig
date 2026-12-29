use anyhow::Result;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, params_from_iter};
use std::collections::BTreeMap;
use std::slice;

use crate::domain::entities::{DomainListing, DomainSummary, File, FileListing, FileLoadFailure};
use crate::domain::queries::{BasicQuery, CompositeQuery, FileQuery};
use crate::domain::repositories::FileRepository;
use crate::domain::value_objects::Domain;
use crate::infrastructure::database::DatabaseConnection;
use crate::infrastructure::database::entities::files::{COLUMNS, Model};
use crate::infrastructure::plist::file_archive::FileArchive;

/// Implementation of `FileRepository` that reads a backup's `Manifest.db`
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
}

impl FileRepository for FileRepositoryImpl {
    #[inline]
    async fn search(&self, query: FileQuery) -> Result<FileListing> {
        let stored_bytes = self.db.stored_bytes();
        // A crafted backup can make the query run until it is stopped (#157).
        self.db
            .read(move |connection| read_files(connection, &query, stored_bytes))
            .await
    }

    #[inline]
    async fn domains(&self) -> Result<DomainListing> {
        let stored_bytes = self.db.stored_bytes();
        self.db
            .read(move |connection| read_domains(connection, stored_bytes))
            .await
    }

    /// Reads `Size` from the file's `file` column, a keyed archive in
    /// encrypted and unencrypted backups alike
    #[inline]
    fn recorded_size(&self, file: &File) -> Result<Option<u64>> {
        FileArchive::parse(file.metadata())?.size()
    }
}

/// The condition that `query` puts in SQL, and the values it binds, in order
///
/// `contains` matches with `LIKE`, as sea-orm did: case does not matter for
/// ASCII letters, and `%` and `_` in the text match any characters.
fn condition(query: &FileQuery) -> (String, Vec<String>) {
    let (queries, separator): (&[BasicQuery], &str) = match query {
        FileQuery::Basic(basic_query) => (slice::from_ref(basic_query), " AND "),
        FileQuery::Composite(CompositeQuery::AnyOf(basic_queries)) => (basic_queries, " OR "),
        FileQuery::Composite(CompositeQuery::AllOf(basic_queries)) => (basic_queries, " AND "),
    };
    let (conditions, values): (Vec<&str>, Vec<String>) = queries
        .iter()
        .map(|basic_query| match basic_query {
            BasicQuery::DomainExact(domain) => (r#""domain" = ?"#, domain.clone()),
            BasicQuery::DomainContains(domain) => (r#""domain" LIKE ?"#, format!("%{domain}%")),
            BasicQuery::PathExact(path) => (r#""relativePath" = ?"#, path.clone()),
            BasicQuery::PathContains(path) => (r#""relativePath" LIKE ?"#, format!("%{path}%")),
        })
        .unzip();
    if conditions.is_empty() {
        return (String::new(), values);
    }
    (format!(" WHERE {}", conditions.join(separator)), values)
}

/// Why reading the file list was stopped, when it came to more than the file
/// holds
const TOO_MUCH: &str = "Reading Manifest.db was stopped, as its file list came to more data \
                        than the file holds, which only a damaged or crafted backup can do.";

/// The fewest bytes that a row of Finder's `Files` takes in the file beside
/// its text and blobs
///
/// A row is stored as a cell in a page of the table. The cell holds the
/// lengths of the row and of its record's header, at least a byte each, and
/// the header at least a byte for each of the five columns. The page holds
/// two bytes for the cell's place in it. A table that `SQLite` reads without
/// its own rowid takes one byte fewer, so this is a byte below the least.
const ROW_OVERHEAD: u64 = 8;

/// Reads the files that `query` matches, in the order of their domains and
/// paths
///
/// The rows are sorted here rather than by `SQLite`, which would collect
/// them all before it returned the first. It keeps what it collects in
/// memory, under a limit that a real backup's rows would go past, and a
/// crafted file could fill that memory with rows that it does not store.
fn read_files(
    connection: &Connection,
    query: &FileQuery,
    stored_bytes: u64,
) -> Result<FileListing> {
    let mut files = Vec::new();
    let failures = each_file(connection, query, stored_bytes, |file| files.push(file))?;
    // Byte by byte, as `SQLite` compares text in UTF-8
    files.sort_by(|a, b| {
        (a.domain().value(), a.relative_path().value())
            .cmp(&(b.domain().value(), b.relative_path().value()))
    });
    Ok(FileListing::new(files, failures))
}

/// Reads the domains of all files, in the order of their bytes, and counts
/// the files in each
///
/// It reads the rows as a search does, rather than have `SQLite` group them,
/// so that the counts are those of a search, and what a crafted file returns
/// is limited in the same way (#169).
fn read_domains(connection: &Connection, stored_bytes: u64) -> Result<DomainListing> {
    let mut counts: BTreeMap<Domain, u64> = BTreeMap::new();
    let every_file = FileQuery::all_of(Vec::new());
    let failures = each_file(connection, &every_file, stored_bytes, |file| {
        let count = counts.entry(file.domain().clone()).or_default();
        *count = count.saturating_add(1);
    })?;
    Ok(DomainListing::new(
        counts
            .into_iter()
            .map(|(domain, count)| DomainSummary::new(domain, count))
            .collect(),
        failures,
    ))
}

/// Calls `found` with each file that `query` matches, in no set order, and
/// returns the rows that hold no valid file, in the order of their domains
/// and paths
///
/// The values that the rows hold must add up to less than `stored_bytes`,
/// the bytes that hold data in the database and its log. That holds for
/// every table that is stored in them. A crafted file can make a query return far more than it
/// holds: its pages can share their contents, its columns can be computed,
/// or take long defaults that the rows do not store. Each row costs idig
/// more memory than it does the file, so reading stops at that point
/// (#169).
fn each_file(
    connection: &Connection,
    query: &FileQuery,
    stored_bytes: u64,
    mut found: impl FnMut(File),
) -> Result<Vec<FileLoadFailure>> {
    let (condition, values) = condition(query);
    let mut statement =
        connection.prepare(&format!(r#"SELECT {COLUMNS} FROM "Files"{condition}"#))?;
    let mut rows = statement.query(params_from_iter(values))?;
    let mut left = stored_bytes;
    let mut failures = Vec::new();
    // Each row is decoded and converted on its own, so that one that a
    // damaged or crafted backup holds does not hide the others (#122). An
    // error from the query itself, such as a missing table, a damaged page,
    // or the time limit (#157), still fails the search: the rows after it
    // would be missing.
    while let Some(row) = rows.next()? {
        left = left
            .checked_sub(size_in_file(row)?)
            .ok_or_else(|| anyhow::anyhow!(TOO_MUCH))?;
        match Model::read(row) {
            Ok(model) => {
                let (file_id, domain, relative_path) = (
                    model.file_id.clone(),
                    model.domain.clone(),
                    model.relative_path.clone(),
                );
                match model.into_domain() {
                    Ok(file) => found(file),
                    Err(error) => failures.push((
                        Some(domain),
                        FileLoadFailure::new(
                            Some(file_id),
                            Some(relative_path),
                            format!("{error:#}"),
                        ),
                    )),
                }
            }
            // For example a NULL or a number where text should be
            Err(error) => failures.push((
                text(row, 1),
                FileLoadFailure::new(text(row, 0), text(row, 2), error.into_message()),
            )),
        }
    }
    // Byte by byte, as `SQLite` compares text in UTF-8. A value that is not
    // text comes first, as `SQLite` puts NULL first.
    failures.sort_by(|(a_domain, a), (b_domain, b)| {
        (a_domain, &a.relative_path).cmp(&(b_domain, &b.relative_path))
    });
    Ok(failures.into_iter().map(|(_, failure)| failure).collect())
}

/// The fewest bytes that `row` can take in the file: its text and blobs,
/// and [`ROW_OVERHEAD`]
fn size_in_file(row: &Row<'_>) -> rusqlite::Result<u64> {
    let mut size = ROW_OVERHEAD;
    for index in 0..row.as_ref().column_count() {
        if let ValueRef::Text(bytes) | ValueRef::Blob(bytes) = row.get_ref(index)? {
            size = size.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        }
    }
    Ok(size)
}

/// Returns the text in column `index` of `row`, if it holds text
fn text(row: &Row<'_>, index: usize) -> Option<String> {
    row.get::<_, Option<String>>(index).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::path::Path;
    use std::time::Duration;

    /// The table as Manifest.db defines it, which allows NULL
    const FILES: &str = "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, \
                         relativePath TEXT, flags INTEGER, file BLOB);";

    /// Returns a database in memory that `sql` sets up, without the
    /// settings and limits of `DatabaseConnection::open`
    fn memory_db(sql: &str) -> Result<DatabaseConnection> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch(sql)?;
        Ok(DatabaseConnection::from_connection(connection))
    }

    /// Returns a database in memory that lists `rows`, as SQL values of
    /// `(fileID, domain, relativePath, flags, file)`
    fn listing(rows: &str) -> Result<FileRepositoryImpl> {
        Ok(FileRepositoryImpl::new(memory_db(&format!(
            "{FILES} INSERT INTO Files VALUES {rows};"
        ))?))
    }

    /// Three files in three domains, two of them in `Documents`
    fn test_data() -> Result<FileRepositoryImpl> {
        listing(
            "('356a192b7913b04c54574d18c28d46e6395428ab', 'com.apple.news', \
             'Documents/news.txt', 1, CAST('news content' AS BLOB)),
             ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'com.apple.photos', \
             'Pictures/photo.jpg', 2, CAST('photo content' AS BLOB)),
             ('77de68daecd823babbb58edb1c8e14d7106e83bb', 'com.example.app', \
             'Documents/example.txt', 3, CAST('example content' AS BLOB))",
        )
    }

    /// The domain and path of each file that `query` finds, in order
    async fn found(repo: &FileRepositoryImpl, query: FileQuery) -> Result<Vec<(String, String)>> {
        Ok(repo
            .search(query)
            .await?
            .files
            .iter()
            .map(|file| {
                (
                    file.domain().value().to_owned(),
                    file.relative_path().value().to_owned(),
                )
            })
            .collect())
    }

    /// Pairs of a domain and a path, as `found` gives them
    fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|&(domain, path)| (domain.to_owned(), path.to_owned()))
            .collect()
    }

    /// A row that holds no valid file, as in a damaged or crafted backup,
    /// is returned among the failures, and the other rows are still read
    /// (#122)
    #[tokio::test]
    async fn test_search_reports_rows_that_hold_no_valid_file() -> Result<()> {
        let repo = listing(
            "('356a192b7913b04c54574d18c28d46e6395428ab', 'HomeDomain', 'Documents/keep.txt', 1, x''),
             ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'HomeDomain', '/notes.txt', 1, x''),
             ('not a file ID', 'HomeDomain', 'Documents/bad-id.txt', 1, x''),
             ('77de68daecd823babbb58edb1c8e14d7106e83bb', 'HomeDomain', NULL, 1, x''),
             ('1b6453892473a467d07372d45eb05abc2031647a', 'HomeDomain', 'Documents/later.txt', 1, x'')",
        )?;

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
        assert_eq!(
            errors[0],
            "Invalid column type Null at index: 2, name: relativePath"
        );
        assert!(
            errors[1].starts_with("Invalid RelativePath: "),
            "{errors:?}"
        );
        assert!(errors[2].starts_with("Invalid FileId: "), "{errors:?}");
        Ok(())
    }

    /// Each domain is listed once, sorted byte by byte, with as many files as
    /// a search for it finds. A row that holds no valid file is returned
    /// among the failures, and not counted.
    #[tokio::test]
    async fn test_domains_counts_what_a_search_finds() -> Result<()> {
        let repo = listing(
            "('356a192b7913b04c54574d18c28d46e6395428ab', 'HomeDomain', 'Library', 2, x''),
             ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'AppDomain-b', '', 2, x''),
             ('77de68daecd823babbb58edb1c8e14d7106e83bb', 'HomeDomain', 'Library/a', 1, x''),
             ('1b6453892473a467d07372d45eb05abc2031647a', 'appdomain-a', 'a', 1, x''),
             ('ac3478d69a3c81fa62e60f5c3696165a4e5e6ac4', 'HomeDomain', 'link', 4, x''),
             ('not a file ID', 'HomeDomain', 'bad-id.txt', 1, x''),
             ('c1dfd96eea8cc2b62785275bca38ac261256e278', 'OnlyInvalid', NULL, 1, x''),
             ('902ba3cda1883801594b6e1b452790cc53948fda', NULL, 'no-domain.txt', 1, x'')",
        )?;

        let listing = repo.domains().await?;

        let domains: Vec<(&str, u64)> = listing
            .domains
            .iter()
            .map(|summary| (summary.domain.value(), summary.file_count))
            .collect();
        assert_eq!(
            domains,
            [("AppDomain-b", 1), ("HomeDomain", 3), ("appdomain-a", 1)]
        );
        for (domain, count) in domains {
            let files = repo.search(FileQuery::domain_exact(domain)).await?.files;
            assert_eq!(u64::try_from(files.len())?, count, "{domain}");
        }
        let every_row = repo.search(FileQuery::all_of(vec![])).await?;
        assert_eq!(listing.failures, every_row.failures);
        assert_eq!(listing.failures.len(), 3, "{:?}", listing.failures);
        Ok(())
    }

    /// An error about the whole file list fails the listing of domains too,
    /// also after rows that were read
    #[tokio::test]
    async fn test_domains_fails_when_the_file_list_cannot_be_read() -> Result<()> {
        let failing = memory_db(
            "CREATE TABLE stored (fileID TEXT, domain TEXT, relativePath TEXT, \
             flags INTEGER, file BLOB);
             INSERT INTO stored VALUES
             ('356a192b7913b04c54574d18c28d46e6395428ab', 'HomeDomain', 'a.txt', 1, x''),
             ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'HomeDomain', 'b.txt', 1, NULL);
             CREATE VIEW Files AS SELECT fileID, domain, relativePath, flags,
             CASE WHEN file IS NULL THEN abs(-9223372036854775808) ELSE file END AS file
             FROM stored;",
        )?;

        let result = FileRepositoryImpl::new(failing).domains().await;

        assert_eq!(
            result.err().map(|error| format!("{error:#}")).as_deref(),
            Some("Failed to read :memory:: integer overflow")
        );
        Ok(())
    }

    /// `file` may hold text rather than a blob, as sqlx read it before
    #[tokio::test]
    async fn test_search_reads_a_file_value_stored_as_text() -> Result<()> {
        let repo = listing(
            "('356a192b7913b04c54574d18c28d46e6395428ab', 'HomeDomain', 'notes.txt', 1, 'text')",
        )?;

        let listing = repo.search(FileQuery::domain_exact("HomeDomain")).await?;

        let metadata: Vec<&[u8]> = listing.files.iter().map(File::metadata).collect();
        assert_eq!(metadata, [b"text".as_slice()]);
        assert!(listing.failures.is_empty(), "{:?}", listing.failures);
        Ok(())
    }

    /// An error about the whole file list, rather than one row, fails the
    /// search, so that a partial result is never taken for a complete one
    #[tokio::test]
    async fn test_search_fails_when_the_file_list_cannot_be_read() -> Result<()> {
        // No `Files` table at all
        let without_table = memory_db("")?;
        // A `Files` view that fails partway through, as a damaged page would.
        // `DatabaseConnection::open` refuses views, which this connection
        // allows. SQLite reads the rows in the order of `stored`, so
        // `a.txt` comes before the failure on `b.txt`.
        let failing = memory_db(
            "CREATE TABLE stored (fileID TEXT, domain TEXT, relativePath TEXT, \
             flags INTEGER, file BLOB);
             INSERT INTO stored VALUES
             ('356a192b7913b04c54574d18c28d46e6395428ab', 'HomeDomain', 'a.txt', 1, x''),
             ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'HomeDomain', 'b.txt', 1, NULL),
             ('77de68daecd823babbb58edb1c8e14d7106e83bb', 'HomeDomain', 'c.txt', 1, x'');
             CREATE VIEW Files AS SELECT fileID, domain, relativePath, flags,
             CASE WHEN file IS NULL THEN abs(-9223372036854775808) ELSE file END AS file
             FROM stored;",
        )?;

        let mut errors = Vec::new();
        for db in [without_table, failing] {
            let repo = FileRepositoryImpl::new(db);
            let result = repo.search(FileQuery::domain_exact("HomeDomain")).await;
            errors.push(result.err().map(|error| format!("{error:#}")));
        }

        assert_eq!(
            errors,
            [
                Some("Failed to read :memory:: no such table: Files".to_owned()),
                Some("Failed to read :memory:: integer overflow".to_owned()),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_search_domain_exact() -> Result<()> {
        let repo = test_data()?;

        let found = found(&repo, FileQuery::domain_exact("com.apple.news")).await?;

        assert_eq!(found, pairs(&[("com.apple.news", "Documents/news.txt")]));
        Ok(())
    }

    #[tokio::test]
    async fn test_search_domain_contains() -> Result<()> {
        let repo = test_data()?;

        let found = found(&repo, FileQuery::domain_contains("apple")).await?;

        assert_eq!(
            found,
            pairs(&[
                ("com.apple.news", "Documents/news.txt"),
                ("com.apple.photos", "Pictures/photo.jpg"),
            ])
        );
        Ok(())
    }

    /// `contains` matches with `LIKE`, as it did with sea-orm: case does not
    /// matter for ASCII letters, and `_` and `%` match any characters
    #[tokio::test]
    async fn test_search_contains_matches_as_like_does() -> Result<()> {
        let repo = test_data()?;

        let upper = found(&repo, FileQuery::domain_contains("APPLE.N")).await?;
        let underscore = found(&repo, FileQuery::path_contains("_ictures")).await?;
        let percent = found(&repo, FileQuery::path_contains("news%txt")).await?;

        assert_eq!(upper, pairs(&[("com.apple.news", "Documents/news.txt")]));
        assert_eq!(
            underscore,
            pairs(&[("com.apple.photos", "Pictures/photo.jpg")])
        );
        assert_eq!(percent, pairs(&[("com.apple.news", "Documents/news.txt")]));
        Ok(())
    }

    #[tokio::test]
    async fn test_search_path_exact() -> Result<()> {
        let repo = test_data()?;

        let found = found(&repo, FileQuery::path_exact("Documents/news.txt")).await?;

        assert_eq!(found, pairs(&[("com.apple.news", "Documents/news.txt")]));
        Ok(())
    }

    #[tokio::test]
    async fn test_search_path_contains() -> Result<()> {
        let repo = test_data()?;

        let found = found(&repo, FileQuery::path_contains("Documents")).await?;

        assert_eq!(
            found,
            pairs(&[
                ("com.apple.news", "Documents/news.txt"),
                ("com.example.app", "Documents/example.txt"),
            ])
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_search_any_of() -> Result<()> {
        let repo = test_data()?;

        let found = found(
            &repo,
            FileQuery::any_of(vec![
                BasicQuery::DomainExact("com.apple.news".to_owned()),
                BasicQuery::PathContains("Pictures".to_owned()),
            ]),
        )
        .await?;

        assert_eq!(
            found,
            pairs(&[
                ("com.apple.news", "Documents/news.txt"),
                ("com.apple.photos", "Pictures/photo.jpg"),
            ])
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_search_all_of() -> Result<()> {
        let repo = test_data()?;

        let found = found(
            &repo,
            FileQuery::all_of(vec![
                BasicQuery::DomainContains("apple".to_owned()),
                BasicQuery::PathContains("Documents".to_owned()),
            ]),
        )
        .await?;

        assert_eq!(found, pairs(&[("com.apple.news", "Documents/news.txt")]));
        Ok(())
    }

    #[tokio::test]
    async fn test_search_no_results() -> Result<()> {
        let repo = test_data()?;

        let found = found(&repo, FileQuery::domain_exact("com.nonexistent.app")).await?;

        assert_eq!(found, pairs(&[]));
        Ok(())
    }

    /// No condition at all finds every file
    #[tokio::test]
    async fn test_search_empty_any_of() -> Result<()> {
        let repo = test_data()?;

        let found = found(&repo, FileQuery::any_of(vec![])).await?;

        assert_eq!(
            found,
            pairs(&[
                ("com.apple.news", "Documents/news.txt"),
                ("com.apple.photos", "Pictures/photo.jpg"),
                ("com.example.app", "Documents/example.txt"),
            ])
        );
        Ok(())
    }

    /// An empty path, as a domain's own folder has in a backup, is found and
    /// kept empty
    #[tokio::test]
    async fn test_search_with_empty_relative_paths() -> Result<()> {
        let repo = listing(
            "('356a192b7913b04c54574d18c28d46e6395428ab', 'com.apple.news', \
             'Documents/news.txt', 1, x''),
             ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'AppDomain-com.apple.photos', '', 2, x'')",
        )?;

        let contains = found(&repo, FileQuery::domain_contains("apple")).await?;
        let exact = found(&repo, FileQuery::domain_exact("AppDomain-com.apple.photos")).await?;
        let empty = found(&repo, FileQuery::path_exact("")).await?;

        assert_eq!(
            contains,
            pairs(&[
                ("AppDomain-com.apple.photos", ""),
                ("com.apple.news", "Documents/news.txt"),
            ])
        );
        assert_eq!(exact, pairs(&[("AppDomain-com.apple.photos", "")]));
        assert_eq!(empty, pairs(&[("AppDomain-com.apple.photos", "")]));
        Ok(())
    }

    /// Files are sorted by domain, then by path, byte by byte
    #[tokio::test]
    async fn test_search_sorting_order() -> Result<()> {
        let repo = listing(
            "('356a192b7913b04c54574d18c28d46e6395428ab', 'com.example.app', \
             'Documents/file2.txt', 1, x''),
             ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'com.apple.photos', \
             'Pictures/photo.jpg', 2, x''),
             ('77de68daecd823babbb58edb1c8e14d7106e83bb', 'com.apple.photos', \
             'Documents/file1.txt', 3, x''),
             ('629e88b8f2b2f0c8b6f8c8f2b2f0c8b6f8c8f2b2', 'com.apple.news', '', 4, x''),
             ('1b6453892473a467d07372d45eb05abc2031647a', 'com.apple.photos', \
             'documents/lower.txt', 5, x''),
             ('ac3478d69a3c81fa62e60f5c3696165a4e5e6ac4', 'com.apple.photos', \
             'Documents/é.txt', 6, x''),
             ('c1dfd96eea8cc2b62785275bca38ac261256e278', 'com.apple.photos', \
             'Documents/z.txt', 7, x'')",
        )?;

        let found = found(&repo, FileQuery::domain_contains("com")).await?;

        assert_eq!(
            found,
            pairs(&[
                ("com.apple.news", ""),
                ("com.apple.photos", "Documents/file1.txt"),
                ("com.apple.photos", "Documents/z.txt"),
                ("com.apple.photos", "Documents/é.txt"),
                ("com.apple.photos", "Pictures/photo.jpg"),
                ("com.apple.photos", "documents/lower.txt"),
                ("com.example.app", "Documents/file2.txt"),
            ])
        );
        Ok(())
    }

    /// Searches the database file that `sql` sets up, opened as a backup's
    /// Manifest.db is, with reading given up after `limit` of processor time
    ///
    /// Other tests run at the same time and count towards idig's processor
    /// time, so a search that is to succeed needs a limit far above what it
    /// takes.
    async fn search_file(sql: &str, limit: Duration) -> Result<Result<FileListing, String>> {
        let dir = assert_fs::TempDir::new()?;
        let path = dir.path().join("Manifest.db");
        write_file(&path, sql)?;
        search_path(&path, limit).await
    }

    /// Creates the database at `path` with `sql`
    fn write_file(path: &Path, sql: &str) -> Result<()> {
        let writer = Connection::open(path)?;
        writer.execute_batch(sql)?;
        writer.close().map_err(|(_, error)| error)?;
        Ok(())
    }

    /// Searches the database at `path`, the `Manifest.db` of a backup, as
    /// `search_file` does
    async fn search_path(path: &Path, limit: Duration) -> Result<Result<FileListing, String>> {
        use crate::application::stored_files::BackupDir;
        use anyhow::Context as _;
        use tokio::time::timeout;
        let backup = BackupDir::open(path.parent().context("a database is in a directory")?)?;
        let db = DatabaseConnection::open_backup_within(&backup, limit).await?;
        let repo = FileRepositoryImpl::new(db);
        // Only a safety net, so that a failing test ends before cargo-mutants
        // gives up on it: the search itself gives up after `limit`.
        let search = timeout(
            Duration::from_secs(10),
            repo.search(FileQuery::domain_contains("Home")),
        );
        Ok(search.await?.map_err(|error| {
            // The file's name is that of the temporary folder.
            format!("{error:#}").replace(&path.display().to_string(), "Manifest.db")
        }))
    }

    /// SQL that sets up `Files` with `count` files, whose `relativePath`
    /// `SQLite` computes with `path` each time it reads one
    ///
    /// `SQLite` computes such a column when it inserts a row too, so the
    /// column is put in the schema after the rows are inserted, as a crafted
    /// backup can have it.
    fn files_with_path(count: u32, path: &str) -> String {
        let path = path.replace('\'', "''");
        format!(
            "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, flags INTEGER, file BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})
             INSERT INTO Files SELECT printf('%040d', i), 'HomeDomain', 1, x'' FROM n;
             PRAGMA writable_schema = ON;
             UPDATE sqlite_master SET sql = 'CREATE TABLE Files (fileID TEXT PRIMARY KEY, \
             domain TEXT, relativePath TEXT GENERATED ALWAYS AS ({path}) VIRTUAL, \
             flags INTEGER, file BLOB)' WHERE name = 'Files';"
        )
    }

    /// What the search reports when it gives up
    const TOO_LONG: &str = "Reading Manifest.db was stopped, as it took far more processor \
                            time than a backup needs. A crafted backup can make it run until \
                            it is stopped.";

    /// A search that a crafted backup makes run until it is stopped gives up,
    /// whether each row takes long, or `SQLite` spends long in a single call
    /// (#157)
    #[tokio::test]
    async fn test_search_gives_up_on_a_query_that_runs_too_long() -> Result<()> {
        let second = Duration::from_secs(1);
        // Each row computes its path with a call of `instr` that compares
        // about 4 * 10^8 bytes, which takes about a hundredth of a second. The
        // rows together take far longer than the limit, in few instructions.
        // The values depend on the row, so that SQLite computes them for
        // each.
        let slow = search_file(
            &files_with_path(
                10_000,
                "instr(printf('%.*c', 40000, substr(fileID, 40, 1)), \
                 printf('%.*c', 20000, substr(fileID, 40, 1)) || 'b')",
            ),
            second,
        )
        .await?;
        // A single row, so that SQLite runs too few instructions to check the
        // limit itself. Its path is a single call of `instr` that compares
        // about 10^13 bytes, which takes minutes. So only the check while
        // waiting can end this search before the safety net, wherever SQLite
        // is when the limit passes.
        let single = search_file(
            &files_with_path(
                1,
                "instr(printf('%.*c', 6000000, 'a'), printf('%.*c', 3000000, 'a') || 'b')",
            ),
            second,
        )
        .await?;

        for result in [slow, single] {
            assert_eq!(result.err().as_deref(), Some(TOO_LONG));
        }
        Ok(())
    }

    /// `Files` as a view is refused, so that it cannot produce rows without
    /// end (#148, #153) or end early (#194)
    #[tokio::test]
    async fn test_search_refuses_a_files_view() -> Result<()> {
        let result = search_file(
            &format!(
                "CREATE TABLE stored (fileID TEXT, domain TEXT, relativePath TEXT, \
                 flags INTEGER, file BLOB);
                 INSERT INTO stored VALUES ('{ID}', 'HomeDomain', 'notes.txt', 1, x'');
                 CREATE VIEW Files AS SELECT * FROM stored;"
            ),
            Duration::from_secs(60),
        )
        .await?;

        assert_eq!(
            result.err().as_deref(),
            Some("Failed to read Manifest.db: access to view \"Files\" prohibited")
        );
        Ok(())
    }

    /// A file ID for tests that need one valid file
    const ID: &str = "356a192b7913b04c54574d18c28d46e6395428ab";

    /// A `Files` table that lacks a column is refused, rather than read with
    /// the column's name as each row's value, as `SQLite` would read a name
    /// in double quotes that matches no column as a string (#252)
    #[tokio::test]
    async fn test_search_refuses_a_files_table_that_lacks_a_column() -> Result<()> {
        let result = search_file(
            &format!(
                "CREATE TABLE Files (fileID TEXT, domain TEXT, flags INTEGER, file BLOB);
                 INSERT INTO Files VALUES ('{ID}', 'HomeDomain', 1, x'');"
            ),
            Duration::from_secs(60),
        )
        .await?;

        // SQLite goes on to suggest single quotes, and quotes the statement.
        let error = result.err().unwrap_or_default();
        assert!(
            error.starts_with(r#"Failed to read Manifest.db: no such column: "relativePath""#),
            "{error}"
        );
        Ok(())
    }

    /// A value longer than `SQLite`'s limit fails the search, rather than
    /// being read into memory
    #[tokio::test]
    async fn test_search_fails_on_a_value_past_the_length_limit() -> Result<()> {
        let result = search_file(
            &format!(
                "{FILES} INSERT INTO Files VALUES ('{ID}', 'HomeDomain', 'notes.txt', 1, \
                 zeroblob(16777217));"
            ),
            Duration::from_secs(60),
        )
        .await?;

        assert_eq!(
            result.err().as_deref(),
            Some("Failed to read Manifest.db: string or blob too big")
        );
        Ok(())
    }

    /// A file list that comes to more than the file holds is not read on
    /// (#169). Here each row computes a path of 100 KB, which the file does
    /// not store.
    #[tokio::test]
    async fn test_search_stops_at_more_data_than_the_file_holds() -> Result<()> {
        let result = search_file(
            &files_with_path(1000, "printf('%.*c', 100000, 'a')"),
            Duration::from_secs(60),
        )
        .await?;

        assert_eq!(result.err().as_deref(), Some(TOO_MUCH));
        Ok(())
    }

    /// Listing domains stops there too, though it keeps no row
    #[tokio::test]
    async fn test_domains_stops_at_more_data_than_the_file_holds() -> Result<()> {
        use crate::application::stored_files::BackupDir;
        let dir = assert_fs::TempDir::new()?;
        write_file(
            &dir.path().join("Manifest.db"),
            &files_with_path(1000, "printf('%.*c', 100000, 'a')"),
        )?;
        let backup = BackupDir::open(dir.path())?;
        let db = DatabaseConnection::open_backup_within(&backup, Duration::from_secs(60)).await?;

        let result = FileRepositoryImpl::new(db).domains().await;

        assert_eq!(
            result.err().map(|error| error.to_string()).as_deref(),
            Some(TOO_MUCH)
        );
        Ok(())
    }

    /// A sparse file does not lift the limit: its holes take no room on disk,
    /// however long it claims to be (#169). Each row computes a path of 1 MB,
    /// which the 1 GiB that the file claims would allow.
    #[tokio::test]
    async fn test_search_counts_only_the_data_of_a_sparse_file() -> Result<()> {
        let dir = assert_fs::TempDir::new()?;
        let path = dir.path().join("Manifest.db");
        write_file(&path, &files_with_path(100, "printf('%.*c', 1000000, 'a')"))?;
        OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_len(1 << 30)?;

        let result = search_path(&path, Duration::from_secs(60)).await?;

        assert_eq!(result.err().as_deref(), Some(TOO_MUCH));
        Ok(())
    }

    /// A `Manifest.db` that macOS compresses, as `ditto --hfsCompression`
    /// leaves it, is read in full, though it takes less room than it holds
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_search_reads_a_compressed_file() -> Result<()> {
        use std::process::Command;
        let dir = assert_fs::TempDir::new()?;
        let plain = dir.path().join("plain.db");
        write_file(
            &plain,
            &format!(
                "{FILES}
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
                 INSERT INTO Files SELECT printf('%040x', i), 'HomeDomain', 'notes' || i, 1, x''
                 FROM n;"
            ),
        )?;
        let path = dir.path().join("Manifest.db");
        let copied = Command::new("/usr/bin/ditto")
            .args(["--noclone", "--hfsCompression"])
            .arg(&plain)
            .arg(&path)
            .status()?;
        assert!(copied.success());

        let listing = search_path(&path, Duration::from_secs(60))
            .await?
            .map_err(anyhow::Error::msg)?;

        assert_eq!(listing.files.len(), 1000, "{:?}", listing.failures);
        Ok(())
    }

    /// The smallest rows that a table can hold fit in the file as the search
    /// counts them, so that a real backup is always read in full (#169)
    ///
    /// Each row takes 14 or 15 bytes in the file, and counts as 12: the 4 bytes of
    /// its domain and [`ROW_OVERHEAD`]. The pages hold more than the rows.
    #[tokio::test]
    async fn test_search_reads_the_smallest_rows_in_full() -> Result<()> {
        let result = search_file(
            "CREATE TABLE Files (fileID TEXT, domain TEXT, relativePath TEXT, flags INTEGER, \
             file BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10000)
             INSERT INTO Files SELECT '', 'Home', '', 0, x'' FROM n;",
            Duration::from_secs(60),
        )
        .await?;

        let listing = result.map_err(anyhow::Error::msg)?;
        assert_eq!(listing.failures.len(), 10000);
        Ok(())
    }

    /// Names in the schema that are not valid UTF-8 made sqlx 0.9 panic,
    /// after which the query ended as if it had found no rows. rusqlite does
    /// not read them, and the search finds the file.
    #[tokio::test]
    async fn test_search_reads_a_schema_with_names_that_are_not_utf8() -> Result<()> {
        let result = search_file(
            &format!(
                "{FILES}
                 CREATE INDEX by_domain ON Files (domain);
                 INSERT INTO Files VALUES ('{ID}', 'HomeDomain', 'notes.txt', 1, x'');
                 PRAGMA writable_schema = ON;
                 UPDATE sqlite_master
                 SET sql = replace(sql, 'relativePath TEXT', 'relativePath TEXT' || CAST(x'ff' AS TEXT))
                 WHERE name = 'Files';
                 UPDATE sqlite_master
                 SET sql = replace(sql, 'by_domain', 'by_domain' || CAST(x'ff' AS TEXT)),
                     name = 'by_domain' || CAST(x'ff' AS TEXT)
                 WHERE name = 'by_domain';"
            ),
            Duration::from_secs(60),
        )
        .await?;

        let listing = result.map_err(anyhow::Error::msg)?;
        let paths: Vec<&str> = listing
            .files
            .iter()
            .map(|file| file.relative_path().value())
            .collect();
        assert_eq!(paths, ["notes.txt"]);
        Ok(())
    }

    /// Other errors from the query are reported as they are, and a backup
    /// opened with a time limit is read as before (#157)
    ///
    /// `SQLite` checks the limit only every thousand instructions, so the
    /// backup has enough files for it to be checked.
    #[tokio::test]
    async fn test_search_reports_other_errors_and_reads_within_the_limit() -> Result<()> {
        let minute = Duration::from_secs(60);
        let missing = search_file("CREATE TABLE Other (id INTEGER)", minute).await?;
        let ordinary = search_file(
            &format!(
                "{FILES}
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10000)
                 INSERT INTO Files SELECT printf('%040x', i), 'HomeDomain', 'notes' || i, 1, x''
                 FROM n;"
            ),
            minute,
        )
        .await?;

        assert_eq!(
            missing.err().as_deref(),
            Some("Failed to read Manifest.db: no such table: Files")
        );
        let ordinary = ordinary.map_err(anyhow::Error::msg)?;
        assert_eq!(ordinary.files.len(), 10000, "{:?}", ordinary.failures);
        Ok(())
    }
}
