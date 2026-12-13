//! Writing files below an output directory without following links in it
//!
//! `extract` and `device pull` write files at paths that a backup or a device
//! chose. An output directory may be reused, or overlap the backup, so it may
//! hold symbolic links or hard links that someone else placed there. These
//! helpers keep the writes inside it:
//!
//! - Directories are created one at a time, and a symbolic link below the
//!   output directory is refused rather than followed.
//! - Each file is written to a new temporary file next to its destination,
//!   which is then moved into place. A link or hard link at the destination
//!   is replaced, not written through, and a failed write keeps an earlier
//!   copy.

use anyhow::{Context as _, Result};
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process;

/// How many temporary names to try before giving up on a file
const PARTIAL_NAME_ATTEMPTS: u32 = 100;

/// Creates `dir` and its missing parents below `output_dir`, one at a time
///
/// Symbolic links below `output_dir` are refused rather than followed, so a
/// link placed in a reused output directory cannot redirect writes outside
/// it. `output_dir` itself may be a link. A directory whose attributes cannot
/// be read, for example because an access control list denies it, is refused
/// too: whether it is a link cannot be checked.
pub fn create_dirs_below(output_dir: &Path, dir: &Path) -> Result<()> {
    let relative = dir
        .strip_prefix(output_dir)
        .with_context(|| format!("{} is outside {}", dir.display(), output_dir.display()))?;
    let mut current = output_dir.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => ensure_real_dir(&current, &metadata)?,
            Err(error) if error.kind() == ErrorKind::NotFound => match fs::create_dir(&current) {
                Ok(()) => {}
                // Another run into the same output created it in the meantime.
                Err(create_error) if create_error.kind() == ErrorKind::AlreadyExists => {
                    let metadata = fs::symlink_metadata(&current)
                        .with_context(|| format!("Failed to check {}", current.display()))?;
                    ensure_real_dir(&current, &metadata)?;
                }
                Err(create_error) => {
                    return Err(create_error).with_context(|| {
                        format!("Failed to create directory: {}", current.display())
                    });
                }
            },
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to check {}", current.display()));
            }
        }
    }
    Ok(())
}

/// Fails unless `metadata`, read without following links, is a directory's
fn ensure_real_dir(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    if metadata.file_type().is_symlink() {
        anyhow::bail!(
            "Refusing to follow a symbolic link in the output directory: {}",
            path.display()
        );
    }
    if !metadata.is_dir() {
        anyhow::bail!("Not a directory: {}", path.display());
    }
    Ok(())
}

/// Creates an empty temporary file next to `destination` and returns its path
///
/// The file is created exclusively, so it never replaces an existing file,
/// and only this process writes to it. Move it into place with
/// [`fs::rename`], which replaces a link at `destination` instead of
/// following it, and remove it if writing fails.
pub fn create_partial_file(destination: &Path) -> Result<PathBuf> {
    let pid = process::id();
    for attempt in 0..PARTIAL_NAME_ATTEMPTS {
        let path = partial_path(destination, pid, attempt);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to create temporary file: {}", path.display())
                });
            }
        }
    }
    Err(anyhow::anyhow!(
        "Failed to find a free temporary name next to {}",
        destination.display()
    ))
}

/// Returns a temporary path next to `destination`, unique to process `pid`
/// and `attempt`
///
/// The name is short, so it fits wherever the destination's name fits.
pub fn partial_path(destination: &Path, pid: u32, attempt: u32) -> PathBuf {
    destination.with_file_name(format!(".idig-partial-{pid}-{attempt}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_fs::TempDir;
    use pretty_assertions::assert_eq;

    #[test]
    fn test_partial_path() {
        assert_eq!(
            partial_path(Path::new("/tmp/out/DCIM/IMG_0001.HEIC"), 42, 3),
            PathBuf::from("/tmp/out/DCIM/.idig-partial-42-3")
        );
    }

    /// Other errors than the expected "not found" and "already exists" are
    /// reported, each saying which step failed
    #[cfg(unix)]
    #[test]
    fn test_helpers_report_which_step_failed() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let output = TempDir::new()?;
        // Without search permission, nothing in it can be checked.
        let unsearchable = output.path().join("unsearchable");
        fs::create_dir(&unsearchable)?;
        fs::set_permissions(&unsearchable, fs::Permissions::from_mode(0o600))?;
        // Without write permission, nothing can be created in it.
        let read_only = output.path().join("read-only");
        fs::create_dir(&read_only)?;
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o500))?;

        let checked = create_dirs_below(output.path(), &unsearchable.join("a"));
        let created = create_dirs_below(output.path(), &read_only.join("a"));
        let partial = create_partial_file(&read_only.join("file"));
        for dir in [&unsearchable, &read_only] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }

        let message = |result: Result<_>| result.err().map(|error| format!("{error:#}"));
        let checked = message(checked).unwrap_or_default();
        assert!(checked.starts_with("Failed to check"), "{checked}");
        let created = message(created).unwrap_or_default();
        assert!(
            created.starts_with("Failed to create directory"),
            "{created}"
        );
        let partial = message(partial.map(|_| ())).unwrap_or_default();
        assert!(
            partial.starts_with("Failed to create temporary file"),
            "{partial}"
        );
        Ok(())
    }

    /// Two runs into the same output may create the same new directory at
    /// once; neither may fail because the other got there first
    #[test]
    fn test_create_dirs_below_tolerates_a_concurrent_creator() -> Result<()> {
        use std::sync::{Arc, Barrier};
        use std::thread;
        let output = TempDir::new()?;
        for round in 0..200 {
            let dir = output.path().join(format!("round-{round}/DCIM/100APPLE"));
            let barrier = Arc::new(Barrier::new(2));
            let workers: Vec<_> = (0..2)
                .map(|_| {
                    let (output, dir, barrier) = (
                        output.path().to_path_buf(),
                        dir.clone(),
                        Arc::clone(&barrier),
                    );
                    thread::spawn(move || {
                        barrier.wait();
                        create_dirs_below(&output, &dir).map_err(|error| format!("{error:#}"))
                    })
                })
                .collect();
            for worker in workers {
                let created = worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("worker panicked"))?;
                assert_eq!(created, Ok(()), "round {round}");
            }
        }
        Ok(())
    }
}
