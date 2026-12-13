use crate::domain::entities::File;

/// Files found in a backup's file list
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileListing {
    /// Files that were read
    pub files: Vec<File>,
    /// Rows of the file list that do not hold a valid file
    pub failures: Vec<FileLoadFailure>,
}

impl FileListing {
    /// Creates a new `FileListing`
    #[must_use]
    #[inline]
    pub const fn new(files: Vec<File>, failures: Vec<FileLoadFailure>) -> Self {
        Self { files, failures }
    }
}

/// A row of a backup's file list that does not hold a valid file, as in a
/// damaged or crafted backup
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileLoadFailure {
    /// The row's file ID as stored, if it could be read
    pub file_id: Option<String>,
    /// The row's relative path as stored, if it could be read
    pub relative_path: Option<String>,
    /// Why the row does not hold a valid file
    pub error: String,
}

impl FileLoadFailure {
    /// Creates a new `FileLoadFailure`
    #[must_use]
    #[inline]
    pub const fn new(
        file_id: Option<String>,
        relative_path: Option<String>,
        error: String,
    ) -> Self {
        Self {
            file_id,
            relative_path,
            error,
        }
    }
}
