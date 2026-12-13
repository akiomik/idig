//! Reading property lists from a backup, which may have been crafted (#170)
//!
//! A binary property list can refer to the same array or dictionary more than
//! once, and `plist` reads it again for each reference. So a chain of arrays,
//! each referring to the next one twice, expands to 2^n values: 131 bytes
//! take hundreds of megabytes. A long string referred to many times expands
//! too, with the square of the size. And arrays nested deep enough in one
//! another overflow the stack, both while they are read and when they are
//! dropped, which aborts idig. These functions read the list as `plist` does,
//! but give up once it expands far beyond what its size can hold, or nests
//! deeper than a backup's lists do.

use anyhow::{Result, bail, ensure};
use plist::Deserializer;
use plist::stream::{Event, OwnedEvent, Reader};
use serde::de::DeserializeOwned;
use std::io::{Cursor, Read, Seek, SeekFrom};

/// How many values, such as strings, numbers and the starts and ends of
/// arrays, a property list of `size` bytes may hold
///
/// Each value takes at least a byte of its own. In a binary list, that is
/// the reference to it, and for the end of an array or a dictionary, the
/// marker at its start; in an XML list, a tag. So a list holds at most about
/// one value a byte, unless it refers to an array or a dictionary more than
/// once, which Apple's writer does not do. This allows four times as many.
const fn value_limit(size: u64) -> u64 {
    size.saturating_mul(4).saturating_add(64)
}

/// How many bytes of strings and data a property list of `size` bytes may
/// hold
///
/// Apple's writer stores a string or data that occurs more than once only
/// once, and refers to it each time, so a list can hold more of them than its
/// size. A crafted one can hold about a quarter of the square of its size.
/// This allows sixteen times its size, and at least 64 MiB.
fn content_limit(size: u64) -> u64 {
    size.saturating_mul(16).max(64 << 20)
}

/// How deep a property list may nest arrays and dictionaries in one another
///
/// The lists in a backup nest a few levels deep; an `NSKeyedArchiver`
/// archive refers to its objects by UID rather than nesting them. In the
/// 2 MiB of stack that a thread has by default, reading arrays as a `Value`
/// and dropping them overflowed it at between 400 and 500 levels in a debug
/// build, and between 2000 and 4000 in a release build, on an Apple Silicon
/// Mac.
const DEPTH_LIMIT: usize = 128;

/// Which limit a property list went past
#[derive(Debug, Clone, Copy)]
enum Exceeded {
    /// It holds far more values, or strings and data, than its size can
    Size,
    /// It nests arrays and dictionaries deeper than `DEPTH_LIMIT`
    Depth,
}

/// The events of a property list, which end early once it goes past one of
/// its limits
struct Limited<I> {
    events: I,
    values_left: u64,
    content_left: u64,
    /// How many arrays and dictionaries the next event is in
    depth: usize,
    /// The limit that ended the events early, if one did
    exceeded: Option<Exceeded>,
}

impl<I: Iterator<Item = Result<OwnedEvent, plist::Error>>> Iterator for Limited<I> {
    type Item = Result<OwnedEvent, plist::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let event = self.events.next()?;
        let (content, depth) = match &event {
            Ok(Event::String(text)) => (text.len(), self.depth),
            Ok(Event::Data(data)) => (data.len(), self.depth),
            Ok(Event::StartArray(_) | Event::StartDictionary(_)) => {
                (0, self.depth.saturating_add(1))
            }
            Ok(Event::EndCollection) => (0, self.depth.saturating_sub(1)),
            _ => (0, self.depth),
        };
        let values_left = self.values_left.checked_sub(1);
        let content_left = u64::try_from(content)
            .ok()
            .and_then(|content| self.content_left.checked_sub(content));
        if depth > DEPTH_LIMIT {
            self.exceeded = Some(Exceeded::Depth);
            None
        } else if let (Some(values_left), Some(content_left)) = (values_left, content_left) {
            self.values_left = values_left;
            self.content_left = content_left;
            self.depth = depth;
            Some(event)
        } else {
            self.exceeded = Some(Exceeded::Size);
            None
        }
    }
}

/// Reads a property list as `T`, as `plist::from_reader` does, from the start
/// of `reader` to its end
///
/// `T` can be `plist::Value`, to read any list.
///
/// # Errors
///
/// Returns an error if the list cannot be read as `T`, or if it holds far
/// more than its size allows
#[inline]
pub fn from_reader<T: DeserializeOwned>(mut reader: impl Read + Seek) -> Result<T> {
    let size = reader.seek(SeekFrom::End(0))?;
    reader.rewind()?;
    let mut events = Limited {
        events: Reader::new(reader),
        values_left: value_limit(size),
        content_left: content_limit(size),
        depth: 0,
        exceeded: None,
    };
    let read = T::deserialize(&mut Deserializer::new(&mut events));
    // A list that ends early, at a limit, does not read as `T`, but the
    // error that it ended says nothing about why.
    match events.exceeded {
        Some(Exceeded::Size) => bail!(
            "The property list holds far more than its {size} bytes can, as a crafted one \
             can, to take up memory"
        ),
        Some(Exceeded::Depth) => bail!(
            "The property list nests arrays and dictionaries more than {DEPTH_LIMIT} deep, as \
             a crafted one can, to crash idig"
        ),
        None => (),
    }
    let value = read?;
    // As `plist::from_reader` does
    ensure!(
        events.next().transpose()?.is_none(),
        "The property list holds more than one value"
    );
    Ok(value)
}

