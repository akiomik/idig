//! The encryption key and size of a file in an encrypted backup
//!
//! Both are in the file's `file` column, which [`FileArchive`] reads: the
//! wrapped key in `EncryptionKey`, and the length in `Size`.

use crate::infrastructure::plist::file_archive::FileArchive;
use anyhow::{Context as _, Result};
use plist::{Dictionary, Value};

/// The key and size of an encrypted file
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileKey {
    /// The protection class (4 bytes, little endian) followed by the wrapped key
    pub wrapped_key: Vec<u8>,
    /// Length of the file before encryption
    pub size: u64,
}

impl FileKey {
    /// Reads the key and size from a `file` column
    ///
    /// Returns `None` for entries without a key, such as directories.
    ///
    /// # Errors
    /// Returns an error if the data is not a keyed archive of the expected shape
    #[inline]
    pub fn from_archive(archive: &[u8]) -> Result<Option<Self>> {
        let archive = FileArchive::parse(archive)?;
        let Some(key) = archive.get("EncryptionKey")? else {
            return Ok(None);
        };
        let wrapped_key = match key {
            Value::Data(data) => data.clone(),
            Value::Dictionary(object) => ns_data(object)?,
            _ => anyhow::bail!("The file's EncryptionKey is not data"),
        };
        let size = archive.size()?.context("The file's metadata has no size")?;

        Ok(Some(Self { wrapped_key, size }))
    }
}

fn ns_data(object: &Dictionary) -> Result<Vec<u8>> {
    object
        .get("NS.data")
        .and_then(Value::as_data)
        .map(<[u8]>::to_vec)
        .context("The file's EncryptionKey has no data")
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::infrastructure::plist::bounded::tests::{expanding, refuses_expansion};
    use crate::infrastructure::plist::file_archive;
    use plist::Uid;

    /// A property list that expands far beyond its size is refused (#170)
    #[test]
    fn test_from_archive_refuses_a_list_that_expands() -> Result<()> {
        let error = FileKey::from_archive(&expanding(20)?).err();

        assert!(error.as_ref().is_some_and(refuses_expansion), "{error:?}");
        Ok(())
    }

    /// Builds a `file` column laid out like one from a real encrypted backup
    pub fn archive(wrapped_key: Option<&[u8]>, size: u64) -> Result<Vec<u8>> {
        let mut root = Dictionary::new();
        root.insert("Size".to_owned(), Value::Integer(size.into()));
        root.insert("ProtectionClass".to_owned(), Value::Integer(3.into()));
        root.insert("RelativePath".to_owned(), Value::Uid(Uid::new(3)));
        let mut extra = vec![Value::String("Library/file.txt".to_owned())];
        if let Some(key) = wrapped_key {
            let mut data = Dictionary::new();
            data.insert("NS.data".to_owned(), Value::Data(key.to_vec()));
            extra.push(Value::Dictionary(data));
            root.insert("EncryptionKey".to_owned(), Value::Uid(Uid::new(4)));
        }
        file_archive::tests::archive(root, extra)
    }

    #[test]
    fn test_reads_key_and_size() -> Result<()> {
        let key = FileKey::from_archive(&archive(Some(&[1, 2, 3]), 42)?)?;

        assert_eq!(
            key,
            Some(FileKey {
                wrapped_key: vec![1, 2, 3],
                size: 42
            })
        );
        Ok(())
    }

    #[test]
    fn test_entries_without_key() -> Result<()> {
        assert_eq!(FileKey::from_archive(&archive(None, 0)?)?, None);
        Ok(())
    }

    #[test]
    fn test_rejects_other_data() {
        assert!(FileKey::from_archive(b"not a plist").is_err());
        assert!(FileKey::from_archive(&[]).is_err());
    }
}
