//! Access to the contents of the files in a backup

use anyhow::Result;
use std::path::Path;

use crate::domain::entities::File;

/// Reads the contents of files stored in a backup
pub trait BackupFileSource {
    /// Returns the directory that holds the backup
    ///
    /// Nothing is extracted into it (#159).
    fn backup_dir(&self) -> &Path;

    /// Returns whether the backup holds data for `file`
    ///
    /// Directories and some empty files have no data in a backup.
    ///
    /// # Errors
    /// Returns an error if the backup cannot be checked, for example because
    /// permission is denied, or if it holds something other than a regular
    /// file for `file`, such as a symbolic link that could lead to another
    /// of your files
    fn has_data(&self, file: &File) -> Result<bool>;

    /// Writes the contents of `file` to a new file at `destination`, where
    /// nothing is yet
    ///
    /// # Errors
    /// Returns an error if the data cannot be read, decoded, or written
    fn write_file(&self, file: &File, destination: &Path) -> Result<()>;
}
