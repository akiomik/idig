use super::private_copy::{
    CopyDir, CopyError, DATABASE_LOCKS, PrivateCopy, SHM_LOCKS, copy, has_room, locked_for_writing,
    names_a_super_journal, needed,
};
use crate::application::stored_files::{BackupDir, open_backup_file};
use crate::infrastructure::private_files::DIRECTORY_DATABASE;
use anyhow::Context as _;
use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;
use rusqlite::{Connection, ErrorCode, OpenFlags, ffi};
use rustix::fs::{SeekFrom, seek};
use rustix::io::Errno;
use rustix::time::{ClockId, clock_gettime};
use std::cmp::Ordering;
use std::convert::Infallible;
use std::fs;
use std::io::{self, Read as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::panic;
use std::path::{self, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::interval;

/// The first 16 bytes of every `SQLite` 3 database file
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// The name of a backup's file list, in its directory
const DATABASE: &str = "Manifest.db";

/// The files that `SQLite` keeps beside a database, by suffix: a rollback
/// journal, a write-ahead log, and the log's shared-memory index
const FILES_BESIDE: [&str; 3] = ["-journal", "-wal", "-shm"];

/// The files beside a database that hold changes to it, by suffix
///
/// With neither beside it, the database alone holds all its rows, and is
/// read in place. A `-shm` file only coordinates readers and writers of the
/// log (#234).
const LOGS: [&str; 2] = ["-journal", "-wal"];

/// How much processor time idig may spend reading a backup's Manifest.db,
/// from when it is opened
///
/// A crafted Manifest.db can make a query run until it is stopped (#157).
/// `Files` can have columns computed each time they are read, and a single
/// call of `instr`, `replace` or `trim` on long values can take days.
/// Checking the schema for all of these is fragile, as `SQLite` prepares
/// and connects other objects while it answers. So reading gives up once
/// idig has spent this much processor time since it opened the database.
/// Opening a Manifest.db of a million files and listing every file in it
/// takes about five seconds of it on a recent Mac, so the limit leaves
/// about sixty times as much room. A real backup that is far larger, or a
/// slow computer, should not reach it.
///
/// Time spent waiting for the disk does not count, so a large backup on a
/// slow disk or a network share is read as before.
///
/// The limit bounds time, not memory. Memory is bounded by [`LIMITS`], by
/// [`HEAP_LIMIT`], and by the size of the file for what a search keeps
/// (#169). It covers only the queries, not the property lists that idig
/// parses from what they return, such as each file's `file` value (#170).
const READ_TIME_LIMIT: Duration = Duration::from_secs(300);

/// How many `SQLite` instructions run between its checks of the time limit
const INSTRUCTIONS_PER_CHECK: i32 = 1000;

/// How often a read checks the time limit while it waits for `SQLite`
const WAIT_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Why reading Manifest.db was stopped
pub(super) const TOO_LONG: &str = "Reading Manifest.db was stopped, as it took far more processor time \
                        than a backup needs. A crafted backup can make it run until it is \
                        stopped.";

/// Limits on what the database may hold, following `SQLite`'s advice for
/// databases from someone else (<https://www.sqlite.org/security.html>)
///
/// Finder's `Manifest.db` has two tables of at most five columns, a few
/// indexes, and rows of a path and a keyed archive of a few KiB. Each limit
/// leaves room for far more, while a crafted file that goes past one fails
/// to open or to be read, rather than making `SQLite` use memory or time in
/// proportion to it:
/// - the length of a value: 16 MiB;
/// - the length of a statement, including those of the schema: 1 MiB;
/// - the number of columns in a table, an index or a result: 100;
/// - the depth of an expression, as in a column computed from others: 100.
///   A search has at most four conditions, so its own query needs about ten;
/// - the number of tables, indexes and triggers in the schema: 1000;
/// - no attached databases. idig attaches none, and this keeps it so.
const LIMITS: [(Limit, i32); 6] = [
    (Limit::SQLITE_LIMIT_LENGTH, 16 << 20),
    (Limit::SQLITE_LIMIT_SQL_LENGTH, 1 << 20),
    (Limit::SQLITE_LIMIT_COLUMN, 100),
    (Limit::SQLITE_LIMIT_EXPR_DEPTH, 100),
    (Limit::SQLITE_LIMIT_SCHEMA, 1000),
    (Limit::SQLITE_LIMIT_ATTACHED, 0),
];

/// The most memory, in bytes, that `SQLite` may hold at once in idig
///
/// Reading Finder's `Manifest.db` takes a few MiB of it: the page cache, the
/// schema, and the row being read. A crafted file can make `SQLite` hold far
/// more, as its pages can share their contents: statistics that are loaded
/// with the schema, such as the samples in `sqlite_stat4`, or what `SQLite`
/// collects to answer a query. Past the limit, reading fails with "out of
/// memory" instead (#169). It leaves room for several values of the length
/// that [`LIMITS`] allows. It holds for the whole process, which opens one
/// database.
///
/// The rows that a search keeps are idig's own memory, which this does not
/// bound. `FileRepositoryImpl` bounds them by the size of the file.
const HEAP_LIMIT: i64 = 256 << 20;

/// Settings that make a crafted database fail to open or to be read,
/// rather than run code of its own, following `SQLite`'s advice
///
/// - Defensive mode refuses statements that can corrupt the file, such as
///   writes to the schema. idig makes no write anyway: it opens a backup's
///   database read-only, or a private copy of it, where `query_only`
///   refuses every statement that writes.
/// - Views are refused: a backup's `Files` is a table, and a view in its
///   place made a query that never ends (#148, #153), or one that ended
///   early (#194). Triggers are refused too. They run only on writes, which
///   idig never makes.
/// - The schema is not trusted, so that functions and virtual tables that
///   `SQLite` does not mark as harmless cannot be used from it.
/// - A name in double quotes in idig's own statements must name a column.
///   Otherwise `SQLite` would read it as a string, and a `Files` table that
///   lacks a column would give the column's name as each row's value
///   (#252). `DQS_DDL` is left as it is: it applies only to statements that
///   create the schema, and idig runs none. `SQLite` reads a stored schema
///   with double-quoted strings allowed, whatever it says.
const DB_CONFIG: [(DbConfig, bool); 5] = [
    (DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true),
    (DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false),
    (DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false),
    (DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false),
    (DbConfig::SQLITE_DBCONFIG_DQS_DML, false),
];

/// Runs `read`, which reads the database, and gives up on it once idig's
/// processor time has passed `deadline`, giving `None`
///
/// `SQLite` checks the deadline itself, but only between its instructions,
/// and a single instruction can take days (#157): a call of `instr`,
/// `replace` or `trim` on long values. So this also checks the deadline
/// while `read` waits for `SQLite`, and then gives up without waiting for the
/// instruction to end. `SQLite` goes on until it does, and stops at its next
/// check. idig exits on the error, which ends it.
async fn until_deadline<T>(deadline: Duration, read: impl Future<Output = T>) -> Option<T> {
    let passed = async {
        let mut checks = interval(WAIT_CHECK_INTERVAL);
        while processor_time() < deadline {
            checks.tick().await;
        }
    };
    // `read` comes first, so that it wins if both are ready.
    tokio::select! {
        biased;
        output = read => Some(output),
        () = passed => None,
    }
}

/// The processor time that idig has used, on all its threads
pub(super) fn processor_time() -> Duration {
    let time = clock_gettime(ClockId::ProcessCPUTime);
    // Neither is negative: the clock counts up from when idig started.
    Duration::from_secs(u64::try_from(time.tv_sec).unwrap_or_default()).saturating_add(
        Duration::from_nanos(u64::try_from(time.tv_nsec).unwrap_or_default()),
    )
}

/// Why a read of the database gave no result
#[derive(Debug)]
enum Failure {
    /// idig's processor time passed the deadline while it waited
    TooLong,
    /// The read failed, as `SQLite` or the read itself reported
    Read(anyhow::Error),
}

/// Runs `job` on a thread of its own, and waits for its result until idig's
/// processor time passes `deadline`
///
/// The thread is what lets idig give up on an instruction that `SQLite`
/// cannot interrupt (#157): this waits for it, and checks the deadline
/// while it waits. Once the deadline has passed, the thread is left
/// running, and ends when idig exits. #196 proposed running the query on
/// the calling thread, which could not give up on such an instruction.
///
/// A panic in `job` is a panic here too, so that a failed read can never
/// look like one that found nothing (#196).
async fn on_worker<T: Send + 'static>(
    deadline: Duration,
    job: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Failure> {
    let (sender, receiver) = oneshot::channel();
    // Not a task of the runtime, which would wait for the job at shutdown.
    let worker = thread::Builder::new()
        .name("Manifest.db".to_owned())
        .spawn(move || {
            // Nothing waits for the result once the deadline has passed.
            drop(sender.send(job()));
        })
        .map_err(|error| {
            Failure::Read(anyhow::Error::new(error).context("Failed to start reading Manifest.db"))
        })?;
    match until_deadline(deadline, receiver).await {
        None => Err(Failure::TooLong),
        Some(Ok(result)) => result.map_err(Failure::Read),
        // The thread ended without sending its result, so `job` panicked.
        Some(Err(_)) => match worker.join() {
            Err(payload) => panic::resume_unwind(payload),
            Ok(()) => Err(Failure::Read(anyhow::anyhow!(
                "Reading Manifest.db ended without a result"
            ))),
        },
    }
}

/// A backup's `Manifest.db`, open for reading
///
/// It can only be read through [`DatabaseConnection::read`], which runs
/// every query under the time limit.
pub struct DatabaseConnection {
    /// The connection, which only worker threads use, one at a time
    connection: Arc<Mutex<Connection>>,
    /// The processor time of idig after which reading gives up
    deadline: Duration,
    /// The database's file name, as messages name it
    file_name: PathBuf,
    /// How many bytes of the database and its write-ahead log held data
    stored_bytes: u64,
    /// The backup's database, if `SQLite` reads it in place, which every
    /// read then checks for changes
    in_place: Option<InPlace>,
    /// The private copy that `SQLite` reads, if it reads one, kept to be
    /// removed after the connection is closed: fields are dropped in order.
    /// A worker thread that the time limit left behind may still hold the
    /// connection, and make a file in the copy's directory after it is
    /// removed, which then stays.
    _copy: Option<PrivateCopy>,
}

impl DatabaseConnection {
    /// Opens the `Manifest.db` of `backup`, through the backup's directory
    ///
    /// With neither a `-wal` nor a `-journal` beside it, as Finder leaves a
    /// backup, `SQLite` reads the file that `backup` opened, in place, and
    /// ignores everything beside it (#198, #234). With one of them, `SQLite`
    /// reads a copy of the database and that file, in a directory of its own
    /// in the temporary directory, so that it can apply the change that the
    /// file holds without writing the backup. `copying` runs before the copy
    /// is made, as `main` then sets up what removes it if idig is stopped.
    /// With both, the backup is refused, as is a journal that names another
    /// file, which `SQLite` would look for and delete.
    ///
    /// Nothing may write the backup while idig reads it. `SQLite` reads it
    /// without locking it, so it cannot tell, and a database that is being
    /// written may give rows that do not match or an error. idig refuses a
    /// backup that it sees change:
    /// - read in place, each read checks afterwards that the database's size
    ///   and times have not changed, and that neither a `-wal` nor a
    ///   `-journal` has appeared;
    /// - read from a copy, it checks before copying that no other program
    ///   holds a lock that `SQLite` takes to write, and after copying that
    ///   neither file's size and times have changed.
    ///
    /// These are only checks: a change that keeps all of these the same is
    /// not seen, nor a writer that starts after the check. The backup itself
    /// is never written.
    ///
    /// Reading it gives up once idig has spent `READ_TIME_LIMIT` of processor
    /// time since it was opened, copying included.
    ///
    /// # Errors
    ///
    /// Returns an error if the backup has no `Manifest.db`, Finder would not
    /// store what is there or beside it, it cannot be opened, or `copying`
    /// fails
    ///
    /// # Panics
    ///
    /// Panics if opening the database panics
    #[inline]
    pub async fn open_backup(
        backup: &BackupDir,
        copying: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<Self> {
        Self::open_backup_with(backup, READ_TIME_LIMIT, copying, Hooks::none()).await
    }

    /// Opens the `Manifest.db` of `backup`, which reading gives up on once
    /// idig has spent `limit` of processor time since it was opened
    #[cfg(test)]
    pub(crate) async fn open_backup_within(
        backup: &BackupDir,
        limit: Duration,
    ) -> anyhow::Result<Self> {
        Self::open_backup_with(backup, limit, || Ok(()), Hooks::none()).await
    }

    /// Opens the `Manifest.db` of `backup` as [`Self::open_backup`] does,
    /// with `hooks` in place of what tests change
    async fn open_backup_with(
        backup: &BackupDir,
        limit: Duration,
        copying: impl FnOnce() -> anyhow::Result<()>,
        hooks: Hooks,
    ) -> anyhow::Result<Self> {
        let deadline = processor_time().saturating_add(limit);
        let file_name = backup.path().join(DATABASE);
        // Finder stores only regular files here, and `open_file` refuses
        // anything else, a link included.
        let Some(database) = backup.open_file(DATABASE)? else {
            anyhow::bail!(
                "Manifest.db not found in backup directory: {}",
                backup.path().display()
            );
        };
        let source = Source::of(database, file_name.clone())?;
        let mut beside = Vec::new();
        for suffix in FILES_BESIDE {
            let name = format!("{DATABASE}{suffix}");
            beside.push(backup.open_file(&name)?.map(|file| (suffix, file)));
        }
        let [journal, wal, shm] = <[_; 3]>::try_from(beside)
            .map_err(|_| anyhow::anyhow!("one file for each name beside the database"))?;
        // An empty file holds no backup's file list, and SQLite would delete
        // a write-ahead log beside it.
        if source.opened.size == 0 {
            anyhow::bail!("{} is empty", file_name.display());
        }
        let log = match (journal, wal) {
            (Some(_), Some(_)) => anyhow::bail!(
                "{} has both a -wal and a -journal beside it, which neither Finder nor a \
                 device leaves.",
                file_name.display()
            ),
            (Some((suffix, file)), None) | (None, Some((suffix, file))) => {
                let mut path = file_name.clone().into_os_string();
                path.push(suffix);
                Some((suffix, Source::of(file, PathBuf::from(path))?))
            }
            (None, None) => None,
        };
        let mut stored_bytes = source.data_size()?;
        if let Some((_, log)) = &log {
            stored_bytes = stored_bytes.saturating_add(log.data_size()?);
        }
        if log.is_none()
            && let Some(connection) =
                Self::open_in_place(backup, &source, deadline, stored_bytes, &hooks).await?
        {
            return Ok(connection);
        }
        let locked = locked_for_writing(&source.file, DATABASE_LOCKS)
            .with_context(|| format!("Failed to check {}", file_name.display()))?;
        let shm_locked = shm
            .map(|(_, shm)| locked_for_writing(&shm, SHM_LOCKS))
            .transpose()
            .with_context(|| format!("Failed to check {}-shm", file_name.display()))?;
        if locked || shm_locked == Some(true) {
            return Err(written(&file_name));
        }
        copying()?;
        let copy = PrivateCopy::create()?;
        check_room(&copy, &source, log.as_ref(), &*hooks.available)?;
        let dir = copy.dir().try_clone()?;
        let at = Arc::clone(&hooks.at);
        let connection = on_worker(deadline, move || {
            copy_and_open(&dir, &source, log.as_ref(), deadline, &*at)
        })
        .await
        .map_err(|failure| explain(&file_name, failure))?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            deadline,
            file_name,
            stored_bytes,
            in_place: None,
            _copy: Some(copy),
        })
    }

    /// Opens the database of `source`, from `backup`, in place, or gives
    /// `None` if `SQLite` cannot open it through `/dev/fd`
    ///
    /// Opening it there relies on how macOS opens `/dev/fd/N`, which idig
    /// is tested with only on the latest macOS. If an older one refuses it,
    /// the database is read from a copy instead, which needs no such name:
    /// slower, and with room for the copy, but read.
    async fn open_in_place(
        backup: &BackupDir,
        source: &Source,
        deadline: Duration,
        stored_bytes: u64,
        hooks: &Hooks,
    ) -> anyhow::Result<Option<Self>> {
        let file_name = source.path.clone();
        let in_place = InPlace {
            backup: backup.try_clone()?,
            database: source.try_clone_file()?,
            opened: source.opened,
        };
        let held = source.try_clone_file()?;
        let shown = file_name.clone();
        let at = Arc::clone(&hooks.at);
        let open = hooks.in_place;
        let connection = on_worker(deadline, move || {
            at(Moment::Opening);
            let connection = match open(&held) {
                Ok(connection) => connection,
                Err(error) if is_code(&error, ErrorCode::CannotOpen) => return Ok(None),
                Err(error) => return Err(error),
            };
            // SQLite has opened a descriptor of its own.
            drop(held);
            harden(connection, &shown, deadline).map(Some)
        })
        .await;
        // A change while the schema was read can make SQLite fail, and is
        // what to report then.
        in_place.check(&file_name)?;
        let Some(connection) = connection.map_err(|failure| explain(&file_name, failure))? else {
            return Ok(None);
        };
        Ok(Some(Self {
            connection: Arc::new(Mutex::new(connection)),
            deadline,
            file_name,
            stored_bytes,
            in_place: Some(in_place),
            _copy: None,
        }))
    }

    /// Opens the `SQLite` database at `path`, such as the decrypted copy of
    /// an encrypted backup's `Manifest.db`
    ///
    /// The path is passed as an absolute file name, so characters such as
    /// `?`, `#` and `%` in folder names need no escaping.
    ///
    /// Reading it gives up once idig has spent `READ_TIME_LIMIT` of processor
    /// time since it was opened.
    ///
    /// # Errors
    ///
    /// Returns an error if the path cannot be made absolute or the database
    /// cannot be opened
    ///
    /// # Panics
    ///
    /// Panics if opening the database panics
    #[inline]
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        Self::open_within(path, READ_TIME_LIMIT).await
    }

    /// Opens the `SQLite` database at `path`, which reading gives up on once
    /// idig has spent `limit` of processor time since it was opened
    pub(crate) async fn open_within(path: &Path, limit: Duration) -> anyhow::Result<Self> {
        let deadline = processor_time().saturating_add(limit);
        let file_name = plain_file_name(path)
            .with_context(|| format!("Failed to resolve {}", path.display()))?;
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
        let database = open_backup_file(&file_name)?;
        let mut stored_bytes = database
            .as_ref()
            .map(|file| data_size(file, &file_name))
            .transpose()?
            .unwrap_or_default();
        for suffix in FILES_BESIDE {
            let mut beside = file_name.clone().into_os_string();
            beside.push(suffix);
            let beside = PathBuf::from(beside);
            // Only the log holds pages of the database. SQLite refuses to
            // read past a journal that holds a change, as `explain` says.
            if let Some(file) = open_backup_file(&beside)?
                && suffix == "-wal"
            {
                stored_bytes = stored_bytes.saturating_add(data_size(&file, &beside)?);
            }
        }
        if let Some(file) = &database
            && size_of(file, &file_name)? == 0
        {
            anyhow::bail!("{} is empty", file_name.display());
        }
        let opened = file_name.clone();
        let connection = on_worker(deadline, move || {
            let connection = open_by_path(&opened)?;
            harden(connection, &opened, deadline)
        })
        .await
        .map_err(|failure| explain(&file_name, failure))?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            deadline,
            file_name,
            stored_bytes,
            in_place: None,
            _copy: None,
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

    /// Wraps `connection`, which tests have made, with no time limit, no
    /// limit on what it holds, and none of the settings of
    /// [`DatabaseConnection::open`]
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_connection(connection: Connection) -> Self {
        Self {
            connection: Arc::new(Mutex::new(connection)),
            deadline: Duration::MAX,
            file_name: PathBuf::from(":memory:"),
            stored_bytes: u64::MAX,
            in_place: None,
            _copy: None,
        }
    }

    /// How many bytes of the database and its write-ahead log held data when
    /// it was opened, without the holes of a sparse file
    ///
    /// Each value that a query of a table reads is stored in them, so the
    /// values that it returns from one table add up to less than this,
    /// unless the file is damaged or crafted. A log that `SQLite` does not
    /// use counts too, for what it holds.
    #[must_use]
    #[inline]
    pub const fn stored_bytes(&self) -> u64 {
        self.stored_bytes
    }

    /// Runs `read` on the connection, on a thread of its own, and gives up
    /// on it once idig's processor time has passed the deadline
    ///
    /// This is the only way to read the database, so that every query runs
    /// under the time limit (#157). `read` returns only once it has read
    /// all it needs, so that a read that stopped early is an error, never a
    /// shorter result (#194). An error from `SQLite` is a failure of the
    /// whole read: `read` keeps what it finds wrong with a single row in its
    /// result instead (#148).
    ///
    /// # Errors
    ///
    /// Returns the error from `read`, or one that the deadline has passed.
    /// For a database read in place, returns an error instead if it changed
    /// while it was read, as [`DatabaseConnection::open_backup`] says.
    ///
    /// # Panics
    ///
    /// Panics if `read` panics
    #[inline]
    pub async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let connection = Arc::clone(&self.connection);
        let result = on_worker(self.deadline, move || {
            // A read that panicked ended idig, or the test that ran it.
            let connection = connection.lock().unwrap_or_else(PoisonError::into_inner);
            read(&connection)
        })
        .await;
        // Checked whatever the result, as a change can be why a read failed.
        if let Some(in_place) = &self.in_place {
            in_place.check(&self.file_name)?;
        }
        result.map_err(|failure| explain(&self.file_name, failure))
    }
}

