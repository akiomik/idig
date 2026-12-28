//! How idig reads the paths given as `--backup-dir` and `--output`

// The methods in clippy.toml are disallowed in production code only.
#![allow(
    clippy::disallowed_methods,
    reason = "tests use them to set up and inspect files"
)]

use anyhow::Result;
use assert_fs::TempDir;
use rusqlite::Connection;
use std::fs;
use std::path::Path;
use std::process::Command;

/// Creates a backup in `dir` whose Manifest.db lists one file, `name`, in
/// `HomeDomain`
fn create_backup(dir: &Path, name: &str) -> Result<()> {
    fs::create_dir_all(dir)?;
    let db = Connection::open(dir.join("Manifest.db"))?;
    db.execute_batch(&format!(
        "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, \
         flags INTEGER, file BLOB);
         INSERT INTO Files VALUES \
         ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'HomeDomain', '{name}', 1, x'');"
    ))?;
    db.close().map_err(|(_, error)| error)?;
    Ok(())
}

/// A relative `--backup-dir` is a path, even one that reads as a URL:
/// `file:backup?old` is the directory of that name in the current directory,
/// not `backup` with a query (#117, #119, #121)
#[test]
fn test_search_reads_a_relative_backup_dir_that_reads_as_a_url() -> Result<()> {
    let cwd = TempDir::new()?;
    create_backup(&cwd.path().join("file:backup?old"), "intended.txt")?;
    create_backup(&cwd.path().join("backup"), "decoy.txt")?;

    let output = Command::new(env!("CARGO_BIN_EXE_idig"))
        .current_dir(cwd.path())
        .args([
            "search",
            "-b",
            "file:backup?old",
            "--domain-contains",
            "Home",
        ])
        .output()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stdout.contains("intended.txt"), "{stdout}");
    assert!(!stdout.contains("decoy.txt"), "{stdout}");
    Ok(())
}

/// `extract` reads a leading `~` in `--output` as your home directory, as
/// the other options that take a path do: a shell leaves it as it is in
/// `--output=~/out`
#[test]
fn test_extract_expands_a_tilde_in_output() -> Result<()> {
    let temp = TempDir::new()?;
    let home = temp.path().join("home");
    let cwd = temp.path().join("cwd");
    fs::create_dir(&home)?;
    fs::create_dir(&cwd)?;
    create_backup(&temp.path().join("backup"), "notes.txt")?;

    // The output directory is created also when no file matches.
    let output = Command::new(env!("CARGO_BIN_EXE_idig"))
        .current_dir(&cwd)
        .env("HOME", &home)
        .args(["extract", "--backup-dir", "../backup", "--output=~/out"])
        .args(["--domain-exact", "NoSuchDomain"])
        .output()?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(home.join("out").is_dir());
    assert_eq!(fs::read_dir(&cwd)?.count(), 0);
    Ok(())
}
