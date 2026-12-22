//! Files that idig makes for itself in the temporary directory, which only
//! its user can read, and removes once it is done with them
//!
//! Destructors do not run when idig exits on a signal, so the files are also
//! registered here, and the signal handler removes them with
//! [`remove_private_files`]. They are the decrypted copy of an encrypted
//! backup's `Manifest.db`, and the directory holding a copy of a backup's
//! `Manifest.db` to read with its `-wal` or `-journal` (#234).

use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Suffixes of the files `SQLite` may create next to a database
const DATABASE_FILE_SUFFIXES: [&str; 4] = ["", "-journal", "-wal", "-shm"];

/// The name of the database in a directory registered here
pub const DIRECTORY_DATABASE: &str = "Manifest.db";

/// The private files of idig that currently exist
static PRIVATE_FILES: Registry = Registry::new();

/// Removes every private file of idig that still exists, and prevents new
/// ones from being created
///
/// Destructors do not run when idig exits on a signal, so call this before
/// exiting from a signal handler.
#[inline]
pub fn remove_private_files() {
    PRIVATE_FILES.remove_all();
}

/// Creates a new database file at `path` that only the current user can
/// read, and registers it, with the files beside it that `SQLite` may make
pub(crate) fn create_database(path: &Path) -> io::Result<File> {
    PRIVATE_FILES.create_database(path)
}

/// Creates a new directory at `path` that only the current user can enter,
/// for a database named [`DIRECTORY_DATABASE`], and registers it
pub(crate) fn create_directory(path: &Path) -> io::Result<()> {
    PRIVATE_FILES.create_directory(path)
}

/// Removes what [`create_database`] or [`create_directory`] made at `path`,
/// and forgets it
pub(crate) fn remove(path: &Path) {
    PRIVATE_FILES.remove(path);
}

/// Whether `path` is registered
#[cfg(test)]
pub(crate) fn is_registered(path: &Path) -> bool {
    PRIVATE_FILES.contains(path)
}

/// What a registry holds at a path
#[derive(Debug, PartialEq, Eq)]
enum Entry {
    /// A database, with the files beside it that `SQLite` may make
    Database(PathBuf),
    /// A directory holding a database named [`DIRECTORY_DATABASE`], with
    /// the files beside it that `SQLite` may make
    Directory(PathBuf),
}

impl Entry {
    fn path(&self) -> &Path {
        match self {
            Self::Database(path) | Self::Directory(path) => path,
        }
    }

    /// Removes the files, best effort, as most of them usually do not exist
    fn remove(&self) {
        match self {
            Self::Database(path) => remove_database_files(path),
            Self::Directory(path) => {
                remove_database_files(&path.join(DIRECTORY_DATABASE));
                // Empty once the files above are removed, unless something
                // made a file in it since. A worker thread that the time
                // limit left behind can still make one, and the directory
                // then stays in the temporary directory, which only you can
                // enter and which macOS clears.
                drop(fs::remove_dir(path));
            }
        }
    }
}

/// Private files to remove if idig is stopped before it removes them itself
#[derive(Debug)]
struct Registry {
    state: Mutex<RegistryState>,
}

#[derive(Debug)]
struct RegistryState {
    entries: Vec<Entry>,
    /// Set once the files have been removed for exiting; no more are created
    closed: bool,
}

impl Registry {
    const fn new() -> Self {
        Self {
            state: Mutex::new(RegistryState {
                entries: Vec::new(),
                closed: false,
            }),
        }
    }

    /// Creates a new file at `path` that only the current user can read, and
    /// registers it
    ///
    /// The lock is held while the file is created, so a concurrent
    /// [`Self::remove_all`] either sees the file or prevents its creation.
    fn create_database(&self, path: &Path) -> io::Result<File> {
        let mut state = self.open()?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        #[expect(
            clippy::disallowed_methods,
            reason = "`create_new` refuses whatever is at the path, a link included"
        )]
        let file = options.open(path)?;
        state.entries.push(Entry::Database(path.to_path_buf()));
        drop(state);
        Ok(file)
    }

    /// Creates a new directory at `path` that only the current user can
    /// enter, and registers it, holding the lock as [`Self::create_database`]
    /// does
    fn create_directory(&self, path: &Path) -> io::Result<()> {
        let mut state = self.open()?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        // `mkdir` refuses whatever is at the path, a link included.
        builder.create(path)?;
        state.entries.push(Entry::Directory(path.to_path_buf()));
        drop(state);
        Ok(())
    }

    /// Removes and forgets what was registered at `path`
    ///
    /// It is removed while the lock is held, so that [`Self::remove_all`],
    /// as a signal handler runs it meanwhile, waits for it to be gone
    /// rather than find it forgotten but still there.
    fn remove(&self, path: &Path) {
        let mut state = self.lock();
        state.entries.retain(|entry| {
            let removed = entry.path() == path;
            if removed {
                entry.remove();
            }
            !removed
        });
    }

    #[cfg(test)]
    fn contains(&self, path: &Path) -> bool {
        self.lock().entries.iter().any(|entry| entry.path() == path)
    }

    /// Removes the registered files and refuses to create more
    fn remove_all(&self) {
        let mut state = self.lock();
        state.closed = true;
        for entry in state.entries.drain(..) {
            entry.remove();
        }
    }

    /// The state, to register something new, unless idig is exiting
    fn open(&self) -> io::Result<MutexGuard<'_, RegistryState>> {
        let state = self.lock();
        if state.closed {
            return Err(io::Error::other("idig is exiting"));
        }
        Ok(state)
    }

    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Removes a database and the journal files `SQLite` may have left next to it