/// A backup's `Manifest.db` that `SQLite` reads in place, without locking
/// it, and what it was like when it was opened
#[derive(Debug)]
struct InPlace {
    /// The backup's directory, to look for files beside the database
    backup: BackupDir,
    /// The database, as `backup` opened it
    database: fs::File,
    /// What the database was like before `SQLite` opened it
    opened: Stamp,
}

impl InPlace {
    /// Fails if the database at `file_name` has changed since it was opened,
    /// or a `-wal` or `-journal` is now beside it
    ///
    /// Anything at all at either name counts, also something that cannot be
    /// opened. `SQLite` would not read it, as it reads the database without
    /// looking beside it, but a writer may have made it.
    fn check(&self, file_name: &Path) -> anyhow::Result<()> {
        let unchanged = Stamp::of(&self.database, file_name)? == self.opened;
        let alone = LOGS.iter().all(|suffix| {
            matches!(
                self.backup.open_file(&format!("{DATABASE}{suffix}")),
                Ok(None)
            )
        });
        if unchanged && alone {
            Ok(())
        } else {
            Err(written(file_name))
        }
    }
}

/// The error for the backup's database at `file_name`, which another
/// program writes or wrote while idig read it
fn written(file_name: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "{} is being written by another program. idig reads a backup only while nothing \
         writes it; read it again once that has finished.",
        file_name.display()
    )
}

/// Whether `error` is one from `SQLite` with `code`
fn is_code(error: &anyhow::Error, code: ErrorCode) -> bool {
    error
        .downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
        == Some(code)
}

/// When a test can change a backup, or see its copy, while
/// [`DatabaseConnection::open_backup_with`] opens it
#[derive(Debug, Clone, Copy)]
enum Moment<'a> {
    /// Before `SQLite` opens the database in place
    Opening,
    /// Once the database and its log are copied into the directory at this
    /// path, before the sources are checked for changes
    Copied(
        #[cfg_attr(not(test), expect(dead_code, reason = "only tests look at the copy"))] &'a Path,
    ),
}

/// Says how many bytes the copy in a directory may take
type Available = dyn Fn(&CopyDir) -> anyhow::Result<u64> + Send + Sync;

/// What tests change in how [`DatabaseConnection::open_backup_with`] opens
/// a backup
#[derive(Clone)]
struct Hooks {
    /// Runs on the worker thread at each [`Moment`]
    at: Arc<dyn Fn(Moment<'_>) + Send + Sync>,
    /// Opens the database in place, as [`open_in_place`] does
    in_place: fn(&fs::File) -> anyhow::Result<Connection>,
    /// How many bytes the copy may take, as [`CopyDir::available`] says
    available: Arc<Available>,
}

impl Hooks {
    /// What idig itself does
    fn none() -> Self {
        Self {
            at: Arc::new(|_| ()),
            in_place: open_in_place,
            available: Arc::new(CopyDir::available),
        }
    }
}

/// A file of the backup that `SQLite` reads, or a copy of, as it was opened
#[derive(Debug)]
struct Source {
    file: fs::File,
    /// Where it was opened, to name it in messages
    path: PathBuf,
    /// What it was like when it was opened
    opened: Stamp,
}

impl Source {
    fn of(file: fs::File, path: PathBuf) -> anyhow::Result<Self> {
        let opened = Stamp::of(&file, &path)?;
        Ok(Self { file, path, opened })
    }

    fn try_clone_file(&self) -> anyhow::Result<fs::File> {
        self.file
            .try_clone()
            .with_context(|| format!("Failed to open {}", self.path.display()))
    }

    /// How many bytes of it hold data, as [`data_size`] counts them, which
    /// is also how many [`copy`] writes
    fn data_size(&self) -> anyhow::Result<u64> {
        data_size(&self.file, &self.path)
    }

    /// Whether it is still as it was opened
    fn unchanged(&self) -> anyhow::Result<bool> {
        Ok(Stamp::of(&self.file, &self.path)? == self.opened)
    }

