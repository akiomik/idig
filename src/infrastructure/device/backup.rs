//! Device backups over mobilebackup2

use anyhow::{Context as _, Result};
use idevice::IdeviceError;
use idevice::IdeviceService as _;
use idevice::lockdown::LockdownClient;
use idevice::mobilebackup2::{
    BackupDelegate, BackupProgress, DirEntryInfo, FsBackupDelegate, MobileBackup2Client,
};
use idevice::provider::{IdeviceProvider as _, UsbmuxdProvider};
use plist::{Dictionary, Value};
use std::env;
use std::ffi::OsString;
#[cfg(unix)]
use std::fs::Permissions;
use std::fs::{self as std_fs, Metadata};
use std::future::Future;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::fs;

use super::sync_lock::SyncLock;
use crate::domain::entities::{BackupDevice, BackupProgressUpdate, BackupSummary};

/// Minimum interval between progress callbacks
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

/// How many times to try taking the sync lock before giving up
const SYNC_LOCK_ATTEMPTS: u32 = 10;

/// Pause between attempts to take the sync lock
const SYNC_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// Where Finder keeps device backups, relative to the home directory
const FINDER_BACKUP_ROOT: &str = "Library/Application Support/MobileSync/Backup";

/// Refuses a path inside Finder's backup directory
///
/// Backing up into `<Finder's directory>/<UDID>` would update Finder's own
/// backup of the device in place and replace its `Info.plist`.
///
/// # Errors
/// Returns an error if `path` is Finder's backup directory or lies inside it,
/// including through a symbolic link
#[inline]
pub fn ensure_outside_finder_backups(path: &Path) -> Result<()> {
    finder_backup_root().map_or(Ok(()), |root| ensure_outside(path, &root))
}

/// Finder's backup directory, if the home directory is known
fn finder_backup_root() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(FINDER_BACKUP_ROOT))
}

fn ensure_outside(path: &Path, protected_root: &Path) -> Result<()> {
    let resolved = resolve_path(path);
    let protected = resolve_path(protected_root);
    if resolved.starts_with(&protected) {
        return Err(anyhow::anyhow!(
            "Refusing to write into Finder's backup directory ({}). \
             Choose another output directory so Finder's backups stay untouched.",
            protected.display()
        ));
    }
    Ok(())
}

/// Makes `path` absolute and resolves symbolic links in the part of it that
/// exists, so that different spellings of the same directory compare equal
fn resolve_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    };

    let mut existing = absolute.as_path();
    let mut missing: Vec<OsString> = Vec::new();
    loop {
        if let Ok(resolved) = existing.canonicalize() {
            return missing
                .iter()
                .rev()
                .fold(resolved, |resolved, name| resolved.join(name));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                existing = parent;
            }
            _ => return absolute,
        }
    }
}

/// Creates device backups with the mobilebackup2 service
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct DeviceBackup;

impl DeviceBackup {
    /// Creates a new `DeviceBackup`
    #[must_use]
    #[inline]
    pub const fn new() -> Self {
        Self
    }

    /// Reads the details of the device behind `provider`
    ///
    /// # Errors
    /// Returns an error if lockdownd cannot be reached or a pairing session cannot be started
    #[inline]
    pub async fn device_details(&self, provider: &UsbmuxdProvider) -> Result<BackupDevice> {
        let mut lockdown = LockdownClient::connect(provider)
            .await
            .context("Failed to connect to lockdownd on the device")?;
        let pairing_file = provider.get_pairing_file().await.context(
            "Failed to read the pairing record. Is this computer trusted by the device?",
        )?;
        lockdown
            .start_session(&pairing_file)
            .await
            .context("Failed to start a lockdown session with the device")?;

        let mut string_value = async |key: &str| -> Result<String> {
            lockdown
                .get_value(Some(key), None)
                .await
                .with_context(|| format!("Failed to read {key} from the device"))?
                .into_string()
                .with_context(|| format!("{key} is not a string"))
        };
        let udid = string_value("UniqueDeviceID").await?;
        let name = string_value("DeviceName").await?;
        let product_type = string_value("ProductType").await?;
        let product_version = string_value("ProductVersion").await?;
        let build_version = string_value("BuildVersion").await?;

        let will_encrypt = lockdown
            .get_value(Some("WillEncrypt"), Some("com.apple.mobile.backup"))
            .await
            .ok()
            .and_then(|value| value.as_boolean())
            .unwrap_or(false);

        Ok(BackupDevice {
            udid,
            name,
            product_type,
            product_version,
            build_version,
            will_encrypt,
        })
    }

    /// Backs up `device` into `<output_root>/<UDID>`
    ///
    /// An existing backup of the same device in that directory is updated
    /// incrementally. `on_progress` is called at most once
    /// every 500 ms while data arrives.
    ///
    /// # Errors
    /// Returns an error if `output_root` or `<output_root>/<UDID>` is inside
    /// Finder's backup directory, another host is backing up or syncing the
    /// device, the backup service cannot be started, the transfer fails, or the
    /// device does not confirm that the backup finished
    #[inline]
    pub async fn run<F>(
        &self,
        provider: &UsbmuxdProvider,
        device: BackupDevice,
        output_root: &Path,
        on_progress: F,
    ) -> Result<BackupSummary>
    where
        F: Fn(BackupProgressUpdate) + Send + Sync,
    {
        let backup_dir = output_root.join(&device.udid);
        ensure_outside_finder_backups(output_root)?;
        // The device's directory may itself be a link into Finder's directory.
        ensure_outside_finder_backups(&backup_dir)?;

        // Without the lock, a request made while another host is backing up
        // the device waits silently until that backup ends.
        let sync_lock =
            SyncLock::acquire_with_retry(provider, SYNC_LOCK_ATTEMPTS, SYNC_LOCK_RETRY_INTERVAL)
                .await?
                .context(
                    "The device is busy: another backup or sync is in progress \
                     (for example, from Finder). Try again after it finishes.",
                )?;

        let finished = Box::pin(Self::back_up(
            provider,
            &device,
            output_root,
            &backup_dir,
            on_progress,
        ))
        .await;
        // Keep the lock until the backup is checked and Info.plist is written,
        // so that another backup of the device cannot change the directory first.
        // Best effort: closing the connection frees the lock even if this fails.
        drop(sync_lock.release().await);
        finished?;

        Ok(BackupSummary { device, backup_dir })
    }

    /// Transfers the backup into `backup_dir`, checks that the device finished
    /// it, and writes `Info.plist`
    async fn back_up<F>(
        provider: &UsbmuxdProvider,
        device: &BackupDevice,
        output_root: &Path,
        backup_dir: &Path,
        on_progress: F,
    ) -> Result<()>
    where
        F: Fn(BackupProgressUpdate) + Send + Sync,
    {
        prepare_backup_dir(backup_dir).await?;
        Self::transfer(provider, device, output_root, backup_dir, on_progress).await?;
        finalize_backup(
            backup_dir,
            device,
            whole_seconds(SystemTime::now()),
            finder_backup_root().as_deref(),
        )
    }

