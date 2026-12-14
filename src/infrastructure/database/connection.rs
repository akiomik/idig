use crate::application::stored_files::open_backup_file;
use futures_util::future::{Either, select};
use rustix::time::{ClockId, clock_gettime};
use sea_orm::sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sea_orm::sqlx::{Error, query, query_as, query_scalar};
use sea_orm::{DatabaseConnection as SeaOrmConnection, DbErr, RuntimeErr, SqlxSqliteConnector};
use std::fs;
use std::io::{self, Read as _};
use std::path::{self, Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::interval;

/// The first 16 bytes of every `SQLite` 3 database file
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// The files that `SQLite` keeps beside a database, by suffix: a rollback
/// journal, a write-ahead log, and the log's shared-memory index
const FILES_BESIDE: [&str; 3] = ["-journal", "-wal", "-shm"];

/// `SQLite`'s extended result code `SQLITE_READONLY_ROLLBACK`, as sqlx reports it
const SQLITE_READONLY_ROLLBACK: &str = "776";

/// `SQLite`'s result code `SQLITE_INTERRUPT`, as sqlx reports it
const SQLITE_INTERRUPT: &str = "9";

/// How much processor time idig may spend reading a backup's Manifest.db,
/// from when it is opened
///
/// A crafted Manifest.db can make a query run until it is stopped (#157).
/// `Files` can be a view over a recursive query that never ends, or a
/// virtual table whose module runs queries of its own. It can have columns
/// computed each time they are read, and a single call of `instr`, `replace`
/// or `trim` on long values can take days. Checking the schema for all of
/// these is fragile, as `SQLite` prepares and connects other objects while it
/// answers. So reading gives up once idig has spent this much processor time
/// since it opened the database. Opening a Manifest.db of a million files
/// and listing every file in it takes about five seconds of it on a recent
/// Mac, so the limit leaves about sixty times as much room. A real backup
/// that is far larger, or a slow computer, should not reach it.
///
/// Time spent waiting for the disk does not count, so a large backup on a
/// slow disk or a network share is read as before.
///
/// The limit bounds time, not memory: a search collects every row it reads,
/// and a query that never ends can return many cheap rows before the limit
/// is reached (#169). It covers only the queries, not the property lists
/// that idig parses from what they return, such as each file's `file`
/// value (#170).
const READ_TIME_LIMIT: Duration = Duration::from_secs(300);

/// How many `SQLite` instructions run between its checks of the time limit
const INSTRUCTIONS_PER_CHECK: i32 = 1000;

/// How often a read checks the time limit while it waits for `SQLite`
const WAIT_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Why reading Manifest.db was stopped
const TOO_LONG: &str = "Reading Manifest.db was stopped, as it took far more processor time \
                        than a backup needs. A crafted backup can make it run until it is \
                        stopped.";

/// Runs `read`, which reads the database, and gives up on it once idig's
/// processor time has passed `deadline`, giving `None`
///
/// `SQLite` checks the deadline itself, but only between its instructions,
/// and a single instruction can take days (#157): a call of `instr`,
/// `replace` or `trim` on long values. So this also checks the deadline
/// while `read` waits for `SQLite`, and then gives up without waiting for the
/// instruction to end. `SQLite` goes on until it does, and stops at its next
/// check. idig exits on the error, which ends it.
///
/// While rows keep coming, `read` may not wait, so that this check does not
/// run. `SQLite` is then going through its instructions, and checks the
/// deadline itself.
async fn until_deadline<T>(deadline: Duration, read: impl Future<Output = T>) -> Option<T> {
    let passed = async {
        let mut checks = interval(WAIT_CHECK_INTERVAL);
        while processor_time() < deadline {
            checks.tick().await;
        }
    };
    // `read` comes first, so that it wins if both are ready.
    match select(pin!(read), pin!(passed)).await {
        Either::Left((output, _)) => Some(output),
        Either::Right(((), _)) => None,
    }
}

/// The processor time that idig has used, on all its threads
fn processor_time() -> Duration {
    let time = clock_gettime(ClockId::ProcessCPUTime);
    // Neither is negative: the clock counts up from when idig started.
    Duration::from_secs(u64::try_from(time.tv_sec).unwrap_or_default()).saturating_add(
        Duration::from_nanos(u64::try_from(time.tv_nsec).unwrap_or_default()),
    )
}

pub struct DatabaseConnection {
    connection: SeaOrmConnection,
    /// The processor time of idig after which reading gives up, if any
    deadline: Option<Duration>,
}

impl DatabaseConnection {
    /// Opens the `SQLite` database at `path`
    ///
    /// The path is passed as a file name rather than in a `sqlite://` URL, so
    /// characters such as `?`, `#` and `%` in folder names need no escaping.
    ///
    /// Reading it gives up once idig has spent `READ_TIME_LIMIT` of processor
    /// time since it was opened.
    ///
    /// # Errors
    ///
    /// Returns an error if the path cannot be made absolute or the database
    /// cannot be opened
    #[inline]
    pub async fn open(path: &Path) -> Result<Self, DbErr> {
        Self::open_within(path, READ_TIME_LIMIT).await
    }

    /// Opens the `SQLite` database at `path`, which reading gives up on once
    /// idig has spent `limit` of processor time since it was opened
    pub(crate) async fn open_within(path: &Path, limit: Duration) -> Result<Self, DbErr> {
        let deadline = processor_time().saturating_add(limit);
        let file_name = plain_file_name(path).map_err(|error| {
            DbErr::Conn(RuntimeErr::Internal(format!(
                "Failed to resolve {}: {error}",
                path.display()
            )))
        })?;
        // Finder stores a regular file here, and only regular files beside
        // it. SQLite would follow a link here, and read the journal beside
        // its target (#145). It would wait for a writer to open a pipe here
        // or at the journal. It does not open a link beside the database,
        // but depending on the file and what the link leads to, it takes the
        // link for a journal that holds a change, ignores it, or fails with
        // "unable to open database file". An empty file holds no backup's
        // file list, and SQLite would delete a write-ahead log beside it on
        // the first read, even read-only. If nothing is here, SQLite reports
        // it.
        let check = |candidate: &Path| {
            open_backup_file(candidate)
                .map_err(|error| DbErr::Conn(RuntimeErr::Internal(format!("{error:#}"))))
        };
        let file = check(&file_name)?;
        for suffix in FILES_BESIDE {
            let mut beside = file_name.clone().into_os_string();
            beside.push(suffix);
            check(Path::new(&beside))?;
        }
        if file.is_some_and(|file| file.metadata().is_ok_and(|metadata| metadata.len() == 0)) {
            return Err(DbErr::Conn(RuntimeErr::Internal(format!(
                "{} is empty",
                file_name.display()
            ))));
        }
        // Read-only, so that reading a backup never changes it: SQLite would
        // otherwise roll back a journal beside the database, or apply a
        // write-ahead log to it (#132). Rolling back a journal can also
        // delete the file the journal names as its "super-journal": any file
        // before SQLite 3.54, and since then one named and filled like a
        // super-journal. For a database in write-ahead log
        // mode, SQLite still adds a `-shm` file and an empty log if they are
        // missing, rebuilds a stale `-shm` file, and gives an empty log the
        // database's permissions. None of these hold anything from the
        // backup, and SQLite expects them there.
        #[expect(
            clippy::disallowed_methods,
            reason = "the file and the files beside it were checked with `open_backup_file` above"
        )]
        let options = SqliteConnectOptions::new()
            .filename(&file_name)
            .read_only(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            // SQLite interrupts a query once this returns false. It checks
            // only between its instructions, which `until_deadline` makes up
            // for.
            .after_connect(move |connection, _| {
                Box::pin(async move {
                    connection
                        .lock_handle()
                        .await?
                        .set_progress_handler(INSTRUCTIONS_PER_CHECK, move || {
                            processor_time() < deadline
                        });
                    Ok(())
                })
            })
            .connect_with(options)
            .await
            .map_err(|error| DbErr::Conn(RuntimeErr::SqlxError(Arc::new(error))))?;
        // SQLite reads the file only when a query runs. Read the schema now,
        // so that a database it cannot read is reported here. Reading it
        // also loads the statistics in tables such as `sqlite_stat1`, which
        // a crafted backup can make compute values that take days (#157).
        read_within(
            deadline,
            &file_name,
            query("SELECT count(*) FROM sqlite_master").execute(&pool),
        )
        .await?;
        check_names(&pool, &file_name, deadline).await?;
        Ok(Self {
            connection: SqlxSqliteConnector::from_sqlx_sqlite_pool(pool),
            deadline: Some(deadline),
        })
    }

    /// Returns whether `path` is a regular file long enough to hold the
    /// `SQLite` 3 header that does not start with it
    ///
    /// An encrypted backup's `Manifest.db` is such a file, while a decrypted
    /// one starts with the header. Anything that cannot be checked, such as a
    /// missing, short, or non-regular file, or a symbolic link, gives
    /// `false`, so that opening the database reports the actual problem.
    #[must_use]
    #[inline]
    pub fn has_non_sqlite_header(path: &Path) -> bool {
        let Ok(Some(mut file)) = open_backup_file(path) else {
            return false;
        };
        let mut header = [0_u8; 16];
        file.read_exact(&mut header)
            .is_ok_and(|()| &header != SQLITE_HEADER)
    }

    #[cfg(test)]
    #[must_use]
    #[inline]
    pub const fn new_from_connection(connection: SeaOrmConnection) -> Self {
        Self {
            connection,
            deadline: None,
        }
    }

    /// Runs `read`, which reads the database, and gives up on it once idig's
    /// processor time has passed the deadline, as `until_deadline` does
    ///
    /// # Errors
    ///
    /// Returns the error from `read`, or one that the deadline has passed
    #[inline]
    pub async fn within_limit<T>(
        &self,
        read: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let Some(deadline) = self.deadline else {
            return read.await;
        };
        until_deadline(deadline, read)
            .await
            .unwrap_or_else(|| Err(anyhow::anyhow!(TOO_LONG)))
    }

    #[must_use]
    #[inline]
    pub const fn get_connection(&self) -> &SeaOrmConnection {
        &self.connection
    }
}