    /// Copies the length it had when it was opened into a new file `name`
    /// in `dir`, and returns the copy
    fn copy_into(&self, dir: &CopyDir, name: &str, deadline: Duration) -> anyhow::Result<fs::File> {
        let to = dir.create_file(name)?;
        let metadata = self
            .file
            .metadata()
            .with_context(|| format!("Failed to check {}", self.path.display()))?;
        match copy(
            &self.file,
            &to,
            self.opened.size,
            compressed(&metadata),
            deadline,
        ) {
            Ok(()) => Ok(to),
            Err(CopyError::TooLong) => Err(anyhow::anyhow!(TOO_LONG)),
            // Cut short since it was opened
            Err(CopyError::Ended) => Err(written(&self.path)),
            Err(CopyError::Io(error)) => Err(anyhow::Error::from(error).context(format!(
                "Failed to copy {} to {}",
                self.path.display(),
                dir.path().display()
            ))),
        }
    }
}

/// Fails unless the volume of `copy` has room for copies of `database` and
/// the `log` beside it
///
/// This only refuses early, and bounds nothing. Other programs can take the
/// room meanwhile, and running out of room while copying fails too. The
/// copy takes what the sources hold, but a crafted source can hold as much
/// as the room allows, without holes, as a compressed disk image can show
/// it. Rolling back a journal can also grow the copy past what is counted
/// here, which takes room on a volume that keeps no holes. The copy then
/// takes that room until idig ends, and time spent waiting for the disk,
/// which the time limit does not count. A bound would have to cover what
/// `SQLite` writes too, and no limit on the size of a source would keep
/// large real backups readable, so this is left as it is (#261).
fn check_room(
    copy: &PrivateCopy,
    database: &Source,
    log: Option<&(&str, Source)>,
    available: &Available,
) -> anyhow::Result<()> {
    let log_data = log.map(|(_, log)| log.data_size()).transpose()?;
    let wal = log.is_some_and(|(suffix, _)| *suffix == "-wal");
    let needed = needed(database.data_size()?, log_data.unwrap_or_default(), wal);
    let available = available(copy.dir())?;
    if has_room(available, needed) {
        return Ok(());
    }
    let what = match log {
        Some((suffix, _)) => format!("{} and the {suffix} beside it", database.path.display()),
        None => database.path.display().to_string(),
    };
    let temporary = copy
        .dir()
        .path()
        .parent()
        .unwrap_or_else(|| copy.dir().path());
    anyhow::bail!(
        "There is not enough free space in {} for a copy of {what}, which idig reads: it \
         needs about {} MiB, and {} MiB are free.",
        temporary.display(),
        needed.div_ceil(1 << 20),
        available >> 20
    )
}

/// Copies `database`, and the `log` beside it, into `dir`, checks the
/// copies, and opens the copy of the database with the hardening
///
/// Runs on the worker thread, under `deadline`.
fn copy_and_open(
    dir: &CopyDir,
    database: &Source,
    log: Option<&(&str, Source)>,
    deadline: Duration,
    at: &(dyn Fn(Moment<'_>) + Send + Sync),
) -> anyhow::Result<Connection> {
    let copied = database.copy_into(dir, DIRECTORY_DATABASE, deadline)?;
    let copied_log = log
        .map(|(suffix, log)| {
            let name = format!("{DIRECTORY_DATABASE}{suffix}");
            log.copy_into(dir, &name, deadline)
                .map(|file| (*suffix, file))
        })
        .transpose()?;
    at(Moment::Copied(dir.path()));
    let mut unchanged = database.unchanged()?;
    if let Some((_, log)) = log {
        unchanged &= log.unchanged()?;
    }
    if !unchanged {
        return Err(written(&database.path));
    }
    // SQLite finds the name of a super-journal from the end of the journal,
    // and checks nothing before it, so neither is this (#234, rule 4).
    if let Some(("-journal", journal)) = &copied_log
        && names_a_super_journal(journal)
            .with_context(|| format!("Failed to check {}", dir.path().display()))?
    {
        anyhow::bail!(
            "{}-journal names another file as part of a transaction across databases, which \
             a backup never holds.",
            database.path.display()
        );
    }
    drop((copied, copied_log));
    let connection = open_copy(&dir.database())?;
    harden(connection, &database.path, deadline)
}

/// What a file's status says of its contents: its size, and when it was
/// last modified and when its status last changed, to the nanosecond
///
/// Writing to the file changes the times, and so does replacing its contents
/// with a clone or changing its attributes. Only reading it does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    /// The stamp of `file`, which was opened at `path`
    fn of(file: &fs::File, path: &Path) -> anyhow::Result<Self> {
        let metadata = file
            .metadata()
            .with_context(|| format!("Failed to check {}", path.display()))?;
        Ok(Self {
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

/// Returns how many bytes of `file`, which was opened at `path`, hold data:
/// its length, without the holes of a sparse file where the volume shows
/// them
///
/// A sparse file can claim to be exabytes long while it takes a few KiB on
/// disk, as a crafted backup on a disk image or a drive can have it. Its
/// length would then lift the limit on what a search keeps (#169). The
/// blocks that the file takes are not counted instead: a volume that
/// compresses, such as a share on ZFS, reports fewer of them than a real
/// `Manifest.db` holds, which would then be refused.
///
/// This bounds only what a sparse file gets for free. A file that macOS,
/// another volume or a disk image compresses counts in full, as does any
/// file on a volume that does not show its holes, such as over SMB. A
/// crafted file there costs far less to send than it allows, and a volume
/// that a crafted backup controls can report any length. Bounding what a
/// search keeps by itself is left to #169.
fn data_size(file: &fs::File, path: &Path) -> anyhow::Result<u64> {
    let metadata = file
        .metadata()
        .with_context(|| format!("Failed to check {}", path.display()))?;
    if compressed(&metadata) {
        return Ok(metadata.len());
    }
    Ok(count_data(metadata.len(), |position| seek(file, position)))
}

/// Returns whether macOS compresses the file, which it then stores in its
/// extended attributes or resource fork, and which then shows neither data
/// nor holes where seeking looks for them
///
/// On the macOS that idig is tested on, `count_data` counts such a file in
/// full anyway. Older ones, back to macOS 12.3, may report it otherwise.
fn compressed(metadata: &fs::Metadata) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as _;
        metadata.st_flags() & libc::UF_COMPRESSED != 0
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = metadata;
        false
    }
}

/// Adds up the parts of a file of `length` bytes that hold data, as `seek`,
/// with `SEEK_DATA` and `SEEK_HOLE`, finds them, as [`each_data_run`] does
///
/// Where nothing shows where the holes are, the whole length counts.
fn count_data(length: u64, seek: impl FnMut(SeekFrom) -> Result<u64, Errno>) -> u64 {
    let mut data = 0_u64;
    let complete = each_data_run(length, seek, |start, end| {
        data = data.saturating_add(end.saturating_sub(start));
        Ok::<(), Infallible>(())
    });
    if matches!(complete, Ok(true)) {
        data
    } else {
        length
    }
}

/// Calls `visit` with the start and end of each part of a file of `length`
/// bytes that holds data, as `seek`, with `SEEK_DATA` and `SEEK_HOLE`, finds
/// them, and returns whether those were all of its data
///
/// It asks where the next hole is first, and looks for data only from
/// within a hole, as gnulib's `lseek` does: from within data, `SEEK_DATA`
/// gives the start of the next data on macOS 14, which would leave data out.
/// Where no hole follows but the end of the file, `SEEK_HOLE` can fail with
/// ENXIO on macOS, so the rest is data. Any other failure, or answers that
/// contradict each other, such as data that starts at the end, return
/// `false`, as nothing then shows where the holes are: none of the parts
/// given can be trusted, and the whole file is to be taken as data. Each
/// step moves forward, so it ends.
///
/// # Errors
/// Returns the first error from `visit`
pub(super) fn each_data_run<E>(
    length: u64,
    mut seek: impl FnMut(SeekFrom) -> Result<u64, Errno>,
    mut visit: impl FnMut(u64, u64) -> Result<(), E>,
) -> Result<bool, E> {
    let mut offset = 0_u64;
    while offset < length {
        let hole = match seek(SeekFrom::Hole(offset)) {
            Ok(hole) => hole,
            Err(Errno::NXIO) => {
                visit(offset, length)?;
                return Ok(true);
            }
            Err(_) => return Ok(false),
        };
        match hole.cmp(&offset) {
            Ordering::Greater => {
                let end = hole.min(length);
                visit(offset, end)?;
                offset = end;
            }
            Ordering::Equal => match seek(SeekFrom::Data(offset)) {
                Ok(start) if start > offset && start < length => offset = start,
                Err(Errno::NXIO) => break,
                _ => return Ok(false),
            },
            Ordering::Less => return Ok(false),
        }
    }
    Ok(true)
}

/// Returns the size of `file`, which was opened at `path`
fn size_of(file: &fs::File, path: &Path) -> anyhow::Result<u64> {
    Ok(file
        .metadata()
        .with_context(|| format!("Failed to check {}", path.display()))?
        .len())
}

/// Opens the `SQLite` database at `file_name`, read-only
fn open_by_path(file_name: &Path) -> anyhow::Result<Connection> {
    // Read-only, so that reading a backup never changes it: SQLite would
    // otherwise roll back a journal beside the database, or apply a
    // write-ahead log to it (#132). Rolling back a journal can also
    // delete the file the journal names as its "super-journal": any file
    // before SQLite 3.54, and since then one named and filled like a
    // super-journal. For a database in write-ahead log mode, SQLite still
    // adds a `-shm` file and an empty log if they are missing, rebuilds a
    // stale `-shm` file, and gives an empty log the database's
    // permissions. None of these hold anything from the backup, and SQLite
    // expects them there.
    #[expect(
        clippy::disallowed_methods,
        reason = "the file and the files beside it were checked with `open_backup_file` in `open_within`"
    )]
    let connection = Connection::open_with_flags(file_name, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    Ok(connection)
}

/// Opens the database that `file` holds, read-only, as a file that nothing
/// changes
///
/// `immutable=1` makes `SQLite` read the file without locking it, and
/// without looking for or making any file beside it (#234). It reads the
/// file through `/dev/fd`, which on macOS duplicates the descriptor, so it
/// reads the file that `file` opened, whatever is at its path now.
///
/// On Linux, `/dev/fd/N` links to the file's path, which `SQLite` follows
/// and opens again. Another program could put a different file there in
/// between, which the check after each read would not see: the race of
/// opening it by its path, as idig did before. idig supports only macOS,
/// and has no release for Linux, where CI runs the tests, so this is left
/// as it is.
///
/// The name is a URI, which needs no escaping, as it holds only digits of
/// its own.
fn open_in_place(file: &fs::File) -> anyhow::Result<Connection> {
    let uri = format!("file:/dev/fd/{}?immutable=1", file.as_raw_fd());
    // The bundled SQLite reads every name that starts with `file:` as a
    // URI, so the flag only says what the name is.
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY.union(OpenFlags::SQLITE_OPEN_URI);
    #[expect(
        clippy::disallowed_methods,
        reason = "SQLite opens the descriptor that `BackupDir::open_file` opened, and nothing at a path"
    )]
    let connection = Connection::open_with_flags(&uri, flags)?;
    Ok(connection)
}

/// Opens the private copy of a backup's database at `path`, which
/// [`PrivateCopy`] made, to read it
///
/// It is opened to be written, so that `SQLite` can apply a log beside it:
/// roll back a journal that holds an unfinished change, or read a
/// write-ahead log. Opened only to be read, it refuses the journal. It is
/// never created, and no link is followed to it. No statement writes it:
/// `query_only` refuses them, but not what `SQLite` itself writes as it
/// applies the log. Closing it checkpoints nothing: a write-ahead log is
/// read where it is, and its checkpoint would write it into the copy once
/// more, which takes room, outside the time limit, for a copy that is then
/// removed (#261). Rolling back a journal still writes the copy, as it must.
///
/// The path is canonical, and so has no link in it, and is absolute, and so
/// is never a URI.
fn open_copy(path: &Path) -> anyhow::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE.union(OpenFlags::SQLITE_OPEN_NOFOLLOW);
    #[expect(
        clippy::disallowed_methods,
        reason = "idig's own copy, in a directory that only its user can enter, which it has just made"
    )]
    let connection = Connection::open_with_flags(path, flags)?;
    connection.pragma_update(None, "query_only", true)?;
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    Ok(connection)
}

