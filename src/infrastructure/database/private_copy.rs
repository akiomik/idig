//! A private copy of a backup's `Manifest.db` and the `-wal` or `-journal`
//! beside it, which `SQLite` reads as it applies the change that the log
//! holds, without writing the backup (#234, rule 2)

use super::connection::{each_data_run, processor_time};
use crate::infrastructure::private_files::{self, DIRECTORY_DATABASE};
use anyhow::{Context as _, ensure};
use rustix::fd::OwnedFd;
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, fstat, fstatvfs, openat, seek, statat};
use rustix::process::geteuid;
use std::env;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Attempts at finding an unused name for the copy's directory
const NAME_ATTEMPTS: u32 = 100;

/// How much is read and written at a time
const CHUNK: usize = 1 << 20;

/// What is left free on the volume, past what the copy is expected to take,
/// so that the copy does not take the last of it
pub(super) const MARGIN: u64 = 64 << 20;

/// The last 8 bytes of a journal that names a super-journal, and the first
/// 8 of every journal's header
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// The first byte of the database that `SQLite` locks, `PENDING_BYTE`, and
/// how many it locks: that one, `RESERVED_BYTE` and the 510 shared bytes
pub(super) const DATABASE_LOCKS: (i64, i64) = (0x4000_0000, 512);

/// The bytes of a `-shm` file that `SQLite` locks to change the log or the
/// database: the write, checkpoint, recovery and five reader locks, from
/// byte 120
///
/// Byte 128 is left out. A reader locks it for a moment while it sets the
/// `-shm` up, and a writer takes byte 120 before it writes.
pub(super) const SHM_LOCKS: (i64, i64) = (120, 8);

/// A directory in the temporary directory that only idig's user can enter,
/// which holds a copy of a backup's database, and is removed when dropped
#[derive(Debug)]
pub(super) struct PrivateCopy {
    dir: CopyDir,
}

/// The directory of a [`PrivateCopy`], to make the copy in, which the copy
/// removes
#[derive(Debug)]
pub(super) struct CopyDir {
    /// Its path, below the canonical path of the temporary directory
    path: PathBuf,
    /// The directory, as it was created
    fd: OwnedFd,
}

/// Why [`copy`] stopped
#[derive(Debug)]
pub(super) enum CopyError {
    /// idig's processor time passed the deadline
    TooLong,
    /// The source ended before the length to copy
    Ended,
    /// Reading the source or writing the copy failed
    Io(io::Error),
}

impl From<io::Error> for CopyError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl PrivateCopy {
    /// Creates the directory, empty, in the canonical path of the temporary
    /// directory, and checks that it is idig's own
    ///
    /// The path is canonical so that it stays the path of the directory that
    /// was checked, as `SQLite` opens the copy by its path, to write it. So
    /// no other user may be able to change the temporary directory or one
    /// above it, as [`check_ancestors`] checks: they could rename the
    /// private directory and put one of theirs in its place, with a hard
    /// link to a file of yours that `SQLite` would then write. A program of
    /// idig's own user could still do so. It could read the backup anyway,
    /// so this does not guard against it, as for the decrypted copy of an
    /// encrypted backup.
    pub(super) fn create() -> anyhow::Result<Self> {
        let temp = env::temp_dir();
        let temp = fs::canonicalize(&temp)
            .with_context(|| format!("Failed to resolve {}", temp.display()))?;
        check_ancestors(&temp)?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        let names = (0..NAME_ATTEMPTS)
            .map(|attempt| temp.join(format!("idig-copy-{}-{nanos}-{attempt}", process::id())));
        Self::create_first_unused(&temp, names)
    }

