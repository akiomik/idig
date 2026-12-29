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
//! deeper than a backup's lists do. They also refuse a date that `plist`
//! panics on, and turn any other panic in `plist` into an error (#174).
//!
//! The limits grow with the size of the list. [`from_file`] bounds that
//! size for the lists in a backup's directory, `device backup`'s
//! `Status.plist` included (#175).

use anyhow::{Result, bail, ensure};
use plist::stream::{Event, OwnedEvent, Reader};
use plist::{Date, Deserializer};
use serde::de::{DeserializeOwned, DeserializeSeed};
use std::cell::Cell;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::marker::PhantomData;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Once;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How many values a property list of `size` bytes may hold: strings,
/// numbers, the starts and ends of arrays and dictionaries, and the children
/// that a binary array or dictionary declares
///
/// `plist` sets aside room for the children of a binary array or dictionary
/// before it reads them, and `Value` sets aside more, so they count from its
/// start. Arrays and dictionaries whose children overlap, which a crafted
/// list can nest, would otherwise each set aside room for the whole list.
///
/// Each value takes at least a byte of its own. In a binary list, that is
/// the reference to it, and for the end of an array or a dictionary, the
/// marker at its start; in an XML list, a tag. Each child declared takes the
/// byte of its reference. So a list holds at most about two a byte, unless
/// it refers to an array or a dictionary more than once without holding it
/// again. Apple's writer writes an array or a dictionary out again for each
/// place it occurs, even where that is the same object, so each time it is
/// read is paid for in bytes. This allows four a byte.
const fn value_limit(size: u64) -> u64 {
    size.saturating_mul(4).saturating_add(64)
}

/// How many bytes of strings and data a property list of `size` bytes may
/// hold
///
/// Apple's writer can store a string or data once and refer to it from each
/// place it occurs, so a list can hold more of them than its size. A crafted
/// one can hold about a quarter of the square of its size.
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

/// Whether `date` is from the year 0 or later
///
/// `plist`'s `Deserializer` passes each date on in the XML format, which
/// holds only the years 0 to 9999, and panics on one before. Its binary
/// reader refuses dates after 9999, but reads them back to the year -9999.
#[expect(
    clippy::duration_suboptimal_units,
    reason = "the seconds before the Unix epoch are the figure usually given for this date"
)]
fn is_from_the_year_0(date: Date) -> bool {
    // 0000-01-01T00:00:00Z
    UNIX_EPOCH
        .checked_sub(Duration::from_secs(62_167_219_200))
        .is_some_and(|first| first <= SystemTime::from(date))
}

/// Why a property list was refused before it was read to the end
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// It holds far more values, or strings and data, than its size can
    Size,
    /// It nests arrays and dictionaries deeper than `DEPTH_LIMIT`
    Depth,
    /// It holds a date before the year 0
    Date,
}

/// The events of a property list, which end early once it goes past one of
/// its limits
struct Limited<I> {
    events: I,
    values_left: u64,
    content_left: u64,
    /// How many arrays and dictionaries the next event is in
    depth: usize,
    /// Why the events ended early, if they did
    refused: Option<Refused>,
}

impl<I: Iterator<Item = Result<OwnedEvent, plist::Error>>> Iterator for Limited<I> {
    type Item = Result<OwnedEvent, plist::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let event = self.events.next()?;
        // The values it counts as, the bytes of its content, and the depth
        // after it
        let (values, content, depth) = match &event {
            Ok(Event::String(text)) => (1, text.len(), self.depth),
            Ok(Event::Data(data)) => (1, data.len(), self.depth),
            Ok(Event::StartArray(children)) => (
                children.unwrap_or(0).saturating_add(1),
                0,
                self.depth.saturating_add(1),
            ),
            // Each entry is a key and a value
            Ok(Event::StartDictionary(entries)) => (
                entries.unwrap_or(0).saturating_mul(2).saturating_add(1),
                0,
                self.depth.saturating_add(1),
            ),
            Ok(Event::EndCollection) => (1, 0, self.depth.saturating_sub(1)),
            Ok(Event::Date(date)) if !is_from_the_year_0(*date) => {
                self.refused = Some(Refused::Date);
                return None;
            }
            _ => (1, 0, self.depth),
        };
        let values_left = self.values_left.checked_sub(values);
        let content_left = u64::try_from(content)
            .ok()
            .and_then(|content| self.content_left.checked_sub(content));
        if depth > DEPTH_LIMIT {
            self.refused = Some(Refused::Depth);
            None
        } else if let (Some(values_left), Some(content_left)) = (values_left, content_left) {
            self.values_left = values_left;
            self.content_left = content_left;
            self.depth = depth;
            Some(event)
        } else {
            self.refused = Some(Refused::Size);
            None
        }
    }
}

