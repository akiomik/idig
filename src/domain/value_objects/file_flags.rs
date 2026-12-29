use bitflags::bitflags;

bitflags! {
    /// `FileFlags` - Value Object representing the flags of a row of a
    /// backup's file list
    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    pub struct FileFlags: i32 {
        const REGULAR_FILE = 1;
        const DIRECTORY = 2;
        const SYMBOLIC_LINK = 4;
    }
}

/// The kind of file that a row of a backup's file list holds
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileKind {
    /// A file, whose data the backup holds unless it is empty
    RegularFile,
    /// A directory, which has no data in a backup
    Directory,
    /// A symbolic link, which has no data in a backup: its target is in the
    /// row's metadata
    SymbolicLink,
}

impl FileFlags {
    /// Returns the kind of file that these flags name, or `None` if they
    /// name none, or several
    ///
    /// A real backup names exactly one, as 1, 2 or 4. Any other set can only
    /// come from a damaged or crafted backup, which could otherwise have a
    /// row taken for a directory and skipped where its data is missing
    /// (#178).
    #[must_use]
    #[inline]
    pub const fn kind(&self) -> Option<FileKind> {
        match (
            self.contains(Self::REGULAR_FILE),
            self.contains(Self::DIRECTORY),
            self.contains(Self::SYMBOLIC_LINK),
        ) {
            (true, false, false) => Some(FileKind::RegularFile),
            (false, true, false) => Some(FileKind::Directory),
            (false, false, true) => Some(FileKind::SymbolicLink),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kind is known only from flags that name exactly one
    #[test]
    fn test_kind() {
        let unknown = FileFlags::from_bits_retain(8);
        let cases = [
            (FileFlags::REGULAR_FILE, Some(FileKind::RegularFile)),
            (FileFlags::DIRECTORY, Some(FileKind::Directory)),
            (FileFlags::SYMBOLIC_LINK, Some(FileKind::SymbolicLink)),
            (
                FileFlags::REGULAR_FILE | unknown.clone(),
                Some(FileKind::RegularFile),
            ),
            (FileFlags::empty(), None),
            (unknown, None),
            (FileFlags::REGULAR_FILE | FileFlags::DIRECTORY, None),
            (FileFlags::REGULAR_FILE | FileFlags::SYMBOLIC_LINK, None),
            (FileFlags::DIRECTORY | FileFlags::SYMBOLIC_LINK, None),
            (FileFlags::all(), None),
        ];
        for (flags, kind) in cases {
            assert_eq!(flags.kind(), kind, "{flags:?}");
        }
    }

    #[test]
    fn test_file_type_constants() {
        assert_eq!(FileFlags::REGULAR_FILE.bits(), 1);
        assert_eq!(FileFlags::DIRECTORY.bits(), 2);
        assert_eq!(FileFlags::SYMBOLIC_LINK.bits(), 4);
    }
}