/// Reads a property list as `T` from `bytes`, as `plist::from_bytes` does
///
/// # Errors
///
/// Returns an error if the list cannot be read as `T`, or if it holds far
/// more than its size allows
#[inline]
pub fn from_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    from_reader(Cursor::new(bytes))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use plist::{Date, Dictionary, Uid, Value};
    use serde::Deserialize;

    /// A binary property list of `objects`, each encoded already, whose
    /// root is the first; a reference is one byte, so there are at most 256
    fn binary_plist(objects: &[Vec<u8>]) -> Result<Vec<u8>> {
        let mut bytes = b"bplist00".to_vec();
        let mut offsets = Vec::new();
        for object in objects {
            offsets.push(u64::try_from(bytes.len())?);
            bytes.extend(object);
        }
        let table = u64::try_from(bytes.len())?;
        for offset in offsets {
            bytes.extend(offset.to_be_bytes());
        }
        // The trailer: unused bytes, the sizes of an offset and of a
        // reference, then the number of objects, the root and the table
        bytes.extend([0; 6]);
        bytes.extend([8, 1]);
        bytes.extend(u64::try_from(objects.len())?.to_be_bytes());
        bytes.extend(0_u64.to_be_bytes());
        bytes.extend(table.to_be_bytes());
        Ok(bytes)
    }

    /// A binary property list of a dictionary whose key `x` holds a chain
    /// of `depth` arrays, each referring to the next one twice, which expands
    /// to 2^`depth` values
    ///
    /// Reading the list as a type that has no `x` still reads every value of
    /// it, to skip it.
    pub fn expanding(depth: u8) -> Result<Vec<u8>> {
        // The dictionary, its key, then the chain from object 2
        let mut objects = vec![vec![0xD1, 1, 2], vec![0x51, b'x']];
        objects.extend((3..=depth.saturating_add(2)).map(|next| vec![0xA2, next, next]));
        objects.push(vec![0x09]);
        binary_plist(&objects)
    }

    /// Whether `error` says that a property list expands too far
    pub fn refuses_expansion(error: &anyhow::Error) -> bool {
        format!("{error:#}").contains("The property list holds far more than its")
    }

    /// An array of `count` references to object 1
    fn array_of_object_1(count: u16) -> Vec<u8> {
        let mut array = vec![0xAF, 0x11];
        array.extend(count.to_be_bytes());
        array.extend(vec![1; usize::from(count)]);
        array
    }

    /// The marker of an object of type `kind` and `length`, followed by the
    /// length as a four-byte integer
    fn long_object(kind: u8, length: u32) -> Vec<u8> {
        let mut object = vec![kind | 0x0F, 0x12];
        object.extend(length.to_be_bytes());
        object
    }

    /// A value with each kind of content, and a UID, which only a binary
    /// list can hold, if `uid`
    fn every_kind(uid: bool) -> Result<Value> {
        let mut dictionary = Dictionary::new();
        dictionary.insert("text".to_owned(), Value::String("héllo".to_owned()));
        dictionary.insert("data".to_owned(), Value::Data(vec![0, 1, 2]));
        dictionary.insert("negative".to_owned(), Value::Integer((-7_i64).into()));
        dictionary.insert("large".to_owned(), Value::Integer(u64::MAX.into()));
        dictionary.insert("real".to_owned(), Value::Real(1.5));
        dictionary.insert("flag".to_owned(), Value::Boolean(true));
        let date = Date::from_xml_format("2027-01-15T08:00:00Z")?;
        dictionary.insert("date".to_owned(), Value::Date(date));
        if uid {
            dictionary.insert("uid".to_owned(), Value::Uid(Uid::new(3)));
        }
        dictionary.insert(
            "array".to_owned(),
            Value::Array(vec![
                Value::Boolean(false),
                Value::Dictionary(Dictionary::new()),
            ]),
        );
        Ok(Value::Dictionary(dictionary))
    }

    /// Property lists are read as `plist` reads them, in binary and XML, as
    /// any value or as a type (#170)
    #[test]
    fn test_reads_as_plist_does() -> Result<()> {
        #[derive(Debug, Deserialize, PartialEq)]
        struct Typed {
            text: String,
            flag: bool,
        }
        let mut binary = Vec::new();
        every_kind(true)?.to_writer_binary(&mut binary)?;
        let mut xml = Vec::new();
        every_kind(false)?.to_writer_xml(&mut xml)?;

        for (bytes, value) in [(&binary, every_kind(true)?), (&xml, every_kind(false)?)] {
            assert_eq!(
                from_bytes::<Value>(bytes)?,
                Value::from_reader(Cursor::new(bytes))?
            );
            assert_eq!(from_bytes::<Value>(bytes)?, value);
            assert_eq!(
                from_bytes::<Typed>(bytes)?,
                Typed {
                    text: "héllo".to_owned(),
                    flag: true
                }
            );
        }
        assert!(from_bytes::<Value>(b"not a property list").is_err());
        assert!(from_bytes::<Typed>(&binary_plist(&[vec![0x09]])?).is_err());
        Ok(())
    }

    /// A chain of arrays, each referring to the next one twice, is refused
    /// before it expands (#170)
    #[test]
    fn test_refuses_arrays_that_expand() -> Result<()> {
        // 2^40 values, from a few hundred bytes
        let chain = expanding(40)?;

        let error = from_bytes::<Value>(&chain)
            .err()
            .map(|error| error.to_string());

        assert_eq!(
            error,
            Some(format!(
                "The property list holds far more than its {} bytes can, as a crafted one \
                 can, to take up memory",
                chain.len()
            ))
        );
        Ok(())
    }

    /// A long string or data referred to many times is refused before it
    /// takes up memory (#170)
    #[test]
    fn test_refuses_content_that_expands() -> Result<()> {
        // 100 MB from 21 kB each, while every value has a reference of its own
        let mut string = long_object(0x50, 10_000);
        string.extend([b'a'; 10_000]);
        let mut data = long_object(0x40, 10_000);
        data.extend([0; 10_000]);

        for repeated in [string, data] {
            let list = binary_plist(&[array_of_object_1(10_000), repeated])?;
            let error = from_bytes::<Value>(&list)
                .err()
                .map(|error| error.to_string());
            assert!(
                error
                    .as_deref()
                    .is_some_and(|error| error.starts_with("The property list holds far more")),
                "{error:?}"
            );
        }
        Ok(())
    }

    /// A short string referred to many times, as Apple's writer does for
    /// keys, is read (#170)
    #[test]
    fn test_reads_short_content_referred_to_many_times() -> Result<()> {
        let mut key = vec![0x5E];
        key.extend(*b"CFBundleIdent");
        let list = binary_plist(&[array_of_object_1(10_000), key])?;

        let value: Value = from_bytes(&list)?;

        assert_eq!(value.as_array().map(Vec::len), Some(10_000));
        Ok(())
    }

    /// A small list may hold up to 64 MiB of strings and data, however many
    /// times its size that is (#170)
    #[test]
    fn test_reads_content_up_to_64_mib() -> Result<()> {
        // 10 MB, 900 times the size of the list
        let mut string = long_object(0x50, 1000);
        string.extend([b'a'; 1000]);
        let list = binary_plist(&[array_of_object_1(10_000), string])?;

        let value: Value = from_bytes(&list)?;

        assert_eq!(value.as_array().map(Vec::len), Some(10_000));
        Ok(())
    }

    /// An XML property list of `depth` arrays, each in the one before
    fn nested(depth: usize) -> Vec<u8> {
        let mut list = b"<plist>".to_vec();
        list.extend(b"<array>".repeat(depth));
        list.extend(b"</array>".repeat(depth));
        list.extend(b"</plist>");
        list
    }

    /// Arrays nested as deep as the limit are read, in a thread with the
    /// default stack, and dropped (#170)
    #[test]
    fn test_reads_arrays_nested_up_to_the_limit() -> Result<()> {
        let value: Value = from_bytes(&nested(DEPTH_LIMIT))?;
        let mut depth = 0;
        let mut inner = Some(&value);
        while let Some(array) = inner.and_then(Value::as_array) {
            depth += 1;
            inner = array.first();
        }

        assert_eq!(depth, DEPTH_LIMIT);
        Ok(())
    }

    /// Arrays nested deeper than the limit are refused before they overflow
    /// the stack (#170)
    #[test]
    fn test_refuses_arrays_nested_too_deep() {
        // 100,000 overflow the stack when they are read, and when they are
        // dropped after `plist` reads them
        for depth in [DEPTH_LIMIT + 1, 100_000] {
            let error = from_bytes::<Value>(&nested(depth))
                .err()
                .map(|error| error.to_string());

            assert_eq!(
                error.as_deref(),
                Some(
                    "The property list nests arrays and dictionaries more than 128 deep, as a \
                     crafted one can, to crash idig"
                )
            );
        }
    }

    /// More than one value is refused, as `plist` does (#170)
    #[test]
    fn test_refuses_more_than_one_value() {
        let two = b"<plist><true/></plist><plist><false/></plist>";

        assert!(Value::from_reader(Cursor::new(two)).is_err());
        assert!(from_bytes::<Value>(two).is_err());
    }
}