#[expect(
    clippy::disallowed_methods,
    reason = "idig's own files, by path in its private temporary directory"
)]
fn remove_database_files(path: &Path) {
    // Best effort: most of these files usually do not exist.
    for suffix in DATABASE_FILE_SUFFIXES {
        let mut file = path.to_path_buf().into_os_string();
        file.push(suffix);
        drop(fs::remove_file(file));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_file_size::in_child;
    use anyhow::Result;
    use std::fs::write;

    #[test]
    fn test_registry_removes_files_left_behind() -> Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let registry = Registry::new();
        let kept = temp.path().join("kept.db");
        let forgotten = temp.path().join("forgotten.db");
        drop(registry.create_database(&kept)?);
        drop(registry.create_database(&forgotten)?);
        let mut journal = kept.clone().into_os_string();
        journal.push("-journal");
        write(&journal, "journal")?;
        registry.remove(&forgotten);
        write(&forgotten, "not registered")?;

        registry.remove_all();

        assert!(!kept.exists());
        assert!(!Path::new(&journal).exists());
        assert!(forgotten.exists(), "removed again once forgotten");
        Ok(())
    }

    #[test]
    fn test_registry_removes_a_directory_and_the_database_in_it() -> Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let registry = Registry::new();
        let dir = temp.path().join("copy");
        registry.create_directory(&dir)?;
        for suffix in DATABASE_FILE_SUFFIXES {
            write(dir.join(format!("{DIRECTORY_DATABASE}{suffix}")), "data")?;
        }

        registry.remove(&dir);

        assert!(!dir.exists());
        assert!(!registry.contains(&dir));
        Ok(())
    }

    #[test]
    fn test_registry_removes_a_directory_on_exit() -> Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let registry = Registry::new();
        let dir = temp.path().join("copy");
        registry.create_directory(&dir)?;
        write(dir.join(DIRECTORY_DATABASE), "data")?;

        registry.remove_all();

        assert!(!dir.exists());
        Ok(())
    }

    // Sequential, so it does not catch a lock released between the check and
    // the creation (#119).
    #[test]
    fn test_registry_creates_nothing_after_removing_all() -> Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let registry = Registry::new();
        let late = temp.path().join("late.db");
        let late_dir = temp.path().join("late");

        // A signal handler cleaned up while the main thread was about to
        // create a file.
        registry.remove_all();

        assert!(registry.create_database(&late).is_err());
        assert!(registry.create_directory(&late_dir).is_err());
        assert!(!late.exists());
        assert!(!late_dir.exists());
        Ok(())
    }

    /// Removing them all removes what is registered and refuses more, for
    /// the whole process, so this runs in a child process of its own, as
    /// the tests of #192 do
    #[test]
    fn test_remove_private_files_removes_them_and_refuses_more() -> Result<()> {
        if !in_child(
            module_path!(),
            "test_remove_private_files_removes_them_and_refuses_more",
        )? {
            return Ok(());
        }
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("copy");
        let database = temp.path().join("decrypted.db");
        create_directory(&dir)?;
        write(dir.join(DIRECTORY_DATABASE), "data")?;
        drop(create_database(&database)?);

        remove_private_files();

        assert!(!dir.exists());
        assert!(!database.exists());
        assert!(create_directory(&temp.path().join("late")).is_err());
        assert!(!is_registered(&dir));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_registry_creates_private_files() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = assert_fs::TempDir::new()?;
        let registry = Registry::new();
        let path = temp.path().join("private.db");
        let dir = temp.path().join("private");

        drop(registry.create_database(&path)?);
        registry.create_directory(&dir)?;

        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dir)?.permissions().mode() & 0o777, 0o700);
        assert!(
            registry.create_database(&path).is_err(),
            "must not reuse a file"
        );
        assert!(
            registry.create_directory(&dir).is_err(),
            "must not reuse a directory"
        );
        Ok(())
    }
}
