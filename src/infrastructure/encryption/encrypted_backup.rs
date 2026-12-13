//! An encrypted backup unlocked with its password

use anyhow::{Context as _, Result, bail};
use plist::Value;
use secrecy::SecretString;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter};
use std::mem;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use super::cipher::{check_lengths, decrypt};
use super::file_key::FileKey;
use super::keybag::{Keybag, UnlockedKeybag};
use crate::application::stored_files::{open_backup_file, stored_file};
use crate::domain::entities::File as BackupFile;
use crate::domain::repositories::BackupFileSource;
use crate::infrastructure::plist::bounded;

/// Attempts at finding an unused name for the decrypted Manifest.db
const TEMPORARY_NAME_ATTEMPTS: u32 = 100;

/// Suffixes of the files `SQLite` may create next to a database
const DATABASE_FILE_SUFFIXES: [&str; 4] = ["", "-journal", "-wal", "-shm"];

/// The decrypted copies of Manifest.db that currently exist
static DECRYPTED_MANIFESTS: Registry = Registry::new();

/// Removes every decrypted copy of Manifest.db that still exists, and
/// prevents new ones from being created
///
/// Destructors do not run when idig exits on a signal, so call this before
/// exiting from a signal handler.
#[inline]
pub fn remove_decrypted_manifests() {
    DECRYPTED_MANIFESTS.remove_all();
}

/// An encrypted backup whose keys have been unlocked with the password
#[derive(Debug)]
#[non_exhaustive]
pub struct EncryptedBackup {
    backup_dir: PathBuf,
    keybag: UnlockedKeybag,
    manifest_key: Vec<u8>,
}

impl EncryptedBackup {
    /// Unlocks the backup in `backup_dir` with `password`
    ///
    /// This takes a few seconds, as intended by the backup's key derivation.
    ///
    /// # Errors
    /// Returns an error if Manifest.plist is missing, a symbolic link, cannot
    /// be read or lacks the keys, or the password is wrong
    #[inline]
    pub fn unlock(backup_dir: &Path, password: &SecretString) -> Result<Self> {
        let manifest_path = backup_dir.join("Manifest.plist");
        let file = open_backup_file(&manifest_path)?
            .with_context(|| format!("{} does not exist", manifest_path.display()))?;
        let manifest: Value = bounded::from_reader(BufReader::new(file))
            .with_context(|| format!("Failed to read {}", manifest_path.display()))?;
        let manifest = manifest
            .as_dictionary()
            .context("Manifest.plist is not a dictionary")?;
        let keybag = manifest
            .get("BackupKeyBag")
            .and_then(Value::as_data)
            .context("Manifest.plist has no BackupKeyBag")?;
        let manifest_key = manifest
            .get("ManifestKey")
            .and_then(Value::as_data)
            .context("Manifest.plist has no ManifestKey")?
            .to_vec();

        let keybag = Keybag::parse(keybag)
            .context("Failed to read the backup's keybag")?
            .unlock(password)?;
        Ok(Self {
            backup_dir: backup_dir.to_path_buf(),
            keybag,
            manifest_key,
        })
    }

    /// Decrypts Manifest.db into a new temporary file that only the current
    /// user can read, and that is deleted when the result is dropped
    ///
    /// # Errors
    /// Returns an error if the key does not unwrap, Manifest.db is missing or
    /// a symbolic link, or reading or writing fails
    #[inline]
    pub fn decrypt_manifest(&self) -> Result<DecryptedManifest> {
        let key = self
            .keybag
            .unwrap_class_prefixed_key(&self.manifest_key)
            .context("Failed to unwrap the key of Manifest.db")?;
        let source = self.backup_dir.join("Manifest.db");
        let input = open_backup_file(&source)?
            .with_context(|| format!("{} does not exist", source.display()))?;
        let len = input.metadata()?.len();

        let (manifest, output) = DecryptedManifest::create()?;
        decrypt(
            &mut BufReader::new(input),
            &mut BufWriter::new(output),
            &key,
            len,
            len,
        )
        .context("Failed to decrypt Manifest.db")?;
        Ok(manifest)
    }
}

impl BackupFileSource for EncryptedBackup {
    #[inline]
    fn backup_dir(&self) -> &Path {
        &self.backup_dir
    }

    #[inline]
    fn has_data(&self, file: &BackupFile) -> Result<bool> {
        Ok(stored_file(&self.backup_dir, file.id())?.is_some())
    }

