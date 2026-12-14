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
use std::path::{Component, Path, PathBuf, absolute};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::fs;
use tokio::task;

use super::sync_lock::SyncLock;
use crate::application::output_dir::{discard_partial, unused_partial_path};
use crate::application::stored_files::{copy_stored_file, open_backup_file};
use crate::domain::entities::{BackupDevice, BackupProgressUpdate, BackupSummary};
use crate::infrastructure::plist::bounded;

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
    let resolved =
        resolve_path(path).with_context(|| format!("Failed to resolve {}", path.display()))?;
    let unchecked = || {
        format!(
            "Failed to check whether {} is inside Finder's backup directory ({}). If macOS \
             denied access to Finder's directory, grant Full Disk Access to your terminal \
             application.",
            resolved.display(),
            protected_root.display()
        )
    };
    let protected = resolve_following_links(protected_root).with_context(unchecked)?;
    let same_directory = lies_inside_by_identity(&resolved, &protected).with_context(unchecked)?;
    if same_directory || starts_with_ignoring_case(&resolved, &protected) {
        return Err(anyhow::anyhow!(
            "Refusing to write into Finder's backup directory ({}). \
             Choose another output directory so Finder's backups stay untouched.",
            protected.display()
        ));
    }
    Ok(())
}

/// Whether `path` is `prefix` or lies inside it, ignoring case
///
/// The names in a resolved path that do not exist yet keep the case they were
/// given. A case-insensitive volume, as macOS's usually is, creates a name
/// in another case as the same directory, so case is ignored. On a
/// case-sensitive volume, this also matches names that differ from `prefix`
/// only in case, which is safe for a refusal.
fn starts_with_ignoring_case(path: &Path, prefix: &Path) -> bool {
    let folded = |component: Component<'_>| component.as_os_str().to_string_lossy().to_lowercase();
    let mut components = path.components();
    prefix.components().all(|expected| {
        components
            .next()
            .is_some_and(|component| folded(component) == folded(expected))
    })
}

/// Whether the resolved `path` is the resolved `protected` or lies inside it,
/// comparing the directories that exist by identity
///
/// A directory can have more than one name: on macOS, `/Users` is also
/// `/System/Volumes/Data/Users`, and `canonicalize` keeps the name it is
/// given. Where `protected` does not exist yet, `path` would create it if it
/// names the same names, in any case, below the same directory.
fn lies_inside_by_identity(path: &Path, protected: &Path) -> io::Result<bool> {
    let Some((protected_existing, protected_names)) = resolve_existing(protected)? else {
        return Ok(false);
    };
    let protected_existing = identity(&std_fs::metadata(&protected_existing)?);
    if protected_names.is_empty() {
        return lies_inside(path, protected_existing, true);
    }
    let Some((existing, names)) = resolve_existing(path)? else {
        return Ok(false);
    };
    Ok(
        identity(&std_fs::metadata(&existing)?) == protected_existing
            && starts_with_ignoring_case(
                &names.iter().collect::<PathBuf>(),
                &protected_names.iter().collect::<PathBuf>(),
            ),
    )
}

/// Makes `path` absolute and resolves it as macOS will once the directories
/// that do not exist yet are created, so that different spellings of the
/// same directory compare equal
///
/// macOS resolves the part that exists, through links. A name that does not
/// exist yet will be created as a directory, so `..` after it leads back to
/// the directory before it. From there, the rest is resolved again, since it
/// may lead through links again. A link that leads nowhere exists, so `..`
/// after it is kept, and creating the directory fails as macOS fails to
/// resolve it.
///
/// # Errors
/// Returns an error if the part that exists cannot be resolved by name (see
/// [`resolve_existing`])
#[expect(
    clippy::disallowed_methods,
    reason = "`device backup` checks paths and then acts on them until step 3 of #198 moves it onto `Root`"
)]
fn resolve_path(path: &Path) -> io::Result<PathBuf> {
    let mut unresolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    };
    loop {
        let Some((resolved, missing)) = resolve_existing(&unresolved)? else {
            return Ok(unresolved);
        };
        // `missing` starts with a name that does not exist, so the first `..`
        // after a name cancels that name, unless the existing part is no
        // directory. Only the first: after it, the rest may exist.
        let absent = missing.first().is_none_or(|first| {
            std_fs::symlink_metadata(resolved.join(first))
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        });
        let mut rest = Vec::with_capacity(missing.len());
        let mut leading_back = false;
        for component in missing {
            if absent
                && !leading_back
                && component == Component::ParentDir
                && matches!(rest.last(), Some(Component::Normal(_)))
            {
                rest.pop();
                leading_back = true;
            } else {
                rest.push(component);
            }
        }
        let joined = rest
            .iter()
            .fold(resolved, |resolved, component| resolved.join(component));
        if leading_back {
            unresolved = joined;
        } else {
            return Ok(joined);
        }
    }
}

/// Resolves `path`, also following links that lead nowhere yet
///
/// Finder's backup directory may be such a link, as after its backups were
/// moved to a volume that is not mounted. Creating the directory it leads to
/// would make it lead there. Unlike [`resolve_path`], `..` after a name that
/// does not exist is kept, since macOS resolves the link only once that name
/// exists. Creating the output may create that name, as with the output
/// `Staging` for a link to `Staging/../Backups`. Where the link then leads
/// into the device's directory, the area check in [`prepare_backup_dir`]
/// refuses it once the directories are created.
///
/// # Errors
/// Returns an error if `path` cannot be resolved, or if resolving it follows
/// more than [`MAX_LINKS`] links that lead nowhere
#[expect(
    clippy::disallowed_methods,
    reason = "`device backup` checks paths and then acts on them until step 3 of #198 moves it onto `Root`"
)]
fn resolve_following_links(path: &Path) -> io::Result<PathBuf> {
    let mut unresolved = absolute(path)?;
    for _ in 0..=MAX_LINKS {
        let Some((existing, missing)) = resolve_existing(&unresolved)? else {
            return Ok(unresolved);
        };
        // Only the first name that does not exist can be a link: the names
        // after it lie in a directory that does not exist.
        let next = match missing.split_first() {
            Some((Component::Normal(first), rest))
                if std_fs::symlink_metadata(existing.join(first))
                    .is_ok_and(|metadata| metadata.is_symlink()) =>
            {
                let target = std_fs::read_link(existing.join(first))?;
                rest.iter()
                    .fold(existing.join(target), |next, name| next.join(name))
            }
            _ => {
                return Ok(missing
                    .iter()
                    .fold(existing, |resolved, name| resolved.join(name)));
            }
        };
        unresolved = next;
    }
    Err(io::Error::other(format!(
        "Too many levels of symbolic links in {}",
        path.display()
    )))
}

/// Splits `path` into its longest leading part that exists, resolved, and
/// the components after it
///
/// # Errors
/// Returns an error if an entry cannot be read, or if the part that exists
/// cannot be resolved by name. `canonicalize` resolves `..` by removing the
/// name before it, but after a firmlink, such as
/// `/System/Volumes/Data/private`, macOS leads elsewhere: there, to `/`.
fn resolve_existing(path: &Path) -> io::Result<Option<(PathBuf, Vec<Component<'_>>)>> {
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        match std_fs::metadata(existing) {
            Ok(metadata) => {
                let resolved = existing.canonicalize().ok().filter(|resolved| {
                    std_fs::metadata(resolved)
                        .is_ok_and(|found| identity(&found) == identity(&metadata))
                });
                let Some(resolved) = resolved else {
                    return Err(io::Error::other(format!(
                        "{} cannot be resolved by name, because `..` in it does not lead to \
                         the directory before it, as after a firmlink such as \
                         /System/Volumes/Data/private. Spell the path without `..`.",
                        existing.display()
                    )));
                };
                missing.reverse();
                return Ok(Some((resolved, missing)));
            }
            Err(error) if is_absent(&error) => {}
            Err(error) => return Err(error),
        }
        match (existing.parent(), existing.components().next_back()) {
            (Some(parent), Some(last)) => {
                missing.push(last);
                existing = parent;
            }
            _ => return Ok(None),
        }
    }
}