// `without_panics` turns panics into errors by unwinding, which
// `panic = "abort"` turns off, and #174 would come back.
#[cfg(not(panic = "unwind"))]
compile_error!(
    "`bounded` catches the panics of `plist` by unwinding, so it needs panic = \"unwind\" (#174)"
);

thread_local! {
    /// Whether this thread is in `without_panics`, whose panics are errors
    /// rather than messages on stderr
    static CATCHING: Cell<bool> = const { Cell::new(false) };
}

/// Runs `read`, and turns a panic in it into an error (#174)
///
/// `plist` panics on some lists while it parses them, before any event
/// reaches the limits: its XML reader on a date that is after 9999 in UTC,
/// such as `9999-12-31T23:59:59-01:00`. While `read` runs, the panic hook
/// leaves this thread's panics out of stderr, since the error says what the
/// panic did.
///
/// That leaves out every panic on this thread while `read` runs, also one in
/// the reader or in `T`'s `Deserialize`, which a caller might catch itself.
/// idig's readers are files and byte slices, and its types derive
/// `Deserialize`, so all such panics come from `plist`.
fn without_panics<T>(read: impl FnOnce() -> Result<T>) -> Result<T> {
    static QUIET_HOOK: Once = Once::new();
    // A thread that is panicking, as in a `Drop` while unwinding, cannot set
    // the hook: trying would poison `QUIET_HOOK` for every later read. Its
    // panics are still caught, and left out of stderr only if an earlier
    // read has set the hook.
    if !thread::panicking() {
        QUIET_HOOK.call_once(|| {
            let earlier = panic::take_hook();
            panic::set_hook(Box::new(move |info| {
                if !CATCHING.with(Cell::get) {
                    earlier(info);
                }
            }));
        });
    }
    let catching = CATCHING.with(|catching| catching.replace(true));
    let result = panic::catch_unwind(AssertUnwindSafe(read));
    CATCHING.with(|now| now.set(catching));
    result.unwrap_or_else(|panic| {
        let message = panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("with no message");
        bail!(
            "The property list holds something that `plist` panics on ({message}), as a \
             crafted one can, to crash idig"
        )
    })
}

/// Reads a property list as `T`, as `plist::from_reader` does, from the start
/// of `reader` to its end
///
/// `T` can be `plist::Value`, to read any list.
///
/// While it reads, the panic hook leaves out every panic on this thread, also
/// one in `reader` or in `T`'s `Deserialize` that they catch themselves. Use
/// them only with readers and types that do not panic, such as files, byte
/// slices and types that derive `Deserialize`.
///
/// # Errors
///
/// Returns an error if the list cannot be read as `T`, if it holds far more
/// than its size allows, or if `plist` panics on it
#[inline]
pub fn from_reader<T: DeserializeOwned>(reader: impl Read + Seek) -> Result<T> {
    without_panics(move || read_limited(PhantomData, reader, content_limit))
}