/// Applies to `connection` the settings that `SQLite` advises for a
/// database from someone else, and reads the schema of the database, which
/// messages name `file_name`
///
/// `SQLite` interrupts a query once idig's processor time has passed
/// `deadline`. It checks only between its instructions, which
/// [`on_worker`] makes up for.
fn harden(
    mut connection: Connection,
    file_name: &Path,
    deadline: Duration,
) -> anyhow::Result<Connection> {
    // All of these take effect before anything reads the file, which
    // SQLite does only once a statement needs the schema.
    connection.progress_handler(
        INSTRUCTIONS_PER_CHECK,
        Some(move || processor_time() >= deadline),
    )?;
    for (config, on) in DB_CONFIG {
        connection.set_db_config(config, on)?;
    }
    for (limit, value) in LIMITS {
        connection.set_limit(limit, value)?;
    }
    // A damaged or crafted page is reported rather than read past, and the
    // file is read rather than mapped into memory, where an error reading it
    // would end idig.
    connection.pragma_update(None, "cell_size_check", true)?;
    connection.pragma_update(None, "mmap_size", 0)?;
    connection.pragma_update(None, "hard_heap_limit", HEAP_LIMIT)?;
    // Tables and indexes that SQLite makes to answer a query, such as to
    // drop the rows that both sides of an OR find, are kept in memory under
    // the heap limit. In temporary files, a crafted file could make them as
    // large as it likes, as they hold columns that the search never reads.
    connection.pragma_update(None, "temp_store", "MEMORY")?;
    // SQLite reads the file only when a query runs. Read the schema now, so
    // that a database it cannot read is reported here. Reading it also
    // loads the statistics in tables such as `sqlite_stat1`, which a
    // crafted backup can make compute values that take days (#157).
    connection.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
    // SQLite converts text in UTF-16 to UTF-8 as it reads it, which can make
    // it longer than in the file, and the limit on what a search keeps
    // relies on the opposite (#169).
    let encoding: String = connection.pragma_query_value(None, "encoding", |row| row.get(0))?;
    anyhow::ensure!(
        encoding == "UTF-8",
        "{} is encoded in {encoding}, which Finder never uses. idig reads only databases \
         in UTF-8.",
        file_name.display()
    );
    Ok(connection)
}

/// Returns `path` in a form that `SQLite` always takes as a plain file name
///
/// The bundled `SQLite` is built to read a name that starts with `file:` as
/// a URI, with a query after `?`, whatever the flags it is opened with. An
/// absolute path never starts with `file:`.
fn plain_file_name(path: &Path) -> io::Result<PathBuf> {
    path::absolute(path)
}