/// Whether `error` says that an entry does not exist: nothing has its name,
/// or a part of the way to it is not a directory, so nothing can
fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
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
        // idevice joins the device's paths to `output_root`. Resolved, it adds
        // no `..` to them, which the area check refuses.
        let output_root = &resolve_path(output_root).with_context(|| {
            format!(
                "Failed to resolve the output directory {}",
                output_root.display()
            )
        })?;
        let backup_dir = device_dir(output_root, &device.udid)?;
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
        prepare_backup_dir(backup_dir, finder_backup_root().as_deref()).await?;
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
                .with_context(|| format!("Refusing to back up into {}", backup_dir.display()))?;
        // The backup future is large; keep it on the heap.
        let response =
            Box::pin(client.backup_from_path(output_root, Some(&device.udid), None, &delegate))
                .await
                .context("Backup failed")?;
        // Best effort: the backup is complete even if the goodbye is lost.
        drop(client.disconnect().await);

        check_response(response.as_ref(), delegate.refusal())
    }
}

/// Returns the device's directory, `<output_root>/<udid>`
///
/// The device reports its UDID itself. Every UDID is hex digits and dashes,
/// so anything else is refused: an empty UDID, `.` or `..` would make the
/// device's directory `output_root` or the directory that holds it, and an
/// absolute one would replace `output_root`.
fn device_dir(output_root: &Path, udid: &str) -> Result<PathBuf> {
    if udid.is_empty()
        || !udid
            .chars()
            .all(|character| character.is_ascii_hexdigit() || character == '-')
    {
        anyhow::bail!(
            "Refusing to back up a device that reports the UDID {udid:?}, which is not made of \
             hex digits and dashes"
        );
    }
    Ok(output_root.join(udid))
}

/// Creates `backup_dir` if needed and sets its permissions to owner-only (`0700`)
///
/// The backup holds the device's data, unencrypted unless the device encrypts
/// its backups. Access control lists are left as they are.
///
/// Before its permissions are changed, `backup_dir` is checked as the device's
/// directory (see [`BackupArea::new`]). The check before anything is created
/// compares the names that do not exist yet ignoring case only, but a volume
/// may treat other names as equal, such as names in another Unicode
/// normalization form. If this check refuses, the directories that were
/// created, which are empty, are removed again.
///
/// # Errors
/// Returns an error if `backup_dir` cannot be created or made owner-only, or
/// if the device may not back up into it
#[expect(
    clippy::disallowed_methods,
    reason = "`device backup` checks paths and then acts on them until step 3 of #198 moves it onto `Root`"
)]
async fn prepare_backup_dir(backup_dir: &Path, protected_root: Option<&Path>) -> Result<()> {
    // The directories that do not exist yet, deepest first. Where another
    // error stops the walk, creating them fails too.
    #[expect(
        clippy::needless_collect,
        reason = "the walk must run before the directories are created, which a lazy iterator would run after"
    )]
    let created: Vec<&Path> = backup_dir
        .ancestors()
        .take_while(|ancestor| {
            std_fs::symlink_metadata(ancestor).is_err_and(|error| is_absent(&error))
        })
        .collect();
    fs::create_dir_all(backup_dir)
        .await
        .with_context(|| format!("Failed to create {}", backup_dir.display()))?;
    if let Err(error) = BackupArea::new(backup_dir, protected_root) {
        let left: Vec<String> = created
            .into_iter()
            .filter_map(|dir| {
                std_fs::remove_dir(dir).err().map(|remove_error| {
                    format!(
                        "; the directory {} that idig created could not be removed: \
                         {remove_error}",
                        dir.display()
                    )
                })
            })
            .collect();
        anyhow::bail!(
            "Refusing to back up into {}: {error}{}",
            backup_dir.display(),
            left.concat()
        );
    }
    #[cfg(unix)]
    #[expect(
        clippy::disallowed_methods,
        reason = "Following a link is intended. The device's directory may be a link, for example to another volume, and what it leads to is what must stay private. The area check above has just checked where it leads. Mode 0700 clears the mode bits of group and others, though an access control list may still grant them access, and may add access for the owner"
    )]
    fs::set_permissions(backup_dir, Permissions::from_mode(0o700))
        .await
        .with_context(|| format!("Failed to restrict access to {}", backup_dir.display()))?;
    Ok(())
}

/// Fails if idig refused a change that the device asked for, or unless the
/// device's final response reports success
///
/// idevice reports a refused change to the device as a failed operation and
/// goes on, and the device may still report success. No response means the
/// device disconnected before reporting the result.
fn check_response(response: Option<&Dictionary>, refusal: Option<&str>) -> Result<()> {
    if let Some(refusal) = refusal {
        anyhow::bail!(
            "The backup is incomplete, because idig refused a change that the device asked \
             for: {refusal}"
        );
    }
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
/// must not get one.
///
/// Info.plist is written to a new file, which is then renamed over the
/// earlier one. Renaming replaces the entry, so nothing is written through a
/// link put at Info.plist after the area check, or into a file that a hard
/// link shares with a snapshot of the backup (#134, #180). As when the
/// earlier file was written into, the new one keeps its nine permission
/// bits, and is synced before it is reported written.
#[expect(
    clippy::disallowed_methods,
    reason = "`device backup` checks paths and then acts on them until step 3 of #198 moves it onto `Root`"
)]
fn finalize_backup(
    backup_dir: &Path,
    device: &BackupDevice,
    date: SystemTime,
    protected_root: Option<&Path>,
) -> Result<()> {
    ensure_snapshot_finished(backup_dir)?;

    let mut info = Vec::new();
    plist::to_writer_xml(&mut info, &build_info_plist(device, date))
        .context("Failed to serialize Info.plist")?;
    let info_path = backup_dir.join("Info.plist");
    // The temporary file is created next to Info.plist, so this checks the
    // way to it too.
    BackupArea::new(backup_dir, protected_root)
        .with_context(|| format!("Refusing to back up into {}", backup_dir.display()))?
        .ensure_changeable(&info_path)?;
    let earlier_mode = match std_fs::symlink_metadata(&info_path) {
        // A directory there makes the rename fail below.
        Ok(earlier) => Some(earlier.permissions().mode() & 0o777),
        Err(error) if is_absent(&error) => None,
        // The area check has just read these attributes, so this fails only
        // if Info.plist changed since. That cannot be tested; it fails rather
        // than give the new file wider permissions.
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to check {}", info_path.display()));
        }
    };
    let partial = unused_partial_path(&info_path)?;

    #[expect(
        clippy::disallowed_methods,
        reason = "`create_new` refuses whatever is at the path, a link included"
    )]
    let mut file = std_fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .with_context(|| format!("Failed to create {}", partial.display()))?;
    // The file is this run's from here on, so it is removed if anything
    // fails. A file already at its name was someone else's, and is kept.
    let written = earlier_mode
        .map_or(Ok(()), |mode| {
            file.set_permissions(Permissions::from_mode(mode))
        })
        .and_then(|()| file.write_all(&info))
        // As `plist::to_file_xml` did. Only a crash would show the
        // difference, so no test catches its removal.
        .and_then(|()| file.sync_all())
        .with_context(|| format!("Failed to write {}", partial.display()));
    drop(file);
    written
        .and_then(|()| {
            std_fs::rename(&partial, &info_path).with_context(|| {
                format!(
                    "Failed to move {} to {}",
                    partial.display(),
                    info_path.display()
                )
            })
        })
        .map_err(|error| discard_partial(&partial, error))
}

/// Fails unless the device marked the backup in `backup_dir` as finished
///
/// The device rewrites `Status.plist` when a backup starts and sets
/// `SnapshotState` to `finished` only after every file is in place, so an
/// interrupted backup leaves another state behind.
fn ensure_snapshot_finished(backup_dir: &Path) -> Result<()> {
    let status_path = backup_dir.join("Status.plist");
    let file = open_backup_file(&status_path)?
        .with_context(|| format!("{} does not exist", status_path.display()))?;
    let status: Value = bounded::from_reader(io::BufReader::new(file))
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
///
/// A file's data is copied to a new file next to its destination, which is
/// then renamed over it. So an existing file there is replaced rather than
/// written into: a hard link to it keeps what it held (#134), and a file
/// copied onto itself keeps its content. As in `extract`, only the data is
/// copied, into a file only you can read and write: flags such as Finder's
/// Locked would keep the new file from being renamed into place (#139).
#[expect(
    clippy::disallowed_methods,
    reason = "`device backup` checks paths and then acts on them until step 3 of #198 moves it onto `Root`"
)]
async fn copy_tree(src: &Path, dst: &Path, area: &BackupArea) -> Result<()> {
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
            // Created next to `to`, so the check above covers the way to it.
            let partial = unused_partial_path(&to)?;
            let copied = {
                let (from, partial) = (from.clone(), partial.clone());
                // A task that fails, by panicking for one, goes through the
                // same clean-up.
                task::spawn_blocking(move || copy_stored_file(&from, &partial))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|copied| copied)
            };
            let moved = match copied {
                Ok(()) => fs::rename(&partial, &to).await.with_context(|| {
                    format!("Failed to move {} to {}", partial.display(), to.display())
                }),
                Err(error) => Err(error),
            };
            // `partial` was unused just above. Short of a race, as in #188, a
            // file there is the one the copy created.
            moved.map_err(|error| discard_partial(&partial, error))?;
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
#[expect(
    clippy::disallowed_methods,
    reason = "`device backup` checks paths and then acts on them until step 3 of #198 moves it onto `Root`"
)]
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