/// Reads a property list with `seed`, but lets a panic in `plist` through
///
/// `content` gives how many bytes of strings and data a list of a size may
/// hold.
fn read_limited<T, S: for<'de> DeserializeSeed<'de, Value = T>>(
    seed: S,
    mut reader: impl Read + Seek,
    content: fn(u64) -> u64,
) -> Result<T> {
    let size = reader.seek(SeekFrom::End(0))?;
    reader.rewind()?;
    #[expect(
        clippy::disallowed_methods,
        reason = "the events are limited here, as the lint asks"
    )]
    let mut events = Limited {
        events: Reader::new(reader),
        values_left: value_limit(size),
        content_left: content(size),
        depth: 0,
        refused: None,
    };
    let read = seed.deserialize(&mut Deserializer::new(&mut events));
    // Whether another value follows, which `plist::from_reader` refuses
    let next = read.is_ok().then(|| events.next()).flatten();
    // A list that ends early, at a limit, does not read as `T`, or seems to
    // end, but the error says nothing about why.
    match events.refused {
        Some(Refused::Size) => bail!(
            "The property list holds far more than its {size} bytes can, as a crafted one \
             can, to take up memory"
        ),
        Some(Refused::Depth) => bail!(
            "The property list nests arrays and dictionaries more than {DEPTH_LIMIT} deep, as \
             a crafted one can, to crash idig"
        ),
        Some(Refused::Date) => {
            bail!("The property list holds a date before the year 0, which idig cannot read")
        }
        None => (),
    }
    let value = read?;
    ensure!(
        next.transpose()?.is_none(),
        "The property list holds more than one value"
    );
    Ok(value)
}

/// Reads a property list as `T` from `bytes`, as `plist::from_bytes` does
///
/// While it reads, the panic hook leaves out every panic on this thread, also
/// one in `reader` or in `T`'s `Deserialize` that they catch themselves. Use
/// them only with readers and types that do not panic, such as files, byte
/// slices and types that derive `Deserialize`.
///
/// # Errors
///
/// Returns an error if the list cannot be read as `T`, if it holds far more
/// than its size allows, or if `plist` panics on it
#[inline]
pub fn from_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    from_reader(Cursor::new(bytes))
}

/// Reads a property list from `bytes` with `seed`, as [`from_bytes`] does
///
/// It is for a list of which too much would be kept if it were read into a
/// type: `seed` can handle each value as it comes. It must not panic.
///
/// # Errors
///
/// Returns an error if `seed` does, if the list holds far more than its size
/// allows, or if `plist` panics on it
pub(crate) fn from_bytes_with<T, S: for<'de> DeserializeSeed<'de, Value = T>>(
    seed: S,
    bytes: &[u8],
) -> Result<T> {
    without_panics(move || read_limited(seed, Cursor::new(bytes), content_limit))
}

/// Reads a property list as `T` from `bytes`, one of many small lists within
/// another
///
/// It may hold sixteen times its size of strings and data, without the 64 MiB
/// that [`from_bytes`] allows any list, which many small ones would add up.
///
/// # Errors
///
/// Returns an error where [`from_bytes`] does, or past that limit
pub(crate) fn from_nested_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    without_panics(move || {
        read_limited(PhantomData, Cursor::new(bytes), |size| {
            size.saturating_mul(16)
        })
    })
}

/// The most bytes of a property list that [`from_file`] reads
///
/// It is meant to be far more than any backup's `Info.plist` or
/// `Manifest.plist` holds, while it bounds what a crafted list costs.
/// `Info.plist` is the larger one: besides a few names and dates, it holds
/// each app's icon, store metadata and license, which take tens of KiB each,
/// up to about 100 KiB. A thousand apps then take about 100 MiB. Nothing
/// else in either list grows with what the device holds. No real backup was
/// measured for this estimate.
///
/// At most this much is held in memory, and the limits of [`from_reader`]
/// grow with it: a crafted list of this size may hold a billion values and
/// 4 GiB of strings and data. Read into a type of the fields it needs,
/// rather than a `plist::Value`, so that only those are kept.
pub const FILE_SIZE_LIMIT: u64 = 256 << 20;

/// Reads the property list that `file` holds as `T`, as [`from_bytes`] does,
/// once it is read into memory, where seeking costs nothing (#175)
///
/// # Errors
///
/// Returns an error if `file` holds more than [`FILE_SIZE_LIMIT`] bytes or
/// cannot be read, or the list cannot be read as `T` (see [`from_reader`])
#[inline]
pub fn from_file<T: DeserializeOwned>(file: impl Read) -> Result<T> {
    from_bytes(&read_file(file)?)
}

/// Reads the bytes of `file`, a property list
///
/// # Errors
///
/// Returns an error if `file` holds more than [`FILE_SIZE_LIMIT`] bytes or
/// cannot be read
pub(crate) fn read_file(file: impl Read) -> Result<Vec<u8>> {
    read_up_to(file, FILE_SIZE_LIMIT)
}

