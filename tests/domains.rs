//! What `idig domains` prints, and its exit status

// The methods in clippy.toml are disallowed in production code only.
#![allow(
    clippy::disallowed_methods,
    reason = "tests use them to set up and inspect files"
)]

use anyhow::Result;
use assert_fs::TempDir;
use pretty_assertions::assert_eq;
use rusqlite::Connection;
use std::path::Path;
use std::process::{Command, Output};

/// Creates an unencrypted backup in `dir` whose Manifest.db `sql` sets up
fn create_backup(dir: &Path, sql: &str) -> Result<()> {
    let db = Connection::open(dir.join("Manifest.db"))?;
    db.execute_batch(sql)?;
    db.close().map_err(|(_, error)| error)?;
    Ok(())
}

/// Runs `idig domains` on `backup`
///
/// Without backtraces, which CI turns on, an error is all of stderr.
fn domains(backup: &Path) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_idig"))
        .env_remove("RUST_BACKTRACE")
        .env_remove("RUST_LIB_BACKTRACE")
        .arg("domains")
        .arg("--backup-dir")
        .arg(backup)
        .output()?)
}

/// The domains go to stdout, and a row that holds no valid file is warned
/// about on stderr, as `search` does
#[test]
fn test_domains_lists_domains_and_warns_about_invalid_rows() -> Result<()> {
    let backup = TempDir::new()?;
    create_backup(
        backup.path(),
        "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, \
         flags INTEGER, file BLOB);
         INSERT INTO Files VALUES \
         ('0000000000000000000000000000000000000001', 'HomeDomain', 'Library', 2, x''), \
         ('0000000000000000000000000000000000000002', 'AppDomain-a', 'Documents', 2, x''), \
         ('0000000000000000000000000000000000000003', 'HomeDomain', 'Library/a', 1, x''), \
         ('0000000000000000000000000000000000000004', 'HomeDomain', NULL, 1, x'');",
    )?;

    let output = domains(backup.path())?;

    assert_eq!(
        String::from_utf8(output.stdout)?,
        "Found 2 domain(s):
╭─────────────┬───────╮
│ Domain      │ Files │
├─────────────┼───────┤
│ AppDomain-a │ 1     │
│ HomeDomain  │ 2     │
╰─────────────┴───────╯
"
    );
    let warnings = String::from_utf8(output.stderr)?;
    assert!(
        warnings.starts_with("Warning: skipped a row of Manifest.db with file ID"),
        "{warnings}"
    );
    assert_eq!(warnings.lines().count(), 1, "{warnings}");
    assert_eq!(output.status.code(), Some(0));
    Ok(())
}

/// A file list that cannot be read is an error, not a backup without domains
#[test]
fn test_domains_fails_without_a_file_list() -> Result<()> {
    let backup = TempDir::new()?;
    create_backup(backup.path(), "CREATE TABLE Other (id INTEGER);")?;

    let output = domains(backup.path())?;

    assert_eq!(String::from_utf8(output.stdout)?, "");
    let error = String::from_utf8(output.stderr)?;
    assert!(error.contains("no such table: Files"), "{error}");
    assert_eq!(output.status.code(), Some(1));
    Ok(())
}
