//! How idig reads the path given as `--backup-dir`

// The methods in clippy.toml are disallowed in production code only.
#![allow(
    clippy::disallowed_methods,
    reason = "tests use them to set up and inspect files"
)]

use anyhow::Result;
use assert_fs::TempDir;
use sea_orm::sqlx::sqlite::SqliteConnectOptions;
use sea_orm::sqlx::{AssertSqlSafe, Connection as _, Executor as _, SqliteConnection, raw_sql};
use std::fs;
use std::path::Path;
use std::process::Command;

/// Creates a backup in `dir` whose Manifest.db lists one file, `name`, in
/// `HomeDomain`
async fn create_backup(dir: &Path, name: &str) -> Result<()> {
    fs::create_dir_all(dir)?;
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(dir.join("Manifest.db"))
            .create_if_missing(true),
    )
    .await?;
    db.execute(raw_sql(AssertSqlSafe(format!(
        "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, \
         flags INTEGER, file BLOB);
         INSERT INTO Files VALUES \
         ('da4b9237bacccdf19c0760cab7aec4a8359010b0', 'HomeDomain', '{name}', 1, x'');"
    ))))
    .await?;
    db.close().await?;
    Ok(())
}

/// A relative `--backup-dir` is a path, even one that reads as a URL:
/// `file:backup?old` is the directory of that name in the current directory,
/// not `backup` with a query (#117, #119, #121)
#[tokio::test]
async fn test_search_reads_a_relative_backup_dir_that_reads_as_a_url() -> Result<()> {
    let cwd = TempDir::new()?;
    create_backup(&cwd.path().join("file:backup?old"), "intended.txt").await?;
    create_backup(&cwd.path().join("backup"), "decoy.txt").await?;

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
