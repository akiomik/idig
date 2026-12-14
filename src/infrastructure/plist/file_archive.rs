//! The attributes of a file that a backup lists
//!
//! Each row of the `Files` table in Manifest.db has a `file` column holding an
//! `NSKeyedArchiver` property list, in encrypted and unencrypted backups
//! alike. Its root object, an `MBFile`, has the file's length in `Size`, and
//! in an encrypted backup the file's wrapped key in `EncryptionKey`.

use super::bounded;
use anyhow::{Context as _, Result};
use plist::{Dictionary, Value};

/// The root object of a `file` column, with the objects it refers to
#[derive(Debug)]
#[non_exhaustive]
pub struct FileArchive {
    objects: Vec<Value>,
    root: Dictionary,
}

impl FileArchive {
    /// Reads the `file` column `archive`
    ///
    /// # Errors
    /// Returns an error if `archive` is not a keyed archive whose root object
    /// is a dictionary, or if it expands far beyond its size (#170)
    #[inline]
    pub fn parse(archive: &[u8]) -> Result<Self> {
        let value: Value =
            bounded::from_bytes(archive).context("The file's metadata is not a property list")?;
        let Value::Dictionary(mut dictionary) = value else {
            anyhow::bail!("The file's metadata is not a dictionary");
        };
        let Some(Value::Array(objects)) = dictionary.remove("$objects") else {
            anyhow::bail!("The file's metadata has no objects");
        };
        let root = dictionary
            .get("$top")
            .and_then(Value::as_dictionary)
            .and_then(|top| top.get("root"))
            .context("The file's metadata has no root object")?;
        let root = resolve(&objects, root)?
            .as_dictionary()
            .context("The file's root object is not a dictionary")?
            .clone();
        Ok(Self { objects, root })
    }

    /// Returns the root object's `key`, or the object it refers to, or `None`
    /// if the root object has no `key`
    ///
    /// # Errors
    /// Returns an error if `key` refers to an object that is not there
    #[inline]
    pub fn get(&self, key: &str) -> Result<Option<&Value>> {
        self.root
            .get(key)
            .map(|value| resolve(&self.objects, value))
            .transpose()
    }

    /// Returns the file's length, from `Size`, or `None` if it has none
    ///
    /// # Errors
    /// Returns an error if `Size` is not a whole number that is not negative
    #[inline]
    pub fn size(&self) -> Result<Option<u64>> {
        self.get("Size")?
            .map(|size| {
                size.as_unsigned_integer()
                    .context("The file's size is not a whole number")
            })
            .transpose()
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::infrastructure::plist::bounded::tests::{expanding, refuses_expansion};
    use plist::Uid;

    /// Builds a `file` column whose root object is `root`, laid out like one
    /// from a real backup, with `extra` after the root object and its class
    pub fn archive(mut root: Dictionary, extra: Vec<Value>) -> Result<Vec<u8>> {
        root.insert("$class".to_owned(), Value::Uid(Uid::new(2)));
        let mut class = Dictionary::new();
        class.insert("$classname".to_owned(), Value::String("MBFile".to_owned()));
        let mut objects = vec![
            Value::String("$null".to_owned()),
            Value::Dictionary(root),
            Value::Dictionary(class),
        ];
        objects.extend(extra);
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

    /// Returns a root object with `Size` set to `size`
    fn sized(size: Value) -> Dictionary {
        let mut root = Dictionary::new();
        root.insert("Size".to_owned(), size);
        root
    }

    #[test]
    fn test_size_reads_the_length() -> Result<()> {
        let archive = FileArchive::parse(&archive(sized(Value::Integer(42.into())), vec![])?)?;

        assert_eq!(archive.size()?, Some(42));
        Ok(())
    }

    /// `Size` may refer to another object, as any value in a keyed archive
    #[test]
    fn test_size_follows_a_reference() -> Result<()> {
        let bytes = archive(
            sized(Value::Uid(Uid::new(3))),
            vec![Value::Integer(7.into())],
        )?;

        assert_eq!(FileArchive::parse(&bytes)?.size()?, Some(7));
        Ok(())
    }

    #[test]
    fn test_size_is_none_without_one() -> Result<()> {
        let archive = FileArchive::parse(&archive(Dictionary::new(), vec![])?)?;

        assert_eq!(archive.size()?, None);
        Ok(())
    }

    #[test]
    fn test_size_refuses_what_is_not_a_length() -> Result<()> {
        for size in [
            Value::Integer((-1).into()),
            Value::String("5".to_owned()),
            Value::Uid(Uid::new(9)),
        ] {
            let archive = FileArchive::parse(&archive(sized(size.clone()), vec![])?)?;

            assert!(archive.size().is_err(), "{size:?}");
        }
        Ok(())
    }

    #[test]
    fn test_parse_refuses_what_is_not_a_keyed_archive() -> Result<()> {
        let mut bytes = Vec::new();
        plist::to_writer_binary(&mut bytes, &Value::Array(vec![]))?;
        let mut no_root = Dictionary::new();
        no_root.insert("$objects".to_owned(), Value::Array(vec![]));
        let mut no_root_bytes = Vec::new();
        plist::to_writer_binary(&mut no_root_bytes, &Value::Dictionary(no_root))?;

        for archive in [&b"not a plist"[..], &[], &bytes, &no_root_bytes] {
            assert!(FileArchive::parse(archive).is_err(), "{archive:?}");
        }
        Ok(())
    }

    /// A property list that expands far beyond its size is refused (#170)
    #[test]
    fn test_parse_refuses_a_list_that_expands() -> Result<()> {
        let error = FileArchive::parse(&expanding(20)?).err();

        assert!(error.as_ref().is_some_and(refuses_expansion), "{error:?}");
        Ok(())
    }
}
