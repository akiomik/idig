//! Reading a property list while a panic unwinds, as a `Drop` can (#176)
//!
//! This is the only test in its binary, so that its read is the first in the
//! process, as it is when `bounded` sets up its panic hook.

use anyhow::Result;
use idig::infrastructure::plist::bounded::from_bytes;
use plist::Value;
use std::cell::Cell;
use std::panic::{self, AssertUnwindSafe};

const LIST: &[u8] = b"<plist><string>read</string></plist>";

/// Reads `LIST` when dropped, and records whether that worked
struct ReadsWhenDropped<'a>(&'a Cell<Option<bool>>);

impl Drop for ReadsWhenDropped<'_> {
    fn drop(&mut self) {
        let read = panic::catch_unwind(|| from_bytes::<Value>(LIST));
        self.0.set(Some(matches!(read, Ok(Ok(_)))));
    }
}

/// A read while this thread is panicking works, and later reads still do
#[test]
fn test_a_read_while_unwinding_keeps_later_reads_working() -> Result<()> {
    let read_while_unwinding = Cell::new(None);

    let unwound = panic::catch_unwind(AssertUnwindSafe(|| {
        let _reads = ReadsWhenDropped(&read_while_unwinding);
        panic!("unwinding");
    }));

    assert!(unwound.is_err());
    assert_eq!(read_while_unwinding.get(), Some(true));
    assert_eq!(from_bytes::<Value>(LIST)?, Value::String("read".to_owned()));
    Ok(())
}
