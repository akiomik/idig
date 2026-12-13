//! Exit status of the idig binary

// The methods in clippy.toml are disallowed in production code only.
#![allow(
    clippy::disallowed_methods,
    reason = "tests use them to set up and inspect files"
)]

use anyhow::Result;
use assert_fs::TempDir;
use assert_fs::prelude::*;
use rustix::fs::{OFlags, fcntl_setfl};
use sea_orm::sqlx::sqlite::SqliteConnectOptions;
use sea_orm::sqlx::{Connection as _, Executor as _, SqliteConnection, raw_sql};
use std::io::{self, ErrorKind, PipeWriter, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};

/// Returns the writing end of a pipe whose reader has gone, so that writing
/// to it fails with EPIPE, as when `head` has read the lines it wants
///
/// On macOS, Rust creates a pipe before it marks its ends to be closed on
/// `exec`, so a child that another test starts in between keeps the reader.
/// Writing to such a pipe works, so this checks that it fails, and otherwise
/// tries another pipe. Once no process has the reader, none can get it.
fn closed_pipe() -> io::Result<PipeWriter> {
    loop {
        let (reader, mut writer) = io::pipe()?;
        drop(reader);
        match writer.write(b"x") {
            Err(error) if error.kind() == ErrorKind::BrokenPipe => return Ok(writer),
            Err(error) => return Err(error),
            Ok(_) => {}
        }
    }
}

/// An error still exits with 1 when it cannot be written, as when Rust prints
/// an error returned from `main`, rather than with a panic's 101
#[test]
fn test_error_exits_with_1_when_stderr_is_closed() -> io::Result<()> {
    let backup = TempDir::new().map_err(io::Error::other)?;

    let status = Command::new(env!("CARGO_BIN_EXE_idig"))
        .arg("search")
        .arg("--backup-dir")
        .arg(backup.path())
        .args(["--domain-contains", "Home"])
        .stdout(Stdio::null())
        .stderr(closed_pipe()?)
        .status()?;

    assert_eq!(status.code(), Some(1));
    Ok(())
}

/// Creates an unencrypted backup in `dir` whose Manifest.db lists one file
async fn create_backup(dir: &Path) -> Result<()> {
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(dir.join("Manifest.db"))
            .create_if_missing(true),
    )
    .await?;
    db.execute(raw_sql(
        "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, \
         flags INTEGER, file BLOB);
         INSERT INTO Files VALUES \
         ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'HomeDomain', 'notes.txt', 1, x'');",
    ))
    .await?;
    db.close().await?;
    Ok(())
}

/// When the reader of stdout has gone, as in `idig search … | head -1`, the
/// rest of the results is dropped and the search ends as it would have,
/// rather than with a panic's 101 (#164)
#[tokio::test]
async fn test_search_exits_with_0_when_stdout_is_closed() -> Result<()> {
    let backup = TempDir::new()?;
    create_backup(backup.path()).await?;

    let output = Command::new(env!("CARGO_BIN_EXE_idig"))
        .arg("search")
        .arg("--backup-dir")
        .arg(backup.path())
        .args(["--domain-contains", "Home"])
        .stdout(closed_pipe()?)
        .output()?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(stderr, "");
    Ok(())
}

/// Returns a folder of backups holding one whose Info.plist cannot be read,
/// which `list` warns about
fn backups_with_a_broken_one() -> Result<TempDir> {
    let root = TempDir::new()?;
    root.child("00008140-001234567890801E")
        .child("Info.plist")
        .write_str("not a property list")?;
    Ok(root)
}

/// `list` shows the backups it can read on stdout, warns about the others on
/// stderr, and exits with 0
#[test]
fn test_list_warns_about_a_backup_it_cannot_read() -> Result<()> {
    let root = backups_with_a_broken_one()?;

    let output = Command::new(env!("CARGO_BIN_EXE_idig"))
        .arg("list")
        .arg("--backups-root")
        .arg(root.path())
        .output()?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "No backups found.\n"
    );
    assert!(
        stderr.starts_with("Warning: could not read the backup in "),
        "{stderr}"
    );
    Ok(())
}

/// A backup whose Info.plist makes `plist` panic is warned about like any
/// other that cannot be read, and the others are still listed (#174). The
/// warning gives the panic's message, and Rust's own report of the panic is
/// left out.
#[test]
fn test_list_warns_about_a_backup_that_plist_panics_on() -> Result<()> {
    let root = TempDir::new()?;
    root.child("00008140-001234567890801E")
        .child("Info.plist")
        .write_str("<plist><dict><key>Last Backup Date</key><date>9999-12-31T23:59:59-01:00</date></dict></plist>")?;
    root.child("00008140-00123456789A801E")
        .child("Info.plist")
        .write_str(
            "<plist><dict>\
             <key>Device Name</key><string>Healthy iPhone</string>\
             <key>Last Backup Date</key><date>2024-01-15T10:30:00Z</date>\
             <key>Product Name</key><string>iPhone16,1</string>\
             <key>Unique Identifier</key><string>00008140-00123456789A801E</string>\
             </dict></plist>",
        )?;

    let output = Command::new(env!("CARGO_BIN_EXE_idig"))
        .arg("list")
        .arg("--backups-root")
        .arg(root.path())
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stdout.contains("Healthy iPhone"), "{stdout}");
    assert!(!stdout.contains("00008140-001234567890801E"), "{stdout}");
    // All of stderr, with the folder of backups in place of its path, which
    // could hold any of the words checked here. The panic's message is the
    // message of `time`, which panics for `plist`.
    assert_eq!(
        stderr.replace(&root.path().display().to_string(), "<root>"),
        "Warning: could not read the backup in <root>/00008140-001234567890801E: Failed to \
         parse Info.plist file: <root>/00008140-001234567890801E/Info.plist: Failed to parse \
         plist content: The property list holds something that `plist` panics on (local \
         datetime out of valid range), as a crafted one can, to crash idig\n"
    );
    Ok(())
}

/// When the reader of stderr has gone, warnings are dropped and the command
/// ends as it would have, rather than with a panic's 101 (#164)
#[test]
fn test_list_exits_with_0_when_stderr_is_closed() -> Result<()> {
    let root = backups_with_a_broken_one()?;

    let status = Command::new(env!("CARGO_BIN_EXE_idig"))
        .arg("list")
        .arg("--backups-root")
        .arg(root.path())
        .stdout(Stdio::null())
        .stderr(closed_pipe()?)
        .status()?;

    assert_eq!(status.code(), Some(0));
    Ok(())
}

/// Writes to `writer` until it is full, `size` bytes at a time
fn fill(writer: &mut PipeWriter, size: usize) -> io::Result<()> {
    let bytes = vec![0; size];
    loop {
        match writer.write(&bytes) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

/// Other failures to write to stdout, such as a full disk, are errors (#164)
///
/// Here stdout is a pipe that is full and does not wait for its reader, so
/// writing to it fails with EAGAIN.
#[test]
fn test_list_fails_when_stdout_cannot_be_written() -> Result<()> {
    let root = TempDir::new()?;
    let (reader, mut writer) = io::pipe()?;
    fcntl_setfl(&writer, OFlags::NONBLOCK)?;
    // Byte by byte at the end, so that not even a short line fits.
    fill(&mut writer, 4096)?;
    fill(&mut writer, 1)?;

    let output = Command::new(env!("CARGO_BIN_EXE_idig"))
        .arg("list")
        .arg("--backups-root")
        .arg(root.path())
        .stdout(writer)
        .output()?;
    drop(reader);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("Error: Failed to write to stdout\n"),
        "{stderr}"
    );
    Ok(())
}