/// How many symbolic links [`visited_entries`] follows before giving up, as
/// macOS does
const MAX_LINKS: u32 = 32;

/// One step that is left in resolving a path
enum Step {
    Root,
    Parent,
    Name(OsString),
}

/// Adds the steps of `path` to `pending`, the next step last
fn push_steps(pending: &mut Vec<Step>, path: &Path) {
    for component in path.components().rev() {
        match component {
            Component::RootDir => pending.push(Step::Root),
            Component::ParentDir => pending.push(Step::Parent),
            Component::Normal(name) => pending.push(Step::Name(name.to_owned())),
            Component::CurDir | Component::Prefix(_) => {}
        }
    }
}

/// Every entry that resolving `path` visits, in order
///
/// Each entry is where it lies, without following it: the steps that lead to
/// it with every link on the way replaced by its target. An entry that is a
/// link is followed by the entries that resolving its target visits. Entries
/// that do not exist are listed by name, so that a link that leads nowhere yet
/// still shows where it leads.
///
/// `..` stays in the entries for macOS to resolve. Across a firmlink, such as
/// `/System/Volumes/Data/private`, it does not lead where removing the last
/// name would.
///
/// # Errors
/// Returns an error if an entry cannot be read, or if resolving `path` follows
/// more than [`MAX_LINKS`] links
#[expect(
    clippy::disallowed_methods,
    reason = "`device backup` checks paths and then acts on them until step 3 of #198 moves it onto `Root`"
)]
fn visited_entries(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut pending = Vec::new();
    push_steps(&mut pending, &absolute(path)?);
    let mut current = PathBuf::from("/");
    let mut entries = Vec::new();
    let mut links_left = MAX_LINKS;
    while let Some(step) = pending.pop() {
        match step {
            Step::Root => current = PathBuf::from("/"),
            Step::Parent => current.push(".."),
            Step::Name(name) => {
                let entry = current.join(name);
                let is_link = match std_fs::symlink_metadata(&entry) {
                    Ok(metadata) => metadata.file_type().is_symlink(),
                    Err(error) if is_absent(&error) => false,
                    Err(error) => return Err(error),
                };
                if is_link {
                    links_left = links_left.checked_sub(1).ok_or_else(|| {
                        io::Error::other(format!(
                            "Too many levels of symbolic links in {}",
                            path.display()
                        ))
                    })?;
                    push_steps(&mut pending, &std_fs::read_link(&entry)?);
                    entries.push(entry);
                } else {
                    entries.push(entry.clone());
                    current = entry;
                }
            }
        }
    }
    Ok(entries)
}