    /// Creates the directory at the first of `names` in `temp` at which
    /// nothing is, and checks it
    fn create_first_unused(
        temp: &Path,
        names: impl IntoIterator<Item = PathBuf>,
    ) -> anyhow::Result<Self> {
        for dir in names {
            match private_files::create_directory(&dir) {
                Ok(()) => return Self::check(dir),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Failed to create {}", dir.display()));
                }
            }
        }
        anyhow::bail!(
            "Failed to find an unused name for a copy of Manifest.db in {}",
            temp.display()
        )
    }

    /// Opens the directory that was just created at `path`, and checks that
    /// it is a directory of idig's user that only that user can enter
    fn check(path: PathBuf) -> anyhow::Result<Self> {
        // Removed when dropped, also if the check fails
        let opened = openat(
            CWD,
            &path,
            // `union` rather than `|`, which cargo-mutants would turn into
            // `^`, the same for flags that share no bit
            OFlags::RDONLY
                .union(OFlags::DIRECTORY)
                .union(OFlags::NOFOLLOW)
                .union(OFlags::CLOEXEC),
            Mode::empty(),
        );
        let fd = match opened {
            Ok(fd) => fd,
            Err(error) => {
                private_files::remove(&path);
                return Err(io::Error::from(error))
                    .with_context(|| format!("Failed to open {}", path.display()));
            }
        };
        let copy = Self {
            dir: CopyDir { path, fd },
        };
        let stat = fstat(&copy.dir.fd)
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to check {}", copy.dir.path.display()))?;
        ensure!(
            FileType::from_raw_mode(stat.st_mode) == FileType::Directory
                && stat.st_uid == geteuid().as_raw()
                && stat.st_mode & 0o777 == 0o700,
            "{} is not a directory that only you can enter",
            copy.dir.path.display()
        );
        Ok(copy)
    }

    /// The directory, to make the copy in
    pub(super) const fn dir(&self) -> &CopyDir {
        &self.dir
    }
}