/// Returns `path` in a form that `SQLite` always takes as a plain file name
///
/// sqlx opens databases with `SQLITE_OPEN_URI`, so `SQLite` reads a name that
/// starts with `file:` as a URI, with a query after `?`. An absolute path
/// never starts with `file:`.
fn plain_file_name(path: &Path) -> io::Result<PathBuf> {
    path::absolute(path)
}

/// Waits for `read` of the database at `file_name` until `deadline`, and
/// explains its error
async fn read_within<T>(
    deadline: Duration,
    file_name: &Path,
    read: impl Future<Output = Result<T, Error>>,
) -> Result<T, DbErr> {
    until_deadline(deadline, read)
        .await
        .ok_or_else(|| DbErr::Conn(RuntimeErr::Internal(TOO_LONG.to_owned())))?
        .map_err(|error| read_error(file_name, error))
}

/// A row of `sqlite_master`, as bytes
type SchemaRow = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);

/// Refuses the database at `file_name` if its schema holds a name that is
/// not valid UTF-8
///
/// sqlx 0.9 panics in its worker on such a table, column or type name, and
/// the query then ends as if it had found no rows. The names all come from
/// the schema, read here through expressions, for which sqlx looks up no
/// names. A database in UTF-16 would need its names converted before they
/// could be checked, so it is refused too. `SQLite` uses UTF-8 unless asked
/// otherwise.
async fn check_names(pool: &SqlitePool, file_name: &Path, deadline: Duration) -> Result<(), DbErr> {
    let refuse = |problem: &str| {
        DbErr::Conn(RuntimeErr::Internal(format!(
            "{} {problem}",
            file_name.display()
        )))
    };
    let encoding: Vec<u8> = read_within(
        deadline,
        file_name,
        query_scalar("PRAGMA encoding").fetch_one(pool),
    )
    .await?;
    if encoding != b"UTF-8" {
        return Err(refuse(
            "is encoded in UTF-16. idig reads only databases in UTF-8, which SQLite \
             uses unless asked otherwise.",
        ));
    }
    // Each column on its own: bytes that are not valid UTF-8 at the end of
    // one could be at the start of the next.
    let rows: Vec<SchemaRow> = read_within(
        deadline,
        file_name,
        query_as("SELECT CAST(name AS BLOB), CAST(tbl_name AS BLOB), CAST(sql AS BLOB) FROM sqlite_master")
            .fetch_all(pool),
    )
    .await?;
    if rows
        .iter()
        .flat_map(|(name, table, sql)| [name, table, sql])
        .flatten()
        .any(|text| str::from_utf8(text).is_err())
    {
        return Err(refuse(
            "holds a table, column or type name that is not valid UTF-8",
        ));
    }
    Ok(())
}