/// Explains `failure`, from reading the database at `file_name`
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
fn explain(file_name: &Path, failure: Failure) -> anyhow::Error {
    let error = match failure {
        Failure::TooLong => return anyhow::anyhow!(TOO_LONG),
        Failure::Read(error) => error,
    };
    // Errors of idig's own say what they are about.
    let Some(sqlite) = error.downcast_ref::<rusqlite::Error>() else {
        return error;
    };
    let code = sqlite
        .sqlite_error()
        .map(|code| (code.code, code.extended_code.get()));
    match code {
        Some((ErrorCode::OperationInterrupted, _)) => anyhow::anyhow!(TOO_LONG),
        Some((_, ffi::SQLITE_READONLY_ROLLBACK)) => {
            let database = fs::canonicalize(file_name).unwrap_or_else(|_| file_name.to_path_buf());
            anyhow::anyhow!(
                "{name}-journal may hold an unfinished change to {name}, for example from \
                 an interrupted backup, which SQLite would roll back before reading. idig \
                 reads backups without changing them. If this is a backup that Finder made, \
                 backing up the device again should finish or undo the change.",
                name = database.display()
            )
        }
        // SQLite's message, without the description of its code that
        // rusqlite gives as its cause, such as "SQL logic error"
        _ => anyhow::anyhow!("{sqlite}").context(format!("Failed to read {}", file_name.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::stored_files::tests::without_blocking;
    use crate::infrastructure::database::private_copy;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;
    use predicates::path;
    use std::any::Any;
    use std::env;
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    use std::process::{Child, ChildStdout, Command};
    use tokio::time::timeout;

    /// Creates or changes the database at `path` with `sql`, on a connection
    /// with `SQLite`'s defaults
    fn write(path: &Path, sql: &str) -> anyhow::Result<()> {
        let writer = Connection::open(path)?;
        writer.execute_batch(sql)?;
        writer.close().map_err(|(_, error)| error)?;
        Ok(())
    }

    /// Reads `name` from the only row of `marker`, then closes the connection
    async fn read_marker(connection: DatabaseConnection) -> anyhow::Result<String> {
        connection
            .read(|connection| {
                Ok(connection.query_row("SELECT name FROM marker", [], |row| row.get(0))?)
            })
            .await
    }

    /// How a test opens a database: as `main` opens a plain backup's, or
    /// the decrypted copy of an encrypted backup's
    #[derive(Debug, Clone, Copy)]
    enum Opening {
        Backup,
        Path,
    }

    const OPENINGS: [Opening; 2] = [Opening::Backup, Opening::Path];

    impl Opening {
        /// Opens the database at `path`, which for a backup is the
        /// `Manifest.db` in its directory
        async fn open(self, path: &Path) -> anyhow::Result<DatabaseConnection> {
            self.open_within(path, READ_TIME_LIMIT).await
        }

        /// Opens the database at `path` as [`Self::open`] does, with a
        /// processor time limit of `limit`
        async fn open_within(
            self,
            path: &Path,
            limit: Duration,
        ) -> anyhow::Result<DatabaseConnection> {
            match self {
                Self::Backup => {
                    let dir = backup_of(path)?;
                    DatabaseConnection::open_backup_within(&BackupDir::open(dir)?, limit).await
                }
                Self::Path => DatabaseConnection::open_within(path, limit).await,
            }
        }
    }

    /// The backup's directory that holds the database at `path`
    fn backup_of(path: &Path) -> anyhow::Result<&Path> {
        anyhow::ensure!(
            path.file_name() == Some(DATABASE.as_ref()),
            "a backup's database is {DATABASE}: {}",
            path.display()
        );
        path.parent()
            .context("a backup's database is in a directory")
    }

    /// The error that opening the database at `path` gives, as idig shows it
    async fn open_error(opening: Opening, path: &Path) -> String {
        opening
            .open(path)
            .await
            .err()
            .map_or_default(|error| format!("{error:#}"))
    }

    /// Opens the backup in `dir` as `main` does
    async fn open_backup(dir: &Path) -> anyhow::Result<DatabaseConnection> {
        DatabaseConnection::open_backup(&BackupDir::open(dir)?, || Ok(())).await
    }

    #[tokio::test]
    async fn test_open_accepts_any_file_name() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let original = dir.child("original.db");
        write(
            original.path(),
            "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
        )?;

        // Characters with a meaning in URLs, as in a backup folder's name
        for name in ["iPhone?old", "iPhone%41", "iPhone#1", "iPhone 2"] {
            let path = dir.child(name).child("Manifest.db");
            dir.child(name).create_dir_all()?;
            fs::copy(original.path(), path.path())?;

            for opening in OPENINGS {
                let connection = opening.open(path.path()).await?;

                assert_eq!(
                    read_marker(connection).await?,
                    "found",
                    "{name}, {opening:?}"
                );
            }
        }
        Ok(())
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

    /// The name, length, hash of the contents and [`Stamp`] of every entry
    /// in `dir`, sorted by name: all that reading a backup must keep
    fn state(dir: &Path) -> anyhow::Result<Vec<(String, usize, u64, Stamp)>> {
        snapshot(dir)?
            .into_iter()
            .map(|(name, len, hash)| {
                let path = dir.join(&name);
                let stamp = Stamp::of(&fs::File::open(&path)?, &path)?;
                Ok((name, len, hash, stamp))
            })
            .collect()
    }

    /// Writes `Manifest.db` and `Manifest.db-journal` into `dir` as they are
    /// in the middle of a transaction whose change has reached the database
    fn write_interrupted_change(dir: &Path) -> anyhow::Result<()> {
        let source = TempDir::new()?;
        let database = source.path().join("Manifest.db");
        write(
            &database,
            "CREATE TABLE marker (name TEXT, data BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100)
             INSERT INTO marker SELECT 'before', zeroblob(1000) FROM n;",
        )?;
        // A cache of one page makes the change spill into the database file
        // before it is committed: the writer is new, so it reads each page
        // as it changes it, which pushes the ones changed before out.
        let writer = Connection::open(&database)?;
        writer.execute_batch(
            "PRAGMA cache_size = 1;
             BEGIN;
             UPDATE marker SET name = 'after', data = randomblob(1000);",
        )?;
        // A copy taken now has the half-written database and its journal.
        copy_files(source.path(), dir, &["Manifest.db", "Manifest.db-journal"])?;
        writer.execute_batch("ROLLBACK")?;
        writer.close().map_err(|(_, error)| error)?;
        // SQLite writes the journal's header once it has spilled, and rolls
        // back only a journal with one.
        let journal = fs::read(dir.join("Manifest.db-journal"))?;
        anyhow::ensure!(
            journal.first().is_some_and(|&byte| byte != 0),
            "the change did not reach the database file"
        );
        Ok(())
    }

    /// Reading a backup leaves its folder exactly as it was
    #[tokio::test]
    async fn test_open_leaves_the_database_unchanged() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let db = dir.child("Manifest.db");
        write(
            db.path(),
            "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
        )?;
        let before = state(dir.path())?;

        for opening in OPENINGS {
            let connection = opening.open(db.path()).await?;

            assert_eq!(read_marker(connection).await?, "found", "{opening:?}");
            assert_eq!(state(dir.path())?, before, "{opening:?}");
        }
        Ok(())
    }

    /// A journal beside the database holds a change that was never finished,
    /// for example by an interrupted backup. `SQLite` would roll it back into
    /// the database when reading it, so a database opened by its path, as the
    /// decrypted copy of an encrypted backup's is, is reported and left as it
    /// is. A backup's is rolled back in a copy.
    #[tokio::test]
    async fn test_open_reports_an_unfinished_change_without_rolling_it_back() -> anyhow::Result<()>
    {
        let backup = TempDir::new()?;
        write_interrupted_change(backup.path())?;
        let before = state(backup.path())?;

        let error = open_error(Opening::Path, &backup.path().join("Manifest.db")).await;

        assert!(error.contains("Manifest.db-journal"), "{error}");
        assert!(error.contains("unfinished change"), "{error}");
        assert_eq!(state(backup.path())?, before);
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
    fn write_journal_naming(
        dir: &Path,
        super_journal: &Path,
        marker: [u8; 4],
    ) -> anyhow::Result<()> {
        use std::ffi::c_char;
        const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
        write(
            &dir.join("Manifest.db"),
            "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
        )?;
        // The journal ends with a marker, the name, its length, its checksum
        // and the magic number. SQLite sums the name as C `char`s, which are
        // signed on some platforms.
        let name = super_journal.as_os_str().as_encoded_bytes();
        let checksum = name.iter().fold(0_u32, |sum, &byte| {
            sum.wrapping_add(i32::from(c_char::from_ne_bytes([byte])).cast_unsigned())
        });
        let mut journal = JOURNAL_MAGIC.to_vec();
        journal.resize(508, 0);
        journal.extend_from_slice(&marker);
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
        write_journal_naming(control_backup.path(), control.path(), SUPER_JOURNAL_MARKER)?;
        control.assert(path::exists());
        write(
            &control_backup.path().join("Manifest.db"),
            "SELECT count(*) FROM marker",
        )?;
        control.assert(path::missing());
        let target = dir.child(format!("notes{SUPER_JOURNAL_SUFFIX}"));
        let backup = dir.child("backup");
        backup.create_dir_all()?;
        write_journal_naming(backup.path(), target.path(), SUPER_JOURNAL_MARKER)?;
        let before = fs::read(target.path())?;

        // A backup's is refused before SQLite opens it, as another test
        // checks.
        let error = open_error(Opening::Path, &backup.path().join("Manifest.db")).await;

        assert!(error.contains("may hold an unfinished change"), "{error}");
        assert_eq!(fs::read(target.path())?, before);
        Ok(())
    }

    /// A database in UTF-16 is refused: `SQLite` converts its text to UTF-8,
    /// where it can be longer than in the file, and the limit on what a
    /// search keeps relies on the opposite (#169)
    #[tokio::test]
    async fn test_open_refuses_a_database_in_utf16() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("Manifest.db");
        write(
            &path,
            "PRAGMA encoding = 'UTF-16le'; CREATE TABLE Files (fileID TEXT);",
        )?;

        for opening in OPENINGS {
            let error = open_error(opening, &path).await;

            assert_eq!(
                error,
                format!(
                    "{} is encoded in UTF-16le, which Finder never uses. idig reads only \
                     databases in UTF-8.",
                    path.display()
                ),
                "{opening:?}"
            );
        }
        Ok(())
    }

    /// An empty database holds no backup's file list. `SQLite` would delete a
    /// write-ahead log beside it when reading it, even read-only, so it is
    /// refused before `SQLite` opens it.
    #[tokio::test]
    async fn test_open_refuses_an_empty_database_without_touching_its_log() -> anyhow::Result<()> {
        for log in [true, false] {
            let dir = TempDir::new()?;
            dir.child("Manifest.db").touch()?;
            if log {
                dir.child("Manifest.db-wal")
                    .write_binary(b"committed changes")?;
            }
            let before = state(dir.path())?;

            for opening in OPENINGS {
                let error = open_error(opening, &dir.path().join("Manifest.db")).await;

                assert!(error.contains("is empty"), "{opening:?}, {log}: {error}");
                assert_eq!(state(dir.path())?, before, "{opening:?}, {log}");
            }
        }
        Ok(())
    }

    /// A backup folder may be a link, for example to an external drive.
    /// `SQLite` looks for the journal beside the file that links lead to, so
    /// that is the journal the error names, when the database is opened by
    /// its path. A backup's is rolled back in a copy.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_open_names_the_journal_in_a_linked_backup_folder() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;
        let target = TempDir::new()?;
        write_interrupted_change(target.path())?;
        let links = TempDir::new()?;
        let backup = links.path().join("backup");
        symlink(target.path(), &backup)?;

        let journal = fs::canonicalize(target.path().join("Manifest.db-journal"))?;
        let error = open_error(Opening::Path, &backup.join("Manifest.db")).await;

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
            write(&database, "CREATE TABLE marker (value TEXT)")?;
            let beside = dir.path().join(format!("Manifest.db{suffix}"));
            if pipe {
                assert!(Command::new("mkfifo").arg(&beside).status()?.success());
            } else {
                symlink(elsewhere_file.path(), &beside)?;
            }

            let expected = if pipe {
                "is not a regular file"
            } else {
                "is a symbolic link"
            };
            for opening in OPENINGS {
                // Opening a pipe without a writer would block forever, and
                // with it the runtime that runs the test.
                let opened = database.clone();
                let error = without_blocking(move || -> anyhow::Result<String> {
                    let runtime = Builder::new_current_thread().enable_all().build()?;
                    Ok(runtime.block_on(open_error(opening, &opened)))
                })??;

                assert!(error.contains(expected), "{suffix}, {opening:?}: {error}");
            }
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
        write_interrupted_change(target.path())?;
        let before = snapshot(target.path())?;
        let backup = TempDir::new()?;
        symlink(
            target.path().join("Manifest.db"),
            backup.path().join("Manifest.db"),
        )?;

        for opening in OPENINGS {
            let error = open_error(opening, &backup.path().join("Manifest.db")).await;

            assert!(error.contains("is a symbolic link"), "{opening:?}: {error}");
            assert_eq!(snapshot(target.path())?, before, "{opening:?}");
        }
        Ok(())
    }

    /// Changes in a write-ahead log beside the database are read, and the log
    /// is not written back into the database. `SQLite` may add a `-shm` file,
    /// which only coordinates readers. The log counts towards what the
    /// database holds.
    #[tokio::test]
    async fn test_open_reads_a_write_ahead_log_without_applying_it() -> anyhow::Result<()> {
        let source = TempDir::new()?;
        let backup = TempDir::new()?;
        let writer = Connection::open(source.path().join("Manifest.db"))?;
        writer.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE marker (name TEXT);
             INSERT INTO marker VALUES ('in the log');",
        )?;
        // Copied while the writer is open, before closing it applies the log.
        copy_files(
            source.path(),
            backup.path(),
            &["Manifest.db", "Manifest.db-wal"],
        )?;
        writer.close().map_err(|(_, error)| error)?;
        let before = state(backup.path())?;

        for opening in OPENINGS {
            let connection = opening.open(&backup.path().join("Manifest.db")).await?;

            let stored: u64 = before
                .iter()
                .map(|(_, len, _, _)| u64::try_from(*len))
                .sum::<Result<_, _>>()?;
            assert_eq!(connection.stored_bytes(), stored, "{opening:?}");
            assert_eq!(read_marker(connection).await?, "in the log", "{opening:?}");
            let after = state(backup.path())?
                .into_iter()
                .filter(|(name, _, _, _)| name != "Manifest.db-shm")
                .collect::<Vec<_>>();
            assert_eq!(after, before, "{opening:?}");
        }
        Ok(())
    }

    /// A database in write-ahead log mode that was closed cleanly has no log
    /// beside it. Opened by its path, as the decrypted copy of an encrypted
    /// backup's is, `SQLite` adds an empty log and a `-shm` file to read it,
    /// which hold nothing from the database, and leaves it unchanged.
    #[tokio::test]
    async fn test_open_reads_a_database_in_write_ahead_log_mode() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let db = dir.child("Manifest.db");
        write(
            db.path(),
            "PRAGMA journal_mode = WAL;
             CREATE TABLE marker (name TEXT);
             INSERT INTO marker VALUES ('found');",
        )?;
        let before = snapshot(dir.path())?;

        let connection = DatabaseConnection::open(db.path()).await?;

        assert_eq!(connection.stored_bytes(), fs::metadata(db.path())?.len());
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

    /// Writes a database in write-ahead log mode at `path`, closed cleanly,
    /// which leaves nothing beside it
    fn write_in_wal_mode(path: &Path) -> anyhow::Result<()> {
        write(
            path,
            "PRAGMA journal_mode = WAL;
             CREATE TABLE marker (name TEXT);
             INSERT INTO marker VALUES ('found');",
        )?;
        let beside = fs::read_dir(path.parent().context("a database is in a directory")?)?.count();
        anyhow::ensure!(beside == 1, "closing the database left {beside} files");
        Ok(())
    }

    /// With nothing beside it, a backup's database in rollback mode is read
    /// in place, and the backup is left as it was (#234)
    #[tokio::test]
    async fn test_open_backup_reads_a_database_in_rollback_mode_in_place() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("Manifest.db");
        write(
            &db,
            "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
        )?;
        let before = state(dir.path())?;

        let connection = open_backup(dir.path()).await?;

        assert!(connection.in_place.is_some());
        assert_eq!(connection.stored_bytes(), fs::metadata(&db)?.len());
        assert_eq!(read_marker(connection).await?, "found");
        assert_eq!(state(dir.path())?, before);
        Ok(())
    }

    /// A backup's database in write-ahead log mode that was closed cleanly is
    /// read in place too, and nothing is added beside it, unlike when it is
    /// opened by its path (#234)
    #[tokio::test]
    async fn test_open_backup_reads_a_database_in_write_ahead_log_mode_in_place()
    -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("Manifest.db");
        write_in_wal_mode(&db)?;
        let before = state(dir.path())?;

        let connection = open_backup(dir.path()).await?;

        assert!(connection.in_place.is_some());
        assert_eq!(connection.stored_bytes(), fs::metadata(&db)?.len());
        assert_eq!(read_marker(connection).await?, "found");
        assert_eq!(state(dir.path())?, before);
        Ok(())
    }

    /// A `-shm` file alone holds no rows, so the database is read in place,
    /// and the file is left as it is (#234)
    #[tokio::test]
    async fn test_open_backup_reads_a_database_with_only_a_shm_file_in_place() -> anyhow::Result<()>
    {
        let dir = TempDir::new()?;
        write_in_wal_mode(&dir.path().join("Manifest.db"))?;
        // What a stale `-shm` file holds does not matter to a reader that
        // ignores it.
        dir.child("Manifest.db-shm")
            .write_binary(&vec![0x55; 32768])?;
        let before = state(dir.path())?;

        let connection = open_backup(dir.path()).await?;

        assert!(connection.in_place.is_some());
        assert_eq!(read_marker(connection).await?, "found");
        assert_eq!(state(dir.path())?, before);
        Ok(())
    }

    /// The database is read through the backup's directory as it was opened,
    /// even once another directory has taken its place at its path (#198)
    #[tokio::test]
    async fn test_open_backup_reads_the_database_in_the_directory_it_opened() -> anyhow::Result<()>
    {
        let parent = TempDir::new()?;
        let dir = parent.child("backup");
        dir.create_dir_all()?;
        write(
            &dir.path().join("Manifest.db"),
            "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('opened');",
        )?;
        let backup = BackupDir::open(dir.path())?;
        fs::rename(dir.path(), parent.path().join("moved"))?;
        dir.create_dir_all()?;
        write(
            &dir.path().join("Manifest.db"),
            "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('replaced');",
        )?;

        let connection = DatabaseConnection::open_backup(&backup, || Ok(())).await?;

        assert_eq!(read_marker(connection).await?, "opened");
        Ok(())
    }

    /// The message for a backup's database at `path` that changed while idig
    /// read it
    fn being_written(path: &Path) -> String {
        format!(
            "{} is being written by another program. idig reads a backup only while \
             nothing writes it; read it again once that has finished.",
            path.display()
        )
    }

    /// A database read in place that changes while it is read is refused,
    /// whatever the read found: it may not match what the database holds
    /// (#234)
    #[tokio::test]
    async fn test_open_backup_refuses_a_database_that_changes_while_it_is_read()
    -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("Manifest.db");
        write(
            &db,
            "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
        )?;
        let connection = open_backup(dir.path()).await?;

        let changed = db.clone();
        let read = connection
            .read(move |connection| {
                let name: String =
                    connection.query_row("SELECT name FROM marker", [], |row| row.get(0))?;
                write(&changed, "UPDATE marker SET name = 'changed'")?;
                Ok(name)
            })
            .await;

        let error = read.err().map_or_default(|error| format!("{error:#}"));
        assert_eq!(error, being_written(&db));
        Ok(())
    }

    /// A journal or log that appears beside a database read in place means
    /// that something writes it, which `SQLite` does not see, as it ignores
    /// them, so the read is refused (#234)
    #[tokio::test]
    async fn test_open_backup_refuses_a_log_that_appears_while_the_database_is_read()
    -> anyhow::Result<()> {
        for suffix in LOGS {
            let dir = TempDir::new()?;
            let db = dir.path().join("Manifest.db");
            write(
                &db,
                "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
            )?;
            let connection = open_backup(dir.path()).await?;

            let log = dir.path().join(format!("Manifest.db{suffix}"));
            let read = connection
                .read(move |connection| {
                    let name: String =
                        connection.query_row("SELECT name FROM marker", [], |row| row.get(0))?;
                    fs::write(&log, "")?;
                    Ok(name)
                })
                .await;

            let error = read.err().map_or_default(|error| format!("{error:#}"));
            assert_eq!(error, being_written(&db), "{suffix}");
        }
        Ok(())
    }

    /// A change while the database is opened, before `SQLite` reads its
    /// schema, is refused as one while it is read, also when it makes
    /// `SQLite` fail (#234)
    #[tokio::test]
    async fn test_open_backup_refuses_a_database_that_changes_while_it_is_opened()
    -> anyhow::Result<()> {
        for cut in [false, true] {
            let dir = TempDir::new()?;
            let db = dir.path().join("Manifest.db");
            write(
                &db,
                "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
            )?;
            let backup = BackupDir::open(dir.path())?;

            let changed = db.clone();
            let hooks = Hooks {
                at: Arc::new(move |moment| {
                    assert!(matches!(moment, Moment::Opening), "{moment:?}");
                    // Cut within the first page, SQLite cannot read the schema.
                    let changing = if cut {
                        fs::OpenOptions::new()
                            .write(true)
                            .open(&changed)
                            .and_then(|file| file.set_len(100))
                            .map_err(anyhow::Error::from)
                    } else {
                        write(&changed, "UPDATE marker SET name = 'changed'")
                    };
                    assert!(changing.is_ok(), "{cut}: {changing:?}");
                }),
                ..Hooks::none()
            };
            let opened =
                DatabaseConnection::open_backup_with(&backup, READ_TIME_LIMIT, || Ok(()), hooks)
                    .await;

            let error = opened.err().map_or_default(|error| format!("{error:#}"));
            assert_eq!(error, being_written(&db), "cut: {cut}");
        }
        Ok(())
    }

    /// Where [`Hooks::at`] saw the private copy, if it saw one
    type SeenCopy = Arc<Mutex<Option<PathBuf>>>;

    /// Hooks that keep where the copy was made
    fn seeing_the_copy() -> (Hooks, SeenCopy) {
        let seen = SeenCopy::default();
        let kept = Arc::clone(&seen);
        let hooks = Hooks {
            at: Arc::new(move |moment| {
                if let Moment::Copied(dir) = moment {
                    *kept.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir.to_path_buf());
                }
            }),
            ..Hooks::none()
        };
        (hooks, seen)
    }

    /// Where the copy was made, which must have been
    fn seen(copy: &SeenCopy) -> anyhow::Result<PathBuf> {
        copy.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .context("no copy was made")
    }

    /// Opens the backup in `dir` with `hooks`, counting how often `copying`
    /// runs in `copies`
    async fn open_backup_hooked(
        dir: &Path,
        hooks: Hooks,
        copies: &mut u32,
    ) -> anyhow::Result<DatabaseConnection> {
        DatabaseConnection::open_backup_with(
            &BackupDir::open(dir)?,
            READ_TIME_LIMIT,
            || {
                *copies = copies.saturating_add(1);
                Ok(())
            },
            hooks,
        )
        .await
    }

    /// Reads the backup in `dir` from a copy, and checks that the backup is
    /// left as it was, and the copy removed once the connection is closed:
    /// what every row of #234's state matrix asserts
    async fn read_from_a_copy(dir: &Path) -> anyhow::Result<String> {
        let before = state(dir)?;
        let (hooks, copy) = seeing_the_copy();
        let mut copies = 0;

        let connection = open_backup_hooked(dir, hooks, &mut copies).await?;

        let copy = seen(&copy)?;
        assert!(copy.join("Manifest.db").exists(), "{}", copy.display());
        assert_eq!(copies, 1);
        assert!(connection.in_place.is_none());
        let name = read_marker(connection).await?;
        assert!(!copy.exists(), "{} is left behind", copy.display());
        assert_eq!(state(dir)?, before);
        Ok(name)
    }

    /// Refuses to open the backup in `dir`, and checks that the backup is
    /// left as it was, and any copy removed, returning the error and whether
    /// a copy was made
    async fn refused(dir: &Path, hooks: Hooks) -> anyhow::Result<(String, bool)> {
        let before = state(dir)?;
        let seen = SeenCopy::default();
        let kept = Arc::clone(&seen);
        let at = Arc::clone(&hooks.at);
        let hooks = Hooks {
            at: Arc::new(move |moment| {
                if let Moment::Copied(copy) = moment {
                    *kept.lock().unwrap_or_else(PoisonError::into_inner) = Some(copy.to_path_buf());
                }
                at(moment);
            }),
            ..hooks
        };
        let mut copies = 0;

        let error = open_backup_hooked(dir, hooks, &mut copies)
            .await
            .err()
            .map(|error| format!("{error:#}"))
            .context("the backup was read")?;

        let copy = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(copy) = &copy {
            assert!(!copy.exists(), "{} is left behind", copy.display());
        }
        assert_eq!(state(dir)?, before);
        Ok((error, copy.is_some()))
    }

    /// Writes into `dir` a database in write-ahead log mode whose log holds
    /// committed changes, with the `-shm` beside it if `shm`: the rows are
    /// `committed` in the database, and `in the log` once the log is applied
    fn write_committed_log(dir: &Path, shm: bool) -> anyhow::Result<()> {
        write_committed_log_padded(dir, shm, 0)
    }

    /// Writes what [`write_committed_log`] writes, with `padding` bytes of
    /// zeros in the database, in a table of their own
    fn write_committed_log_padded(dir: &Path, shm: bool, padding: u32) -> anyhow::Result<()> {
        let source = TempDir::new()?;
        let writer = Connection::open(source.path().join("Manifest.db"))?;
        writer.execute_batch(&format!(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE marker (name TEXT);
             INSERT INTO marker VALUES ('committed');
             CREATE TABLE padding (data BLOB);
             INSERT INTO padding VALUES (zeroblob({padding}));
             PRAGMA wal_checkpoint(TRUNCATE);
             UPDATE marker SET name = 'in the log';"
        ))?;
        // Copied while the writer is open, before closing it applies the log.
        copy_files(source.path(), dir, &["Manifest.db", "Manifest.db-wal"])?;
        if shm {
            copy_files(source.path(), dir, &["Manifest.db-shm"])?;
        }
        writer.close().map_err(|(_, error)| error)?;
        Ok(())
    }

    /// The committed changes in a write-ahead log are read from a copy, with
    /// or without the `-shm` beside it, which nothing then adds (#234)
    #[tokio::test]
    async fn test_open_backup_reads_a_write_ahead_log_from_a_copy() -> anyhow::Result<()> {
        for shm in [false, true] {
            let dir = TempDir::new()?;
            write_committed_log(dir.path(), shm)?;

            assert_eq!(read_from_a_copy(dir.path()).await?, "in the log", "{shm}");
        }
        Ok(())
    }

    /// Closing the connection to a copy read with its write-ahead log writes
    /// nothing into the copy's database: no checkpoint, which would take room
    /// for the log once more, outside the time limit (#261)
    #[tokio::test]
    async fn test_open_backup_checkpoints_no_copy_on_close() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        write_committed_log(dir.path(), false)?;
        let kept = Arc::new(Mutex::new(None));
        let keeping = Arc::clone(&kept);
        let hooks = Hooks {
            at: Arc::new(move |moment| {
                if let Moment::Copied(copy) = moment {
                    let file = fs::File::open(copy.join("Manifest.db"));
                    assert!(file.is_ok(), "{file:?}");
                    *keeping.lock().unwrap_or_else(PoisonError::into_inner) = file.ok();
                }
            }),
            ..Hooks::none()
        };

        let connection = open_backup_hooked(dir.path(), hooks, &mut 0).await?;
        let name = read_marker(connection).await?;

        let mut copied = Vec::new();
        kept.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .context("no copy was made")?
            .read_to_end(&mut copied)?;
        assert_eq!(name, "in the log");
        assert!(
            copied == fs::read(dir.path().join("Manifest.db"))?,
            "the copy was checkpointed"
        );
        Ok(())
    }

    /// `SQLite` stops at a frame whose salts are not the log's, which leaves
    /// the database's own rows when it is the first (#234)
    #[tokio::test]
    async fn test_open_backup_reads_no_frame_past_one_with_other_salts() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        write_committed_log(dir.path(), false)?;
        let wal = dir.path().join("Manifest.db-wal");
        let mut log = fs::read(&wal)?;
        // The first frame's header follows the log's, of 32 bytes, and has
        // its salts at bytes 8 to 16.
        let salt = log.get_mut(40).context("the log has a frame")?;
        *salt ^= 0xff;
        fs::write(&wal, log)?;

        assert_eq!(read_from_a_copy(dir.path()).await?, "committed");
        Ok(())
    }

    /// A journal that holds an unfinished change is rolled back in the copy,
    /// which gives the rows from before the change (#234)
    #[tokio::test]
    async fn test_open_backup_rolls_back_an_unfinished_change_in_a_copy() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        write_interrupted_change(dir.path())?;

        assert_eq!(read_from_a_copy(dir.path()).await?, "before");
        Ok(())
    }

    /// A journal that holds no change, empty or with no header, leaves the
    /// committed rows (#234)
    #[tokio::test]
    async fn test_open_backup_reads_past_a_journal_that_is_not_hot() -> anyhow::Result<()> {
        for journal in [Vec::new(), vec![0; 512]] {
            let dir = TempDir::new()?;
            write(
                &dir.path().join("Manifest.db"),
                "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
            )?;
            fs::write(dir.path().join("Manifest.db-journal"), &journal)?;

            assert_eq!(
                read_from_a_copy(dir.path()).await?,
                "found",
                "{}",
                journal.len()
            );
        }
        Ok(())
    }

    /// A backup's database with both a `-wal` and a `-journal` beside it is
    /// refused, before anything is copied (#234, rule 3)
    #[tokio::test]
    async fn test_open_backup_refuses_both_a_log_and_a_journal() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        write_committed_log(dir.path(), true)?;
        fs::write(dir.path().join("Manifest.db-journal"), [])?;

        let (error, copied) = refused(dir.path(), Hooks::none()).await?;

        assert_eq!(
            error,
            format!(
                "{} has both a -wal and a -journal beside it, which neither Finder nor a \
                 device leaves.",
                dir.path().join("Manifest.db").display()
            )
        );
        assert!(!copied);
        Ok(())
    }

    /// A source that changes while it is copied is refused, and the copy
    /// removed (#234)
    #[tokio::test]
    async fn test_open_backup_refuses_a_source_that_changes_while_it_is_copied()
    -> anyhow::Result<()> {
        for changed in ["Manifest.db", "Manifest.db-wal"] {
            let dir = TempDir::new()?;
            write_committed_log(dir.path(), false)?;
            let path = dir.path().join(changed);
            let hooks = Hooks {
                at: Arc::new(move |moment| {
                    if matches!(moment, Moment::Copied(_)) {
                        let appended = fs::OpenOptions::new()
                            .append(true)
                            .open(&path)
                            .and_then(|mut file| io::Write::write_all(&mut file, b"more"));
                        assert!(appended.is_ok(), "{appended:?}");
                    }
                }),
                ..Hooks::none()
            };
            let before = state(dir.path())?;

            let opened = open_backup_hooked(dir.path(), hooks, &mut 0).await;

            let error = opened.err().map_or_default(|error| format!("{error:#}"));
            assert_eq!(
                error,
                being_written(&dir.path().join("Manifest.db")),
                "{changed}"
            );
            // Only the file that the test changed has changed.
            let after = state(dir.path())?;
            assert_eq!(after.len(), before.len());
            for (old, new) in before.iter().zip(&after) {
                assert_eq!(old == new, old.0 != changed, "{}", old.0);
            }
        }
        Ok(())
    }

    /// The marker that `SQLite` writes in front of the name of a super-journal
    /// for a database with pages of 4 KiB: the number of the page that holds
    /// its lock bytes
    const SUPER_JOURNAL_MARKER: [u8; 4] = ((0x4000_0000_u32 >> 12) + 1).to_be_bytes();

    /// A journal that names a super-journal is refused, whatever the marker
    /// in front of the name, and the file it names is left as it is (#234,
    /// rule 4)
    #[tokio::test]
    async fn test_open_backup_refuses_a_journal_that_names_another_file() -> anyhow::Result<()> {
        for marker in [SUPER_JOURNAL_MARKER, [0xff; 4]] {
            let dir = TempDir::new()?;
            let target = dir.child(format!("notes{SUPER_JOURNAL_SUFFIX}"));
            let backup = dir.child("backup");
            backup.create_dir_all()?;
            write_journal_naming(backup.path(), target.path(), marker)?;
            let before = fs::read(target.path())?;

            let (error, copied) = refused(backup.path(), Hooks::none()).await?;

            assert_eq!(
                error,
                format!(
                    "{}-journal names another file as part of a transaction across databases, \
                     which a backup never holds.",
                    backup.path().join("Manifest.db").display()
                ),
                "{marker:?}"
            );
            assert!(copied, "{marker:?}");
            assert_eq!(fs::read(target.path())?, before, "{marker:?}");
        }
        Ok(())
    }

    /// A backup's database is refused without a copy when the volume has no
    /// room for it
    #[tokio::test]
    async fn test_open_backup_refuses_a_copy_without_room() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        write_committed_log(dir.path(), false)?;
        let hooks = Hooks {
            available: Arc::new(|_| Ok(private_copy::MARGIN)),
            ..Hooks::none()
        };

        let (error, copied) = refused(dir.path(), hooks).await?;

        assert!(
            error.starts_with("There is not enough free space in "),
            "{error}"
        );
        assert!(
            error.ends_with(&format!(
                " for a copy of {} and the -wal beside it, which idig reads: it needs about 1 \
                 MiB, and 64 MiB are free.",
                dir.path().join("Manifest.db").display()
            )),
            "{error}"
        );
        assert!(!copied);
        Ok(())
    }

    /// The room that a copy needs is what [`private_copy::needed`] counts
    /// for the log beside the database, with the margin: a `-shm` for a
    /// write-ahead log, none for a journal
    #[tokio::test]
    async fn test_open_backup_needs_room_for_what_it_copies() -> anyhow::Result<()> {
        for (suffix, wal) in [("-wal", true), ("-journal", false)] {
            for spare in [0, 1] {
                let dir = TempDir::new()?;
                if wal {
                    write_committed_log(dir.path(), false)?;
                } else {
                    write(
                        &dir.path().join("Manifest.db"),
                        "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
                    )?;
                    fs::write(dir.path().join("Manifest.db-journal"), [])?;
                }
                let size = |name: &str| fs::metadata(dir.path().join(name)).map(|file| file.len());
                let needed = private_copy::needed(
                    size("Manifest.db")?,
                    size(&format!("Manifest.db{suffix}"))?,
                    wal,
                );
                // One byte short, or just enough
                let available = needed
                    .saturating_add(private_copy::MARGIN)
                    .saturating_add(spare)
                    .saturating_sub(1);
                let hooks = Hooks {
                    available: Arc::new(move |_| Ok(available)),
                    ..Hooks::none()
                };

                let opened = open_backup_hooked(dir.path(), hooks, &mut 0).await;

                match opened {
                    Ok(connection) => {
                        assert_eq!(spare, 1, "{suffix}");
                        let name = read_marker(connection).await?;
                        assert_eq!(name, if wal { "in the log" } else { "found" }, "{suffix}");
                    }
                    Err(error) => {
                        let error = format!("{error:#}");
                        assert_eq!(spare, 0, "{suffix}: {error}");
                        assert!(
                            error.starts_with("There is not enough free space"),
                            "{suffix}: {error}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// A backup's database is read from a copy when `SQLite` cannot open it
    /// in place, as an older macOS might refuse its name (#198)
    #[tokio::test]
    async fn test_open_backup_reads_a_copy_when_it_cannot_read_in_place() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        write(
            &dir.path().join("Manifest.db"),
            "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
        )?;
        let before = state(dir.path())?;
        let (hooks, copy) = seeing_the_copy();
        let hooks = Hooks {
            in_place: |_| {
                Err(
                    rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_CANTOPEN), None)
                        .into(),
                )
            },
            ..hooks
        };
        let mut copies = 0;

        let connection = open_backup_hooked(dir.path(), hooks, &mut copies).await?;

        assert_eq!(copies, 1);
        assert!(connection.in_place.is_none());
        assert_eq!(read_marker(connection).await?, "found");
        assert!(!seen(&copy)?.exists());
        assert_eq!(state(dir.path())?, before);
        Ok(())
    }

    /// Any other failure to open it in place is reported, without a copy
    #[tokio::test]
    async fn test_open_backup_reports_other_failures_to_read_in_place() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        write(
            &dir.path().join("Manifest.db"),
            "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
        )?;
        let hooks = Hooks {
            in_place: |_| {
                Err(
                    rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_NOTADB), None)
                        .into(),
                )
            },
            ..Hooks::none()
        };

        let (error, copied) = refused(dir.path(), hooks).await?;

        assert!(error.contains("file is not a database"), "{error}");
        assert!(!copied);
        Ok(())
    }

    /// A compressed database is copied whole, as it shows no holes
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_open_backup_copies_a_compressed_database() -> anyhow::Result<()> {
        let source = TempDir::new()?;
        let dir = TempDir::new()?;
        // macOS compresses only what gets smaller.
        write_committed_log_padded(source.path(), false, 600_000)?;
        let compressed_copy = Command::new("/usr/bin/ditto")
            .args(["--noclone", "--hfsCompression"])
            .arg(source.path().join("Manifest.db"))
            .arg(dir.path().join("Manifest.db"))
            .status()?;
        assert!(compressed_copy.success());
        copy_files(source.path(), dir.path(), &["Manifest.db-wal"])?;
        // Without it, the test would check only a plain file.
        assert!(compressed(&fs::metadata(dir.path().join("Manifest.db"))?));

        assert_eq!(read_from_a_copy(dir.path()).await?, "in the log");
        Ok(())
    }

    /// Set in a child process of the test binary, to the database whose lock
    /// [`test_lock_holder_in_a_child_process`] holds
    const LOCK_HOLDER: &str = "IDIG_TEST_LOCK_HOLDER";

    /// Set in that child process, to what it runs to take the lock
    const LOCK_HOLDER_SQL: &str = "IDIG_TEST_LOCK_HOLDER_SQL";

    /// Set in that child process instead, to the first byte that it locks
    /// as a writer, by itself rather than through `SQLite`
    const LOCK_HOLDER_BYTE: &str = "IDIG_TEST_LOCK_HOLDER_BYTE";

    /// What the child prints once it holds the lock
    const LOCK_HELD: &str = "idig-test-lock-held";

    /// In the child process that [`hold_lock`] starts, holds a lock on a
    /// database until its input ends, and otherwise does nothing
    #[test]
    fn test_lock_holder_in_a_child_process() -> anyhow::Result<()> {
        use std::io::{Read as _, Write as _};
        let Some(path) = env::var_os(LOCK_HOLDER) else {
            return Ok(());
        };
        let held: Box<dyn Any> = if let Ok(byte) = env::var(LOCK_HOLDER_BYTE) {
            let file = fs::OpenOptions::new().read(true).write(true).open(&path)?;
            private_copy::lock_for_writing(&file, (byte.parse()?, 1))?;
            Box::new(file)
        } else {
            let connection = Connection::open(&path)?;
            connection.execute_batch(&env::var(LOCK_HOLDER_SQL)?)?;
            Box::new(connection)
        };
        let mut stdout = io::stdout();
        writeln!(stdout, "{LOCK_HELD}")?;
        stdout.flush()?;
        io::stdin().read_to_end(&mut Vec::new())?;
        drop(held);
        Ok(())
    }

    /// A child process that holds the locks that `sql` takes in the
    /// database at `path`, until it is dropped, and what it prints
    struct LockHolder {
        child: Child,
        output: io::Lines<io::BufReader<ChildStdout>>,
    }

    impl Drop for LockHolder {
        fn drop(&mut self) {
            // Ending its input ends it. What it prints until then is read, so
            // that it does not fail to print it.
            drop(self.child.stdin.take());
            for line in self.output.by_ref() {
                drop(line);
            }
            drop(self.child.wait());
        }
    }

    /// A child process that holds the locks that `sql` takes in the database
    /// at `path`
    fn hold_lock(path: &Path, sql: &str) -> anyhow::Result<LockHolder> {
        hold(path, (LOCK_HOLDER_SQL, sql.to_owned()))
    }

    /// A child process that holds a writer's lock on byte `byte` of the
    /// file at `path`
    fn hold_byte(path: &Path, byte: i64) -> anyhow::Result<LockHolder> {
        hold(path, (LOCK_HOLDER_BYTE, byte.to_string()))
    }

    /// A child process that holds the lock on the file at `path` that
    /// `what` says
    fn hold(path: &Path, (name, value): (&str, String)) -> anyhow::Result<LockHolder> {
        use std::io::BufRead as _;
        use std::process::Stdio;
        // The test binary names tests without the crate.
        let module = module_path!();
        let module = module.split_once("::").map_or(module, |(_, rest)| rest);
        let mut child = Command::new(env::current_exe()?)
            .args([
                "--exact",
                &format!("{module}::test_lock_holder_in_a_child_process"),
                "--nocapture",
            ])
            .env(LOCK_HOLDER, path)
            .env(name, value)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().context("the child's output is piped")?;
        let mut holder = LockHolder {
            child,
            output: io::BufReader::new(stdout).lines(),
        };
        while let Some(line) = holder.output.next() {
            if line?.contains(LOCK_HELD) {
                return Ok(holder);
            }
        }
        anyhow::bail!("the child ended before it held the lock")
    }

    /// A backup that another program writes is refused before it is
    /// copied, in rollback mode and in write-ahead log mode (#234)
    #[tokio::test]
    async fn test_open_backup_refuses_a_database_another_program_writes() -> anyhow::Result<()> {
        for wal in [false, true] {
            let dir = TempDir::new()?;
            let db = dir.path().join("Manifest.db");
            if wal {
                write_in_wal_mode(&db)?;
            } else {
                write(
                    &db,
                    "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
                )?;
            }
            let _writer = hold_lock(
                &db,
                "BEGIN IMMEDIATE; INSERT INTO marker VALUES ('uncommitted');",
            )?;
            let beside = if wal {
                "Manifest.db-wal"
            } else {
                "Manifest.db-journal"
            };
            assert!(dir.path().join(beside).exists(), "{beside}");

            let (error, copied) = refused(dir.path(), Hooks::none()).await?;

            assert_eq!(error, being_written(&db), "{wal}");
            assert!(!copied, "{wal}");
        }
        Ok(())
    }

    /// Only the bytes that a writer locks count. A reader locks byte 128 of
    /// the `-shm` for a moment while it sets it up, and nothing locks the
    /// bytes around those of the database (#234)
    #[tokio::test]
    async fn test_open_backup_checks_only_the_bytes_that_a_writer_locks() -> anyhow::Result<()> {
        let (start, length) = private_copy::DATABASE_LOCKS;
        let last = start.saturating_add(length).saturating_sub(1);
        for (file, byte, writing) in [
            ("Manifest.db-shm", 119, false),
            ("Manifest.db-shm", 120, true),
            ("Manifest.db-shm", 127, true),
            ("Manifest.db-shm", 128, false),
            ("Manifest.db", start.saturating_sub(1), false),
            ("Manifest.db", start, true),
            ("Manifest.db", last, true),
            ("Manifest.db", last.saturating_add(1), false),
        ] {
            let dir = TempDir::new()?;
            write_committed_log(dir.path(), true)?;
            let _holder = hold_byte(&dir.path().join(file), byte)?;

            if writing {
                let (error, copied) = refused(dir.path(), Hooks::none()).await?;
                assert_eq!(
                    error,
                    being_written(&dir.path().join("Manifest.db")),
                    "{file}, {byte}"
                );
                assert!(!copied, "{file}, {byte}");
            } else {
                let name = read_from_a_copy(dir.path()).await?;
                assert_eq!(name, "in the log", "{file}, {byte}");
            }
        }
        Ok(())
    }

    /// A backup that another program only reads is read, as readers take
    /// only shared locks
    #[tokio::test]
    async fn test_open_backup_reads_a_database_another_program_reads() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("Manifest.db");
        write_in_wal_mode(&db)?;
        let _reader = hold_lock(
            &db,
            "PRAGMA wal_autocheckpoint = 0;
             UPDATE marker SET name = 'in the log';
             BEGIN;
             CREATE TEMP TABLE seen AS SELECT * FROM marker;",
        )?;

        assert_eq!(read_from_a_copy(dir.path()).await?, "in the log");
        Ok(())
    }

    /// A backup's database that is read in place is not copied, and the
    /// handler that would remove a copy is not set up
    #[tokio::test]
    async fn test_open_backup_copies_nothing_to_read_in_place() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        write(
            &dir.path().join("Manifest.db"),
            "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
        )?;
        let (hooks, copy) = seeing_the_copy();
        let mut copies = 0;

        let connection = open_backup_hooked(dir.path(), hooks, &mut copies).await?;

        assert_eq!(read_marker(connection).await?, "found");
        assert_eq!(copies, 0);
        assert!(
            copy.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
        );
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
        write(
            db.path(),
            "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
        )?;
        fs::set_permissions(db.path(), fs::Permissions::from_mode(0o400))?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500))?;

        let mut reads = Vec::new();
        for opening in OPENINGS {
            reads.push(match opening.open(db.path()).await {
                Ok(connection) => read_marker(connection).await,
                Err(error) => Err(error),
            });
        }
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;

        for read in reads {
            assert_eq!(read?, "found");
        }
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

    /// Only the parts of a file that hold data count, not the holes of a
    /// sparse file, which take no room on disk (#169)
    #[test]
    fn test_data_size_leaves_out_holes() -> anyhow::Result<()> {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let dir = TempDir::new()?;
        let block = [b'a'; 4096];
        let sparse_path = dir.path().join("sparse");
        let mut sparse = fs::File::create_new(&sparse_path)?;
        sparse.write_all(&block)?;
        sparse.seek(SeekFrom::Start(1 << 20))?;
        sparse.write_all(&block)?;
        sparse.set_len(1 << 30)?;
        let full_path = dir.path().join("full");
        let mut full = fs::File::create_new(&full_path)?;
        full.write_all(&[b'a'; 10_000])?;
        let empty_path = dir.path().join("empty");
        let empty = fs::File::create_new(&empty_path)?;
        let late_path = dir.path().join("late");
        let mut late = fs::File::create_new(&late_path)?;
        late.seek(SeekFrom::Start(1 << 20))?;
        late.write_all(&block)?;
        late.set_len(1 << 30)?;

        let sizes = [
            data_size(&sparse, &sparse_path)?,
            data_size(&full, &full_path)?,
            data_size(&empty, &empty_path)?,
            data_size(&late, &late_path)?,
        ];

        assert_eq!(sizes, [8192, 10_000, 0, 4096]);
        Ok(())
    }

    /// A file that macOS compresses, as `ditto --hfsCompression` leaves it,
    /// counts in full, though it takes less room than it holds and reports
    /// no data where seeking looks for it
    #[cfg(target_os = "macos")]
    #[test]
    fn test_data_size_counts_a_compressed_file_in_full() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let plain = dir.path().join("plain");
        fs::write(&plain, "notes ".repeat(100_000))?;
        let path = dir.path().join("compressed");
        let copied = Command::new("/usr/bin/ditto")
            .args(["--noclone", "--hfsCompression"])
            .arg(&plain)
            .arg(&path)
            .status()?;
        assert!(copied.success());
        let file = fs::File::open(&path)?;
        // Without it, the test would check only a plain file.
        assert!(compressed(&file.metadata()?));
        assert!(!compressed(&fs::metadata(&plain)?));

        let size = data_size(&file, &path)?;

        assert_eq!(size, 600_000);
        Ok(())
    }

    /// A file of `length` bytes that holds `data` at these extents, sorted and
    /// apart, as a volume reports it to `SEEK_DATA` and `SEEK_HOLE`
    #[derive(Clone, Copy)]
    struct SparseFile<'a> {
        length: u64,
        data: &'a [(u64, u64)],
        /// `SEEK_DATA` from within data gives the start of the next data, as
        /// gnulib reports of macOS 14
        data_skips_ahead: bool,
        /// `SEEK_HOLE` fails with ENXIO when only the end of the file
        /// follows, as gnulib reports of macOS
        no_hole_at_end: bool,
    }

    impl SparseFile<'_> {
        fn seek(self, position: SeekFrom) -> Result<u64, Errno> {
            let within = |offset: u64| {
                self.data
                    .iter()
                    .find(|&&(start, end)| start <= offset && offset < end)
            };
            match position {
                SeekFrom::Hole(offset) if offset < self.length => match within(offset) {
                    Some(&(_, end)) if end == self.length && self.no_hole_at_end => {
                        Err(Errno::NXIO)
                    }
                    Some(&(_, end)) => Ok(end),
                    None => Ok(offset),
                },
                SeekFrom::Data(offset) if offset < self.length => {
                    if within(offset).is_some() && !self.data_skips_ahead {
                        return Ok(offset);
                    }
                    self.data
                        .iter()
                        .map(|&(start, _)| start)
                        .find(|&start| start > offset)
                        .ok_or(Errno::NXIO)
                }
                // No answer is needed there.
                _ => panic!("sought at or past the end"),
            }
        }
    }

    /// Counts the data of a file of `length` bytes with `seek`, and fails
    /// rather than seek far more often than a few extents need, so that a
    /// walk that never ends fails instead
    fn count_with(length: u64, mut seek: impl FnMut(SeekFrom) -> Result<u64, Errno>) -> u64 {
        let mut calls = 0_u32;
        count_data(length, |position| {
            calls = calls.saturating_add(1);
            assert!(calls <= 100, "seeking did not end");
            seek(position)
        })
    }

    /// The data between the holes adds up the same, whichever of the faults
    /// that macOS has in seeking the volume shows
    #[test]
    fn test_count_data_adds_up_the_data_between_holes() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        // The length, the extents that hold data, and how much they hold
        type Case = (u64, &'static [(u64, u64)], u64);
        let files: [Case; 6] = [
            (0, &[], 0),
            (10_000, &[(0, 10_000)], 10_000),
            (GIB, &[], 0),
            (GIB, &[(0, 4096), (MIB, MIB + 4096)], 8192),
            (GIB, &[(4096, 8192)], 4096),
            (
                GIB,
                &[(0, 4096), (MIB, MIB + 8192), (GIB - 4096, GIB)],
                16_384,
            ),
        ];

        for (length, extents, held) in files {
            for (data_skips_ahead, no_hole_at_end) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let file = SparseFile {
                    length,
                    data: extents,
                    data_skips_ahead,
                    no_hole_at_end,
                };
                assert_eq!(
                    count_with(length, |position| file.seek(position)),
                    held,
                    "{extents:?} of {length}, skipping ahead: {data_skips_ahead}, \
                     no hole at the end: {no_hole_at_end}"
                );
            }
        }
    }

    /// When seeking fails, or its answers contradict each other, the file
    /// counts in full, as nothing then shows where its holes are
    #[test]
    fn test_count_data_counts_the_length_when_seeking_tells_nothing() {
        const LENGTH: u64 = 1 << 30;
        let fails = |_| Err(Errno::IO);
        // As a file that macOS compresses reports
        let finds_nothing = |_| Err(Errno::NXIO);
        let both_at_start = |_| Ok(0);
        let hole_before = |position| match position {
            SeekFrom::Hole(_) => Ok(0),
            SeekFrom::Data(offset) => Ok(offset.saturating_add(4096)),
            _ => Err(Errno::INVAL),
        };
        let data_before = |position| match position {
            SeekFrom::Hole(offset) if offset < 4096 => Ok(4096),
            SeekFrom::Hole(offset) => Ok(offset),
            _ => Ok(0),
        };
        // No data can start at the end, or past it.
        let data_at_end = |position| match position {
            SeekFrom::Hole(offset) => Ok(offset),
            _ => Ok(LENGTH),
        };
        let data_past_end = |position| match position {
            SeekFrom::Hole(offset) => Ok(offset),
            _ => Ok(LENGTH.saturating_add(1)),
        };

        let counts = [
            count_with(LENGTH, fails),
            count_with(LENGTH, finds_nothing),
            count_with(LENGTH, both_at_start),
            count_with(LENGTH, hole_before),
            count_with(LENGTH, data_before),
            count_with(LENGTH, data_at_end),
            count_with(LENGTH, data_past_end),
        ];

        assert_eq!(counts, [LENGTH; 7]);
    }

    /// Each setting of `harden`, as `SQLite` reports it
    #[tokio::test]
    async fn test_open_applies_the_settings_for_untrusted_databases() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("Manifest.db");
        write(&path, "CREATE TABLE marker (name TEXT)")?;

        for opening in OPENINGS {
            settings_are_for_untrusted_databases(opening.open(&path).await?).await?;
        }
        Ok(())
    }

    /// Checks each setting of `harden` on `connection`
    async fn settings_are_for_untrusted_databases(
        connection: DatabaseConnection,
    ) -> anyhow::Result<()> {
        let settings = connection
            .read(|connection| {
                let mut settings = Vec::new();
                for (name, config) in [
                    ("defensive", DbConfig::SQLITE_DBCONFIG_DEFENSIVE),
                    ("enable_view", DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW),
                    ("enable_trigger", DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER),
                    ("trusted_schema", DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA),
                    ("dqs_dml", DbConfig::SQLITE_DBCONFIG_DQS_DML),
                ] {
                    settings.push((name, i64::from(connection.db_config(config)?)));
                }
                for (name, limit) in [
                    ("length", Limit::SQLITE_LIMIT_LENGTH),
                    ("sql_length", Limit::SQLITE_LIMIT_SQL_LENGTH),
                    ("column", Limit::SQLITE_LIMIT_COLUMN),
                    ("expr_depth", Limit::SQLITE_LIMIT_EXPR_DEPTH),
                    ("schema", Limit::SQLITE_LIMIT_SCHEMA),
                    ("attached", Limit::SQLITE_LIMIT_ATTACHED),
                ] {
                    settings.push((name, i64::from(connection.limit(limit)?)));
                }
                for name in [
                    "cell_size_check",
                    "mmap_size",
                    "hard_heap_limit",
                    "temp_store",
                ] {
                    settings.push((
                        name,
                        connection.pragma_query_value(None, name, |row| row.get(0))?,
                    ));
                }
                Ok(settings)
            })
            .await?;

        assert_eq!(
            settings,
            [
                ("defensive", 1),
                ("enable_view", 0),
                ("enable_trigger", 0),
                ("trusted_schema", 0),
                ("dqs_dml", 0),
                ("length", 16_777_216),
                ("sql_length", 1_048_576),
                ("column", 100),
                ("expr_depth", 100),
                ("schema", 1000),
                ("attached", 0),
                ("cell_size_check", 1),
                ("mmap_size", 0),
                ("hard_heap_limit", 268_435_456),
                ("temp_store", 2),
            ]
        );
        Ok(())
    }

    /// A schema that goes past a limit of [`LIMITS`] fails to open, rather
    /// than make `SQLite` hold it
    #[tokio::test]
    async fn test_open_refuses_a_schema_past_the_limits() -> anyhow::Result<()> {
        let deep = format!(
            "CREATE TABLE Files (fileID TEXT CHECK (length(fileID) > 0{}))",
            " + 0".repeat(100)
        );
        let wide = format!(
            "CREATE TABLE Files ({})",
            (0..101)
                .map(|column| format!("c{column}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let long = format!(
            "CREATE TABLE Files (fileID TEXT DEFAULT '{}')",
            "a".repeat(1 << 20)
        );
        let many = (0..1001)
            .map(|table| format!("CREATE TABLE t{table} (c);"))
            .collect::<Vec<_>>()
            .concat();
        let dir = TempDir::new()?;
        let mut paths = Vec::new();
        for (name, schema) in [
            ("deep", deep),
            ("wide", wide),
            ("long", long),
            ("many", many),
        ] {
            dir.child(name).create_dir_all()?;
            let path = dir.path().join(name).join("Manifest.db");
            write(&path, &format!("BEGIN; {schema}; COMMIT;"))?;
            paths.push(path);
        }

        for opening in OPENINGS {
            let mut errors = Vec::new();
            for path in &paths {
                let error = open_error(opening, path).await;
                errors.push(
                    error
                        .strip_prefix(&format!("Failed to read {}: ", path.display()))
                        .unwrap_or(&error)
                        .to_owned(),
                );
            }
            schema_errors_are_past_the_limits(&errors);
        }
        Ok(())
    }

    /// Checks the errors of `test_open_refuses_a_schema_past_the_limits`
    fn schema_errors_are_past_the_limits(errors: &[String]) {
        assert_eq!(
            errors,
            [
                "malformed database schema (Files) - Expression tree is too large (maximum \
                 depth 100)",
                "malformed database schema (Files) - too many columns on Files",
                "malformed database schema (Files) - string or blob too big",
                "too many schema objects",
            ]
        );
    }

    /// idig attaches no other database, and the connection allows none
    #[tokio::test]
    async fn test_open_allows_no_attached_database() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("Manifest.db");
        write(&path, "CREATE TABLE marker (name TEXT)")?;
        for opening in OPENINGS {
            let connection = opening.open(&path).await?;

            let attached = connection
                .read(|connection| Ok(connection.execute_batch("ATTACH ':memory:' AS other")?))
                .await;

            let error = attached.err().map_or_default(|error| format!("{error:#}"));
            assert_eq!(
                error,
                format!(
                    "Failed to read {}: too many attached databases - max 0",
                    path.display()
                ),
                "{opening:?}"
            );
        }
        Ok(())
    }

    /// `SQLite` interrupts a query once idig's processor time has passed the
    /// deadline, which is reported as such (#157)
    ///
    /// The query runs on this thread, without the check while waiting, so
    /// only `SQLite`'s own check can stop it. It counts to a million, which
    /// takes far more than the thousand instructions between checks, and
    /// would finish without them.
    #[test]
    fn test_open_interrupts_a_query_once_the_deadline_has_passed() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let path = dir.path().join("Manifest.db");
        write(&path, "CREATE TABLE marker (name TEXT)")?;
        let connection = harden(open_by_path(&path)?, &path, Duration::ZERO)?;

        let count = connection.query_row(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000000) \
             SELECT count(*) FROM n",
            [],
            |row| row.get::<_, i64>(0),
        );

        let error = count.map_err(|error| explain(&path, Failure::Read(error.into())).to_string());
        assert_eq!(error, Err(TOO_LONG.to_owned()));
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
        let dir = TempDir::new()?;
        let path = dir.child("Manifest.db");
        write(
            path.path(),
            "CREATE TABLE marker (name TEXT);
             CREATE INDEX marker_name ON marker (name);
             INSERT INTO marker VALUES ('found');
             ANALYZE;
             PRAGMA writable_schema = ON;
             UPDATE sqlite_master SET sql = 'CREATE TABLE sqlite_stat1 (tbl, idx, stat \
             GENERATED ALWAYS AS (instr(printf(''%.*c'', 6000000, ''a''), \
             printf(''%.*c'', 3000000, ''a'') || ''b'')) VIRTUAL)' \
             WHERE name = 'sqlite_stat1';",
        )?;

        for opening in OPENINGS {
            // Only a safety net, so that a failing test ends before
            // cargo-mutants gives up on it.
            let result = timeout(
                Duration::from_secs(10),
                opening.open_within(path.path(), Duration::from_secs(1)),
            )
            .await?;

            assert_eq!(
                result.err().map(|error| error.to_string()),
                Some(TOO_LONG.to_owned()),
                "{opening:?}"
            );
        }
        Ok(())
    }

    /// A panic while reading is a panic of the caller, not a read that found
    /// nothing (#196)
    #[tokio::test]
    #[should_panic(expected = "the read panicked")]
    async fn test_read_panics_when_the_read_panics() {
        // Without a connection, nothing panics, and the test fails.
        let Ok(memory) = Connection::open_in_memory() else {
            return;
        };
        let connection = DatabaseConnection::from_connection(memory);

        let _: anyhow::Result<()> = connection.read(|_| panic!("the read panicked")).await;
    }

    /// Once the deadline has passed, a read gives up at once, while an
    /// earlier read may still hold the connection
    #[tokio::test]
    #[expect(
        clippy::await_holding_lock,
        reason = "the test holds the connection, as a read that the deadline ended does"
    )]
    async fn test_read_gives_up_once_the_deadline_has_passed() -> anyhow::Result<()> {
        let connection = DatabaseConnection {
            deadline: Duration::ZERO,
            ..DatabaseConnection::from_connection(Connection::open_in_memory()?)
        };
        let held = Arc::clone(&connection.connection);
        let guard = held.lock().unwrap_or_else(PoisonError::into_inner);

        let read = timeout(Duration::from_secs(10), connection.read(|_| Ok(()))).await?;
        drop(guard);

        assert_eq!(
            read.err().map(|error| error.to_string()),
            Some(TOO_LONG.to_owned())
        );
        Ok(())
    }
}
