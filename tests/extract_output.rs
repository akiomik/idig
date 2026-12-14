//! Where the idig binary extracts to, given an output directory relative to
//! its current directory

#![cfg(target_os = "macos")]
// The methods in clippy.toml are disallowed in production code only.
#![allow(
    clippy::disallowed_methods,
    reason = "tests use them to set up and inspect files"
)]
// `allow-print-in-tests` in clippy.toml does not reach the `Drop` below.
#![allow(
    clippy::print_stderr,
    reason = "a test may print: a panic there only fails the test (#164)"
)]

use anyhow::{Result, ensure};
use assert_fs::TempDir;
use sea_orm::sqlx::sqlite::SqliteConnectOptions;
use sea_orm::sqlx::{AssertSqlSafe, Connection as _, Executor as _, SqliteConnection, raw_sql};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, Output};

/// The ID that `notes.txt` is stored under in the backup
const FILE_ID: &str = "da4b9237bacccdf19c0760cab7aec4a8359010b0";

/// Creates an unencrypted backup in `dir` that holds `notes.txt`
async fn create_backup(dir: &Path) -> Result<()> {
    let stored = dir.join(&FILE_ID[..2]);
    fs::create_dir_all(&stored)?;
    fs::write(stored.join(FILE_ID), "hello")?;
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(dir.join("Manifest.db"))
            .create_if_missing(true),
    )
    .await?;
    let sql = format!(
        "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, \
         flags INTEGER, file BLOB);
         INSERT INTO Files VALUES ('{FILE_ID}', 'HomeDomain', 'notes.txt', 1, x'');"
    );
    db.execute(raw_sql(AssertSqlSafe(sql))).await?;
    db.close().await?;
    Ok(())
}

/// Runs `idig extract` from the current directory `cwd`, into `output`
/// relative to it, with the options `extra`
fn extract_from(backup: &Path, cwd: &Path, output: &str, extra: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_idig"))
        .current_dir(cwd)
        .arg("extract")
        .arg("--backup-dir")
        .arg(backup)
        .args(["--output", output, "--domain-exact", "HomeDomain"])
        .args(extra)
        .output()?)
}

/// Runs `chmod` with `args` on `path`
fn chmod(args: &[&str], path: &Path) -> Result<()> {
    let status = Command::new("chmod").args(args).arg(path).status()?;
    ensure!(status.success(), "chmod failed");
    Ok(())
}

/// Removes the access control lists of everything in a directory when
/// dropped, so that a test that fails or returns early leaves nothing that
/// cannot be removed
struct Denials<'a>(&'a Path);

impl Drop for Denials<'_> {
    fn drop(&mut self) {
        if let Err(error) = chmod(&["-R", "-N"], self.0) {
            eprintln!("{}: {error:#}", self.0.display());
        }
    }
}

/// `-o . --into-existing` is refused in the backup and extracts outside it,
/// even when a directory above the current directory denies reading its
/// attributes, which resolving `.` by its path would need (#159). So is a
/// new output directory, which is not created in the backup.
#[tokio::test]
async fn test_extract_into_the_current_directory_below_a_denied_directory() -> Result<()> {
    let temp = TempDir::new()?;
    let backup = temp.path().join("backup");
    create_backup(&backup).await?;
    let inside = backup.join("denied").join("cwd");
    let outside = temp.path().join("denied").join("cwd");
    fs::create_dir_all(&inside)?;
    fs::create_dir_all(&outside)?;
    let denials = Denials(temp.path());
    for denied in [backup.join("denied"), temp.path().join("denied")] {
        chmod(&["+a", "everyone deny readattr"], &denied)?;
        ensure!(
            fs::metadata(&denied).is_err_and(|error| error.kind() == ErrorKind::PermissionDenied),
            "reading the attributes of {} is not denied",
            denied.display()
        );
    }

    let refused = extract_from(&backup, &inside, ".", &["--into-existing"]);
    let extracted = extract_from(&backup, &outside, ".", &["--into-existing"]);
    let refused_new = extract_from(&backup, &inside, "new", &[]);
    let extracted_new = extract_from(&backup, &outside, "new", &[]);
    drop(denials);

    let refused = refused?;
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains(&format!(
            "Refusing to extract into the backup being read: . is {} or inside it",
            backup.display()
        )),
        "{stderr}"
    );
    assert_eq!(fs::read_dir(&inside)?.count(), 0);
    let extracted = extracted?;
    assert_eq!(
        extracted.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&extracted.stderr)
    );
    assert_eq!(
        fs::read_to_string(outside.join("HomeDomain/notes.txt"))?,
        "hello"
    );

    let refused_new = refused_new?;
    assert_eq!(refused_new.status.code(), Some(1));
    let refused_stderr = String::from_utf8_lossy(&refused_new.stderr);
    assert!(
        refused_stderr.contains(&format!(
            "Refusing to extract into the backup being read: new is {} or inside it",
            backup.display()
        )),
        "{refused_stderr}"
    );
    assert_eq!(fs::read_dir(&inside)?.count(), 0);
    let extracted_new = extracted_new?;
    assert_eq!(
        extracted_new.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&extracted_new.stderr)
    );
    assert_eq!(
        fs::read_to_string(outside.join("new/HomeDomain/notes.txt"))?,
        "hello"
    );
    Ok(())
}
