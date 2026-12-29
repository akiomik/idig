//! Access to the contents of the files in a backup

use anyhow::Result;
use std::fs;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;

use crate::domain::entities::File;

/// Reads the contents of files stored in a backup
pub trait BackupFileSource {
    /// Returns the directory that holds the backup, as it was opened to read
    /// the backup, and its path for messages
    ///
    /// Nothing is extracted into it (#159).
    fn backup_dir(&self) -> (BorrowedFd<'_>, &Path);

    /// Opens the data that the backup holds for `file`, or returns `None` if
    /// it holds none
    ///
    /// Directories and some empty files have no data in a backup. What is
    /// opened is what [`BackupFileSource::write_file`] then reads, so it
    /// cannot be replaced in between.
    ///
    /// # Errors
    /// Returns an error if the backup cannot be read, for example because
    /// permission is denied, or if it holds something other than a regular
    /// file for `file`, such as a symbolic link that could lead to another
    /// of your files
    fn open_data(&self, file: &File) -> Result<Option<fs::File>>;

    /// Writes the contents of `file` into `destination`, which writes to a
    /// new, empty file, from `data`, which [`BackupFileSource::open_data`]
    /// opened for it
    ///
    /// The caller created that file where nothing was, with the
    /// permissions it chose, and moves it into place once it is complete, or
    /// removes it if this fails (#198).
    ///
    /// # Errors
    /// Returns an error if the data cannot be read, decoded, or written
    fn write_file(
        &self,
        file: &File,
        data: fs::File,
        destination: &mut Destination<'_>,
    ) -> Result<()>;
}

/// Where [`BackupFileSource::write_file`] writes a file, which tells how many
/// bytes each write wrote, so that the progress of a large file can be shown
pub struct Destination<'a> {
    file: &'a mut fs::File,
    written: &'a mut dyn FnMut(u64),
}

impl<'a> Destination<'a> {
    /// Returns a destination that writes to `file`, and passes `written` the
    /// number of bytes that each write wrote
    #[inline]
    pub fn new(file: &'a mut fs::File, written: &'a mut dyn FnMut(u64)) -> Self {
        Self { file, written }
    }
}

impl AsFd for Destination<'_> {
    #[inline]
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl io::Write for Destination<'_> {
    #[inline]
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.file.write(bytes)?;
        (self.written)(u64::try_from(count).unwrap_or(u64::MAX));
        Ok(count)
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        // A `File` keeps nothing back.
        Ok(())
    }
}
