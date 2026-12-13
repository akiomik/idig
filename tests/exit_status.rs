//! Exit status of the idig binary

use assert_fs::TempDir;
use std::io;
use std::process::{Command, Stdio};

/// An error still exits with 1 when it cannot be written, as when Rust prints
/// an error returned from `main`, rather than with a panic's 101
#[test]
fn test_error_exits_with_1_when_stderr_is_closed() -> io::Result<()> {
    let backup = TempDir::new().map_err(io::Error::other)?;
    let (reader, writer) = io::pipe()?;
    // With no reader left, writing to the pipe fails with EPIPE.
    drop(reader);

    let status = Command::new(env!("CARGO_BIN_EXE_idig"))
        .arg("search")
        .arg("--backup-dir")
        .arg(backup.path())
        .args(["--domain-contains", "Home"])
        .stdout(Stdio::null())
        .stderr(writer)
        .status()?;

    assert_eq!(status.code(), Some(1));
    Ok(())
}
