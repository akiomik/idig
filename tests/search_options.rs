//! Which files the search options of `search` and `extract` choose

// The methods in clippy.toml are disallowed in production code only.
#![allow(
    clippy::disallowed_methods,
    reason = "tests use them to set up and inspect files"
)]

use anyhow::Result;
use assert_fs::TempDir;
use rusqlite::Connection;
use std::process::Command;

/// Search options, and how many of the entries that the test lists they
/// choose
const CASES: [(&[&str], usize); 6] = [
    (&["--domain-exact", "AppDomain-a"], 2),
    (&["--domain-contains", "Domain-a"], 4),
    (&["--path-exact", "Documents"], 2),
    (&["--path-contains", "Documents"], 3),
    (
        &[
            "--domain-exact",
            "AppDomain-a",
            "--path-contains",
            "Documents",
        ],
        1,
    ),
    (
        &[
            "--domain-exact",
            "AppDomain-a",
            "--path-contains",
            "Documents",
            "--or",
        ],
        4,
    ),
];

/// Each option matches as its name says, and several must all match unless
/// `--or` is given
///
/// The entries are directories, which `extract` counts as skipped, so that
/// the backup needs no data.
#[test]
fn test_search_options_choose_the_files_they_name() -> Result<()> {
    let backup = TempDir::new()?;
    let db = Connection::open(backup.path().join("Manifest.db"))?;
    db.execute_batch(
        "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, \
         flags INTEGER, file BLOB);
         INSERT INTO Files VALUES \
         ('0000000000000000000000000000000000000001', 'AppDomain-a', 'Documents', 2, x''), \
         ('0000000000000000000000000000000000000002', 'AppDomain-a', 'Library', 2, x''), \
         ('0000000000000000000000000000000000000003', 'AppDomain-ab', 'Documents', 2, x''), \
         ('0000000000000000000000000000000000000004', 'AppDomain-ab', 'Documents/b', 2, x''), \
         ('0000000000000000000000000000000000000005', 'HomeDomain', 'Library', 2, x'');",
    )?;
    db.close().map_err(|(_, error)| error)?;
    let outputs = TempDir::new()?;

    for (case, (options, expected)) in CASES.into_iter().enumerate() {
        let search = Command::new(env!("CARGO_BIN_EXE_idig"))
            .args(["search", "--backup-dir"])
            .arg(backup.path())
            .args(options)
            .output()?;
        let found = String::from_utf8_lossy(&search.stdout);
        assert!(
            found.starts_with(&format!("Found {expected} file(s):")),
            "{options:?}: {found}"
        );

        let extract = Command::new(env!("CARGO_BIN_EXE_idig"))
            .args(["extract", "--backup-dir"])
            .arg(backup.path())
            .arg("--output")
            .arg(outputs.path().join(case.to_string()))
            .args(options)
            .output()?;
        let summary = String::from_utf8_lossy(&extract.stdout);
        let skipped = summary
            .lines()
            .find(|line| line.contains("Skipped"))
            .and_then(|line| line.split('│').nth(2))
            .map(str::trim);
        assert_eq!(
            skipped,
            Some(expected.to_string().as_str()),
            "{options:?}: {summary}"
        );
    }
    Ok(())
}