/// Explains `error` from the first read of the database at `file_name`
///
/// A read-only connection fails with `SQLITE_READONLY_ROLLBACK` when a
/// journal beside the database may hold a change that was never finished.
/// A read-write connection would roll it back, or delete the journal if it
/// turned out to hold none, but `SQLite` cannot tell which without writing,
/// nor when it cannot read the journal. `SQLite` looks for the journal beside
/// the file that links lead to, so that is the one named.
///
/// The error does not suggest rolling the journal back with another tool:
/// in a crafted backup, that could delete a file the journal names.
fn read_error(file_name: &Path, error: Error) -> DbErr {
    if let Error::Database(database_error) = &error
        && database_error.code().as_deref() == Some(SQLITE_READONLY_ROLLBACK)
    {
        let database = fs::canonicalize(file_name).unwrap_or_else(|_| file_name.to_path_buf());
        return DbErr::Conn(RuntimeErr::Internal(format!(
            "{name}-journal may hold an unfinished change to {name}, for example from \
             an interrupted backup, which SQLite would roll back before reading. idig \
             reads backups without changing them. If this is a backup that Finder made, \
             backing up the device again should finish or undo the change.",
            name = database.display()
        )));
    }
    if let Error::Database(database_error) = &error
        && database_error.code().as_deref() == Some(SQLITE_INTERRUPT)
    {
        return DbErr::Conn(RuntimeErr::Internal(TOO_LONG.to_owned()));
    }
    DbErr::Conn(RuntimeErr::SqlxError(Arc::new(error)))
}

