//! Access control lists that deny reading the attributes of files, for tests
//! of what still works then
#![cfg(target_os = "macos")]

use anyhow::Result;
use std::fs;
use std::path::Path;
use std::process::Command;

/// Denies `rights`, which include reading attributes, on the file or link
/// at `path` itself, even to its owner
///
/// `chmod` opens a pipe, which blocks, so a pipe is given the denial
/// through its directory instead.
pub fn deny(path: &Path, rights: &str) -> Result<()> {
    let status = Command::new("chmod")
        .args(["-h", "+a", &format!("everyone deny {rights}")])
        .arg(path)
        .status()?;
    anyhow::ensure!(status.success(), "chmod failed");
    anyhow::ensure!(fs::symlink_metadata(path).is_err(), "still readable");
    Ok(())
}

/// Allows reading the attributes of everything in `dir` again
pub fn allow_attributes(dir: &Path) -> Result<()> {
    let status = Command::new("chmod").args(["-R", "-N"]).arg(dir).status()?;
    anyhow::ensure!(status.success(), "chmod failed");
    Ok(())
}

/// Allows reading the attributes of everything in a directory again when
/// dropped, so that a test that fails or returns early leaves nothing that
/// cannot be removed
pub struct Denials<'a>(pub &'a Path);

impl Drop for Denials<'_> {
    fn drop(&mut self) {
        if let Err(error) = allow_attributes(self.0) {
            eprintln!("{}: {error:#}", self.0.display());
        }
    }
}