/// Fails unless only idig's user or the system can change `dir` and each
/// directory above it, or rename what they hold
///
/// Each must be a directory, not a link, owned by idig's user or by root,
/// that only its owner can write to, or that is sticky, as `/tmp` is: then
/// others can add to it, but not rename or remove what is not theirs. These
/// only their owners can change. `dir` is canonical, so a link on the way
/// would have been put there since.
///
/// Access control lists that let others write are not seen, as for a
/// backup's own directories.
fn check_ancestors(dir: &Path) -> anyhow::Result<()> {
    let user = geteuid().as_raw();
    for ancestor in dir.ancestors() {
        let stat = statat(CWD, ancestor, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to check {}", ancestor.display()))?;
        let owned = stat.st_uid == user || stat.st_uid == 0;
        let others_write = stat.st_mode & 0o022 != 0;
        let sticky = stat.st_mode & 0o1000 != 0;
        ensure!(
            FileType::from_raw_mode(stat.st_mode) == FileType::Directory
                && owned
                && (!others_write || sticky),
            "{} is not a directory that only you or the system can change, so idig makes no \
             copy of Manifest.db in it. Set TMPDIR to one that is.",
            ancestor.display()
        );
    }
    Ok(())
}

impl Drop for PrivateCopy {
    #[inline]
    fn drop(&mut self) {
        private_files::remove(&self.dir.path);
    }
}

impl CopyDir {
    /// Another handle of the directory, for a worker thread
    pub(super) fn try_clone(&self) -> anyhow::Result<Self> {
        let fd = self
            .fd
            .try_clone()
            .with_context(|| format!("Failed to open {}", self.path.display()))?;
        Ok(Self {
            path: self.path.clone(),
            fd,
        })
    }

    /// The path of the copy of the database
    pub(super) fn database(&self) -> PathBuf {
        self.path.join(DIRECTORY_DATABASE)
    }

    /// The path of the directory, to name it in messages
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Creates the file `name` in the directory, to read and write, that
    /// only idig's user can read
    pub(super) fn create_file(&self, name: &str) -> anyhow::Result<File> {
        let fd = openat(
            &self.fd,
            name,
            OFlags::RDWR
                .union(OFlags::CREATE)
                .union(OFlags::EXCL)
                .union(OFlags::NOFOLLOW)
                .union(OFlags::CLOEXEC),
            Mode::from_raw_mode(0o600),
        )
        .map_err(io::Error::from)
        .with_context(|| format!("Failed to create {}", self.path.join(name).display()))?;
        Ok(File::from(fd))
    }

    /// How many bytes the volume of the directory has free for idig
    pub(super) fn available(&self) -> anyhow::Result<u64> {
        let stat = fstatvfs(&self.fd)
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to check {}", self.path.display()))?;
        Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
    }
}

/// How many bytes the copy may take on disk, at most, for a database that
/// holds `database` bytes of data beside a log that holds `log`
///
/// A journal counts twice: once copied, and once more as `SQLite` rolls it
/// back, writing its pages into the copy of the database, into holes that
/// the copy left. Rolling back can also grow the copy past that, as
/// `check_room` in `connection.rs` says. A write-ahead log counts once:
/// `SQLite` reads it where it is, and nothing checkpoints it into the copy,
/// as the copy is opened with `query_only` and with no checkpoint on close
/// (#261). `SQLite` makes a `-shm` file for it, of 32 KiB for every 4096
/// frames, and each frame takes at least 536 bytes: less than a 64th of the
/// log, and 32 KiB more for its first part.
pub(super) const fn needed(database: u64, log: u64, wal: bool) -> u64 {
    let (copies, shm) = if wal {
        (1, (log >> 6).saturating_add(64 << 10))
    } else {
        (2, 0)
    };
    database
        .saturating_add(log.saturating_mul(copies))
        .saturating_add(shm)
}

/// Whether `available` bytes leave room for `needed`, with [`MARGIN`] to
/// spare
///
/// This is only an early refusal, as other programs can take the room
/// meanwhile. Running out of room while copying fails too.
pub(super) fn has_room(available: u64, needed: u64) -> bool {
    needed
        .checked_add(MARGIN)
        .is_some_and(|total| total <= available)
}

/// Copies the first `length` bytes of `from` into `to`, which is empty, and
/// gives `to` that length
///
/// A file that macOS compresses has no holes to show, and is copied whole.
/// Otherwise only the parts that hold data are copied, as
/// [`each_data_run`] finds them, so that a sparse file stays sparse, and the
/// whole file where nothing shows its holes. Stops once idig's processor
/// time passes `deadline`, and if `from` ends before `length`, as when it
/// was cut short meanwhile: a short read is never taken for zeros.
pub(super) fn copy(
    from: &File,
    to: &File,
    length: u64,
    compressed: bool,
    deadline: Duration,
) -> Result<(), CopyError> {
    let mut buffer = vec![0_u8; CHUNK];
    let mut range =
        |start: u64, end: u64| copy_range(from, to, (start, end), deadline, &mut buffer);
    // A part that was copied before the walk gave up is copied again.
    let complete =
        !compressed && each_data_run(length, |position| seek(from, position), &mut range)?;
    if !complete {
        range(0, length)?;
    }
    to.set_len(length)?;
    Ok(())
}

/// Copies the bytes from `start` to `end` of `from` into `to`, through
/// `buffer`
fn copy_range(
    from: &File,
    to: &File,
    (start, end): (u64, u64),
    deadline: Duration,
    buffer: &mut [u8],
) -> Result<(), CopyError> {
    let mut offset = start;
    while offset < end {
        if processor_time() >= deadline {
            return Err(CopyError::TooLong);
        }
        let left = usize::try_from(end.saturating_sub(offset)).unwrap_or(usize::MAX);
        let chunk = buffer.get_mut(..left.min(buffer.len())).unwrap_or_default();
        let read = from.read_at(chunk, offset)?;
        let Some(read_bytes) = chunk.get(..read).filter(|bytes| !bytes.is_empty()) else {
            return Err(CopyError::Ended);
        };
        to.write_all_at(read_bytes, offset)?;
        offset = offset.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
    }
    Ok(())
}

/// Whether the journal `file` ends with [`JOURNAL_MAGIC`], as one does that
/// names a super-journal, which `SQLite` finds from its end (#234, rule 4)
///
/// `SQLite` checks nothing else before it follows the name, not even the
/// marker in front of it.
pub(super) fn names_a_super_journal(file: &File) -> io::Result<bool> {
    let length = file.metadata()?.len();
    let Some(start) = length.checked_sub(8) else {
        return Ok(false);
    };
    let mut end = [0_u8; 8];
    file.read_exact_at(&mut end, start)?;
    Ok(end == JOURNAL_MAGIC)
}

/// Whether another process holds a lock on `(start, length)` bytes of
/// `file` that a writer takes
///
/// It asks for the lock that a reader takes, which only a writer's lock
/// conflicts with: `SQLite`'s readers hold shared locks. The kernel reports
/// only other processes' locks, and idig holds none on a backup.
pub(super) fn locked_for_writing(file: &File, range: (i64, i64)) -> io::Result<bool> {
    let [read_lock, _, unlocked] = LOCK_TYPES;
    let lock = fcntl_lock(file, libc::F_GETLK, read_lock, range)?;
    Ok(lock.l_type != unlocked)
}

/// Takes the lock that a writer takes on `range` bytes of `file`, which is
/// open for writing, as another program would
#[cfg(test)]
pub(super) fn lock_for_writing(file: &File, range: (i64, i64)) -> io::Result<()> {
    let [_, write_lock, _] = LOCK_TYPES;
    fcntl_lock(file, libc::F_SETLK, write_lock, range).map(drop)
}

/// Runs `command` of `fcntl`, such as `F_GETLK`, for a lock of `kind` on
/// `(start, length)` bytes of `file`, and returns the lock as it gives it
fn fcntl_lock(
    file: &File,
    command: libc::c_int,
    kind: libc::c_short,
    (start, length): (i64, i64),
) -> io::Result<libc::flock> {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "`SEEK_SET` is 0, of type `c_int`, which `flock` holds as `c_short`"
    )]
    let mut lock = libc::flock {
        l_start: start,
        l_len: length,
        l_pid: 0,
        l_type: kind,
        l_whence: libc::SEEK_SET as libc::c_short,
    };
    // SAFETY: `lock` is a valid `flock` that lives for the call, which
    // `fcntl` only reads and writes.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), command, &raw mut lock) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(lock)
}