    #[inline]
    fn write_file(&self, file: &BackupFile, destination: &Path) -> Result<()> {
        let file_key = FileKey::from_archive(file.metadata())?
            .context("The backup has no key for this file")?;
        let key = self
            .keybag
            .unwrap_class_prefixed_key(&file_key.wrapped_key)?;

        let source = stored_file(&self.backup_dir, file.id())?
            .context("The backup holds no data for this file")?;
        // Refuses a link or a named pipe that replaced the file after the
        // check, without waiting on the pipe (#180)
        let input = open_backup_file(&source)?
            .with_context(|| format!("{} is no longer there", source.display()))?;
        let len = input.metadata()?.len();
        check_lengths(len, file_key.size)
            .with_context(|| format!("Failed to decrypt {}", source.display()))?;
        // Only the current user can read decrypted data, as with the
        // decrypted Manifest.db, also while it is being written.
        #[expect(
            clippy::disallowed_methods,
            reason = "`create_new` refuses whatever is at the path, a link included"
        )]
        let output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(destination)
            .with_context(|| format!("Failed to create {}", destination.display()))?;
        decrypt(
            &mut BufReader::new(input),
            &mut BufWriter::new(output),
            &key,
            len,
            file_key.size,
        )
        .with_context(|| format!("Failed to decrypt {}", source.display()))
    }
}

/// A decrypted copy of Manifest.db in the temporary directory, deleted when
/// dropped
#[derive(Debug)]
#[non_exhaustive]
pub struct DecryptedManifest {
    path: PathBuf,
}

impl DecryptedManifest {
    /// Creates a new, empty file that only the current user can read
    fn create() -> Result<(Self, File)> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        let dir = env::temp_dir();
        for attempt in 0..TEMPORARY_NAME_ATTEMPTS {
            let path = dir.join(format!(
                "idig-manifest-{}-{nanos}-{attempt}.db",
                process::id()
            ));
            match DECRYPTED_MANIFESTS.create(&path) {
                Ok(file) => return Ok((Self { path }, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Failed to create {}", path.display()));
                }
            }
        }
        bail!(
            "Failed to find an unused name for the decrypted Manifest.db in {}",
            dir.display()
        )
    }

    /// Path of the decrypted database
    #[must_use]
    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DecryptedManifest {
    #[inline]
    fn drop(&mut self) {
        remove_database_files(&self.path);
        DECRYPTED_MANIFESTS.forget(&self.path);
    }
}

/// Private files to remove if idig is stopped before it removes them itself
#[derive(Debug)]
struct Registry {
    state: Mutex<RegistryState>,
}

#[derive(Debug)]
struct RegistryState {
    paths: Vec<PathBuf>,
    /// Set once the files have been removed for exiting; no more are created
    closed: bool,
}

impl Registry {
    const fn new() -> Self {
        Self {
            state: Mutex::new(RegistryState {
                paths: Vec::new(),
                closed: false,
            }),
        }
    }

    /// Creates a new file at `path` that only the current user can read, and
    /// registers it
    ///
    /// The lock is held while the file is created, so a concurrent
    /// [`Self::remove_all`] either sees the file or prevents its creation.
    fn create(&self, path: &Path) -> io::Result<File> {
        let mut state = self.lock();
        if state.closed {
            return Err(io::Error::other("idig is exiting"));
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        #[expect(
            clippy::disallowed_methods,
            reason = "`create_new` refuses whatever is at the path, a link included"
        )]
        let file = options.open(path)?;
        state.paths.push(path.to_path_buf());
        drop(state);
        Ok(file)
    }

    fn forget(&self, path: &Path) {
        self.lock().paths.retain(|registered| registered != path);
    }

    #[cfg(test)]
    fn contains(&self, path: &Path) -> bool {
        self.lock()
            .paths
            .iter()
            .any(|registered| registered == path)
    }

    /// Removes the registered files and refuses to create more
    fn remove_all(&self) {
        let mut state = self.lock();
        state.closed = true;
        for path in mem::take(&mut state.paths) {
            remove_database_files(&path);
        }
    }

    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Removes a database and the journal files `SQLite` may have left next to it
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
    use super::super::cipher::tests::encrypt;
    use super::super::file_key::tests::archive;
    use super::super::keybag::tests::{PASSWORD, keybag_bytes, secret, wrap};
    use super::*;
    use crate::domain::value_objects::{Domain, FileFlags, FileId, RelativePath};
    use plist::Dictionary;
    use std::fs::{read, read_to_string, write};
    const MANIFEST_CLASS: u32 = 3;
    const FILE_CLASS: u32 = 4;
    const FILE_KEY: [u8; 32] = [22; 32];