/// Explains `error`, from reading a row, if the time limit interrupted the
/// query, or returns it
#[must_use]
#[inline]
pub fn explain_read_error(error: DbErr) -> anyhow::Error {
    let DbErr::Query(RuntimeErr::SqlxError(sqlx_error)) = &error else {
        return error.into();
    };
    let Error::Database(database_error) = sqlx_error.as_ref() else {
        return error.into();
    };
    if database_error.code().as_deref() == Some(SQLITE_INTERRUPT) {
        return anyhow::anyhow!(TOO_LONG);
    }
    error.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::stored_files::tests::without_blocking;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;
    use predicates::path;
    use sea_orm::sqlx::{Connection as _, SqliteConnection, raw_sql};
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    use std::process::Command;

    #[tokio::test]
    async fn test_open_accepts_any_file_name() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use sea_orm::{ConnectionTrait as _, DbBackend, Statement};
        let dir = TempDir::new()?;
        let original = dir.child("original.db");
        // Created through options too: a URL would break if `$TMPDIR` held `?`.
        let setup = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(original.path())
                    .create_if_missing(true),
            )
            .await?;
        raw_sql("CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');")
            .execute(&setup)
            .await?;
        setup.close().await;

        // Characters with a meaning in URLs, as in a backup folder's name
        for name in ["iPhone?old", "iPhone%41", "iPhone#1", "iPhone 2"] {
            let path = dir.child(name).child("Manifest.db");
            dir.child(name).create_dir_all()?;
            fs::copy(original.path(), path.path())?;

            let connection = DatabaseConnection::open(path.path()).await?;
            let row = connection
                .get_connection()
                .query_one_raw(Statement::from_string(
                    DbBackend::Sqlite,
                    "SELECT name FROM marker",
                ))
                .await?
                .context("no row")?;

            assert_eq!(row.try_get::<String>("", "name")?, "found", "{name}");
        }
        Ok(())
    }

    /// Opens a single connection to the database at `path`, creating it
    async fn connect_writer(path: &Path) -> anyhow::Result<SqliteConnection> {
        Ok(SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
        )
        .await?)
    }

    /// Copies each of `names` from `from` to `to`
    fn copy_files(from: &Path, to: &Path, names: &[&str]) -> anyhow::Result<()> {
        for name in names {
            fs::copy(from.join(name), to.join(name))?;
        }
        Ok(())
    }

    /// Returns the name, length and a hash of the contents of every entry in
    /// `dir`, sorted by name
    fn snapshot(dir: &Path) -> anyhow::Result<Vec<(String, usize, u64)>> {
        let mut entries = fs::read_dir(dir)?
            .map(|entry| {
                let entry = entry?;
                let contents = fs::read(entry.path())?;
                let mut hasher = DefaultHasher::new();
                contents.hash(&mut hasher);
                Ok((
                    entry.file_name().to_string_lossy().into_owned(),
                    contents.len(),
                    hasher.finish(),
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        entries.sort();
        Ok(entries)
    }

    /// Writes `Manifest.db` and `Manifest.db-journal` into `dir` as they are
    /// in the middle of a transaction whose change has reached the database
    async fn write_interrupted_change(dir: &Path) -> anyhow::Result<()> {
        let source = TempDir::new()?;
        let database = source.path().join("Manifest.db");
        let mut setup = connect_writer(&database).await?;
        raw_sql(
            "CREATE TABLE marker (name TEXT, data BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100)
             INSERT INTO marker SELECT 'before', zeroblob(1000) FROM n;",
        )
        .execute(&mut setup)
        .await?;
        setup.close().await?;
        // A cache of one page makes the change spill into the database file
        // before it is committed. The bundled SQLite puts the page caches of
        // a process's connections in one group, which evicts pages only once
        // the group as a whole is full. So while other tests' connections are
        // open, a connection that has read the pages may keep them all,
        // change them where they are, and never spill. This one has read
        // none, so it reads each page as it changes it, which spills the ones
        // changed before.
        let mut writer = connect_writer(&database).await?;
        raw_sql(
            "PRAGMA cache_size = 1;
             BEGIN;
             UPDATE marker SET name = 'after', data = randomblob(1000);",
        )
        .execute(&mut writer)
        .await?;
        // A copy taken now has the half-written database and its journal.
        copy_files(source.path(), dir, &["Manifest.db", "Manifest.db-journal"])?;
        raw_sql("ROLLBACK").execute(&mut writer).await?;
        writer.close().await?;
        // SQLite writes the journal's header once it has spilled, and rolls
        // back only a journal with one.
        let journal = fs::read(dir.join("Manifest.db-journal"))?;
        anyhow::ensure!(
            journal.first().is_some_and(|&byte| byte != 0),
            "the change did not reach the database file"
        );
        Ok(())
    }

    /// Reads `name` from the only row of `marker`, then closes the connection
    async fn read_marker(connection: DatabaseConnection) -> anyhow::Result<String> {
        use anyhow::Context as _;
        use sea_orm::{ConnectionTrait as _, DbBackend, Statement};
        let row = connection
            .get_connection()
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT name FROM marker",
            ))
            .await?
            .context("no row")?;
        connection.get_connection().close_by_ref().await?;
        Ok(row.try_get::<String>("", "name")?)
    }

    /// Reading a backup leaves its folder exactly as it was
    #[tokio::test]
    async fn test_open_leaves_the_database_unchanged() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let db = dir.child("Manifest.db");
        let mut writer = connect_writer(db.path()).await?;
        raw_sql("CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');")
            .execute(&mut writer)
            .await?;
        writer.close().await?;
        let before = snapshot(dir.path())?;

        let connection = DatabaseConnection::open(db.path()).await?;

        assert_eq!(read_marker(connection).await?, "found");
        assert_eq!(snapshot(dir.path())?, before);
        Ok(())
    }

    /// A journal beside the database holds a change that was never finished,
    /// for example by an interrupted backup. `SQLite` would roll it back into
    /// the database when reading it, so it is reported and left as it is.
    #[tokio::test]
    async fn test_open_reports_an_unfinished_change_without_rolling_it_back() -> anyhow::Result<()>
    {
        let backup = TempDir::new()?;
        write_interrupted_change(backup.path()).await?;
        let before = snapshot(backup.path())?;

        let result = DatabaseConnection::open(&backup.path().join("Manifest.db")).await;

        let error = result.err().map_or_default(|error| error.to_string());
        assert!(error.contains("Manifest.db-journal"), "{error}");
        assert!(error.contains("unfinished change"), "{error}");
        assert_eq!(snapshot(backup.path())?, before);
        Ok(())
    }

    /// The end of a name that `SQLite` 3.54 and later take for a
    /// "super-journal": `-mj` and 9 hex digits, the 7th of them a 9
    const SUPER_JOURNAL_SUFFIX: &str = "-mj000000900";

    /// Writes a `Manifest.db` into `dir`, and a journal beside it that holds
    /// no pages but names `super_journal` as its "super-journal"
    ///
    /// `super_journal` lists the journal, as `SQLite` 3.54 and later require
    /// before they delete it. They also require its name to end in
    /// `SUPER_JOURNAL_SUFFIX`.
    async fn write_journal_naming(dir: &Path, super_journal: &Path) -> anyhow::Result<()> {
        use std::ffi::c_char;
        const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
        let mut writer = connect_writer(&dir.join("Manifest.db")).await?;
        raw_sql("CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');")
            .execute(&mut writer)
            .await?;
        writer.close().await?;
        // The journal ends with the name, its length, its checksum and the
        // magic number. SQLite sums the name as C `char`s, which are signed
        // on some platforms.
        let name = super_journal.as_os_str().as_encoded_bytes();
        let checksum = name.iter().fold(0_u32, |sum, &byte| {
            sum.wrapping_add(i32::from(c_char::from_ne_bytes([byte])).cast_unsigned())
        });
        let mut journal = JOURNAL_MAGIC.to_vec();
        journal.resize(512, 0);
        journal.extend_from_slice(name);
        journal.extend_from_slice(&u32::try_from(name.len())?.to_be_bytes());
        journal.extend_from_slice(&checksum.to_be_bytes());
        journal.extend_from_slice(&JOURNAL_MAGIC);
        fs::write(dir.join("Manifest.db-journal"), journal)?;
        // SQLite compares the name with the journal's, after following
        // links, as `/var` is on macOS.
        let mut listed = fs::canonicalize(dir)?
            .join("Manifest.db-journal")
            .into_os_string()
            .into_encoded_bytes();
        listed.push(0);
        fs::write(super_journal, listed)?;
        Ok(())
    }

    /// A journal can name a "super-journal", which `SQLite` deletes after
    /// rolling the journal back. Before 3.54, a crafted backup could use this
    /// to delete any file you can delete. 3.54 deletes only a file named like
    /// a super-journal that lists the journal, but the journal must still
    /// never be rolled back.
    #[tokio::test]
    async fn test_open_never_deletes_a_file_that_a_journal_names() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        // First check that SQLite honours the journal in this environment:
        // writing to the database rolls it back and deletes the file.
        let control = dir.child(format!("control{SUPER_JOURNAL_SUFFIX}"));
        let control_backup = dir.child("control");
        control_backup.create_dir_all()?;
        write_journal_naming(control_backup.path(), control.path()).await?;
        control.assert(path::exists());
        let mut writer = connect_writer(&control_backup.path().join("Manifest.db")).await?;
        raw_sql("SELECT count(*) FROM marker")
            .execute(&mut writer)
            .await?;
        writer.close().await?;
        control.assert(path::missing());
        let target = dir.child(format!("notes{SUPER_JOURNAL_SUFFIX}"));
        let backup = dir.child("backup");
        backup.create_dir_all()?;
        write_journal_naming(backup.path(), target.path()).await?;
        let before = fs::read(target.path())?;

        let result = DatabaseConnection::open(&backup.path().join("Manifest.db")).await;

        let error = result.err().map_or_default(|error| error.to_string());
        assert!(error.contains("may hold an unfinished change"), "{error}");
        assert_eq!(fs::read(target.path())?, before);
        Ok(())
    }

    /// A database in UTF-16 is refused, as its names would need converting
    /// before they could be checked for sqlx
    #[tokio::test]
    async fn test_open_refuses_a_database_in_utf16() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("Manifest.db");
        let mut writer = connect_writer(&path).await?;
        raw_sql("PRAGMA encoding = 'UTF-16le'; CREATE TABLE Files (fileID TEXT);")
            .execute(&mut writer)
            .await?;
        writer.close().await?;

        let result = DatabaseConnection::open(&path).await;

        let error = result.err().map_or_default(|error| error.to_string());
        assert!(error.contains("is encoded in UTF-16"), "{error}");
        Ok(())
    }

    /// An empty database holds no backup's file list. `SQLite` would delete a
    /// write-ahead log beside it when reading it, even read-only, so it is
    /// refused before `SQLite` opens it.
    #[tokio::test]
    async fn test_open_refuses_an_empty_database_without_touching_its_log() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        dir.child("Manifest.db").touch()?;
        dir.child("Manifest.db-wal")
            .write_binary(b"committed changes")?;
        let before = snapshot(dir.path())?;

        let result = DatabaseConnection::open(&dir.path().join("Manifest.db")).await;

        let error = result.err().map_or_default(|error| error.to_string());
        assert!(error.contains("is empty"), "{error}");
        assert_eq!(snapshot(dir.path())?, before);
        Ok(())
    }

    /// A backup folder may be a link, for example to an external drive.
    /// `SQLite` looks for the journal beside the file that links lead to, so
    /// that is the journal the error names.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_open_names_the_journal_in_a_linked_backup_folder() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;
        let target = TempDir::new()?;
        write_interrupted_change(target.path()).await?;
        let links = TempDir::new()?;
        let backup = links.path().join("backup");
        symlink(target.path(), &backup)?;

        let result = DatabaseConnection::open(&backup.join("Manifest.db")).await;

        let error = result.err().map_or_default(|error| error.to_string());
        let journal = fs::canonicalize(target.path().join("Manifest.db-journal"))?;
        assert!(error.contains(&journal.display().to_string()), "{error}");
        Ok(())
    }

    /// `SQLite` also opens the files beside the database, and would wait for
    /// a writer to open a pipe at the journal. Finder stores only regular
    /// files there, so a pipe or a link is refused before `SQLite` opens
    /// anything.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_open_refuses_what_finder_does_not_store_beside_the_database() -> anyhow::Result<()>
    {
        use std::os::unix::fs::symlink;
        use tokio::runtime::Builder;
        let elsewhere = TempDir::new()?;
        let elsewhere_file = elsewhere.child("file");
        elsewhere_file.write_str("data")?;
        for (suffix, pipe) in [("-journal", true), ("-wal", false), ("-shm", false)] {
            let dir = TempDir::new()?;
            let database = dir.path().join("Manifest.db");
            let mut writer = connect_writer(&database).await?;
            raw_sql("CREATE TABLE marker (value TEXT)")
                .execute(&mut writer)
                .await?;
            writer.close().await?;
            let beside = dir.path().join(format!("Manifest.db{suffix}"));
            if pipe {
                assert!(Command::new("mkfifo").arg(&beside).status()?.success());
            } else {
                symlink(elsewhere_file.path(), &beside)?;
            }

            // Opening a pipe without a writer would block forever, and with
            // it the runtime that runs the test.
            let error = without_blocking(move || -> anyhow::Result<String> {
                let runtime = Builder::new_current_thread().enable_all().build()?;
                Ok(runtime
                    .block_on(DatabaseConnection::open(&database))
                    .err()
                    .map_or_default(|error| error.to_string()))
            })??;

            let expected = if pipe {
                "is not a regular file"
            } else {
                "is a symbolic link"
            };
            assert!(error.contains(expected), "{suffix}: {error}");
        }
        elsewhere_file.assert("data");
        Ok(())
    }

    /// A crafted backup could store a link to another database of yours at
    /// `Manifest.db`. It is refused before `SQLite` opens it, which would also
    /// read the journal beside the link's target (#145).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_open_refuses_a_linked_database() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;
        let target = TempDir::new()?;
        write_interrupted_change(target.path()).await?;
        let before = snapshot(target.path())?;
        let backup = TempDir::new()?;
        symlink(
            target.path().join("Manifest.db"),
            backup.path().join("Manifest.db"),
        )?;

        let result = DatabaseConnection::open(&backup.path().join("Manifest.db")).await;

        let error = result.err().map_or_default(|error| error.to_string());
        assert!(error.contains("is a symbolic link"), "{error}");
        assert_eq!(snapshot(target.path())?, before);
        Ok(())
    }

    /// Changes in a write-ahead log beside the database are read, and the log
    /// is not written back into the database. `SQLite` may add a `-shm` file,
    /// which only coordinates readers.
    #[tokio::test]
    async fn test_open_reads_a_write_ahead_log_without_applying_it() -> anyhow::Result<()> {
        let source = TempDir::new()?;
        let backup = TempDir::new()?;
        let mut writer = connect_writer(&source.path().join("Manifest.db")).await?;
        raw_sql(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE marker (name TEXT);
             INSERT INTO marker VALUES ('in the log');",
        )
        .execute(&mut writer)
        .await?;
        // Copied while the writer is open, before closing it applies the log.
        copy_files(
            source.path(),
            backup.path(),
            &["Manifest.db", "Manifest.db-wal"],
        )?;
        writer.close().await?;
        let before = snapshot(backup.path())?;

        let connection = DatabaseConnection::open(&backup.path().join("Manifest.db")).await?;

        assert_eq!(read_marker(connection).await?, "in the log");
        let after = snapshot(backup.path())?
            .into_iter()
            .filter(|(name, _, _)| name != "Manifest.db-shm")
            .collect::<Vec<_>>();
        assert_eq!(after, before);
        Ok(())
    }

    /// A database in write-ahead log mode that was closed cleanly has no log
    /// beside it. `SQLite` adds an empty log and a `-shm` file to read it,
    /// which hold nothing from the database, and leaves it unchanged.
    #[tokio::test]
    async fn test_open_reads_a_database_in_write_ahead_log_mode() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let db = dir.child("Manifest.db");
        let mut writer = connect_writer(db.path()).await?;
        raw_sql(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE marker (name TEXT);
             INSERT INTO marker VALUES ('found');",
        )
        .execute(&mut writer)
        .await?;
        writer.close().await?;
        let before = snapshot(dir.path())?;

        let connection = DatabaseConnection::open(db.path()).await?;

        assert_eq!(read_marker(connection).await?, "found");
        let after = snapshot(dir.path())?;
        assert_eq!(after.first(), before.first());
        let names = after
            .iter()
            .map(|(name, _, _)| name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["Manifest.db", "Manifest.db-shm", "Manifest.db-wal"]);
        assert_eq!(after.get(2).map(|(_, len, _)| *len), Some(0));
        Ok(())
    }

    /// A backup in a folder that cannot be written to, such as a read-only
    /// volume, can still be read
    #[cfg(unix)]
    #[tokio::test]
    async fn test_open_reads_a_database_in_a_read_only_folder() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let parent = TempDir::new()?;
        let dir = parent.child("backup");
        dir.create_dir_all()?;
        let db = dir.child("Manifest.db");
        let mut writer = connect_writer(db.path()).await?;
        raw_sql("CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');")
            .execute(&mut writer)
            .await?;
        writer.close().await?;
        fs::set_permissions(db.path(), fs::Permissions::from_mode(0o400))?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500))?;

        let read = match DatabaseConnection::open(db.path()).await {
            Ok(connection) => read_marker(connection).await,
            Err(error) => Err(error.into()),
        };
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;

        assert_eq!(read?, "found");
        Ok(())
    }

    #[test]
    fn test_plain_file_name_is_never_a_uri() -> anyhow::Result<()> {
        // A relative path such as `-b 'file:backup.db?old'` would otherwise
        // be read by SQLite as a URI naming `backup.db`.
        let name = plain_file_name(Path::new("file:backup.db?old/Manifest.db"))?;

        assert!(name.is_absolute());
        assert!(name.ends_with("file:backup.db?old/Manifest.db"));
        Ok(())
    }

    #[test]
    fn test_has_non_sqlite_header() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let plaintext = dir.child("plain.db");
        plaintext.write_binary(b"SQLite format 3\0rest of the page")?;
        let encrypted = dir.child("encrypted.db");
        encrypted.write_binary(&[
            0x17, 0xd5, 0xd8, 0xa7, 0xf4, 0xb2, 0x94, 0x7e, 0x21, 0x11, 0xb4, 0xab, 0x29, 0xbd,
            0xaa, 0x92, 0x00,
        ])?;

        assert!(!DatabaseConnection::has_non_sqlite_header(plaintext.path()));
        assert!(DatabaseConnection::has_non_sqlite_header(encrypted.path()));
        Ok(())
    }

    #[test]
    fn test_has_non_sqlite_header_is_inconclusive_for_incomplete_files() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let empty = dir.child("empty.db");
        empty.touch()?;
        let short = dir.child("short.db");
        short.write_binary(&[0x17, 0xd5, 0xd8])?;
        let directory = dir.child("directory.db");
        directory.create_dir_all()?;

        for path in [
            empty.path(),
            short.path(),
            directory.path(),
            &dir.path().join("missing.db"),
        ] {
            assert!(
                !DatabaseConnection::has_non_sqlite_header(path),
                "{}",
                path.display()
            );
        }
        Ok(())
    }

    /// A link is not followed, even to a file that is not `SQLite`, so that
    /// opening the database reports the link
    #[cfg(unix)]
    #[test]
    fn test_has_non_sqlite_header_does_not_follow_links() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new()?;
        let encrypted = dir.child("encrypted.db");
        encrypted.write_binary(&[0x17; 17])?;
        let link = dir.path().join("link.db");
        symlink(encrypted.path(), &link)?;

        assert!(DatabaseConnection::has_non_sqlite_header(encrypted.path()));
        assert!(!DatabaseConnection::has_non_sqlite_header(&link));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_has_non_sqlite_header_does_not_block_on_pipes() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let pipe = dir.path().join("pipe.db");
        assert!(Command::new("mkfifo").arg(&pipe).status()?.success());

        // Opening a pipe without a writer would block forever.
        assert!(!without_blocking(move || {
            DatabaseConnection::has_non_sqlite_header(&pipe)
        })?);
        Ok(())
    }

    /// `SQLite` interrupts a query once idig's processor time has passed the
    /// deadline, which the search reports as such (#157)
    ///
    /// The query reads `Files` without `within_limit`, so only `SQLite`'s own
    /// check can stop it.
    #[tokio::test]
    async fn test_open_interrupts_a_query_that_runs_too_long() -> anyhow::Result<()> {
        use sea_orm::{ConnectionTrait as _, DbBackend, Statement};
        use tokio::time::timeout;
        let dir = TempDir::new()?;
        let path = dir.child("Manifest.db");
        let mut writer = connect_writer(path.path()).await?;
        raw_sql(
            "CREATE VIEW Files AS \
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT i FROM n",
        )
        .execute(&mut writer)
        .await?;
        writer.close().await?;

        let connection =
            DatabaseConnection::open_within(path.path(), Duration::from_secs(1)).await?;
        // Only a safety net, so that a failing test ends before cargo-mutants
        // gives up on it.
        let count = timeout(
            Duration::from_secs(10),
            connection
                .get_connection()
                .query_one_raw(Statement::from_string(
                    DbBackend::Sqlite,
                    "SELECT count(*) FROM Files",
                )),
        )
        .await?;

        let error = count
            .err()
            .map(|error| explain_read_error(error).to_string());
        assert_eq!(error.as_deref(), Some(TOO_LONG));
        Ok(())
    }

    /// Opening gives up on statistics that take too long to load (#157)
    ///
    /// Reading the schema loads `sqlite_stat1`, which is changed so that
    /// loading it computes a single call of `instr` that compares about 10^13
    /// bytes, which takes minutes. `SQLite` checks the deadline only between
    /// instructions, so only the check while waiting can end the open before
    /// the safety net.
    #[tokio::test]
    async fn test_open_gives_up_on_statistics_that_take_too_long() -> anyhow::Result<()> {
        use tokio::time::timeout;
        let dir = TempDir::new()?;
        let path = dir.child("Manifest.db");
        let mut writer = connect_writer(path.path()).await?;
        raw_sql(
            "CREATE TABLE marker (name TEXT);
             CREATE INDEX marker_name ON marker (name);
             INSERT INTO marker VALUES ('found');
             ANALYZE;
             PRAGMA writable_schema = ON;
             UPDATE sqlite_master SET sql = 'CREATE TABLE sqlite_stat1 (tbl, idx, stat \
             GENERATED ALWAYS AS (instr(printf(''%.*c'', 6000000, ''a''), \
             printf(''%.*c'', 3000000, ''a'') || ''b'')) VIRTUAL)' \
             WHERE name = 'sqlite_stat1';",
        )
        .execute(&mut writer)
        .await?;
        writer.close().await?;

        // Only a safety net, so that a failing test ends before cargo-mutants
        // gives up on it.
        let result = timeout(
            Duration::from_secs(10),
            DatabaseConnection::open_within(path.path(), Duration::from_secs(1)),
        )
        .await?;

        assert_eq!(
            result.err().map(|error| error.to_string()),
            Some(format!("Connection Error: {TOO_LONG}"))
        );
        Ok(())
    }

    /// An interrupt while the database is opened is reported as such (#157)
    ///
    /// `SQLite` interrupts a query itself when its own check finds that the
    /// deadline has passed before the check while waiting does. That race
    /// cannot be arranged here, so the error comes from a connection that
    /// interrupts every query.
    #[tokio::test]
    async fn test_read_error_explains_an_interrupt() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let path = dir.child("Manifest.db");
        let mut connection = connect_writer(path.path()).await?;
        connection
            .lock_handle()
            .await?
            .set_progress_handler(1, || false);

        let interrupted = query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000) \
             SELECT count(*) FROM n",
        )
        .execute(&mut connection)
        .await;

        let error = interrupted
            .err()
            .map(|error| read_error(path.path(), error).to_string());
        assert_eq!(error, Some(format!("Connection Error: {TOO_LONG}")));
        Ok(())
    }
}