    /// Runs the mobilebackup2 exchange that copies the backup to the host
    ///
    /// The device may only change files inside `backup_dir`, its directory in
    /// `output_root`.
    async fn transfer<F>(
        provider: &UsbmuxdProvider,
        device: &BackupDevice,
        output_root: &Path,
        backup_dir: &Path,
        on_progress: F,
    ) -> Result<()>
    where
        F: Fn(BackupProgressUpdate) + Send + Sync,
    {
        let mut client = MobileBackup2Client::connect(provider)
            .await
            .context("Failed to start the backup service on the device")?;
        let delegate =
            ProgressDelegate::new(on_progress, backup_dir, finder_backup_root().as_deref())
                .with_context(|| format!("Failed to read {}", backup_dir.display()))?;
        // The backup future is large; keep it on the heap.
        let response =
            Box::pin(client.backup_from_path(output_root, Some(&device.udid), None, &delegate))
                .await
                .context("Backup failed")?;
        // Best effort: the backup is complete even if the goodbye is lost.
        drop(client.disconnect().await);

        check_response(response.as_ref())
    }
}

/// Creates `backup_dir` if needed and sets its permissions to owner-only (`0700`)
///
/// The backup holds the device's data, unencrypted unless the device encrypts
/// its backups. Access control lists are left as they are.
async fn prepare_backup_dir(backup_dir: &Path) -> Result<()> {
    fs::create_dir_all(backup_dir)
        .await
        .with_context(|| format!("Failed to create {}", backup_dir.display()))?;
    #[cfg(unix)]
    fs::set_permissions(backup_dir, Permissions::from_mode(0o700))
        .await
        .with_context(|| format!("Failed to restrict access to {}", backup_dir.display()))?;
    Ok(())
}

/// Fails unless the device's final response reports success
///
/// No response means the device disconnected before reporting the result.
fn check_response(response: Option<&Dictionary>) -> Result<()> {
    let response =
        response.context("The device disconnected before reporting the result of the backup")?;
    let description = response
        .get("ErrorDescription")
        .and_then(Value::as_string)
        .unwrap_or("no description");
    match response.get("ErrorCode").and_then(Value::as_signed_integer) {
        Some(0) => Ok(()),
        Some(code) => Err(anyhow::anyhow!(
            "Device reported backup error {code}: {description}"
        )),
        None => Err(anyhow::anyhow!(
            "Device did not report whether the backup succeeded: {description}"
        )),
    }
}

/// Writes Info.plist for the backup in `backup_dir`, once the device has
/// finished it
///
/// `list` shows a backup only if it has Info.plist, so an unfinished backup
/// must not get one. An existing Info.plist may be a link, so it is not
/// written through a link into `protected_root`.
fn finalize_backup(
    backup_dir: &Path,
    device: &BackupDevice,
    date: SystemTime,
    protected_root: Option<&Path>,
) -> Result<()> {
    ensure_snapshot_finished(backup_dir)?;

    let info = build_info_plist(device, date);
    let info_path = backup_dir.join("Info.plist");
    BackupArea::new(backup_dir, protected_root)?.ensure_changeable(&info_path)?;
    plist::to_file_xml(&info_path, &info)
        .with_context(|| format!("Failed to write {}", info_path.display()))
}

/// Fails unless the device marked the backup in `backup_dir` as finished
///
/// The device rewrites `Status.plist` when a backup starts and sets
/// `SnapshotState` to `finished` only after every file is in place, so an
/// interrupted backup leaves another state behind.
fn ensure_snapshot_finished(backup_dir: &Path) -> Result<()> {
    let status_path = backup_dir.join("Status.plist");
    let status = Value::from_file(&status_path)
        .with_context(|| format!("Failed to read {}", status_path.display()))?;
    match status
        .as_dictionary()
        .and_then(|status| status.get("SnapshotState"))
        .and_then(Value::as_string)
    {
        Some("finished") => Ok(()),
        state => Err(anyhow::anyhow!(
            "The backup did not finish: {} reports the state {:?}",
            status_path.display(),
            state.unwrap_or("unknown")
        )),
    }
}

/// Copies `src` to `dst`, including the contents of directories
///
/// Every destination is checked against `area` before it is written, because
/// an existing entry inside `dst` may be a link. Backups hold only regular
/// files and directories, so other kinds of entries are not copied.
async fn copy_tree(src: &Path, dst: &Path, area: &BackupArea) -> io::Result<()> {
    let mut pending = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((from, to)) = pending.pop() {
        area.ensure_changeable(&to)?;
        let file_type = fs::symlink_metadata(&from).await?.file_type();
        if file_type.is_dir() {
            fs::create_dir_all(&to).await?;
            let mut entries = fs::read_dir(&from).await?;
            while let Some(entry) = entries.next_entry().await? {
                pending.push((entry.path(), to.join(entry.file_name())));
            }
        } else if file_type.is_file() {
            fs::copy(&from, &to).await?;
        }
    }
    Ok(())
}

/// Removes what is at `to` if a rename of `from` could not replace it, so
/// that moving `from` onto it replaces it, as libimobiledevice does
///
/// A rename fails when `to` is a directory that is not empty, or when `from`
/// is a directory and `to` is not. Nothing is removed if `from` does not
/// exist, or if `to` is `from` or holds it under any name. The delegate has
/// already refused links at either end.
async fn clear_move_destination(from: &Path, to: &Path) -> io::Result<()> {
    let source = fs::symlink_metadata(from).await?;
    let destination = match fs::symlink_metadata(to).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if holds(&destination, from).await? {
        return Ok(());
    }
    if destination.is_dir() {
        fs::remove_dir_all(to).await
    } else if source.is_dir() {
        fs::remove_file(to).await
    } else {
        // A rename replaces a file or link with a file in one step.
        Ok(())
    }
}

