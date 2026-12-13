use anyhow::Result;
use std::path::Path;

use crate::domain::value_objects::DeviceEntryKind;

/// Read access to a file system on a connected device
///
/// Paths are absolute, `/`-separated paths in the device's file system as
/// exposed by the service the implementation is connected to.
pub trait DeviceFileSystem {
    /// Returns what `path` points to
    ///
    /// # Errors
    /// Returns an error if the path does not exist or cannot be accessed
    #[allow(
        async_fn_in_trait,
        reason = "This trait is only used internally and Send bounds are handled explicitly"
    )]
    async fn entry_kind(&mut self, path: &str) -> Result<DeviceEntryKind>;

    /// Lists the names of the entries in the directory at `path`, excluding `.` and `..`
    ///
    /// # Errors
    /// Returns an error if the directory cannot be read
    #[allow(
        async_fn_in_trait,
        reason = "This trait is only used internally and Send bounds are handled explicitly"
    )]
    async fn list_dir(&mut self, path: &str) -> Result<Vec<String>>;

    /// Copies the file at `path` to a new file at `destination` on the host,
    /// where nothing is yet, returning the number of bytes copied
    ///
    /// # Errors
    /// Returns an error if the file cannot be read or the destination cannot be written
    #[allow(
        async_fn_in_trait,
        reason = "This trait is only used internally and Send bounds are handled explicitly"
    )]
    async fn copy_file(&mut self, path: &str, destination: &Path) -> Result<u64>;
}