/// Reads all of `reader`, which must hold at most `limit` bytes
fn read_up_to(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    ensure!(
        u64::try_from(bytes.len())? <= limit,
        "The list is larger than {} MiB, far more than a backup's lists hold",
        limit.checked_div(1024 * 1024).unwrap_or_default()
    );
    Ok(bytes)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use plist::{Date, Dictionary, Uid, Value};
    use serde::Deserialize;
    use std::io;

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
            let read: Value = from_bytes(bytes)?;
            assert_eq!(read, Value::from_reader(Cursor::new(bytes))?);
            assert_eq!(read, value);
            // In the order they were written, which `==` does not compare
            let keys = |list: &Value| {
                list.as_dictionary()
                    .map(|dictionary| dictionary.keys().cloned().collect::<Vec<_>>())
            };
            assert_eq!(keys(&read), keys(&value));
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

    /// A short string referred to many times, as Apple's writer can do for
    /// a key or a value that repeats, is read (#170)
    #[test]
    fn test_reads_short_content_referred_to_many_times() -> Result<()> {
        let mut key = long_object(0x50, 18);
        key.extend(*b"CFBundleIdentifier");
        let list = binary_plist(&[array_of_object_1(10_000), key])?;

        let value: Value = from_bytes(&list)?;

        let read = Value::String("CFBundleIdentifier".to_owned());
        assert_eq!(value, Value::Array(vec![read; 10_000]));
        Ok(())
    }

    /// A list of `count` references to a string of `length` bytes
    fn repeated_string(count: u16, length: u32) -> Result<Vec<u8>> {
        let mut string = long_object(0x50, length);
        string.extend(b"a".repeat(usize::try_from(length)?));
        binary_plist(&[array_of_object_1(count), string])
    }

    /// A small list may hold up to 64 MiB of strings and data, however many
    /// times its size that is, but no more (#170)
    #[test]
    fn test_reads_content_up_to_64_mib() -> Result<()> {
        // 64 MiB from 16 kB, then a byte more for each reference
        let list = repeated_string(8192, 8192)?;
        let over = repeated_string(8192, 8193)?;

        let value: Value = from_bytes(&list)?;
        let error = from_bytes::<Value>(&over).err();

        let strings = value
            .as_array()
            .map(|strings| strings.iter().filter_map(Value::as_string));
        let read = strings.map(|strings| strings.map(str::len).sum::<usize>());
        assert_eq!(read, Some(64 << 20));
        assert!(error.as_ref().is_some_and(refuses_expansion), "{error:?}");
        Ok(())
    }

    /// A list within another gets no 64 MiB, only sixteen times its size
    #[test]
    fn test_nested_lists_hold_up_to_sixteen_times_their_size() -> Result<()> {
        let within = repeated_string(8, 8192)?;
        let over = repeated_string(20, 8192)?;

        assert!(from_nested_bytes::<Value>(&within).is_ok());
        let error = from_nested_bytes::<Value>(&over).err();
        assert!(error.as_ref().is_some_and(refuses_expansion), "{error:?}");
        assert!(from_bytes::<Value>(&over).is_ok());
        Ok(())
    }

    /// The events that `limited` passes on from `events`, before one that
    /// goes past `values` or the limit it went past
    fn passed(events: Vec<OwnedEvent>, values: u64) -> (usize, Option<Refused>) {
        let mut limited = Limited {
            events: events.into_iter().map(Ok),
            values_left: values,
            content_left: u64::MAX,
            depth: 0,
            refused: None,
        };
        let passed = limited.by_ref().count();
        (passed, limited.refused)
    }

    /// The children that a binary array or dictionary declares count as
    /// values before they are read, since `plist` sets aside room for them
    /// (#170)
    #[test]
    fn test_counts_the_children_that_a_collection_declares() {
        let array = || vec![Event::StartArray(Some(9)), Event::EndCollection];
        let dictionary = || vec![Event::StartDictionary(Some(5)), Event::EndCollection];

        // The start, its children, and the end
        assert_eq!(passed(array(), 11), (2, None));
        assert_eq!(passed(array(), 10), (1, Some(Refused::Size)));
        assert_eq!(passed(array(), 9), (0, Some(Refused::Size)));
        // Each entry of a dictionary is a key and a value
        assert_eq!(passed(dictionary(), 12), (2, None));
        assert_eq!(passed(dictionary(), 11), (1, Some(Refused::Size)));
        assert_eq!(passed(dictionary(), 10), (0, Some(Refused::Size)));
        // An XML list declares none
        let xml = vec![Event::StartArray(None), Event::EndCollection];
        assert_eq!(passed(xml, 2), (2, None));
    }

    /// A binary list with a date at `seconds` since 2001
    fn dated(seconds: f64) -> Result<Vec<u8>> {
        let mut date = vec![0x33];
        date.extend(seconds.to_be_bytes());
        binary_plist(&[vec![0xA1, 1], date])
    }

    /// A date from the year 0 is read, but one before it is refused, since
    /// `plist` panics on it (#170)
    #[test]
    fn test_refuses_dates_before_the_year_0() -> Result<()> {
        // 0000-01-01T00:00:00Z, and a second before
        let first = dated(-63_145_526_400.0)?;
        let before = dated(-63_145_526_401.0)?;

        // The year -1 in UTC
        let xml = b"<plist><array><date>0000-01-01T00:00:00+01:00</date></array></plist>";

        let value: Value = from_bytes(&first)?;
        let errors = [
            from_bytes::<Value>(&before).err(),
            from_bytes::<Vec<String>>(&before).err(),
            from_bytes::<Value>(xml).err(),
        ];

        let date = Date::from_xml_format("0000-01-01T00:00:00Z")?;
        assert_eq!(value, Value::Array(vec![Value::Date(date)]));
        for error in errors.map(|error| error.map(|error| error.to_string())) {
            assert_eq!(
                error.as_deref(),
                Some("The property list holds a date before the year 0, which idig cannot read")
            );
        }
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

    /// A date after 9999 in UTC, which `plist`'s XML reader panics on, is
    /// refused as an error (#174)
    #[test]
    fn test_refuses_a_date_that_plist_panics_on() {
        let list = b"<plist><array><date>9999-12-31T23:59:59-01:00</date></array></plist>";

        let error = from_bytes::<Value>(list)
            .err()
            .map(|error| error.to_string());

        assert_eq!(
            error.as_deref(),
            Some(
                "The property list holds something that `plist` panics on (local datetime out \
                 of valid range), as a crafted one can, to crash idig"
            )
        );
    }

    /// A list is read up to the limit, and refused beyond it (#175)
    #[test]
    fn test_reads_files_up_to_the_limit() -> Result<()> {
        let limit = 3 * 1024 * 1024;
        let at_limit = vec![7; 3 * 1024 * 1024];
        let over_limit = vec![7; 3 * 1024 * 1024 + 1];

        assert_eq!(read_up_to(&at_limit[..], limit)?, at_limit);
        assert_eq!(
            read_up_to(&over_limit[..], limit)
                .err()
                .map(|error| error.to_string()),
            Some("The list is larger than 3 MiB, far more than a backup's lists hold".to_owned())
        );
        Ok(())
    }

    /// `from_file` refuses a list larger than 256 MiB without parsing it
    #[test]
    fn test_from_file_refuses_more_than_256_mib() {
        let over_limit = io::repeat(b' ').take(FILE_SIZE_LIMIT.saturating_add(1));

        let error = from_file::<Value>(over_limit).err();

        assert_eq!(
            error.map(|error| error.to_string()),
            Some("The list is larger than 256 MiB, far more than a backup's lists hold".to_owned())
        );
    }

    /// `from_file` reads a list as `from_bytes` does
    #[test]
    fn test_reads_a_list_from_a_file() -> Result<()> {
        let list = br#"<plist version="1.0"><dict><key>IsEncrypted</key><true/></dict></plist>"#;

        let value: Value = from_file(&list[..])?;

        assert_eq!(
            value
                .as_dictionary()
                .and_then(|dict| dict.get("IsEncrypted"))
                .and_then(Value::as_boolean),
            Some(true)
        );
        Ok(())
    }

    /// More than one value is refused, as `plist` does (#170)
    #[test]
    fn test_refuses_more_than_one_value() {
        let two = b"<plist><true/></plist><plist><false/></plist>";

        assert!(Value::from_reader(Cursor::new(two)).is_err());
        assert!(from_bytes::<Value>(two).is_err());
    }
}