/// The paths of the entries directly inside the directory that `dir` leads
/// to, or none if it does not exist
fn entries_of(dir: &Path) -> io::Result<Vec<PathBuf>> {
    match std_fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect(),
        Err(error) if is_absent(&error) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Whether resolving `path` passes through the directory with the identity
/// `dir`, or ends there if `including_itself`
///
/// Each part of `path` that ends before its last name is a directory that
/// resolving it passes through. Identities are compared rather than names, so
/// names that differ only in case match on a case-insensitive volume.
#[expect(
    clippy::disallowed_methods,
    reason = "`device backup` checks paths and then acts on them until step 3 of #198 moves it onto `Root`"
)]
fn lies_inside(path: &Path, dir: (u64, u64), including_itself: bool) -> io::Result<bool> {
    for ancestor in path.ancestors().skip(usize::from(!including_itself)) {
        match std_fs::symlink_metadata(ancestor) {
            Ok(metadata) if identity(&metadata) == dir => return Ok(true),
            Ok(_) => {}
            Err(error) if is_absent(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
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
/// path that reaches the link's target some other way does not. It must keep
/// leading where it did when the area was created.
///
/// When the area is created, it also checks that nothing the device may
/// change affects where the device's directory, Finder's backup directory or
/// a backup in it leads. Finder keeps each device's backup in an entry of its
/// directory, which may be a link, for example after the backup was moved to
/// another volume. None may lead through an entry inside the device's
/// directory, and the device's directory may not lie inside where Finder's
/// directory or one of its backups leads, nor be it. Every change lies inside
/// the device's directory, so no change can then reach Finder's backups or
/// make the device's directory lead elsewhere. Links deeper inside Finder's
/// backups are not followed: Finder does not create them.
struct BackupArea {
    /// The device's directory, as idevice spells it
    dir: PathBuf,
    /// The entry of the device's directory, which may be a link
    entry: (u64, u64),
    /// Where the device's directory leads
    target: (u64, u64),
    /// The first change refused, which fails the backup
    refusal: OnceLock<String>,
}

impl BackupArea {
    /// # Errors
    /// Returns an error if the device's directory or Finder's backup
    /// directory, `protected_root`, cannot be read or listed, or if the device
    /// could change where either or one of Finder's backups leads
    #[expect(
        clippy::disallowed_methods,
        reason = "`device backup` checks paths and then acts on them until step 3 of #198 moves it onto `Root`"
    )]
    fn new(device_dir: &Path, protected_root: Option<&Path>) -> io::Result<Self> {
        let device_target = identity(&std_fs::metadata(device_dir)?);
        for entry in visited_entries(device_dir)? {
            if lies_inside(&entry, device_target, false)? {
                return Err(io::Error::other(format!(
                    "it leads through {}, which lies inside it, so the backup could change \
                     where it leads",
                    entry.display()
                )));
            }
        }
        if let Some(root) = protected_root {
            let finder_error = |why: String| {
                io::Error::other(format!(
                    "{why}. Choose another output directory so Finder's backups ({}) stay \
                     untouched.",
                    root.display()
                ))
            };
            // Without Full Disk Access, macOS denies access to Finder's
            // backups. Where they lead is then unknown, so the backup stops.
            // So does a link loop, which access would not resolve.
            let unchecked = |error: io::Error| {
                let advice = if error.kind() == io::ErrorKind::PermissionDenied {
                    " Grant Full Disk Access to your terminal application."
                } else {
                    ""
                };
                io::Error::new(
                    error.kind(),
                    format!(
                        "Failed to check Finder's backup directory ({}): {error}.{advice}",
                        root.display()
                    ),
                )
            };
            let device_path = std_fs::canonicalize(device_dir)?;
            // Neither `protected` nor where it leads may lie inside the
            // device's directory, and the device's directory may not lie
            // inside where it leads.
            let ensure_apart = |protected: &Path, name: &str| -> io::Result<()> {
                for entry in visited_entries(protected).map_err(unchecked)? {
                    if lies_inside(&entry, device_target, false).map_err(unchecked)? {
                        return Err(finder_error(format!(
                            "{name} leads through {}, which lies inside it",
                            entry.display()
                        )));
                    }
                }
                match std_fs::metadata(protected).map_err(unchecked) {
                    Ok(target) => {
                        if lies_inside(&device_path, identity(&target), true)? {
                            return Err(finder_error(format!("it lies inside {name}")));
                        }
                    }
                    Err(error) if is_absent(&error) => {}
                    Err(error) => return Err(error),
                }
                Ok(())
            };
            ensure_apart(root, "Finder's backup directory")?;
            // Finder keeps each device's backup in an entry of its directory,
            // which may be a link, for example after the backup was moved to
            // another volume.
            for entry in entries_of(root).map_err(unchecked)? {
                ensure_apart(&entry, &format!("Finder's backup {}", entry.display()))?;
            }
        }
        Ok(Self {
            dir: device_dir.to_path_buf(),
            entry: identity(&std_fs::symlink_metadata(device_dir)?),
            target: device_target,
            refusal: OnceLock::new(),
        })
    }

    /// Fails unless the device may change `path`, which must lie strictly
    /// inside its directory
    fn ensure_changeable(&self, path: &Path) -> io::Result<()> {
        self.record(self.check(path, false))
    }

    /// Like [`Self::ensure_changeable`], but also allows the device's
    /// directory itself, which creating changes nothing in
    fn ensure_creatable_dir(&self, path: &Path) -> io::Result<()> {
        self.record(self.check(path, true))
    }

    /// Keeps the first refusal in `checked`, so that it fails the backup
    /// even if the device goes on and reports success
    fn record(&self, checked: io::Result<()>) -> io::Result<()> {
        if let Err(error) = &checked {
            self.refusal.get_or_init(|| error.to_string());
        }
        checked
    }

    /// The first change refused, if any
    fn refusal(&self) -> Option<&str> {
        self.refusal.get().map(String::as_str)
    }

    /// Walks up from `path` to the device's directory
    #[expect(
        clippy::disallowed_methods,
        reason = "`device backup` checks paths and then acts on them until step 3 of #198 moves it onto `Root`"
    )]
    fn check(&self, path: &Path, allow_device_dir: bool) -> io::Result<()> {
        let refuse =
            |why: String| io::Error::other(format!("Refusing to change {}: {why}", path.display()));
        // Walking up by name is only sound without `..`.
        if path
            .components()
            .any(|component| component == Component::ParentDir)
        {
            return Err(refuse(
                "it contains `..`, which may lead anywhere".to_owned(),
            ));
        }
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
            if identity(&entry) == self.entry {
                if identity(&std_fs::metadata(ancestor)?) != self.target {
                    return Err(refuse(format!(
                        "the device's backup directory ({}) no longer leads where it did \
                         when the backup started",
                        self.dir.display()
                    )));
                }
                if depth == 0 && !allow_device_dir {
                    return Err(refuse("it is the device's backup directory".to_owned()));
                }
                return Ok(());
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
            self.dir.display()
        )))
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
    /// The first change refused, if any, which fails the backup
    fn refusal(&self) -> Option<&str> {
        self.area.refusal()
    }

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
        // During an incremental backup, the phone asks for files of the
        // previous one, such as `Manifest.db`. Finder stores regular files
        // there: a link to another of your files would send that file to the
        // phone, and a pipe would keep the backup waiting (#145).
        Box::pin(async move {
            match open_backup_file(path) {
                Ok(Some(file)) => Ok(Box::new(file) as Box<dyn Read + Send>),
                // The phone reads a missing file as having no previous backup.
                Ok(None) => Err(IdeviceError::NotFound),
                Err(error) => Err(IdeviceError::InternalError(format!("{error:#}"))),
            }
        })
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
                .map_err(|error| IdeviceError::InternalError(format!("{error:#}")))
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
    use crate::application::output_dir::partial_path;
    use crate::domain::value_objects::MetadataId;
    use crate::infrastructure::plist::entities::BackupInfo;
    use chrono::{DateTime, Utc};
    use pretty_assertions::assert_eq;
    use std::fs::{
        create_dir_all, hard_link, metadata, read_dir, read_to_string, remove_file,
        set_permissions, symlink_metadata, write,
    };
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::process;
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

    /// The device reports its UDID itself, so only a UDID that is one name
    /// may name its directory
    #[test]
    fn test_device_dir_refuses_udids_that_are_not_one_name() -> anyhow::Result<()> {
        let root = Path::new("/out");

        assert_eq!(
            device_dir(root, "00008140-001234567890801E")?,
            root.join("00008140-001234567890801E")
        );
        assert_eq!(
            device_dir(root, "0123456789abcdef0123456789ABCDEF01234567")?,
            root.join("0123456789abcdef0123456789ABCDEF01234567")
        );
        for udid in [
            "",
            ".",
            "..",
            "/",
            "/tmp/x",
            "a/b",
            "../00008140",
            "-x",
            "0000\n",
        ] {
            assert!(device_dir(root, udid).is_err(), "{udid:?} was accepted");
        }
        Ok(())
    }

    /// A name that does not exist yet is no link, so `..` after it leads to
    /// the directory that will hold it, as it does once the backup creates it
    #[test]
    fn test_resolve_path_resolves_parent_directories_after_missing_names() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let root = temp.path().canonicalize()?;
        let protected = temp.path().join("MobileSync/Backup");
        create_dir_all(&protected)?;

        let missing = temp.path().join("missing/../x");
        let nested = temp.path().join("a/b/../../x/y");
        let into_protected = temp.path().join("MobileSync/missing/../Backup");

        assert_eq!(resolve_path(&missing)?, root.join("x"));
        assert_eq!(resolve_path(&nested)?, root.join("x/y"));
        assert!(ensure_outside(&into_protected, &protected).is_err());
        Ok(())
    }

    /// Once `..` leads back to a directory that exists, the rest of the path
    /// is resolved as macOS resolves it, through links
    #[cfg(unix)]
    #[test]
    fn test_resolve_path_follows_links_after_leading_back() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let root = temp.path().canonicalize()?;
        create_dir_all(temp.path().join("storage/current"))?;
        symlink("storage/current", temp.path().join("current"))?;

        let path = temp.path().join("missing/../current/../backups");
        let deeper = temp.path().join("a/b/../../current/../backups");

        assert_eq!(resolve_path(&path)?, root.join("storage/backups"));
        assert_eq!(resolve_path(&deeper)?, root.join("storage/backups"));
        Ok(())
    }

    /// A directory can have more than one name: through the firmlink
    /// `/System/Volumes/Data/private`, the temporary directory has another.
    /// Finder's directory under another name is refused before anything is
    /// created, whether it exists or not.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_ensure_outside_refuses_finder_directory_under_another_name() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let root = temp.path().canonicalize()?;
        let data = Path::new("/System/Volumes/Data").join(root.strip_prefix("/")?);
        create_dir_all(root.join("MobileSync/Backup"))?;
        create_dir_all(root.join("Other"))?;
        let protected = root.join("MobileSync/Backup");
        let absent = root.join("Other/Backup");

        assert!(metadata(&data)?.is_dir());
        assert!(ensure_outside(&data.join("MobileSync/Backup"), &protected).is_err());
        assert!(ensure_outside(&data.join("MobileSync/Backup/new"), &protected).is_err());
        assert!(ensure_outside(&data.join("Other/backup/new"), &absent).is_err());
        assert!(ensure_outside(&data.join("MobileSync"), &protected).is_ok());
        assert!(ensure_outside(&data.join("Other/Backups"), &absent).is_ok());
        Ok(())
    }

    /// Where Finder's directory cannot be checked, as without Full Disk
    /// Access, the backup stops before anything is created
    #[cfg(unix)]
    #[test]
    fn test_ensure_outside_refuses_when_finder_directory_cannot_be_checked() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let mobile_sync = temp.path().join("MobileSync");
        create_dir_all(mobile_sync.join("Backup"))?;
        set_permissions(&mobile_sync, Permissions::from_mode(0o000))?;

        let result = ensure_outside(
            &temp.path().join("idig-backups"),
            &mobile_sync.join("Backup"),
        );
        let below = resolve_path(&mobile_sync.join("Backup/new"));
        set_permissions(&mobile_sync, Permissions::from_mode(0o700))?;

        assert!(result.is_err_and(|error| format!("{error:#}").contains("Full Disk Access")));
        // Not taken for names that do not exist
        assert!(below.is_err());
        Ok(())
    }

    /// macOS resolves `..` after the firmlink `/System/Volumes/Data/private`
    /// to `/`, but `canonicalize` to `/System/Volumes/Data`. Such a path is
    /// refused rather than resolved to another directory.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_resolve_path_refuses_parent_directories_after_firmlinks() {
        let firmlink = Path::new("/System/Volumes/Data/private/..");
        // `canonicalize` fails on this one, since /System/Volumes/Data/tmp
        // does not exist, though /tmp does.
        let through_link = firmlink.join("tmp/idig-new");
        let at_root = firmlink.join("idig-new");

        for path in [&through_link, &at_root] {
            assert!(
                resolve_path(path).is_err_and(|error| error.to_string().contains("without `..`")),
                "{}",
                path.display()
            );
        }
        assert!(ensure_outside(&through_link, Path::new("/nonexistent/Backup")).is_err());
    }

    /// Finder's directory may be a link to a directory that does not exist,
    /// as after its backups were moved to a volume that is not mounted.
    /// Creating that directory as the output would make the link lead to it,
    /// so it is refused before anything is created.
    #[cfg(unix)]
    #[test]
    fn test_ensure_outside_follows_finder_links_that_lead_nowhere() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let mobile_sync = temp.path().join("MobileSync");
        create_dir_all(&mobile_sync)?;
        let protected = mobile_sync.join("Backup");
        symlink(temp.path().join("External/Backup"), &protected)?;
        symlink("../Elsewhere/Backup", mobile_sync.join("Relative"))?;
        let chained = mobile_sync.join("Chained");
        symlink("Relative", &chained)?;

        let external = temp.path().join("External");
        assert!(ensure_outside(&external.join("Backup"), &protected).is_err());
        assert!(
            ensure_outside(
                &external.join("Backup/00008140-001234567890801E"),
                &protected
            )
            .is_err()
        );
        assert!(ensure_outside(&temp.path().join("Elsewhere/Backup"), &chained).is_err());
        assert!(ensure_outside(&external, &protected).is_ok());
        assert!(ensure_outside(&external.join("Backups"), &protected).is_ok());
        Ok(())
    }

    /// In a link's target, `..` after a name that does not exist is kept, as
    /// macOS resolves the link only once that name exists. Until then, the
    /// link leads nowhere, so a backup into the directory that it would lead
    /// to goes ahead.
    #[cfg(unix)]
    #[test]
    fn test_ensure_outside_keeps_parent_directories_in_finder_links() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let mobile_sync = temp.path().join("MobileSync");
        create_dir_all(&mobile_sync)?;
        create_dir_all(temp.path().join("external/Backups"))?;
        let protected = mobile_sync.join("Backup");
        symlink("../external/Old Mount/../Backups", &protected)?;

        ensure_outside(&temp.path().join("external/Backups"), &protected)?;
        Ok(())
    }

    /// macOS follows up to 32 links, so a chain of 32 that leads nowhere is
    /// resolved, and one of 33 is refused. `link{n}` leads to `link{n + 1}`,
    /// and `link33` to `missing`. The chain starts from the resolved temporary
    /// directory, since macOS also counts a link on the way to it, such as
    /// `/var`.
    #[cfg(unix)]
    #[test]
    fn test_resolve_following_links_follows_up_to_32_links() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let root = temp.path().canonicalize()?;
        for index in 0..33 {
            symlink(
                format!("link{}", index + 1),
                temp.path().join(format!("link{index}")),
            )?;
        }
        symlink("missing", temp.path().join("link33"))?;

        assert_eq!(
            resolve_following_links(&root.join("link2"))?,
            root.join("missing")
        );
        assert!(resolve_following_links(&root.join("link1")).is_err());
        Ok(())
    }

    /// Where a part of the way to Finder's directory is a file, as after a
    /// migration, Finder's directory cannot exist, which does not stop a
    /// backup elsewhere
    #[test]
    fn test_finder_directory_below_a_file_does_not_exist() -> anyhow::Result<()> {
        let ws = workspace()?;
        let file = ws.mobile_sync().join("Moved");
        write(&file, "")?;
        let protected = file.join("Backup");

        ensure_outside(&ws.output, &protected)?;
        ensure_outside(&ws.device_dir, &protected)?;
        ensure_outside(&file.join("x"), &ws.finder)?;
        BackupArea::new(&ws.device_dir, Some(&protected))?;
        Ok(())
    }

    /// A link that leads nowhere exists, so `..` after it does not cancel it:
    /// macOS fails to resolve the path rather than leading elsewhere
    #[cfg(unix)]
    #[test]
    fn test_resolve_path_keeps_parent_directories_after_dangling_links() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let root = temp.path().canonicalize()?;
        symlink("storage/current", temp.path().join("current"))?;

        let path = temp.path().join("current/../backups");

        assert_eq!(resolve_path(&path)?, root.join("current/../backups"));
        Ok(())
    }

    /// Where Finder's directory does not exist yet, a name that differs from
    /// it only in case is refused, since a case-insensitive volume would
    /// create it as Finder's directory
    #[test]
    fn test_ensure_outside_refuses_finder_directory_in_another_case() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        create_dir_all(temp.path().join("MobileSync"))?;
        let protected = temp.path().join("MobileSync/Backup");

        assert!(ensure_outside(&temp.path().join("MobileSync/backup"), &protected).is_err());
        assert!(ensure_outside(&temp.path().join("MobileSync/BACKUP/x"), &protected).is_err());
        assert!(ensure_outside(&temp.path().join("mobilesync/backup"), &protected).is_err());
        assert!(ensure_outside(&temp.path().join("MobileSync/Backups"), &protected).is_ok());
        assert!(ensure_outside(&temp.path().join("MobileSync"), &protected).is_ok());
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

        assert!(check_response(Some(&response), None).is_ok());
    }

    #[test]
    fn test_check_response_requires_a_result() {
        assert!(check_response(None, None).is_err());
        assert!(check_response(Some(&Dictionary::new()), None).is_err());
    }

    #[test]
    fn test_check_response_error() {
        let mut response = Dictionary::new();
        response.insert("ErrorCode".to_owned(), 105.into());
        response.insert(
            "ErrorDescription".to_owned(),
            "Insufficient free disk space".into(),
        );

        let result = check_response(Some(&response), None);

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

    /// Where the check before anything is created misses Finder's directory,
    /// the area check refuses it once it is created, and the directories
    /// that idig created, which are empty, are removed again
    #[cfg(unix)]
    #[tokio::test]
    async fn test_prepare_backup_dir_removes_what_it_created_when_refused() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        create_dir_all(temp.path().join("MobileSync"))?;
        let finder = temp.path().join("MobileSync/Backup");
        symlink(temp.path().join("Moved/Backup"), &finder)?;
        let device_dir = temp.path().join("Moved/Backup/00008140-001234567890801E");

        let result = prepare_backup_dir(&device_dir, Some(&finder)).await;

        assert!(result.is_err());
        assert!(!temp.path().join("Moved").try_exists()?);
        Ok(())
    }

    /// Finder's backup of the device may have been moved to the output
    /// directory and linked back. It is refused before its permissions are
    /// changed, and what was created for it is removed.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_prepare_backup_dir_refuses_a_finder_backup_moved_there() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let finder = temp.path().join("MobileSync/Backup");
        create_dir_all(&finder)?;
        let moved = temp.path().join("External/00008140-001234567890801E");
        create_dir_all(&moved)?;
        set_permissions(&moved, Permissions::from_mode(0o755))?;
        symlink(&moved, finder.join("00008140-001234567890801E"))?;
        let not_yet = temp.path().join("Unmounted/00008140-00ABCDEF01234567");
        symlink(&not_yet, finder.join("00008140-00ABCDEF01234567"))?;

        let existing = prepare_backup_dir(&moved, Some(&finder)).await;
        let created = prepare_backup_dir(&not_yet, Some(&finder)).await;

        assert!(existing.is_err());
        assert_eq!(metadata(&moved)?.permissions().mode() & 0o777, 0o755);
        assert!(created.is_err());
        assert!(!temp.path().join("Unmounted").try_exists()?);
        Ok(())
    }

    /// APFS treats names in another Unicode normalization form as equal,
    /// which the check before anything is created does not
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_prepare_backup_dir_refuses_finder_directory_in_another_normalization()
    -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        create_dir_all(temp.path().join("MobileSync"))?;
        let finder = temp.path().join("MobileSync/Backup");
        symlink(temp.path().join("\u{e9}t\u{e9}/Backup"), &finder)?;
        let device_dir = temp
            .path()
            .join("e\u{301}te\u{301}/Backup/00008140-001234567890801E");

        let result = prepare_backup_dir(&device_dir, Some(&finder)).await;

        assert!(result.is_err());
        assert!(!temp.path().join("\u{e9}t\u{e9}").try_exists()?);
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

        prepare_backup_dir(&created, None).await?;
        prepare_backup_dir(&existing, None).await?;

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

    /// A link at `Status.plist` is refused, not followed (#145)
    #[test]
    fn test_ensure_snapshot_finished_refuses_links() -> anyhow::Result<()> {
        use std::fs::rename;
        let temp = assert_fs::TempDir::new()?;
        write_status(temp.path(), "finished")?;
        let elsewhere = temp.path().join("elsewhere.plist");
        rename(temp.path().join("Status.plist"), &elsewhere)?;
        symlink(&elsewhere, temp.path().join("Status.plist"))?;

        let message = ensure_snapshot_finished(temp.path())
            .err()
            .map_or_default(|error| format!("{error:#}"));
        assert!(message.contains("is a symbolic link"), "{message}");
        Ok(())
    }

    /// A property list that expands far beyond its size is refused (#170)
    #[test]
    fn test_ensure_snapshot_finished_refuses_a_list_that_expands() -> anyhow::Result<()> {
        use crate::infrastructure::plist::bounded::tests::{expanding, refuses_expansion};
        let temp = assert_fs::TempDir::new()?;
        write(temp.path().join("Status.plist"), expanding(20)?)?;

        let error = ensure_snapshot_finished(temp.path()).err();

        assert!(error.as_ref().is_some_and(refuses_expansion), "{error:?}");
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

    /// A copy onto an existing file replaces it rather than writing into it,
    /// so a hard link to it keeps what it held (#134)
    #[tokio::test]
    async fn test_delegate_copy_replaces_hard_linked_files() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("00008140-001234567890801E");
        create_dir_all(dir.join("src"))?;
        write(dir.join("src/file"), "new")?;
        create_dir_all(dir.join("dst"))?;
        write(dir.join("dst/file"), "earlier")?;
        write(dir.join("single"), "earlier")?;
        // As in a snapshot of the backup made with `cp -al`
        let snapshot = temp.path().join("snapshot");
        create_dir_all(&snapshot)?;
        hard_link(dir.join("dst/file"), snapshot.join("file"))?;
        hard_link(dir.join("single"), snapshot.join("single"))?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

        delegate.copy(&dir.join("src"), &dir.join("dst")).await?;
        delegate
            .copy(&dir.join("src/file"), &dir.join("single"))
            .await?;

        assert_eq!(read_to_string(dir.join("dst/file"))?, "new");
        assert_eq!(read_to_string(dir.join("single"))?, "new");
        assert_eq!(read_to_string(snapshot.join("file"))?, "earlier");
        assert_eq!(read_to_string(snapshot.join("single"))?, "earlier");
        Ok(())
    }

    /// A file copied onto itself keeps its content, and a failed copy leaves
    /// no temporary file behind
    #[tokio::test]
    async fn test_delegate_copy_leaves_no_temporary_file() -> anyhow::Result<()> {
        let names = |dir: &Path| -> anyhow::Result<Vec<String>> {
            let mut names = read_dir(dir)?
                .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                .collect::<anyhow::Result<Vec<_>>>()?;
            names.sort();
            Ok(names)
        };
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("00008140-001234567890801E");
        create_dir_all(dir.join("taken/inside"))?;
        write(dir.join("file"), "data")?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

        delegate.copy(&dir.join("file"), &dir.join("file")).await?;

        assert_eq!(read_to_string(dir.join("file"))?, "data");
        assert_eq!(names(&dir)?, ["file", "taken"]);

        // A directory cannot be replaced by a file, so the copy fails.
        let result = delegate.copy(&dir.join("file"), &dir.join("taken")).await;

        assert!(result.is_err());
        assert_eq!(names(&dir)?, ["file", "taken"]);
        assert_eq!(names(&dir.join("taken"))?, ["inside"]);
        Ok(())
    }

    /// A source's flags are not copied: a locked file would keep its copy
    /// from being renamed into place or removed (#139)
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn test_delegate_copy_leaves_flags_behind() -> anyhow::Result<()> {
        use std::os::macos::fs::MetadataExt as _;
        use std::process::Command;
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("00008140-001234567890801E");
        create_dir_all(&dir)?;
        write(dir.join("earlier"), "earlier")?;
        let mut results = Vec::new();
        for flag in ["uchg", "uappnd"] {
            let source = dir.join(flag);
            write(&source, "data")?;
            let flagged = Command::new("chflags").arg(flag).arg(&source).status()?;
            assert!(flagged.success());
            let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

            let new = delegate
                .copy(&source, &dir.join(format!("{flag}-new")))
                .await;
            let onto = delegate.copy(&source, &dir.join("earlier")).await;
            results.push((flag, new, onto));
        }
        let names = read_dir(&dir)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let flags = [dir.join("uchg-new"), dir.join("earlier")]
            .iter()
            .map(|path| Ok(symlink_metadata(path)?.st_flags()))
            .collect::<anyhow::Result<Vec<_>>>();
        let cleared = Command::new("chflags")
            .args(["-R", "0"])
            .arg(&dir)
            .status()?;

        assert!(cleared.success());
        for (flag, new, onto) in results {
            new.map_err(|error| anyhow::anyhow!("{flag}: {error}"))?;
            onto.map_err(|error| anyhow::anyhow!("{flag}: {error}"))?;
        }
        assert_eq!(flags?, [0, 0]);
        assert_eq!(read_to_string(dir.join("earlier"))?, "data");
        assert!(
            names.iter().all(|name| !name.starts_with(".idig-partial")),
            "{names:?}"
        );
        Ok(())
    }

    /// A copy that fails keeps the file it would have replaced
    #[tokio::test]
    async fn test_delegate_copy_keeps_destination_when_it_fails() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let dir = temp.path().join("00008140-001234567890801E");
        create_dir_all(&dir)?;
        write(dir.join("unreadable"), "data")?;
        set_permissions(dir.join("unreadable"), Permissions::from_mode(0o000))?;
        write(dir.join("earlier"), "earlier")?;
        let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;

        let result = delegate
            .copy(&dir.join("unreadable"), &dir.join("earlier"))
            .await;
        set_permissions(dir.join("unreadable"), Permissions::from_mode(0o600))?;

        assert!(result.is_err());
        assert_eq!(read_to_string(dir.join("earlier"))?, "earlier");
        assert_eq!(read_dir(&dir)?.count(), 2);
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

    /// During an incremental backup, the phone asks for files of the
    /// previous one, such as `Manifest.db`. A link there to another of your
    /// files is refused rather than sent to the phone, and a pipe does not
    /// keep the backup waiting. A missing file is still reported as missing,
    /// which the phone reads as having no previous backup.
    #[cfg(unix)]
    #[test]
    fn test_delegate_sends_the_phone_only_what_finder_stores() -> anyhow::Result<()> {
        use crate::application::stored_files::tests::without_blocking;
        use std::process::Command;
        use tokio::runtime::Builder;
        let backup = assert_fs::TempDir::new()?;
        let elsewhere = assert_fs::TempDir::new()?;
        let private = elsewhere.path().join("private");
        write(&private, "private")?;
        write(backup.path().join("Status.plist"), "status")?;
        symlink(&private, backup.path().join("Manifest.db"))?;
        let pipe = backup.path().join("Info.plist");
        assert!(Command::new("mkfifo").arg(&pipe).status()?.success());
        let dir = backup.path().to_owned();

        let (stored, linked, piped, missing) = without_blocking(move || -> anyhow::Result<_> {
            let runtime = Builder::new_current_thread().build()?;
            let delegate = ProgressDelegate::new(|_| {}, &dir, None)?;
            let read = |name: &str| runtime.block_on(delegate.open_file_read(&dir.join(name)));
            let mut stored = String::new();
            read("Status.plist")?.read_to_string(&mut stored)?;
            Ok((
                stored,
                read("Manifest.db").err(),
                read("Info.plist").err(),
                read("Manifest.plist").err(),
            ))
        })??;

        assert_eq!(stored, "status");
        assert!(
            matches!(&linked, Some(IdeviceError::InternalError(message)) if message.contains("is a symbolic link")),
            "{linked:?}"
        );
        assert!(
            matches!(&piped, Some(IdeviceError::InternalError(message)) if message.contains("is not a regular file")),
            "{piped:?}"
        );
        assert!(
            matches!(missing, Some(IdeviceError::NotFound)),
            "{missing:?}"
        );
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

    /// The device's directory may not lead through a link inside itself:
    /// moving a directory in it could then make it lead elsewhere
    #[cfg(unix)]
    #[test]
    fn test_area_refuses_device_directory_that_leads_through_itself() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let output = temp.path().join("idig-backups");
        let primary = output.join("primary");
        create_dir_all(primary.join("slot"))?;
        // The device's directory leads to `primary` through `slot/current`.
        symlink(&primary, primary.join("slot/current"))?;
        let dir = output.join("00008140-001234567890801E");
        symlink(primary.join("slot/current"), &dir)?;

        let area = BackupArea::new(&dir, None);

        assert!(area.is_err());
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

    /// A path with `..` may lead anywhere below where it is spelled, so it is
    /// refused
    #[tokio::test]
    async fn test_delegate_refuses_paths_with_parent_directories() -> anyhow::Result<()> {
        let ws = workspace()?;
        let dir = &ws.device_dir;
        write(dir.join("file"), "data")?;
        let delegate = ProgressDelegate::new(|_| {}, dir, None)?;

        let created = delegate.create_dir_all(&dir.join("../new")).await;
        let moved = delegate
            .rename(&dir.join("file"), &dir.join("../moved"))
            .await;

        assert!(created.is_err());
        assert!(moved.is_err());
        assert!(!ws.output.join("new").exists());
        assert_eq!(read_to_string(dir.join("file"))?, "data");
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

    /// Finder's backup directory may lead into the device's directory in
    /// many ways. Each is refused before the backup starts.
    #[cfg(unix)]
    #[test]
    fn test_area_refuses_finder_directory_that_leads_into_device_directory() -> anyhow::Result<()> {
        type Setup = fn(&Path, &Path, &Path) -> io::Result<PathBuf>;
        let cases: [(&str, Setup); 7] = [
            ("a link to it", |_, dir, mobile_sync| {
                symlink(dir, mobile_sync.join("Backup"))?;
                Ok(mobile_sync.join("Backup"))
            }),
            ("a link to a directory in it", |_, dir, mobile_sync| {
                create_dir_all(dir.join("archive"))?;
                symlink(
                    "../idig-backups/00008140-001234567890801E/archive",
                    mobile_sync.join("Backup"),
                )?;
                Ok(mobile_sync.join("Backup"))
            }),
            ("a link deep into it", |_, dir, mobile_sync| {
                create_dir_all(dir.join("archive/finder"))?;
                symlink(dir.join("archive/finder"), mobile_sync.join("Backup"))?;
                Ok(mobile_sync.join("Backup"))
            }),
            ("a link that leads nowhere yet", |_, _, mobile_sync| {
                symlink(
                    "../idig-backups/00008140-001234567890801E/archive",
                    mobile_sync.join("Backup"),
                )?;
                Ok(mobile_sync.join("Backup"))
            }),
            ("a link in it", |external, dir, _| {
                create_dir_all(dir.join("MobileSync"))?;
                symlink(external, dir.join("MobileSync/Backup"))?;
                Ok(dir.join("MobileSync/Backup"))
            }),
            ("a link in it on the way", |external, dir, _| {
                create_dir_all(dir.join("Support"))?;
                symlink(external, dir.join("Support/MobileSync"))?;
                Ok(dir.join("Support/MobileSync/Backup"))
            }),
            (
                "a link in it that another link leads to",
                |external, dir, mobile_sync| {
                    create_dir_all(dir.join("links"))?;
                    symlink(external, dir.join("links/current"))?;
                    symlink(dir.join("links/current"), mobile_sync.join("Backup"))?;
                    Ok(mobile_sync.join("Backup"))
                },
            ),
        ];
        for (case, setup) in cases {
            let temp = assert_fs::TempDir::new()?;
            let external = temp.path().join("external");
            create_dir_all(external.join("Backup"))?;
            let dir = temp.path().join("idig-backups/00008140-001234567890801E");
            create_dir_all(&dir)?;
            let mobile_sync = temp.path().join("MobileSync");
            create_dir_all(&mobile_sync)?;
            let finder = setup(&external, &dir, &mobile_sync)?;

            let area = BackupArea::new(&dir, Some(&finder));

            assert!(area.is_err(), "{case}");
        }
        Ok(())
    }

    /// Finder keeps each device's backup in an entry of its directory, which
    /// may be a link, for example after the backup was moved to another
    /// volume. One that leads to the device's directory, into it, or to a
    /// directory that holds it is refused, whatever its name.
    #[cfg(unix)]
    #[test]
    fn test_area_refuses_a_finder_backup_that_leads_into_device_directory() -> anyhow::Result<()> {
        type Setup = fn(&Workspace) -> io::Result<()>;
        let cases: [(&str, Setup); 4] = [
            ("a link to it", |ws| {
                symlink(&ws.device_dir, ws.finder.join("00008140-001234567890801E"))
            }),
            ("a link to a directory in it", |ws| {
                create_dir_all(ws.device_dir.join("archive"))?;
                symlink(ws.device_dir.join("archive"), ws.finder.join("other"))
            }),
            ("a link into it that leads nowhere yet", |ws| {
                symlink(ws.device_dir.join("archive"), ws.finder.join("other"))
            }),
            ("a link to the directory that holds it", |ws| {
                symlink(&ws.output, ws.finder.join("other"))
            }),
        ];
        for (case, setup) in cases {
            let ws = workspace()?;
            setup(&ws)?;

            let area = BackupArea::new(&ws.device_dir, Some(&ws.finder));

            assert!(area.is_err(), "{case}");
        }
        Ok(())
    }

    /// Finder's backups may lead elsewhere, even next to the device's
    /// directory, or nowhere
    #[cfg(unix)]
    #[test]
    fn test_area_allows_finder_backups_elsewhere() -> anyhow::Result<()> {
        let ws = workspace()?;
        create_dir_all(ws.finder.join("00008140-001234567890801E"))?;
        create_dir_all(ws.output.join("00008140-00ABCDEF01234567"))?;
        symlink(
            ws.output.join("00008140-00ABCDEF01234567"),
            ws.finder.join("00008140-00ABCDEF01234567"),
        )?;
        symlink(ws.output.join("unmounted"), ws.finder.join("unmounted"))?;

        BackupArea::new(&ws.device_dir, Some(&ws.finder))?;
        Ok(())
    }

    /// Where Finder's backups lead is unknown if its directory cannot be
    /// listed, so the backup does not start
    #[cfg(unix)]
    #[test]
    fn test_area_refuses_finder_directory_it_cannot_list() -> anyhow::Result<()> {
        let ws = workspace()?;
        set_permissions(&ws.finder, Permissions::from_mode(0o100))?;

        let area = BackupArea::new(&ws.device_dir, Some(&ws.finder));
        set_permissions(&ws.finder, Permissions::from_mode(0o700))?;

        assert!(area.is_err_and(|error| error.to_string().contains("Full Disk Access")));
        Ok(())
    }

    /// Finder's directory may lead through links, as long as none lies in the
    /// device's directory
    #[cfg(unix)]
    #[test]
    fn test_area_allows_finder_directory_elsewhere() -> anyhow::Result<()> {
        let ws = workspace()?;
        let linked = ws.mobile_sync().join("Linked");
        symlink(&ws.finder, &linked)?;

        BackupArea::new(&ws.device_dir, Some(&ws.finder))?;
        BackupArea::new(&ws.device_dir, Some(&linked))?;
        BackupArea::new(&ws.device_dir, Some(&ws.mobile_sync().join("Missing")))?;
        // Finder has never backed up a device on this Mac.
        BackupArea::new(&ws.device_dir, Some(&ws.mobile_sync().join("None/Backup")))?;
        Ok(())
    }

    /// The path helpers report an entry they cannot read rather than skip it
    #[cfg(unix)]
    #[test]
    fn test_path_helpers_report_entries_they_cannot_read() -> anyhow::Result<()> {
        let temp = assert_fs::TempDir::new()?;
        let locked = temp.path().join("locked");
        create_dir_all(locked.join("inner"))?;
        let outer = identity(&metadata(temp.path())?);
        set_permissions(&locked, Permissions::from_mode(0o000))?;

        let visited = visited_entries(&locked.join("inner"));
        let inside = lies_inside(&locked.join("inner/file"), outer, false);
        set_permissions(&locked, Permissions::from_mode(0o700))?;

        assert!(visited.is_err());
        assert!(inside.is_err());
        Ok(())
    }

    /// `..` is resolved as macOS does. Across a firmlink, such as `private` in
    /// `/System/Volumes/Data`, it leads elsewhere than the path suggests.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_area_resolves_parent_directories_as_macos_does() -> anyhow::Result<()> {
        let ws = workspace()?;
        create_dir_all(ws.device_dir.join("archive"))?;
        let archive = ws.device_dir.join("archive");
        // `/System/Volumes/Data/private/..` is `/`, so this leads to the
        // archive, through `/var` if the temporary directory is there.
        let spelled = archive.strip_prefix("/private").unwrap_or(&archive);
        let through_firmlink =
            Path::new("/System/Volumes/Data/private/..").join(spelled.strip_prefix("/")?);
        let finder = ws.mobile_sync().join("Linked");
        symlink(&through_firmlink, &finder)?;

        let area = BackupArea::new(&ws.device_dir, Some(&finder));

        assert!(metadata(&through_firmlink)?.is_dir());
        assert!(area.is_err());
        Ok(())
    }

    /// A link into the device's directory that spells it in another case
    /// leads into it on a case-insensitive volume
    #[cfg(unix)]
    #[test]
    fn test_area_matches_finder_directory_in_any_case() -> anyhow::Result<()> {
        let ws = workspace()?;
        create_dir_all(ws.device_dir.join("archive"))?;
        let other_case = ws.output.join("00008140-001234567890801e");
        let same_dir = metadata(&other_case).is_ok();
        let finder = ws.mobile_sync().join("Linked");
        symlink(other_case.join("archive"), &finder)?;

        let area = BackupArea::new(&ws.device_dir, Some(&finder));

        assert_eq!(area.is_err(), same_dir);
        Ok(())
    }

    /// The device's directory may be a link, but not into Finder's directory
    #[cfg(unix)]
    #[test]
    fn test_area_refuses_device_directory_inside_finder_directory() -> anyhow::Result<()> {
        let ws = workspace()?;
        let finders_copy = ws.finder.join("00008140-001234567890801E");
        create_dir_all(&finders_copy)?;
        let into_copy = ws.output.join("into-copy");
        symlink(&finders_copy, &into_copy)?;
        let into_finder = ws.output.join("into-finder");
        symlink(&ws.finder, &into_finder)?;

        let copy = BackupArea::new(&into_copy, Some(&ws.finder));
        let finder = BackupArea::new(&into_finder, Some(&ws.finder));

        assert!(copy.is_err());
        assert!(finder.is_err());
        Ok(())
    }

    /// Where Finder's directory leads is unknown if it cannot be read, so the
    /// backup does not start
    #[cfg(unix)]
    #[test]
    fn test_area_refuses_finder_directory_it_cannot_check() -> anyhow::Result<()> {
        let ws = workspace()?;
        let mobile_sync = ws.mobile_sync();
        set_permissions(&mobile_sync, Permissions::from_mode(0o000))?;

        let area = BackupArea::new(&ws.device_dir, Some(&ws.finder));
        set_permissions(&mobile_sync, Permissions::from_mode(0o700))?;

        assert!(area.is_err_and(|error| error.to_string().contains("Full Disk Access")));
        Ok(())
    }

    /// A link that leads to itself is refused rather than followed forever
    #[cfg(unix)]
    #[test]
    fn test_area_refuses_finder_directory_in_a_link_loop() -> anyhow::Result<()> {
        let ws = workspace()?;
        let finder = ws.mobile_sync().join("Loop");
        symlink(&finder, &finder)?;
        symlink(ws.finder.join("b"), ws.finder.join("a"))?;
        symlink(ws.finder.join("a"), ws.finder.join("b"))?;

        let itself = BackupArea::new(&ws.device_dir, Some(&finder));
        let backups = BackupArea::new(&ws.device_dir, Some(&ws.finder));

        // Full Disk Access would not resolve a loop, so it is not suggested.
        for area in [itself, backups] {
            assert!(area.is_err_and(|error| !error.to_string().contains("Full Disk Access")));
        }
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
            self.finder.parent().map_or_default(Path::to_path_buf)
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

    /// idevice tells the device that a refused change failed and goes on, so a
    /// refusal fails the backup even if the device then reports success
    #[tokio::test]
    async fn test_a_refused_change_fails_the_backup() -> anyhow::Result<()> {
        let ws = workspace()?;
        create_dir_all(ws.device_dir.join("src"))?;
        write(ws.device_dir.join("src/inner"), "data")?;
        create_dir_all(ws.device_dir.join("dst"))?;
        symlink(&ws.output, ws.device_dir.join("dst/inner"))?;
        let mut success = Dictionary::new();
        success.insert("ErrorCode".to_owned(), 0.into());
        let delegate = ProgressDelegate::new(|_| {}, &ws.device_dir, None)?;
        let copying = ProgressDelegate::new(|_| {}, &ws.device_dir, None)?;

        delegate
            .create_dir_all(&ws.device_dir.join("Snapshot"))
            .await?;
        let before = check_response(Some(&success), delegate.refusal());
        let refused = delegate.create_dir_all(&ws.output.join("elsewhere")).await;
        let refused_later = delegate.create_dir_all(&ws.output.join("later")).await;
        delegate
            .create_dir_all(&ws.device_dir.join("Later"))
            .await?;
        // The destination itself may be changed; only the link it holds is
        // refused, part way through the copy.
        let copied = copying
            .copy(&ws.device_dir.join("src"), &ws.device_dir.join("dst"))
            .await;

        assert!(before.is_ok());
        assert!(refused.is_err());
        assert!(refused_later.is_err());
        assert!(copied.is_err());
        for refusal in [delegate.refusal(), copying.refusal()] {
            let result = check_response(Some(&success), refusal);
            assert!(
                result.is_err_and(|error| error.to_string().contains("refused a change")),
                "{refusal:?}"
            );
        }
        // The first refusal is kept.
        assert!(
            delegate
                .refusal()
                .is_some_and(|refusal| refusal.contains("elsewhere"))
        );
        assert!(
            copying
                .refusal()
                .is_some_and(|refusal| refusal.contains("dst/inner"))
        );
        Ok(())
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

    /// An earlier Info.plist is replaced, not written into, so a hard link
    /// to it keeps what it held (#134)
    #[test]
    fn test_finalize_replaces_a_hard_linked_info_plist() -> anyhow::Result<()> {
        let (temp, device_dir, finder) = finalize_fixture()?;
        write_status(&device_dir, "finished")?;
        let info_path = device_dir.join("Info.plist");
        write(&info_path, "earlier")?;
        // As in a snapshot of the backup made with `cp -al`
        let snapshot = temp.path().join("snapshot-Info.plist");
        hard_link(&info_path, &snapshot)?;

        finalize_backup(
            &device_dir,
            &test_device(),
            SystemTime::UNIX_EPOCH,
            Some(&finder),
        )?;

        assert_eq!(read_to_string(&snapshot)?, "earlier");
        let info: BackupInfo = plist::from_file(&info_path)?;
        assert_eq!(info.device_name, "My iPhone");
        Ok(())
    }

    /// The new Info.plist keeps the permissions of the earlier one, as
    /// writing into it did, whether they are narrower or wider than a new
    /// file's
    #[test]
    fn test_finalize_keeps_the_permissions_of_an_earlier_info_plist() -> anyhow::Result<()> {
        let (_temp, device_dir, finder) = finalize_fixture()?;
        write_status(&device_dir, "finished")?;
        let info_path = device_dir.join("Info.plist");

        for mode in [0o640, 0o666] {
            write(&info_path, "earlier")?;
            set_permissions(&info_path, Permissions::from_mode(mode))?;

            finalize_backup(
                &device_dir,
                &test_device(),
                SystemTime::UNIX_EPOCH,
                Some(&finder),
            )?;

            assert_eq!(metadata(&info_path)?.permissions().mode() & 0o777, mode);
            let info: BackupInfo = plist::from_file(&info_path)?;
            assert_eq!(info.device_name, "My iPhone");
        }
        Ok(())
    }

    /// Info.plist is written to a temporary file first, which is gone
    /// afterwards, also when moving it into place fails. A name already in
    /// use is left alone.
    #[test]
    fn test_finalize_leaves_no_temporary_file() -> anyhow::Result<()> {
        let names = |dir: &Path| -> anyhow::Result<Vec<String>> {
            let mut names = read_dir(dir)?
                .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                .collect::<anyhow::Result<Vec<_>>>()?;
            names.sort();
            Ok(names)
        };
        let (_temp, device_dir, finder) = finalize_fixture()?;
        write_status(&device_dir, "finished")?;
        let info_path = device_dir.join("Info.plist");
        let taken = partial_path(&info_path, process::id(), 0);
        write(&taken, "someone else's")?;
        let taken_name = taken
            .file_name()
            .context("no name")?
            .to_string_lossy()
            .into_owned();

        finalize_backup(
            &device_dir,
            &test_device(),
            SystemTime::UNIX_EPOCH,
            Some(&finder),
        )?;

        assert_eq!(
            names(&device_dir)?,
            [
                taken_name.clone(),
                "Info.plist".to_owned(),
                "Status.plist".to_owned()
            ]
        );
        assert_eq!(read_to_string(&taken)?, "someone else's");

        // A directory cannot be replaced by a file, so the move fails.
        remove_file(&info_path)?;
        create_dir_all(info_path.join("inside"))?;

        let result = finalize_backup(
            &device_dir,
            &test_device(),
            SystemTime::UNIX_EPOCH,
            Some(&finder),
        );

        assert!(result.is_err());
        assert_eq!(
            names(&device_dir)?,
            [
                taken_name,
                "Info.plist".to_owned(),
                "Status.plist".to_owned()
            ]
        );
        assert_eq!(names(&info_path)?, ["inside"]);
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

        let updates = seen.lock().map_or_default(|u| u.clone());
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