    /// The `file` column for a file with `contents` in the test backup
    fn file_metadata(contents: &[u8]) -> Result<Vec<u8>> {
        let mut wrapped = FILE_CLASS.to_le_bytes().to_vec();
        wrapped.extend(wrap(&[4; 32], &FILE_KEY)?);
        archive(Some(&wrapped), u64::try_from(contents.len())?)
    }

    /// Writes an encrypted backup with one file, laid out like a real one
    fn write_backup(
        dir: &Path,
        manifest_db: &[u8],
        file_id: &str,
        contents: &[u8],
    ) -> Result<Vec<u8>> {
        let manifest_db_key = [11; 32];
        let mut manifest_key = MANIFEST_CLASS.to_le_bytes().to_vec();
        manifest_key.extend(wrap(&[3; 32], &manifest_db_key)?);
        let mut plist = Dictionary::new();
        plist.insert(
            "BackupKeyBag".to_owned(),
            Value::Data(keybag_bytes(true, &[1, MANIFEST_CLASS, FILE_CLASS])?),
        );
        plist.insert("ManifestKey".to_owned(), Value::Data(manifest_key));
        plist.insert("IsEncrypted".to_owned(), Value::Boolean(true));
        plist::to_file_binary(dir.join("Manifest.plist"), &Value::Dictionary(plist))?;
        // Manifest.db is a whole number of pages, so it has no padding.
        let mut padded = encrypt(&manifest_db_key, manifest_db);
        padded.truncate(manifest_db.len());
        write(dir.join("Manifest.db"), padded)?;
        fs::create_dir_all(dir.join(&file_id[..2]))?;
        write(
            dir.join(&file_id[..2]).join(file_id),
            encrypt(&FILE_KEY, contents),
        )?;
        file_metadata(contents)
    }

    fn backup_file(id: &str, metadata: Vec<u8>) -> Result<BackupFile> {
        Ok(BackupFile::new(
            FileId::new(id)?,
            Domain::new("HomeDomain".to_owned())?,
            RelativePath::new("Library/file.txt".to_owned())?,
            FileFlags::REGULAR_FILE,
            metadata,
        ))
    }

    #[test]
    fn test_decrypts_manifest_and_files() -> Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let manifest_db: Vec<u8> = (0..=250_u8).cycle().take(4096).collect();
        let id = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        let metadata = write_backup(temp.path(), &manifest_db, id, b"secret contents")?;

        let backup = EncryptedBackup::unlock(temp.path(), &secret(PASSWORD))?;
        let manifest = backup.decrypt_manifest()?;
        let file = backup_file(id, metadata)?;
        let destination = temp.path().join("out.txt");
        backup.write_file(&file, &destination)?;

