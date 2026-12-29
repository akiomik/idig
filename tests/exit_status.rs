//! Exit status of the idig binary

// The methods in clippy.toml are disallowed in production code only.
#![allow(
    clippy::disallowed_methods,
    reason = "tests use them to set up and inspect files"
)]

use anyhow::Result;
use assert_fs::TempDir;
use assert_fs::prelude::*;
use plist::{Dictionary, Uid, Value};
use rusqlite::Connection;
use rustix::fs::{OFlags, fcntl_setfl};
use std::fmt::Write as _;
use std::fs::{File, read_to_string};
use std::io::{self, ErrorKind, PipeWriter, Write as _};
use std::path::Path;
use std::process::{Command, Output, Stdio};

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

/// The file ID of `notes.txt` in `HomeDomain`
const NOTES_ID: &str = "da4b9237bacccdf19c0760cab7aec4a8359010b0";

/// The file ID of the directory `Library` in `HomeDomain`
const LIBRARY_ID: &str = "1111111111111111111111111111111111111111";

/// Creates an unencrypted backup in `dir` whose Manifest.db lists `rows`, as
/// SQL values of `(fileID, domain, relativePath, flags, file)`
fn create_backup_listing(dir: &Path, rows: &str) -> Result<()> {
    let db = Connection::open(dir.join("Manifest.db"))?;
    db.execute_batch(&format!(
        "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, \
         flags INTEGER, file BLOB);
         INSERT INTO Files VALUES {rows};"
    ))?;
    db.close().map_err(|(_, error)| error)?;
    Ok(())
}

/// Returns, as an SQL blob, a `file` column that records `size` as the
/// file's length, laid out as in a real backup: a keyed archive whose root
/// object is an `MBFile`
fn file_column(size: u64) -> Result<String> {
    let mut root = Dictionary::new();
    root.insert("Size".to_owned(), Value::Integer(size.into()));
    root.insert("Mode".to_owned(), Value::Integer(0o100_644.into()));
    root.insert("$class".to_owned(), Value::Uid(Uid::new(2)));
    let mut class = Dictionary::new();
    class.insert("$classname".to_owned(), Value::String("MBFile".to_owned()));
    class.insert(
        "$classes".to_owned(),
        Value::Array(vec![
            Value::String("MBFile".to_owned()),
            Value::String("NSObject".to_owned()),
        ]),
    );
    let mut top = Dictionary::new();
    top.insert("root".to_owned(), Value::Uid(Uid::new(1)));
    let mut archive = Dictionary::new();
    archive.insert(
        "$archiver".to_owned(),
        Value::String("NSKeyedArchiver".to_owned()),
    );
    archive.insert("$version".to_owned(), Value::Integer(100_000.into()));
    archive.insert("$top".to_owned(), Value::Dictionary(top));
    archive.insert(
        "$objects".to_owned(),
        Value::Array(vec![
            Value::String("$null".to_owned()),
            Value::Dictionary(root),
            Value::Dictionary(class),
        ]),
    );
    let mut bytes = Vec::new();
    plist::to_writer_binary(&mut bytes, &Value::Dictionary(archive))?;
    let mut blob = String::from("x'");
    for byte in bytes {
        write!(blob, "{byte:02x}")?;
    }
    blob.push('\'');
    Ok(blob)
}

/// Creates an unencrypted backup in `dir` whose Manifest.db lists one file,
/// `notes.txt`, without its data
fn create_backup(dir: &Path) -> Result<()> {
    create_backup_listing(
        dir,
        &format!("('{NOTES_ID}', 'HomeDomain', 'notes.txt', 1, x'')"),
    )
}

/// Runs `idig extract` on all of `backup`'s files in `HomeDomain`, into
/// `output`, with the options `extra`
///
/// Without backtraces, which CI turns on, the error is all of stderr.
fn extract_home_domain(backup: &Path, output: &Path, extra: &[&str]) -> io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_idig"))
        .env_remove("RUST_BACKTRACE")
        .env_remove("RUST_LIB_BACKTRACE")
        .arg("extract")
        .arg("--backup-dir")
        .arg(backup)
        .arg("--output")
        .arg(output)
        .args(["--domain-exact", "HomeDomain"])
        .args(extra)
        .output()
}

