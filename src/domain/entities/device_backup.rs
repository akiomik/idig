use std::path::PathBuf;

/// Details of the device being backed up, as reported by lockdownd
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BackupDevice {
    /// Unique Device Identifier, which also names the backup directory
    pub udid: String,
    /// User-assigned device name
    pub name: String,
    /// Hardware model identifier such as `iPhone17,5`
    pub product_type: String,
    /// iOS version
    pub product_version: String,
    /// iOS build number
    pub build_version: String,
    /// Whether the device encrypts its backups
    pub will_encrypt: bool,
}

/// Snapshot of backup progress
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct BackupProgressUpdate {
    /// Overall progress in percent, or `None` while the device has not reported it
    pub percent: Option<f64>,
    /// Bytes exchanged with the device so far, in either direction
    pub bytes_transferred: u64,
}

/// Outcome of a successful backup
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BackupSummary {
    /// The device that was backed up
    pub device: BackupDevice,
    /// Directory holding the backup (`<output root>/<UDID>`)
    pub backup_dir: PathBuf,
    /// The first request from the device that failed, though the device
    /// reported the backup as complete (#191)
    pub failed_request: Option<String>,
    /// Why the names of the device's apps could not be read, if so
    pub app_names_error: Option<String>,
}