        assert_eq!(read(manifest.path())?, manifest_db);
        assert!(backup.has_data(&file)?);
        assert_eq!(read_to_string(&destination)?, "secret contents");
        Ok(())
    }

    /// Data that is missing is reported as missing, and data that cannot be
    /// checked as an error
    #[cfg(unix)]
    #[test]
    fn test_has_data_tells_missing_from_unreadable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = assert_fs::TempDir::new()?;
        let id = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        let metadata = write_backup(temp.path(), &[0; 1024], id, b"x")?;
        let backup = EncryptedBackup::unlock(temp.path(), &secret(PASSWORD))?;
        let file = backup_file(id, metadata.clone())?;
        let missing = backup_file("b1b2c3d4e5f60718293a4b5c6d7e8f9012345678", metadata)?;
        let prefix = temp.path().join("a1");

        let missing_data = backup.has_data(&missing)?;
        // Without search permission, the file in it cannot be checked.
        fs::set_permissions(&prefix, fs::Permissions::from_mode(0o600))?;
        let unreadable = backup.has_data(&file);
        fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700))?;

        assert!(!missing_data);
        assert!(unreadable.is_err());
        Ok(())
    }

    /// A crafted backup could store a link to another of your files where a
    /// file's data goes, or make the directory holding it a link. It is
    /// refused, not decrypted (#136).
    #[cfg(unix)]
    #[test]
    fn test_refuses_links_in_the_backup() -> Result<()> {
        use std::os::unix::fs::symlink;
        let id = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        for link_the_directory in [false, true] {
            let temp = assert_fs::TempDir::new()?;
            let backup_dir = temp.path().join("backup");
            fs::create_dir_all(&backup_dir)?;
            let metadata = write_backup(&backup_dir, &[0; 1024], id, b"secret contents")?;
            let link = if link_the_directory {
                backup_dir.join(&id[..2])
            } else {
                backup_dir.join(&id[..2]).join(id)
            };
            let elsewhere = temp.path().join("elsewhere");
            fs::rename(&link, &elsewhere)?;
            symlink(&elsewhere, &link)?;
            let backup = EncryptedBackup::unlock(&backup_dir, &secret(PASSWORD))?;
            let file = backup_file(id, metadata)?;
            let destination = temp.path().join("out.txt");

            let checked = backup.has_data(&file);
            let written = backup.write_file(&file, &destination);

            for result in [checked.map(|_| ()), written] {
                let message = result.err().map(|e| format!("{e:#}")).unwrap_or_default();
                assert!(message.contains("symbolic link"), "{message}");
            }
            assert!(!destination.exists());
        }
        Ok(())
    }

    /// A crafted backup could store links at `Manifest.plist` and
    /// `Manifest.db`, for example to another backup's. They are refused, not
    /// read (#145).
    #[cfg(unix)]
    #[test]
    fn test_refuses_links_at_the_backups_own_files() -> Result<()> {
        use std::os::unix::fs::symlink;
        let id = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        for name in ["Manifest.plist", "Manifest.db"] {
            let temp = assert_fs::TempDir::new()?;
            let backup_dir = temp.path().join("backup");
            fs::create_dir_all(&backup_dir)?;
            write_backup(&backup_dir, &[0; 1024], id, b"secret contents")?;
            let elsewhere = temp.path().join("elsewhere");
            fs::rename(backup_dir.join(name), &elsewhere)?;
            symlink(&elsewhere, backup_dir.join(name))?;

            let result = EncryptedBackup::unlock(&backup_dir, &secret(PASSWORD))
                .and_then(|backup| backup.decrypt_manifest());

            let message = result.err().map(|e| format!("{e:#}")).unwrap_or_default();
            assert!(message.contains("is a symbolic link"), "{name}: {message}");
        }
        Ok(())
    }

    /// The output is created with `create_new`, so whatever is already at its
    /// path is refused rather than written, such as a file or link put there
    /// after its path was chosen, even a link that leads nowhere (#119)
    #[cfg(unix)]
    #[test]
    fn test_write_file_refuses_an_existing_destination() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = assert_fs::TempDir::new()?;
        let id = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        let metadata = write_backup(temp.path(), &[0; 1024], id, b"secret contents")?;
        let backup = EncryptedBackup::unlock(temp.path(), &secret(PASSWORD))?;
        let file = backup_file(id, metadata)?;
        let earlier = temp.path().join("earlier.txt");
        fs::write(&earlier, "earlier")?;
        let link = temp.path().join("link.txt");
        symlink(&earlier, &link)?;
        // A check that the path exists would follow this link and miss it.
        let missing = temp.path().join("missing.txt");
        let nowhere = temp.path().join("nowhere.txt");
        symlink(&missing, &nowhere)?;

        for destination in [&earlier, &link, &nowhere] {
            let result = backup.write_file(&file, destination);

            let message = result.err().map(|e| format!("{e:#}")).unwrap_or_default();
            assert!(
                message.starts_with("Failed to create"),
                "{}: {message}",
                destination.display()
            );
            assert_eq!(fs::read_to_string(&earlier)?, "earlier");
            assert!(!missing.try_exists()?);
            assert_eq!(fs::read_link(&link)?, earlier);
            assert_eq!(fs::read_link(&nowhere)?, missing);
        }
        Ok(())
    }

    /// A damaged file leaves no output behind (#119)
    ///
    /// The output is created with `create_new`, so an earlier file is never
    /// emptied. Without the check of the lengths, a damaged file would leave
    /// an empty or partial output behind. 32 bytes are whole AES blocks, so a
    /// check for whole blocks alone would let them through, though they are
    /// too long for the 15 bytes the backup lists. The intact file is written
    /// first, so that the errors cannot come from a broken fixture.
    #[test]
    fn test_damaged_file_creates_no_output() -> Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let id = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        let metadata = write_backup(temp.path(), &[0; 1024], id, b"secret contents")?;
        let backup = EncryptedBackup::unlock(temp.path(), &secret(PASSWORD))?;
        let file = backup_file(id, metadata)?;
        let stored = temp.path().join(&id[..2]).join(id);
        backup.write_file(&file, &temp.path().join("intact.txt"))?;

        for len in [0, 15, 32] {
            fs::OpenOptions::new()
                .write(true)
                .open(&stored)?
                .set_len(len)?;
            let destination = temp.path().join(format!("out-{len}.txt"));

            let result = backup.write_file(&file, &destination);

            assert!(
                result.is_err_and(|error| format!("{error:#}").contains("The encrypted data")),
                "{len}"
            );
            assert!(!destination.try_exists()?, "{len}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_decrypted_manifest_is_private_and_removed() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = assert_fs::TempDir::new()?;
        let id = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        write_backup(temp.path(), &[0; 1024], id, b"x")?;
        let backup = EncryptedBackup::unlock(temp.path(), &secret(PASSWORD))?;

        let manifest = backup.decrypt_manifest()?;
        let path = manifest.path().to_path_buf();
        let mode = fs::metadata(&path)?.permissions().mode() & 0o777;
        drop(manifest);

        assert_eq!(mode, 0o600);
        assert!(!path.exists());
        Ok(())
    }

    /// Searches and extracts from an encrypted backup the way `idig extract`
    /// does: through the decrypted Manifest.db, opened by `SQLite`
    #[tokio::test]
    async fn test_extract_from_encrypted_backup() -> Result<()> {
        extract_from_encrypted_backup(None).await
    }

    /// An encrypted backup whose directory denies listing it and reading its
    /// attributes can still be read by name. It cannot be identified, but
    /// extracting it elsewhere still works (#159)
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_extract_from_encrypted_backup_that_denies_listing() -> Result<()> {
        extract_from_encrypted_backup(Some("list,readattr")).await
    }

    /// Extracts a file from an encrypted backup into a new directory beside
    /// it, with `denied` rights denied on the backup's directory
    async fn extract_from_encrypted_backup(denied: Option<&str>) -> Result<()> {
        use crate::application::{ExtractService, SearchParams};
        use crate::infrastructure::database::DatabaseConnection;
        use crate::infrastructure::database::entities::files::{ActiveModel, Entity};
        use crate::infrastructure::repositories::FileRepositoryImpl;
        use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _, Database, Set};
        use std::os::unix::fs::PermissionsExt as _;

        let temp = assert_fs::TempDir::new()?;
        let id = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        let contents = b"notes from the encrypted backup";
        let plain_db = temp.path().join("plain.db");
        let plain = Database::connect(format!("sqlite://{}?mode=rwc", plain_db.display())).await?;
        let schema = sea_orm::Schema::new(sea_orm::DatabaseBackend::Sqlite);
        plain
            .execute(
                plain
                    .get_database_backend()
                    .build(&schema.create_table_from_entity(Entity)),
            )
            .await?;
        ActiveModel {
            file_id: Set(id.to_owned()),
            domain: Set("HomeDomain".to_owned()),
            relative_path: Set("Library/Notes/notes.txt".to_owned()),
            flags: Set(1),
            file: Set(file_metadata(contents)?),
        }
        .insert(&plain)
        .await?;
        plain.close().await?;
        let backup_dir = temp.path().join("backup");
        fs::create_dir_all(&backup_dir)?;
        write_backup(&backup_dir, &read(&plain_db)?, id, contents)?;
        if let Some(rights) = denied {
            chmod(&["+a", &format!("everyone deny {rights}")], &backup_dir)?;
        }

        let output = temp.path().join("out");
        // Fails rather than returns, so that the denial is always lifted
        let outcome = async {
            if denied.is_some() {
                // Then the directory can only be opened to search it, and its
                // attributes cannot be read through that either.
                anyhow::ensure!(
                    fs::read_dir(&backup_dir).is_err() && fs::metadata(&backup_dir).is_err(),
                    "{} can still be listed or its attributes read",
                    backup_dir.display()
                );
            }
            let backup = EncryptedBackup::unlock(&backup_dir, &secret(PASSWORD))?;
            let manifest = backup.decrypt_manifest()?;
            let db = DatabaseConnection::open(manifest.path()).await?;
            let repository = FileRepositoryImpl::new(db);
            let params = SearchParams::new(Some("HomeDomain".to_owned()), None, None, None, false);
            ExtractService::new()
                .extract_from(&repository, &backup, &output, params)
                .await
        }
        .await;
        if denied.is_some() {
            chmod(&["-N"], &backup_dir)?;
        }
        let result = outcome?;

        assert_eq!(result.extracted_count, 1);
        assert!(result.errors.is_empty());
        let extracted = output.join("Library/Notes/notes.txt");
        assert_eq!(read(&extracted)?, contents.to_vec());
        // Decrypted data is for the current user only, like the decrypted
        // Manifest.db.
        let mode = fs::metadata(&extracted)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        Ok(())
    }

    /// Runs `chmod` with `args` on `path`
    fn chmod(args: &[&str], path: &Path) -> Result<()> {
        use std::process::Command;
        let status = Command::new("chmod").args(args).arg(path).status()?;
        anyhow::ensure!(status.success(), "chmod failed");
        Ok(())
    }

    #[test]
    fn test_registry_removes_files_left_behind() -> Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let registry = Registry::new();
        let kept = temp.path().join("kept.db");
        let forgotten = temp.path().join("forgotten.db");
        drop(registry.create(&kept)?);
        drop(registry.create(&forgotten)?);
        let mut journal = kept.clone().into_os_string();
        journal.push("-journal");
        write(&journal, "journal")?;
        registry.forget(&forgotten);

        registry.remove_all();

        assert!(!kept.exists());
        assert!(!Path::new(&journal).exists());
        assert!(forgotten.exists());
        Ok(())
    }

    // Sequential, so it does not catch a lock released between the check and
    // the creation (#119).
    #[test]
    fn test_registry_creates_nothing_after_removing_all() -> Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let registry = Registry::new();
        let late = temp.path().join("late.db");

        // A signal handler cleaned up while the main thread was about to
        // create a file.
        registry.remove_all();

        assert!(registry.create(&late).is_err());
        assert!(!late.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_registry_creates_private_files() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = assert_fs::TempDir::new()?;
        let registry = Registry::new();
        let path = temp.path().join("private.db");

        drop(registry.create(&path)?);

        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        assert!(registry.create(&path).is_err(), "must not reuse a file");
        Ok(())
    }

    #[test]
    fn test_decrypted_manifest_is_registered_until_dropped() -> Result<()> {
        let (manifest, file) = DecryptedManifest::create()?;
        drop(file);
        let path = manifest.path().to_path_buf();

        assert!(DECRYPTED_MANIFESTS.contains(&path));
        drop(manifest);
        assert!(!DECRYPTED_MANIFESTS.contains(&path));
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn test_wrong_password() -> Result<()> {
        let temp = assert_fs::TempDir::new()?;
        write_backup(
            temp.path(),
            &[0; 1024],
            "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
            b"x",
        )?;

        let error = EncryptedBackup::unlock(temp.path(), &secret("wrong"))
            .err()
            .context("unlocked")?;

        assert_eq!(error.to_string(), "The backup password is incorrect");
        Ok(())
    }

    /// A Manifest.plist that expands far beyond its size is refused (#170)
    #[test]
    fn test_unlock_refuses_a_manifest_that_expands() -> Result<()> {
        use crate::infrastructure::plist::bounded::tests::{expanding, refuses_expansion};
        let temp = assert_fs::TempDir::new()?;
        write(temp.path().join("Manifest.plist"), expanding(20)?)?;

        let error = EncryptedBackup::unlock(temp.path(), &secret(PASSWORD)).err();

        assert!(error.as_ref().is_some_and(refuses_expansion), "{error:?}");
        Ok(())
    }

    #[test]
    fn test_file_without_key_is_an_error() -> Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let id = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        write_backup(temp.path(), &[0; 1024], id, b"x")?;
        let backup = EncryptedBackup::unlock(temp.path(), &secret(PASSWORD))?;
        let file = backup_file(id, archive(None, 1)?)?;

        assert!(backup.write_file(&file, &temp.path().join("out")).is_err());
        Ok(())
    }
}
