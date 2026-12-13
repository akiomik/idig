//! The encryption key and size of a file in an encrypted backup
//!
//! Each row of the `Files` table in Manifest.db has a `file` column holding an
//! `NSKeyedArchiver` property list. For an encrypted backup, its root object
//! has the file's wrapped key in `EncryptionKey` and its length in `Size`.

use crate::infrastructure::plist::bounded;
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
        let value: Value =
            bounded::from_bytes(archive).context("The file's metadata is not a property list")?;
        let dictionary = value
            .as_dictionary()
            .context("The file's metadata is not a dictionary")?;
        let objects = dictionary
            .get("$objects")
            .and_then(Value::as_array)
            .context("The file's metadata has no objects")?;
        let root = dictionary
            .get("$top")
            .and_then(Value::as_dictionary)
            .and_then(|top| top.get("root"))
            .context("The file's metadata has no root object")?;
        let root = resolve(objects, root)?
            .as_dictionary()
            .context("The file's root object is not a dictionary")?;

        let Some(key) = root.get("EncryptionKey") else {
            return Ok(None);
        };
        let wrapped_key = match resolve(objects, key)? {
            Value::Data(data) => data.clone(),
            Value::Dictionary(object) => ns_data(object)?,
            _ => anyhow::bail!("The file's EncryptionKey is not data"),
        };
        let size = root
            .get("Size")
            .map(|size| resolve(objects, size))
            .transpose()?
            .and_then(Value::as_unsigned_integer)
            .context("The file's metadata has no size")?;

        Ok(Some(Self { wrapped_key, size }))
    }
}

/// Follows `value` to the object it refers to, if it is a reference
fn resolve<'a>(objects: &'a [Value], value: &'a Value) -> Result<&'a Value> {
    match value {
        Value::Uid(uid) => {
            let index = usize::try_from(uid.get())?;
            objects
                .get(index)
                .with_context(|| format!("The file's metadata refers to missing object {index}"))
        }
        other => Ok(other),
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
        root.insert("RelativePath".to_owned(), Value::Uid(Uid::new(2)));
        root.insert("$class".to_owned(), Value::Uid(Uid::new(4)));
        let mut objects = vec![
            Value::String("$null".to_owned()),
            Value::Dictionary(root),
            Value::String("Library/file.txt".to_owned()),
        ];
        if let Some(key) = wrapped_key {
            let mut data = Dictionary::new();
            data.insert("NS.data".to_owned(), Value::Data(key.to_vec()));
            data.insert("$class".to_owned(), Value::Uid(Uid::new(5)));
            objects.push(Value::Dictionary(data));
            if let Some(Value::Dictionary(root_object)) = objects.get_mut(1) {
                root_object.insert("EncryptionKey".to_owned(), Value::Uid(Uid::new(3)));
            }
        }
        let mut top = Dictionary::new();
        top.insert("root".to_owned(), Value::Uid(Uid::new(1)));
        let mut archive = Dictionary::new();
        archive.insert(
            "$archiver".to_owned(),
            Value::String("NSKeyedArchiver".to_owned()),
        );
        archive.insert("$version".to_owned(), Value::Integer(100_000.into()));
        archive.insert("$top".to_owned(), Value::Dictionary(top));
        archive.insert("$objects".to_owned(), Value::Array(objects));

        let mut bytes = Vec::new();
        plist::to_writer_binary(&mut bytes, &Value::Dictionary(archive))?;
        Ok(bytes)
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