/// Returns the count in the row `name` of the table of counts that `extract`
/// shows
fn count<'a>(stdout: &'a str, name: &str) -> Option<&'a str> {
    stdout.lines().find_map(|line| {
        let cells: Vec<&str> = line
            .split('│')
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .collect();
        match cells.as_slice() {
            [row, count] if *row == name => Some(*count),
            _ => None,
        }
    })
}

/// `extract` extracts the files it can, shows the ones it could not, and
/// then exits with 1, so that a script can tell that the extraction is
/// incomplete (#151)
#[test]
fn test_extract_exits_with_1_when_files_fail() -> Result<()> {
    let backup = TempDir::new()?;
    let escaping = "0000000000000000000000000000000000000000";
    create_backup_listing(
        backup.path(),
        &format!(
            "('{NOTES_ID}', 'HomeDomain', 'notes.txt', 1, x''), \
             ('{escaping}', 'HomeDomain', '../escaping.txt', 1, x'')"
        ),
    )?;
    backup
        .child(&NOTES_ID[..2])
        .child(NOTES_ID)
        .write_str("notes")?;
    backup
        .child(&escaping[..2])
        .child(escaping)
        .write_str("escaping")?;
    let temp = TempDir::new()?;
    let output = temp.path().join("out");

    let result = extract_home_domain(backup.path(), &output, &[])?;

    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{stdout}{stderr}");
    assert_eq!(
        read_to_string(output.join("HomeDomain/notes.txt"))?,
        "notes"
    );
    assert_eq!(count(&stdout, "Extracted"), Some("1"), "{stdout}");
    assert_eq!(count(&stdout, "Errors"), Some("1"), "{stdout}");
    assert!(stdout.contains("../escaping.txt"), "{stdout}");
    assert_eq!(
        stderr,
        "Error: 1 file(s) could not be extracted; see the errors above\n"
    );
    Ok(())
}

/// Files that the backup rightly holds no data for, a directory and an empty
/// file, are skipped and do not fail the extraction (#151)
#[test]
fn test_extract_exits_with_0_when_files_are_only_skipped() -> Result<()> {
    let backup = TempDir::new()?;
    create_backup_listing(
        backup.path(),
        &format!(
            "('{NOTES_ID}', 'HomeDomain', 'notes.txt', 1, {}), \
             ('{LIBRARY_ID}', 'HomeDomain', 'Library', 2, x'')",
            file_column(0)?
        ),
    )?;
    let temp = TempDir::new()?;

    let result = extract_home_domain(backup.path(), &temp.path().join("out"), &[])?;

    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(0), "{stdout}{stderr}");
    assert_eq!(count(&stdout, "Skipped"), Some("2"), "{stdout}");
    assert_eq!(count(&stdout, "Errors"), Some("0"), "{stdout}");
    assert_eq!(stderr, "");
    Ok(())
}

/// A file that the backup holds no data for, although its metadata records
/// a size, is an error, so that a script can tell that the backup, and so
/// the extraction, is incomplete (#178)
#[test]
fn test_extract_exits_with_1_when_data_is_missing() -> Result<()> {
    let backup = TempDir::new()?;
    create_backup_listing(
        backup.path(),
        &format!(
            "('{NOTES_ID}', 'HomeDomain', 'notes.txt', 1, {})",
            file_column(5)?
        ),
    )?;
    let temp = TempDir::new()?;

    let result = extract_home_domain(backup.path(), &temp.path().join("out"), &[])?;

    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{stdout}{stderr}");
    assert_eq!(count(&stdout, "Skipped"), Some("0"), "{stdout}");
    assert_eq!(count(&stdout, "Errors"), Some("1"), "{stdout}");
    assert!(stdout.contains("notes.txt"), "{stdout}");
    assert!(stdout.contains("5 bytes"), "{stdout}");
    Ok(())
}