/// Whether the entry with `metadata`, read without following links, is
/// `from` or a directory that holds it, with links in `from` followed
///
/// Names are not enough: on a case-insensitive volume `aa` and `AA` are one
/// directory, and a link can lead into the entry. So this compares file
/// identities along the resolved path of `from`, which starts with `from`
/// itself.
async fn holds(metadata: &Metadata, from: &Path) -> io::Result<bool> {
    let entry = identity(metadata);
    for ancestor in fs::canonicalize(from).await?.ancestors() {
        if identity(&fs::metadata(ancestor).await?) == entry {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Drops the sub-second part of `time`, matching the dates Finder writes
fn whole_seconds(time: SystemTime) -> SystemTime {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| UNIX_EPOCH.checked_add(Duration::from_secs(elapsed.as_secs())))
        .unwrap_or(time)
}

/// Builds the host-side `Info.plist` that Finder writes next to a backup
///
/// mobilebackup2 does not need this file, but `idig list` reads it to show
/// the backup. The device does not report its marketing name, so `Product Name`
/// holds the model identifier.
fn build_info_plist(device: &BackupDevice, backup_date: SystemTime) -> Dictionary {
    let udid = device.udid.to_uppercase();
    let mut info = Dictionary::new();
    info.insert(
        "Build Version".to_owned(),
        device.build_version.clone().into(),
    );
    info.insert("Device Name".to_owned(), device.name.clone().into());
    info.insert("Display Name".to_owned(), device.name.clone().into());
    info.insert(
        "Last Backup Date".to_owned(),
        Value::Date(backup_date.into()),
    );
    info.insert(
        "Product Name".to_owned(),
        device.product_type.clone().into(),
    );
    info.insert(
        "Product Type".to_owned(),
        device.product_type.clone().into(),
    );
    info.insert(
        "Product Version".to_owned(),
        device.product_version.clone().into(),
    );
    info.insert("Target Identifier".to_owned(), udid.clone().into());
    info.insert("Target Type".to_owned(), "Device".into());
    info.insert("Unique Identifier".to_owned(), udid.into());
    info
}

/// Identifies a file or directory independently of the path used to reach it
fn identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

/// The files that the device may change during a backup
///
/// A change must lie inside the device's directory, `<OUTPUT>/<UDID>`, and
/// every entry on the way below that directory must be a regular file or a
/// directory. A backup holds nothing else, because the device cannot create
/// anything else, so a symbolic link or special file there was placed by
/// someone else, and a link may lead anywhere. Apple's backup service only
/// uses paths in the device's directory, so only a misbehaving device asks for
/// others.
///
/// The device's directory may itself be a link, for example to another
/// volume. It is recognized by the identity of that entry, so a name that
/// differs only in case still matches on a case-insensitive volume, while a
/// path that reaches the link's target some other way does not. It must also
/// lead where it did when the area was created, so that nothing can make it
/// lead elsewhere during the backup.
///
/// A change must also stay clear of Finder's backup directory: it may neither
/// lie inside that directory nor hold it, because Finder's directory can be a
/// link that leads into the device's directory. Nor may it hold any entry on
/// the way to Finder's directory, because any of them may be a link that lies
/// in the device's directory.
struct BackupArea {
    /// The device's directory, as idevice spells it
    device_dir: PathBuf,
    /// The entry of the device's directory, which may be a link
    device_entry: (u64, u64),
    /// Where the device's directory leads
    device_target: (u64, u64),
    /// Finder's backup directory, looked up again for every change because
    /// it may be a link to a directory that the backup creates
    protected_root: Option<PathBuf>,
}

impl BackupArea {
    /// # Errors
    /// Returns an error if the device's directory cannot be read
    fn new(device_dir: &Path, protected_root: Option<&Path>) -> io::Result<Self> {
        Ok(Self {
            device_dir: device_dir.to_path_buf(),
            device_entry: identity(&std_fs::symlink_metadata(device_dir)?),
            device_target: identity(&std_fs::metadata(device_dir)?),
            protected_root: protected_root.map(Path::to_path_buf),
        })
    }

    /// Fails unless the device may change `path`, which must lie strictly
    /// inside its directory
    fn ensure_changeable(&self, path: &Path) -> io::Result<()> {
        self.check(path, false)
    }

    /// Like [`Self::ensure_changeable`], but also allows the device's
    /// directory itself, which creating changes nothing in
    fn ensure_creatable_dir(&self, path: &Path) -> io::Result<()> {
        self.check(path, true)
    }

    /// Walks up from `path` to the device's directory
    fn check(&self, path: &Path, allow_device_dir: bool) -> io::Result<()> {
        let refuse =
            |why: String| io::Error::other(format!("Refusing to change {}: {why}", path.display()));
        for (depth, ancestor) in path.ancestors().enumerate() {
            if ancestor.as_os_str().is_empty() {
                break;
            }
            let entry = match std_fs::symlink_metadata(ancestor) {
                Ok(entry) => entry,
                // Not created yet, so nothing that a backup cannot hold
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if identity(&entry) == self.device_entry {
                if identity(&std_fs::metadata(ancestor)?) != self.device_target {
                    return Err(refuse(format!(
                        "the device's backup directory ({}) no longer leads where it did \
                         when the backup started",
                        self.device_dir.display()
                    )));
                }
                if depth == 0 && !allow_device_dir {
                    return Err(refuse("it is the device's backup directory".to_owned()));
                }
                return self.ensure_clear_of_finder(path);
            }
            let file_type = entry.file_type();
            if !file_type.is_file() && !file_type.is_dir() {
                let kind = if file_type.is_symlink() {
                    "a symbolic link"
                } else {
                    "neither a regular file nor a directory"
                };
                return Err(refuse(format!(
                    "{} is {kind}, which a backup never holds",
                    ancestor.display()
                )));
            }
        }
        Err(refuse(format!(
            "the device may only change files inside its backup directory ({})",
            self.device_dir.display()
        )))
    }

    /// Fails if `path` lies inside Finder's backup directory or holds it, or
    /// holds any entry on the way to it, such as a link
    fn ensure_clear_of_finder(&self, path: &Path) -> io::Result<()> {
        let Some(root) = &self.protected_root else {
            return Ok(());
        };
        // macOS resolves names to the way they are stored, so names that
        // differ only in case match once resolved.
        let resolved = resolve_path(path);
        let target = resolve_path(root);
        // Where each entry on the way lies: its parent resolved, but not the
        // entry itself, which may be a link
        let mut entries = root.ancestors().filter_map(|ancestor| {
            Some(resolve_path(ancestor.parent()?).join(ancestor.file_name()?))
        });
        if resolved.starts_with(&target)
            || target.starts_with(&resolved)
            || entries.any(|entry| entry.starts_with(&resolved))
        {
            return Err(io::Error::other(format!(
                "Refusing to change {}: it would change Finder's backup directory ({}). \
                 Choose another output directory so Finder's backups stay untouched.",
                path.display(),
                root.display()
            )));
        }
        Ok(())
    }
}

/// `BackupDelegate` that stores files with [`FsBackupDelegate`] and reports
/// throttled progress
///
/// It copies directories itself, because [`FsBackupDelegate`] only creates the
/// destination directory without copying its contents. It refuses every change
/// outside its [`BackupArea`].
///
/// Known gap, deliberately left for now: reads are not limited, including the
/// source of a copy. A real backup has not yet been shown to read only inside
/// the device's directory. See <https://github.com/akiomik/idig/issues/126>.
struct ProgressDelegate<F> {
    inner: FsBackupDelegate,
    on_progress: F,
    last_report: Mutex<Option<Instant>>,
    area: BackupArea,
}

impl<F> ProgressDelegate<F> {
    /// # Errors
    /// Returns an error if the device's directory cannot be read
    fn new(on_progress: F, device_dir: &Path, protected_root: Option<&Path>) -> io::Result<Self> {
        Ok(Self {
            inner: FsBackupDelegate,
            on_progress,
            last_report: Mutex::new(None),
            area: BackupArea::new(device_dir, protected_root)?,
        })
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Reports a refused or failed file operation to idevice
#[expect(
    clippy::needless_pass_by_value,
    reason = "used with `map_err`, which passes the error by value"
)]
fn internal_error(error: io::Error) -> IdeviceError {
    IdeviceError::InternalError(error.to_string())
}

impl<F> BackupDelegate for ProgressDelegate<F>
where
    F: Fn(BackupProgressUpdate) + Send + Sync,
{
    fn get_free_disk_space(&self, path: &Path) -> u64 {
        self.inner.get_free_disk_space(path)
    }

    fn open_file_read<'a>(
        &'a self,
        path: &'a Path,
    ) -> BoxFuture<'a, Result<Box<dyn Read + Send>, IdeviceError>> {
        self.inner.open_file_read(path)
    }

    fn create_file_write<'a>(
        &'a self,
        path: &'a Path,
    ) -> BoxFuture<'a, Result<Box<dyn Write + Send>, IdeviceError>> {
        Box::pin(async move {
            self.area.ensure_changeable(path).map_err(internal_error)?;
            self.inner.create_file_write(path).await
        })
    }

    fn create_dir_all<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<(), IdeviceError>> {
        Box::pin(async move {
            // The device's directory is the parent of files at the top of
            // the backup.
            self.area
                .ensure_creatable_dir(path)
                .map_err(internal_error)?;
            self.inner.create_dir_all(path).await
        })
    }

    fn remove<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<(), IdeviceError>> {
        Box::pin(async move {
            self.area.ensure_changeable(path).map_err(internal_error)?;
            self.inner.remove(path).await
        })
    }

    fn rename<'a>(
        &'a self,
        from: &'a Path,
        to: &'a Path,
    ) -> BoxFuture<'a, Result<(), IdeviceError>> {
        Box::pin(async move {
            for path in [from, to] {
                self.area.ensure_changeable(path).map_err(internal_error)?;
            }
            clear_move_destination(from, to)
                .await
                .map_err(|error| IdeviceError::InternalError(error.to_string()))?;
            self.inner.rename(from, to).await
        })
    }

    fn copy<'a>(&'a self, src: &'a Path, dst: &'a Path) -> BoxFuture<'a, Result<(), IdeviceError>> {
        Box::pin(async move {
            copy_tree(src, dst, &self.area)
                .await
                .map_err(|error| IdeviceError::InternalError(error.to_string()))
        })
    }

    fn exists<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, bool> {
        self.inner.exists(path)
    }

    fn is_dir<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, bool> {
        self.inner.is_dir(path)
    }

    fn list_dir<'a>(
        &'a self,
        path: &'a Path,
    ) -> BoxFuture<'a, Result<Vec<DirEntryInfo>, IdeviceError>> {
        self.inner.list_dir(path)
    }

    fn on_progress(&self, progress: BackupProgress) {
        let now = Instant::now();
        let Ok(mut last_report) = self.last_report.lock() else {
            return;
        };
        if last_report.is_some_and(|last| now.duration_since(last) < PROGRESS_INTERVAL) {
            return;
        }
        *last_report = Some(now);
        drop(last_report);

        let percent =
            (progress.overall_progress >= 0.0).then_some(progress.overall_progress.min(100.0));
        (self.on_progress)(BackupProgressUpdate {
            percent,
            bytes_transferred: progress.session_bytes_done,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::value_objects::MetadataId;
    use crate::infrastructure::plist::entities::BackupInfo;
    use chrono::{DateTime, Utc};
    use pretty_assertions::assert_eq;
    use std::fs::{
        create_dir_all, metadata, read_dir, read_to_string, remove_file, set_permissions,
        symlink_metadata, write,
    };
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_device() -> BackupDevice {
        BackupDevice {
            udid: "00008140-001234567890801e".to_owned(),
            name: "My iPhone".to_owned(),
            product_type: "iPhone17,5".to_owned(),
            product_version: "27.2.1".to_owned(),
            build_version: "24C101".to_owned(),
            will_encrypt: true,
        }
    }

    #[test]
    fn test_info_plist_is_readable_by_list() -> anyhow::Result<()> {
        let date: DateTime<Utc> = "2026-12-13T01:02:03Z".parse()?;
        let info = build_info_plist(&test_device(), date.into());

        let mut bytes = Vec::new();
        plist::to_writer_xml(&mut bytes, &info)?;
        let parsed: BackupInfo = plist::from_bytes(&bytes)?;
        let metadata = parsed.to_domain(MetadataId::new("00008140-001234567890801E")?)?;

        assert_eq!(metadata.udid(), "00008140-001234567890801E");
        assert_eq!(metadata.device_name(), "My iPhone");
        assert_eq!(metadata.product_name(), "iPhone17,5");
        assert_eq!(*metadata.last_backup_date(), date);
        Ok(())
    }

    #[test]
    fn test_whole_seconds() {
        let time = UNIX_EPOCH + Duration::from_millis(1_700_000_000_123);

        assert_eq!(
            whole_seconds(time),
            UNIX_EPOCH + Duration::from_secs(1_700_000_000)
        );
    }

    #[test]
    fn test_info_plist_uses_uppercase_udid() {
        let info = build_info_plist(&test_device(), SystemTime::UNIX_EPOCH);

        assert_eq!(
            info.get("Unique Identifier").and_then(Value::as_string),
            Some("00008140-001234567890801E")
        );
        assert_eq!(
            info.get("Target Identifier").and_then(Value::as_string),
            Some("00008140-001234567890801E")
        );
        assert_eq!(
            info.get("Target Type").and_then(Value::as_string),
            Some("Device")
        );
    }

    #[test]
    fn test_ensure_outside_accepts_other_directories() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let protected = temp.path().join("MobileSync/Backup");
        create_dir_all(&protected)?;

        assert!(ensure_outside(&temp.path().join("idig-backups"), &protected).is_ok());
        assert!(ensure_outside(&temp.path().join("MobileSync"), &protected).is_ok());
        Ok(())
    }

    #[test]
    fn test_ensure_outside_rejects_protected_directory_and_children() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let protected = temp.path().join("MobileSync/Backup");
        create_dir_all(&protected)?;

        assert!(ensure_outside(&protected, &protected).is_err());
        assert!(ensure_outside(&protected.join("new/child"), &protected).is_err());
        assert!(ensure_outside(&temp.path().join("MobileSync/./Backup"), &protected).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_ensure_outside_sees_through_symlinks() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let protected = temp.path().join("MobileSync/Backup");
        create_dir_all(&protected)?;
        let link = temp.path().join("shortcut");
        symlink(&protected, &link)?;

        assert!(ensure_outside(&link, &protected).is_err());
        Ok(())
    }

    #[test]
    fn test_check_response_success() {
        let mut response = Dictionary::new();
        response.insert("ErrorCode".to_owned(), 0.into());

        assert!(check_response(Some(&response)).is_ok());
    }

    #[test]
    fn test_check_response_requires_a_result() {
        assert!(check_response(None).is_err());
        assert!(check_response(Some(&Dictionary::new())).is_err());
    }

    #[test]
    fn test_check_response_error() {
        let mut response = Dictionary::new();
        response.insert("ErrorCode".to_owned(), 105.into());
        response.insert(
            "ErrorDescription".to_owned(),
            "Insufficient free disk space".into(),
        );

        let result = check_response(Some(&response));

        assert!(result.is_err());
        if let Err(error) = result {
            let message = error.to_string();
            assert!(message.contains("105"));
            assert!(message.contains("Insufficient free disk space"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_ensure_outside_rejects_linked_device_directory() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let protected = temp.path().join("MobileSync/Backup");
        create_dir_all(protected.join("00008140-001234567890801E"))?;
        let output = temp.path().join("idig-backups");
        create_dir_all(&output)?;
        let device_dir = output.join("00008140-001234567890801E");
        symlink(protected.join("00008140-001234567890801E"), &device_dir)?;

        assert!(ensure_outside(&output, &protected).is_ok());
        assert!(ensure_outside(&device_dir, &protected).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_prepare_backup_dir_is_owner_only() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let created = temp.path().join("new/device");
        let existing = temp.path().join("existing");
        create_dir_all(&existing)?;
        set_permissions(&existing, Permissions::from_mode(0o755))?;

        prepare_backup_dir(&created).await?;
        prepare_backup_dir(&existing).await?;

        for dir in [&created, &existing] {
            let mode = metadata(dir)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        Ok(())
    }

    fn write_status(dir: &Path, state: &str) -> anyhow::Result<()> {
        let mut status = Dictionary::new();
        status.insert("SnapshotState".to_owned(), state.into());
        plist::to_file_binary(dir.join("Status.plist"), &status)?;
        Ok(())
    }

    #[test]
    fn test_ensure_snapshot_finished() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        write_status(temp.path(), "finished")?;

        assert!(ensure_snapshot_finished(temp.path()).is_ok());
        Ok(())
    }

    #[test]
    fn test_ensure_snapshot_finished_rejects_unfinished_backups() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        assert!(ensure_snapshot_finished(temp.path()).is_err());

        write_status(temp.path(), "uploading")?;
        let result = ensure_snapshot_finished(temp.path());

        assert!(result.is_err());
        if let Err(error) = result {
            assert!(error.to_string().contains("uploading"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_delegate_copies_directory_contents() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let src = temp.path().join("src");
        create_dir_all(src.join("nested/deeper"))?;
        write(src.join("a.txt"), "a")?;
        write(src.join("nested/deeper/b.txt"), "b")?;
        let dst = temp.path().join("dst");
        let delegate = ProgressDelegate::new(|_| {}, temp.path(), None)?;

        delegate.copy(&src, &dst).await?;
        delegate
            .copy(&src.join("a.txt"), &temp.path().join("c.txt"))
            .await?;

        assert_eq!(read_to_string(dst.join("a.txt"))?, "a");
        assert_eq!(read_to_string(dst.join("nested/deeper/b.txt"))?, "b");
        assert_eq!(read_to_string(temp.path().join("c.txt"))?, "a");
        Ok(())
    }

    #[tokio::test]
    async fn test_delegate_rename_replaces_directory() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("00008140-001234567890801E");
        create_dir_all(dir.join("Snapshot/aa"))?;
        write(dir.join("Snapshot/aa/new"), "new")?;
        create_dir_all(dir.join("aa"))?;
        write(dir.join("aa/old"), "old")?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

        delegate
            .rename(&dir.join("Snapshot/aa"), &dir.join("aa"))
            .await?;

        assert_eq!(read_to_string(dir.join("aa/new"))?, "new");
        assert!(!dir.join("aa/old").exists());
        assert!(!dir.join("Snapshot/aa").exists());
        Ok(())
    }

    #[tokio::test]
    async fn test_delegate_rename_never_removes_its_own_source() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("00008140-001234567890801E");
        create_dir_all(dir.join("aa/inner"))?;
        write(dir.join("aa/inner/file"), "kept")?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

        // Onto its own parent, and onto itself
        drop(
            delegate
                .rename(&dir.join("aa/inner"), &dir.join("aa"))
                .await,
        );
        drop(delegate.rename(&dir.join("aa"), &dir.join("aa")).await);
        assert_eq!(read_to_string(dir.join("aa/inner/file"))?, "kept");

        // Onto itself in another case: one directory on a case-insensitive
        // volume, where this renames it in place
        delegate.rename(&dir.join("aa"), &dir.join("AA")).await?;
        assert_eq!(read_to_string(dir.join("AA/inner/file"))?, "kept");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_rename_never_removes_a_source_reached_through_a_link()
    -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("00008140-001234567890801E");
        create_dir_all(dir.join("aa/sub/inner"))?;
        write(dir.join("aa/sub/inner/file"), "kept")?;
        symlink(dir.join("aa/sub"), dir.join("link"))?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

        // `link/inner` is `aa/sub/inner`, so removing `aa` would remove it.
        drop(
            delegate
                .rename(&dir.join("link/inner"), &dir.join("aa"))
                .await,
        );

        assert_eq!(read_to_string(dir.join("aa/sub/inner/file"))?, "kept");
        Ok(())
    }

    /// A backup never holds links, since the device cannot create them, so a
    /// link is refused at either end of a move or removal: it may lead
    /// elsewhere, or sit outside the device's directory itself
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_refuses_to_move_or_remove_links() -> anyhow::Result<()> {
        let ws = workspace()?;
        let dir = &ws.device_dir;
        create_dir_all(dir.join("Snapshot/aa"))?;
        write(dir.join("Snapshot/aa/new"), "new")?;
        create_dir_all(dir.join("target"))?;
        write(dir.join("target/old"), "old")?;
        symlink(dir.join("target"), dir.join("link"))?;
        // Outside the device's directory, leading into it
        symlink(dir.join("target"), ws.output.join("shortcut"))?;
        let delegate = ProgressDelegate::new(|_| {}, dir, None)?;

        for link in [dir.join("link"), ws.output.join("shortcut")] {
            let shown = link.display();
            assert!(
                delegate
                    .rename(&dir.join("Snapshot/aa"), &link)
                    .await
                    .is_err(),
                "onto {shown}"
            );
            assert!(
                delegate.rename(&link, &dir.join("moved")).await.is_err(),
                "from {shown}"
            );
            assert!(delegate.remove(&link).await.is_err(), "remove {shown}");
            assert!(link.is_symlink(), "{shown}");
        }
        assert_eq!(read_to_string(dir.join("Snapshot/aa/new"))?, "new");
        assert_eq!(read_to_string(dir.join("target/old"))?, "old");
        Ok(())
    }

    /// The device's directory itself may be a link, for example to another
    /// volume
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_works_when_device_directory_is_a_link() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let elsewhere = temp.path().join("external/00008140-001234567890801E");
        create_dir_all(&elsewhere)?;
        create_dir_all(temp.path().join("idig-backups"))?;
        let dir = temp.path().join("idig-backups/00008140-001234567890801E");
        symlink(&elsewhere, &dir)?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

        delegate.create_dir_all(&dir.join("Snapshot")).await?;
        drop(
            delegate
                .create_file_write(&dir.join("Snapshot/file"))
                .await?,
        );
        delegate
            .rename(&dir.join("Snapshot/file"), &dir.join("file"))
            .await?;

        assert!(metadata(elsewhere.join("file"))?.is_file());
        assert!(delegate.remove(&dir).await.is_err());
        Ok(())
    }

    /// Paths that spell the device's directory in another case lead to it
    /// on a case-insensitive volume, and elsewhere on other volumes
    #[tokio::test]
    async fn test_delegate_matches_device_directory_by_identity() -> anyhow::Result<()> {
        let ws = workspace()?;
        let dir = &ws.device_dir;
        let other_case = ws.output.join("00008140-001234567890801e");
        let same_dir = metadata(&other_case).is_ok();
        let delegate = ProgressDelegate::new(|_| {}, dir, None)?;

        let result = delegate.create_dir_all(&other_case.join("Snapshot")).await;

        assert_eq!(result.is_ok(), same_dir);
        Ok(())
    }

    /// A link below the device's directory is refused anywhere in a path,
    /// even one that leads inside the directory or nowhere
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_refuses_paths_through_any_link() -> anyhow::Result<()> {
        let ws = workspace()?;
        let dir = &ws.device_dir;
        write(dir.join("Manifest.db"), "manifest")?;
        symlink(dir.join("Manifest.db"), dir.join("upload"))?;
        // Relative links to a path that does not exist
        symlink("../dangling-file", dir.join("dangling"))?;
        symlink("../dangling-dir", dir.join("dangling-dir"))?;
        let delegate = ProgressDelegate::new(|_| {}, dir, None)?;

        // The device removes an upload's destination, then writes it.
        drop(delegate.remove(&dir.join("upload")).await);
        assert!(
            delegate
                .create_file_write(&dir.join("upload"))
                .await
                .is_err()
        );
        assert!(
            delegate
                .create_file_write(&dir.join("dangling"))
                .await
                .is_err()
        );
        assert!(
            delegate
                .create_dir_all(&dir.join("dangling-dir/aa"))
                .await
                .is_err()
        );

        assert_eq!(read_to_string(dir.join("Manifest.db"))?, "manifest");
        assert_eq!(read_dir(&ws.output)?.count(), 1);
        Ok(())
    }

    /// An entry whose attributes cannot be read is refused rather than taken
    /// for one that does not exist yet: it may be a link
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_delegate_refuses_paths_it_cannot_check() -> anyhow::Result<()> {
        use std::process::Command;
        let ws = workspace()?;
        let dir = &ws.device_dir;
        let link = dir.join("Snapshot");
        symlink(&ws.finder, &link)?;
        // Reading the link's own attributes is denied; following it is not.
        let denied = Command::new("chmod")
            .args(["-h", "+a", "everyone deny readattr"])
            .arg(&link)
            .status()?;
        assert!(denied.success());
        let delegate = ProgressDelegate::new(|_| {}, dir, None)?;

        let result = delegate.create_file_write(&link.join("new")).await;
        let allowed = Command::new("chmod")
            .args(["-h", "-N"])
            .arg(&link)
            .status()?;
        assert!(allowed.success());

        assert!(result.is_err());
        assert_eq!(read_dir(&ws.finder)?.count(), 1);
        Ok(())
    }

    /// A link inside the device's directory is refused even when it leads
    /// back to that directory
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_refuses_links_to_device_directory() -> anyhow::Result<()> {
        let ws = workspace()?;
        let dir = &ws.device_dir;
        write(dir.join("Manifest.db"), "manifest")?;
        symlink(dir, dir.join("shortcut"))?;
        let delegate = ProgressDelegate::new(|_| {}, dir, None)?;

        let removed = delegate.remove(&dir.join("shortcut/Manifest.db")).await;
        let written = delegate
            .create_file_write(&dir.join("shortcut/Manifest.db"))
            .await;

        assert!(removed.is_err());
        assert!(written.is_err());
        assert_eq!(read_to_string(dir.join("Manifest.db"))?, "manifest");
        Ok(())
    }

    /// A move cannot make the device's directory lead elsewhere when it leads
    /// through a link inside itself, whichever path the move uses
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_never_redirects_device_directory() -> anyhow::Result<()> {
        for through_device_dir in [true, false] {
            let temp = assert_fs::TempDir::new()?;
            let output = temp.path().join("idig-backups");
            let primary = output.join("primary");
            let secondary = temp.path().join("secondary");
            create_dir_all(primary.join("slot"))?;
            create_dir_all(primary.join("staging"))?;
            create_dir_all(&secondary)?;
            // The device's directory leads to `primary` through `slot/current`.
            symlink(&primary, primary.join("slot/current"))?;
            symlink(&secondary, primary.join("staging/current"))?;
            let dir = output.join("00008140-001234567890801E");
            symlink(primary.join("slot/current"), &dir)?;
            let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

            // Replacing `slot` with `staging` would make the device's
            // directory lead to `secondary`. Through the device's directory,
            // the move removes the link it leads through and then fails.
            let parent = if through_device_dir { &dir } else { &primary };
            let moved = delegate
                .rename(&parent.join("staging"), &parent.join("slot"))
                .await;
            drop(delegate.create_dir_all(&dir.join("new")).await);

            assert!(
                moved.is_err(),
                "through the device's directory: {through_device_dir}"
            );
            assert_eq!(read_dir(&secondary)?.count(), 0);
        }
        Ok(())
    }

    /// The device's directory must lead where it did when the backup started
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_refuses_device_directory_that_leads_elsewhere() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let primary = temp.path().join("primary");
        let secondary = temp.path().join("secondary");
        create_dir_all(&primary)?;
        create_dir_all(&secondary)?;
        let hop = temp.path().join("hop");
        symlink(&primary, &hop)?;
        create_dir_all(temp.path().join("idig-backups"))?;
        let dir = temp.path().join("idig-backups/00008140-001234567890801E");
        symlink(&hop, &dir)?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;
        // Something else changes where the device's directory leads.
        remove_file(&hop)?;
        symlink(&secondary, &hop)?;

        let created = delegate.create_dir_all(&dir.join("new")).await;

        assert!(created.is_err());
        assert_eq!(read_dir(&secondary)?.count(), 0);
        Ok(())
    }

    /// A name that differs from the device's directory only in case reaches
    /// it on a case-insensitive volume, also when that directory is a link
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_matches_linked_device_directory_in_any_case() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let elsewhere = temp.path().join("external/00008140-001234567890801E");
        create_dir_all(&elsewhere)?;
        create_dir_all(temp.path().join("idig-backups"))?;
        let dir = temp.path().join("idig-backups/00008140-001234567890801E");
        symlink(&elsewhere, &dir)?;
        let other_case = temp.path().join("idig-backups/00008140-001234567890801e");
        let same_dir = symlink_metadata(&other_case).is_ok();
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

        let created = delegate.create_dir_all(&other_case.join("Snapshot")).await;

        assert_eq!(created.is_ok(), same_dir);
        Ok(())
    }

    /// Any directory on the way to Finder's directory may be a link that lies
    /// in the device's directory, and must not be removed either
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_refuses_to_remove_links_on_the_way_to_finder_directory()
    -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let external = temp.path().join("external");
        create_dir_all(external.join("Backup"))?;
        write(external.join("Backup/Info.plist"), "Finder's")?;
        let dir = temp.path().join("idig-backups/00008140-001234567890801E");
        create_dir_all(dir.join("Support"))?;
        create_dir_all(dir.join("Staging"))?;
        symlink(&external, dir.join("Support/MobileSync"))?;
        let finder = dir.join("Support/MobileSync/Backup");
        let delegate = ProgressDelegate::new(|_| {}, &dir, Some(&finder))?;

        let moved = delegate
            .rename(&dir.join("Staging"), &dir.join("Support"))
            .await;
        let removed = delegate.remove(&dir.join("Support")).await;

        assert!(moved.is_err());
        assert!(removed.is_err());
        assert_eq!(read_to_string(finder.join("Info.plist"))?, "Finder's");
        Ok(())
    }

    /// Finder's directory may be a link that lies in the device's directory.
    /// Neither that link nor where it leads may change.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_refuses_to_remove_link_to_finder_directory() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let external = temp.path().join("external");
        create_dir_all(&external)?;
        write(external.join("Info.plist"), "Finder's")?;
        let dir = temp.path().join("idig-backups/00008140-001234567890801E");
        create_dir_all(dir.join("MobileSync"))?;
        create_dir_all(dir.join("Staging"))?;
        let finder = dir.join("MobileSync/Backup");
        symlink(&external, &finder)?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, Some(&finder))?;

        let moved = delegate
            .rename(&dir.join("Staging"), &dir.join("MobileSync"))
            .await;
        let removed = delegate.remove(&dir.join("MobileSync")).await;

        assert!(moved.is_err());
        assert!(removed.is_err());
        assert!(symlink_metadata(&finder)?.file_type().is_symlink());
        Ok(())
    }

    /// Only regular files and directories are changed, because a backup holds
    /// nothing else
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_refuses_special_files() -> anyhow::Result<()> {
        use std::process::Command;
        let ws = workspace()?;
        let dir = &ws.device_dir;
        create_dir_all(dir.join("data"))?;
        write(dir.join("data/file"), "data")?;
        let made = Command::new("mkfifo").arg(dir.join("pipe")).status()?;
        assert!(made.success());
        let delegate = ProgressDelegate::new(|_| {}, dir, None)?;

        let moved = delegate.rename(&dir.join("pipe"), &dir.join("data")).await;
        let removed = delegate.remove(&dir.join("pipe")).await;

        assert!(moved.is_err());
        assert!(removed.is_err());
        assert_eq!(read_to_string(dir.join("data/file"))?, "data");
        Ok(())
    }

    /// Finder's directory is looked up for every change, because it may be a
    /// link to a directory that the backup creates
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_refuses_finder_directory_created_during_backup() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("idig-backups/00008140-001234567890801E");
        create_dir_all(&dir)?;
        create_dir_all(temp.path().join("MobileSync"))?;
        let finder = temp.path().join("MobileSync/Backup");
        symlink(dir.join("archive"), &finder)?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, Some(&finder))?;

        delegate.create_dir_all(&dir.join("archive")).await?;
        let written = delegate.create_file_write(&dir.join("archive/file")).await;

        assert!(written.is_err());
        assert_eq!(read_dir(dir.join("archive"))?.count(), 0);
        Ok(())
    }

    /// A name that differs from Finder's directory only in case leads into it
    /// on a case-insensitive volume
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_matches_finder_directory_in_any_case() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("idig-backups/00008140-001234567890801E");
        create_dir_all(dir.join("archive"))?;
        create_dir_all(temp.path().join("MobileSync"))?;
        let finder = temp.path().join("MobileSync/Backup");
        symlink(dir.join("archive"), &finder)?;
        let same_dir = metadata(dir.join("ARCHIVE")).is_ok();
        let delegate = ProgressDelegate::new(|_| {}, &dir, Some(&finder))?;

        let created = delegate.create_dir_all(&dir.join("ARCHIVE/new")).await;

        assert_eq!(created.is_err(), same_dir);
        Ok(())
    }

    /// Finder's directory may be a link to a directory deep inside the
    /// device's directory, whose ancestors must not be removed either
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_refuses_to_remove_ancestors_of_finder_directory() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("idig-backups/00008140-001234567890801E");
        create_dir_all(dir.join("archive/finder"))?;
        write(dir.join("archive/finder/Info.plist"), "Finder's")?;
        create_dir_all(dir.join("Snapshot/archive"))?;
        create_dir_all(temp.path().join("MobileSync"))?;
        let finder = temp.path().join("MobileSync/Backup");
        symlink(dir.join("archive/finder"), &finder)?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, Some(&finder))?;

        assert!(
            delegate
                .rename(&dir.join("Snapshot/archive"), &dir.join("archive"))
                .await
                .is_err()
        );
        assert!(delegate.remove(&dir.join("archive")).await.is_err());

        assert_eq!(
            read_to_string(dir.join("archive/finder/Info.plist"))?,
            "Finder's"
        );
        Ok(())
    }

    /// Finder's directory may itself be a link into the device's directory
    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_refuses_finder_directory_inside_device_directory() -> anyhow::Result<()>
    {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("idig-backups/00008140-001234567890801E");
        create_dir_all(dir.join("archive"))?;
        write(dir.join("archive/Info.plist"), "Finder's")?;
        write(dir.join("file"), "data")?;
        create_dir_all(temp.path().join("MobileSync"))?;
        let finder = temp.path().join("MobileSync/Backup");
        symlink(dir.join("archive"), &finder)?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, Some(&finder))?;

        assert!(
            delegate
                .create_file_write(&dir.join("archive/new"))
                .await
                .is_err()
        );
        assert!(
            delegate
                .remove(&dir.join("archive/Info.plist"))
                .await
                .is_err()
        );
        assert!(
            delegate
                .rename(&dir.join("file"), &dir.join("archive/Info.plist"))
                .await
                .is_err()
        );
        assert_eq!(read_dir(dir.join("archive"))?.count(), 1);
        assert_eq!(read_to_string(dir.join("archive/Info.plist"))?, "Finder's");
        Ok(())
    }

    #[tokio::test]
    async fn test_delegate_rename_replaces_file_with_directory() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("00008140-001234567890801E");
        create_dir_all(dir.join("Snapshot/aa"))?;
        write(dir.join("Snapshot/aa/new"), "new")?;
        write(dir.join("aa"), "old file")?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

        delegate
            .rename(&dir.join("Snapshot/aa"), &dir.join("aa"))
            .await?;

        assert_eq!(read_to_string(dir.join("aa/new"))?, "new");
        Ok(())
    }

    #[tokio::test]
    async fn test_delegate_rename_keeps_directory_when_source_is_missing() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("00008140-001234567890801E");
        create_dir_all(dir.join("aa"))?;
        write(dir.join("aa/old"), "old")?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

        let result = delegate
            .rename(&dir.join("Snapshot/missing"), &dir.join("aa"))
            .await;

        assert!(result.is_err());
        assert_eq!(read_to_string(dir.join("aa/old"))?, "old");
        Ok(())
    }

    /// A destination that cannot be read is reported, not taken for one that
    /// does not exist. The delegate checks it before, so this only shows when
    /// the helper is called directly.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_clear_move_destination_reports_unreadable_destination() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let from = temp.path().join("from");
        write(&from, "data")?;
        let locked = temp.path().join("locked");
        create_dir_all(&locked)?;
        set_permissions(&locked, Permissions::from_mode(0o000))?;

        let result = clear_move_destination(&from, &locked.join("to")).await;
        set_permissions(&locked, Permissions::from_mode(0o700))?;

        assert!(result.is_err());
        Ok(())
    }

    /// A device's backup directory inside an output directory, next to a
    /// stand-in for Finder's backups
    struct Workspace {
        _temp: assert_fs::TempDir,
        output: PathBuf,
        device_dir: PathBuf,
        finder: PathBuf,
    }

    impl Workspace {
        /// The parent of the stand-in for Finder's backups
        fn mobile_sync(&self) -> PathBuf {
            self.finder
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default()
        }
    }

    fn workspace() -> anyhow::Result<Workspace> {
        let temp = assert_fs::TempDir::new()?;
        let output = temp.path().join("idig-backups");
        let device_dir = output.join("00008140-001234567890801E");
        let finder = temp.path().join("MobileSync/Backup");
        create_dir_all(&device_dir)?;
        create_dir_all(&finder)?;
        write(finder.join("Info.plist"), "Finder's")?;
        Ok(Workspace {
            _temp: temp,
            output,
            device_dir,
            finder,
        })
    }

    #[tokio::test]
    async fn test_delegate_refuses_paths_outside_device_directory() -> anyhow::Result<()> {
        let ws = workspace()?;
        let dir = &ws.device_dir;
        write(dir.join("file"), "data")?;
        write(ws.output.join("other"), "other")?;
        let delegate = ProgressDelegate::new(|_| {}, dir, None)?;
        let outside = [
            ws.output.join("new"),
            ws.output.join("other"),
            ws.output.clone(),
            ws.finder.join("Info.plist"),
            ws.finder.clone(),
            // An ancestor of Finder's directory, as when the output directory
            // is ~/Library/Application Support
            ws.mobile_sync(),
        ];

        for path in &outside {
            let shown = path.display();
            assert!(
                delegate.create_dir_all(&path.join("x")).await.is_err(),
                "mkdir {shown}"
            );
            assert!(
                delegate.create_file_write(path).await.is_err(),
                "create {shown}"
            );
            assert!(delegate.remove(path).await.is_err(), "remove {shown}");
            assert!(
                delegate.rename(&dir.join("file"), path).await.is_err(),
                "rename to {shown}"
            );
            assert!(
                delegate.rename(path, &dir.join("moved")).await.is_err(),
                "rename from {shown}"
            );
            assert!(
                delegate.copy(&dir.join("file"), path).await.is_err(),
                "copy to {shown}"
            );
        }
        // The device directory itself cannot be removed or moved away either.
        assert!(delegate.remove(dir).await.is_err());
        assert!(
            delegate
                .rename(dir, &ws.output.join("moved"))
                .await
                .is_err()
        );

        assert_eq!(read_to_string(dir.join("file"))?, "data");
        assert_eq!(read_to_string(ws.output.join("other"))?, "other");
        assert!(!ws.output.join("new").exists());
        assert_eq!(read_to_string(ws.finder.join("Info.plist"))?, "Finder's");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_delegate_refuses_links_out_of_device_directory() -> anyhow::Result<()> {
        let ws = workspace()?;
        let dir = &ws.device_dir;
        write(dir.join("file"), "data")?;
        symlink(&ws.finder, dir.join("Snapshot"))?;
        symlink(ws.finder.join("Info.plist"), dir.join("Manifest.plist"))?;
        create_dir_all(dir.join("src/Snapshot"))?;
        write(dir.join("src/Snapshot/x"), "x")?;
        create_dir_all(dir.join("dst"))?;
        symlink(&ws.finder, dir.join("dst/Snapshot"))?;
        let delegate = ProgressDelegate::new(|_| {}, dir, None)?;

        assert!(
            delegate
                .create_file_write(&dir.join("Snapshot/new"))
                .await
                .is_err()
        );
        assert!(
            delegate
                .create_file_write(&dir.join("Manifest.plist"))
                .await
                .is_err()
        );
        assert!(
            delegate
                .create_dir_all(&dir.join("Snapshot/aa"))
                .await
                .is_err()
        );
        assert!(
            delegate
                .remove(&dir.join("Snapshot/Info.plist"))
                .await
                .is_err()
        );
        assert!(
            delegate
                .rename(&dir.join("file"), &dir.join("Snapshot/file"))
                .await
                .is_err()
        );
        assert!(
            delegate
                .copy(&dir.join("file"), &dir.join("Snapshot/file"))
                .await
                .is_err()
        );
        // A link inside an existing copy destination is caught too.
        assert!(
            delegate
                .copy(&dir.join("src"), &dir.join("dst"))
                .await
                .is_err()
        );

        assert_eq!(read_dir(&ws.finder)?.count(), 1);
        assert_eq!(read_to_string(ws.finder.join("Info.plist"))?, "Finder's");
        Ok(())
    }

    #[tokio::test]
    async fn test_delegate_works_inside_device_directory() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("idig-backups/00008140-001234567890801E");
        // The backup creates the device's directory before the device starts.
        create_dir_all(&dir)?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

        // The device's directory itself may only be created.
        delegate.create_dir_all(&dir).await?;
        delegate.create_dir_all(&dir.join("Snapshot/aa")).await?;
        let mut file = delegate
            .create_file_write(&dir.join("Snapshot/aa/file"))
            .await?;
        file.write_all(b"data")?;
        drop(file);
        delegate
            .rename(&dir.join("Snapshot/aa"), &dir.join("aa"))
            .await?;
        delegate.copy(&dir.join("aa"), &dir.join("bb")).await?;
        delegate.remove(&dir.join("aa")).await?;

        assert_eq!(read_to_string(dir.join("bb/file"))?, "data");
        assert!(!dir.join("aa").exists());
        assert!(!dir.join("Snapshot/aa").exists());
        Ok(())
    }

    /// A device's backup directory next to a stand-in for Finder's backups
    fn finalize_fixture() -> anyhow::Result<(assert_fs::TempDir, PathBuf, PathBuf)> {
        let temp = assert_fs::TempDir::new()?;
        let device_dir = temp.path().join("idig-backups/00008140-001234567890801E");
        let finder = temp.path().join("MobileSync/Backup");
        create_dir_all(&device_dir)?;
        create_dir_all(&finder)?;
        write(finder.join("Info.plist"), "Finder's")?;
        Ok((temp, device_dir, finder))
    }

    #[test]
    fn test_finalize_writes_info_plist_for_finished_backup() -> anyhow::Result<()> {
        let (_temp, device_dir, finder) = finalize_fixture()?;
        write_status(&device_dir, "finished")?;
        let date: DateTime<Utc> = "2026-12-13T01:02:03Z".parse()?;

        finalize_backup(&device_dir, &test_device(), date.into(), Some(&finder))?;

        let info: BackupInfo = plist::from_file(device_dir.join("Info.plist"))?;
        assert_eq!(info.device_name, "My iPhone");
        Ok(())
    }

    #[test]
    fn test_finalize_skips_info_plist_for_unfinished_backup() -> anyhow::Result<()> {
        let (_temp, device_dir, finder) = finalize_fixture()?;
        write_status(&device_dir, "uploading")?;

        let result = finalize_backup(
            &device_dir,
            &test_device(),
            SystemTime::UNIX_EPOCH,
            Some(&finder),
        );

        assert!(result.is_err());
        assert!(!device_dir.join("Info.plist").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_finalize_refuses_info_plist_linked_out_of_device_directory() -> anyhow::Result<()> {
        let (temp, device_dir, finder) = finalize_fixture()?;
        write_status(&device_dir, "finished")?;
        let elsewhere = temp.path().join("idig-backups/local-info");
        write(&elsewhere, "mine")?;
        symlink("../local-info", device_dir.join("Info.plist"))?;

        let result = finalize_backup(
            &device_dir,
            &test_device(),
            SystemTime::UNIX_EPOCH,
            Some(&finder),
        );

        assert!(result.is_err());
        assert_eq!(read_to_string(elsewhere)?, "mine");

        // A link that leads nowhere yet is refused too.
        remove_file(device_dir.join("Info.plist"))?;
        symlink("../dangling-info", device_dir.join("Info.plist"))?;
        let dangling = finalize_backup(
            &device_dir,
            &test_device(),
            SystemTime::UNIX_EPOCH,
            Some(&finder),
        );
        assert!(dangling.is_err());
        assert!(
            symlink_metadata(temp.path().join("idig-backups/dangling-info"))
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_finalize_refuses_info_plist_linked_into_protected_directory() -> anyhow::Result<()> {
        let (_temp, device_dir, finder) = finalize_fixture()?;
        write_status(&device_dir, "finished")?;
        symlink(finder.join("Info.plist"), device_dir.join("Info.plist"))?;

        let result = finalize_backup(
            &device_dir,
            &test_device(),
            SystemTime::UNIX_EPOCH,
            Some(&finder),
        );

        assert!(result.is_err());
        assert_eq!(read_to_string(finder.join("Info.plist"))?, "Finder's");
        Ok(())
    }

    #[test]
    fn test_progress_is_throttled() -> anyhow::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let delegate = ProgressDelegate::new(
            move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            },
            &env::temp_dir(),
            None,
        )?;

        for _ in 0..10 {
            delegate.on_progress(BackupProgress::default());
        }

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn test_progress_hides_unknown_percent() -> anyhow::Result<()> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let delegate = ProgressDelegate::new(
            move |update: BackupProgressUpdate| {
                if let Ok(mut updates) = sink.lock() {
                    updates.push(update);
                }
            },
            &env::temp_dir(),
            None,
        )?;

        delegate.on_progress(BackupProgress {
            overall_progress: -1.0,
            session_bytes_done: 42,
            ..BackupProgress::default()
        });

        let updates = seen.lock().map(|u| u.clone()).unwrap_or_default();
        assert_eq!(
            updates,
            vec![BackupProgressUpdate {
                percent: None,
                bytes_transferred: 42,
            }]
        );
        Ok(())
    }
}
