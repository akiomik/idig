//! What `idig domains` prints, and its exit status

// The methods in clippy.toml are disallowed in production code only.
#![allow(
    clippy::disallowed_methods,
    reason = "tests use them to set up and inspect files"
)]

use anyhow::Result;
use assert_fs::TempDir;
use plist::{Dictionary, Value};
use pretty_assertions::assert_eq;
use rusqlite::Connection;
use std::fs::write;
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
╭─────┬─────────────┬───────╮
│ App │ Domain      │ Files │
├─────┼─────────────┼───────┤
│     │ AppDomain-a │ 1     │
│     │ HomeDomain  │ 2     │
╰─────┴─────────────┴───────╯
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

/// An app is named as `Info.plist` does. When the names cannot be read, the
/// domains are still listed, but the command fails.
#[test]
fn test_domains_names_apps_and_fails_when_it_cannot() -> Result<()> {
    let backup = TempDir::new()?;
    create_backup(
        backup.path(),
        "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, \
         flags INTEGER, file BLOB);
         INSERT INTO Files VALUES \
         ('0000000000000000000000000000000000000001', 'AppDomain-a', 'Documents', 2, x''), \
         ('0000000000000000000000000000000000000002', 'AppDomainGroup-a', 'Library', 2, x'');",
    )?;
    let table = |name: &str| {
        format!(
            "Found 2 domain(s):
╭─{0}─┬──────────────────┬───────╮
│ {1:<2$} │ Domain           │ Files │
├─{0}─┼──────────────────┼───────┤
│ {name:<2$} │ AppDomain-a      │ 1     │
│ {3:<2$} │ AppDomainGroup-a │ 1     │
╰─{0}─┴──────────────────┴───────╯
",
            "─".repeat(name.len().max(3)),
            "App",
            name.len().max(3),
            "",
        )
    };
    let info = |metadata: &[u8]| -> Result<Vec<u8>> {
        let mut app = Dictionary::new();
        app.insert("iTunesMetadata".to_owned(), Value::Data(metadata.to_vec()));
        let mut apps = Dictionary::new();
        apps.insert("a".to_owned(), Value::Dictionary(app));
        let mut root = Dictionary::new();
        root.insert("Applications".to_owned(), Value::Dictionary(apps));
        let mut bytes = Vec::new();
        plist::to_writer_binary(&mut bytes, &Value::Dictionary(root))?;
        Ok(bytes)
    };
    let named = b"<plist><dict><key>itemName</key><string>Example</string></dict></plist>";

    for (list, name, error) in [
        (info(named)?, "Example", None),
        (
            info(b"damaged")?,
            "",
            Some("The names of 1 app(s) in Info.plist could not be read"),
        ),
        (
            b"damaged".to_vec(),
            "",
            Some("The names of the apps could not be read"),
        ),
    ] {
        write(backup.path().join("Info.plist"), list)?;

        let output = domains(backup.path())?;

        assert_eq!(String::from_utf8(output.stdout)?, table(name));
        let stderr = String::from_utf8(output.stderr)?;
        assert_eq!(stderr.is_empty(), error.is_none(), "{stderr}");
        assert!(stderr.contains(error.unwrap_or_default()), "{stderr}");
        assert_eq!(output.status.code(), Some(i32::from(error.is_some())));
    }
    Ok(())
}