/// `extract` writes into a new output directory, and refuses one that
/// already exists unless `--into-existing` is given (#200)
#[test]
fn test_extract_writes_into_an_existing_directory_only_when_told() -> Result<()> {
    let backup = TempDir::new()?;
    create_backup_listing(
        backup.path(),
        &format!("('{NOTES_ID}', 'HomeDomain', 'notes.txt', 1, x'')"),
    )?;
    backup
        .child(&NOTES_ID[..2])
        .child(NOTES_ID)
        .write_str("notes")?;
    let output = TempDir::new()?;
    // Where the extraction would write `notes.txt`, in its domain's directory
    let destination = output.path().join("HomeDomain/notes.txt");
    output.child("HomeDomain/notes.txt").write_str("earlier")?;

    let refused = extract_home_domain(backup.path(), output.path(), &[])?;

    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert_eq!(
        stderr,
        format!(
            "Error: Output directory already exists: {}; name a new one, or pass \
             --into-existing to write into it\n",
            output.path().display()
        )
    );
    assert_eq!(read_to_string(&destination)?, "earlier");

    let written = extract_home_domain(backup.path(), output.path(), &["--into-existing"])?;

    let written_stdout = String::from_utf8_lossy(&written.stdout);
    let written_stderr = String::from_utf8_lossy(&written.stderr);
    assert_eq!(
        written.status.code(),
        Some(0),
        "{written_stdout}{written_stderr}"
    );
    assert_eq!(read_to_string(&destination)?, "notes");
    Ok(())
}

/// When the reader of stdout has gone, as in `idig search … | head -1`, the
/// rest of the results is dropped and the search ends as it would have,
/// rather than with a panic's 101 (#164)
#[test]
fn test_search_exits_with_0_when_the_reader_of_stdout_has_gone() -> Result<()> {
    let backup = TempDir::new()?;
    create_backup(backup.path())?;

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

/// Asserts that `output` is of a run that failed only because it could not
/// write to stdout
fn assert_stdout_failed(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("Error: Failed to write to stdout\n"),
        "{stderr}"
    );
}

/// With stdout closed, as by `>&-`, the results are thrown away and `list`
/// exits with 0, as with `>/dev/null`
///
/// Rust opens `/dev/null` in place of a closed stdout before `main`, for
/// reading and writing. idig cannot tell that from a stdout that a service
/// has set to `/dev/null` on purpose, so it takes it as one (#172). Should
/// Rust stop doing so, writing would fail with EBADF, and `list` with it.
#[test]
fn test_list_exits_with_0_when_stdout_is_closed() -> Result<()> {
    let root = TempDir::new()?;

    // The shell closes stdout for idig, which `Command` has no way to do.
    let output = Command::new("/bin/sh")
        .args(["-c", r#"exec "$0" list --backups-root "$1" >&-"#])
        .arg(env!("CARGO_BIN_EXE_idig"))
        .arg(root.path())
        .output()?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(stderr, "");
    Ok(())
}

/// With stdout open only for reading, as by `1</dev/null`, the results are
/// lost, so `list` fails rather than exit with 0 (#172)
#[test]
fn test_list_fails_when_stdout_is_read_only() -> Result<()> {
    let root = TempDir::new()?;

    let output = Command::new(env!("CARGO_BIN_EXE_idig"))
        .arg("list")
        .arg("--backups-root")
        .arg(root.path())
        .stdout(File::open("/dev/null")?)
        .output()?;

    assert_stdout_failed(&output);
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

    assert_stdout_failed(&output);
    Ok(())
}

/// `device backup` does not go on without checking a relative output against
/// Finder's backup directory when the current directory is gone
///
/// No device has the UDID, so that none is backed up even without the check.
#[test]
fn test_device_backup_fails_when_the_current_directory_is_gone() -> Result<()> {
    let home = TempDir::new()?;
    let gone = home.child("gone");
    gone.create_dir_all()?;

    let output = Command::new("/bin/sh")
        .args([
            "-c",
            r#"cd "$1" && rmdir "$1" && exec "$2" device backup -o new --udid none"#,
            "sh",
        ])
        .arg(gone.path())
        .arg(env!("CARGO_BIN_EXE_idig"))
        .env("HOME", home.path())
        .output()?;

    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("The current directory cannot be read"),
        "{stderr}"
    );
    assert_eq!(output.status.code(), Some(1));
    Ok(())
}