/// `F_RDLCK`, `F_WRLCK` and `F_UNLCK`, as `flock` holds them, which libc
/// gives as `c_short` on macOS
#[cfg(target_os = "macos")]
const LOCK_TYPES: [libc::c_short; 3] = [libc::F_RDLCK, libc::F_WRLCK, libc::F_UNLCK];

/// `F_RDLCK`, `F_WRLCK` and `F_UNLCK`, as `flock` holds them, which libc
/// gives as `c_int` on Linux
#[cfg(not(target_os = "macos"))]
#[expect(
    clippy::cast_possible_truncation,
    reason = "small constants, which `flock` holds as `c_short`"
)]
const LOCK_TYPES: [libc::c_short; 3] = [
    libc::F_RDLCK as libc::c_short,
    libc::F_WRLCK as libc::c_short,
    libc::F_UNLCK as libc::c_short,
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek as _, SeekFrom as IoSeekFrom, Write as _};

    /// The data of a file of `length` bytes with `parts` written at their
    /// offsets, and holes elsewhere
    fn sparse(dir: &Path, length: u64, parts: &[(u64, &[u8])]) -> anyhow::Result<File> {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.join("sparse"))?;
        for (offset, bytes) in parts {
            file.seek(IoSeekFrom::Start(*offset))?;
            file.write_all(bytes)?;
        }
        file.set_len(length)?;
        Ok(file)
    }

    /// What `copy` makes of `from`, in a new file in `dir`
    fn copied(dir: &Path, from: &File, length: u64, compressed: bool) -> anyhow::Result<Vec<u8>> {
        let to = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.join("copy"))?;
        copy(from, &to, length, compressed, Duration::MAX)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        Ok(fs::read(dir.join("copy"))?)
    }

    #[test]
    fn test_copy_keeps_the_bytes_and_the_length() -> anyhow::Result<()> {
        let dir = assert_fs::TempDir::new()?;
        let length = 3 * (CHUNK as u64) + 5;
        let parts: [(u64, &[u8]); 3] = [
            (0, b"start"),
            (CHUNK as u64 + 7, &[1; 4096]),
            (length - 5, b"end.."),
        ];
        let from = sparse(dir.path(), length, &parts)?;
        let mut expected = vec![0_u8; usize::try_from(length)?];
        for (offset, bytes) in parts {
            let offset = usize::try_from(offset)?;
            expected
                .get_mut(offset..offset + bytes.len())
                .context("in the file")?
                .copy_from_slice(bytes);
        }

        for compressed in [false, true] {
            fs::remove_file(dir.path().join("copy")).or_else(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(error)
                }
            })?;
            assert_eq!(
                copied(dir.path(), &from, length, compressed)?,
                expected,
                "{compressed}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_copy_copies_only_the_length_it_is_given() -> anyhow::Result<()> {
        let dir = assert_fs::TempDir::new()?;
        let from = sparse(dir.path(), 10, &[(0, b"0123456789")])?;

        assert_eq!(copied(dir.path(), &from, 4, false)?, b"0123");
        Ok(())
    }

    #[test]
    fn test_copy_fails_for_a_file_cut_short() -> anyhow::Result<()> {
        let dir = assert_fs::TempDir::new()?;
        let from = sparse(dir.path(), 10, &[(0, b"0123456789")])?;

        // Copied whole, as for a compressed file, so that the copy reads past
        // the end
        let error = copied(dir.path(), &from, 20, true).err();

        assert_eq!(
            error.map(|error| error.to_string()).as_deref(),
            Some("Ended")
        );
        Ok(())
    }

    #[test]
    fn test_copy_gives_up_once_the_deadline_has_passed() -> anyhow::Result<()> {
        let dir = assert_fs::TempDir::new()?;
        let from = sparse(dir.path(), 10, &[(0, b"0123456789")])?;
        let to = File::from(
            openat(
                CWD,
                dir.path().join("copy"),
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL,
                Mode::from_raw_mode(0o600),
            )
            .map_err(io::Error::from)?,
        );

        let error = copy(&from, &to, 10, false, Duration::ZERO).err();

        assert!(matches!(error, Some(CopyError::TooLong)), "{error:?}");
        Ok(())
    }

    /// A sparse file stays sparse, where the volume shows its holes, as
    /// APFS does
    #[cfg(target_os = "macos")]
    #[test]
    fn test_copy_leaves_holes() -> anyhow::Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        let dir = assert_fs::TempDir::new()?;
        let from = sparse(dir.path(), 1 << 30, &[(0, b"start")])?;

        copied(dir.path(), &from, 1 << 30, false)?;

        let copy = fs::metadata(dir.path().join("copy"))?;
        assert_eq!(copy.len(), 1 << 30);
        assert!(copy.blocks() * 512 < 1 << 20, "{} blocks", copy.blocks());
        Ok(())
    }

    #[test]
    fn test_names_a_super_journal_reads_the_end() -> anyhow::Result<()> {
        let dir = assert_fs::TempDir::new()?;
        for (name, contents, expected) in [
            ("empty", Vec::new(), false),
            ("short", JOURNAL_MAGIC[1..].to_vec(), false),
            ("magic", JOURNAL_MAGIC.to_vec(), true),
            (
                "header",
                [JOURNAL_MAGIC.as_slice(), &[0; 504]].concat(),
                false,
            ),
            (
                "pointer",
                [&[0; 600][..], JOURNAL_MAGIC.as_slice()].concat(),
                true,
            ),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, contents)?;

            assert_eq!(
                names_a_super_journal(&File::open(&path)?)?,
                expected,
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_needed_counts_a_journal_twice_and_the_shm_of_a_wal() {
        assert_eq!(needed(1000, 0, false), 1000);
        assert_eq!(needed(1000, 100, false), 1200);
        assert_eq!(needed(1000, 6400, true), 1000 + 6400 + 100 + 65_536);
        assert_eq!(needed(u64::MAX, u64::MAX, true), u64::MAX);
    }

    #[test]
    fn test_has_room_keeps_the_margin() {
        assert!(has_room(MARGIN + 100, 100));
        assert!(!has_room(MARGIN + 99, 100));
        assert!(!has_room(u64::MAX, u64::MAX));
    }

    /// A directory that another user could change, or the one above it, is
    /// refused for the copy, as they could rename the private directory and
    /// put another in its place (#259)
    #[test]
    fn test_check_ancestors_refuses_a_directory_that_others_can_change() -> anyhow::Result<()> {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = assert_fs::TempDir::new()?;
        let root = fs::canonicalize(dir.path())?;
        let shared = root.join("shared");
        let temp = shared.join("temp");
        fs::create_dir(&shared)?;
        fs::create_dir(&temp)?;

        // Sticky, as `/tmp` is: others can add files, but not rename or
        // remove the ones of others.
        for (mode, refused) in [
            (0o755, false),
            (0o775, true),
            (0o757, true),
            (0o1777, false),
        ] {
            fs::set_permissions(&shared, fs::Permissions::from_mode(mode))?;

            let checked = check_ancestors(&temp);

            assert_eq!(checked.is_err(), refused, "{mode:o}: {checked:?}");
        }
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755))?;
        let link = root.join("link");
        symlink(&shared, &link)?;
        assert!(
            check_ancestors(&link.join("temp")).is_err(),
            "a link on the way"
        );
        let error = check_ancestors(&link).err().map(|error| error.to_string());
        assert_eq!(
            error.as_deref(),
            Some(
                format!(
                    "{} is not a directory that only you or the system can change, so idig makes \
                     no copy of Manifest.db in it. Set TMPDIR to one that is.",
                    link.display()
                )
                .as_str()
            )
        );
        Ok(())
    }

    /// A failure of `fcntl` is reported, rather than taken for a lock: a
    /// writer's lock on a file open only to be read fails with `EBADF`
    #[test]
    fn test_fcntl_lock_reports_a_failure() -> anyhow::Result<()> {
        let dir = assert_fs::TempDir::new()?;
        let path = dir.path().join("file");
        fs::write(&path, "data")?;

        let locked = lock_for_writing(&File::open(&path)?, (0, 1));

        assert_eq!(
            locked.map_err(|error| error.raw_os_error()),
            Err(Some(libc::EBADF))
        );
        Ok(())
    }

    /// A link at the path of the directory is refused, also to a directory
    /// that would pass the check, as it is not the one that was made
    #[test]
    fn test_private_copy_refuses_a_link() -> anyhow::Result<()> {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = assert_fs::TempDir::new()?;
        let temp = fs::canonicalize(dir.path())?;
        let target = temp.join("target");
        let link = temp.join("link");
        fs::create_dir(&target)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
        symlink(&target, &link)?;

        let checked = PrivateCopy::check(link.clone()).map(drop);

        assert!(checked.is_err(), "{checked:?}");
        assert!(target.exists() && link.exists());
        Ok(())
    }

    /// A name that is taken is passed over, and any other failure is
    /// reported at once
    #[test]
    fn test_private_copy_passes_over_a_name_that_is_taken() -> anyhow::Result<()> {
        let dir = assert_fs::TempDir::new()?;
        let temp = fs::canonicalize(dir.path())?;
        let [taken, free] = [temp.join("taken"), temp.join("free")];
        fs::create_dir(&taken)?;

        let copy = PrivateCopy::create_first_unused(&temp, [taken, free.clone()])?;
        let missing = temp.join("missing").join("copy");
        let error = PrivateCopy::create_first_unused(&temp, [missing.clone(), free.clone()])
            .err()
            .map(|error| error.to_string());

        assert_eq!(copy.dir().path(), free);
        assert_eq!(
            error,
            Some(format!("Failed to create {}", missing.display())),
            "must not try another name"
        );
        Ok(())
    }

    #[test]
    fn test_private_copy_is_only_for_its_user_and_removed() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let copy = PrivateCopy::create()?;
        let dir = copy.dir().path().to_path_buf();
        drop(copy.dir().create_file(DIRECTORY_DATABASE)?);

        let mode = fs::metadata(&dir)?.permissions().mode() & 0o777;
        let file_mode = fs::metadata(copy.dir().database())?.permissions().mode() & 0o777;
        assert!(private_files::is_registered(&dir));
        assert!(
            copy.dir().create_file(DIRECTORY_DATABASE).is_err(),
            "must not reuse a file"
        );
        assert!(copy.dir().available()? > 0);
        assert_eq!(copy.dir().try_clone()?.path(), dir);
        drop(copy);

        assert_eq!((mode, file_mode), (0o700, 0o600));
        assert!(!dir.exists());
        assert!(!private_files::is_registered(&dir));
        Ok(())
    }
}
