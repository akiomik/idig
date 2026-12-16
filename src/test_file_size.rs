//! Writes that fail partway, for tests of what they leave behind (#192)
//!
//! A test runs itself again in a child process of the test binary, with
//! [`in_child`]. There, [`limit`] stops files from growing past a size, so
//! that a write past it fails with `EFBIG` after part of the data is
//! written, as when a disk fills up. The limit holds for the whole process,
//! so it cannot be set in the process that runs the other tests at the same
//! time.

use anyhow::{Result, ensure};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use std::env;
use std::process::Command;

/// Set in the child process that [`in_child`] starts
const CHILD: &str = "IDIG_TEST_FILE_SIZE_CHILD";

/// Whether this is the child process; in the test process, runs the test
/// again in a child process, and checks that it passed there
///
/// `module` is the test's `module_path!()`, and `test` the name of its
/// function. A test calls this first, and returns at once when it returns
/// `false`.
///
/// # Errors
/// Returns an error if the child process cannot be started, or the test
/// did not pass in it, with what it printed
pub fn in_child(module: &str, test: &str) -> Result<bool> {
    if env::var_os(CHILD).is_some() {
        return Ok(true);
    }
    // The test binary names tests without the crate.
    let module = module.split_once("::").map_or(module, |(_, rest)| rest);
    let name = format!("{module}::{test}");
    let output = Command::new(env::current_exe()?)
        .args(["--exact", &name, "--nocapture"])
        .env(CHILD, "1")
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Checks that the child ran the test rather than filtering it out.
    ensure!(
        output.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{name} failed in a child process:\n{stdout}{stderr}"
    );
    Ok(false)
}

/// Stops files from growing past `bytes` in this child process, until the
/// returned guard is dropped
///
/// A write past it then fails with `EFBIG`, rather than stopping the process
/// with `SIGXFSZ`, which is ignored.
///
/// # Errors
/// Returns an error outside the child process that [`in_child`] started, or
/// if the limit cannot be set
pub fn limit(bytes: u64) -> Result<Limit> {
    ensure!(
        env::var_os(CHILD).is_some(),
        "Only a child process started by in_child may limit the size of files"
    );
    // SAFETY: SIG_IGN installs no handler code, and this process runs only
    // one test.
    let previous = unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };
    ensure!(previous != libc::SIG_ERR, "Failed to ignore SIGXFSZ");
    let before = getrlimit(Resource::Fsize);
    setrlimit(
        Resource::Fsize,
        Rlimit {
            current: Some(bytes),
            maximum: before.maximum,
        },
    )?;
    Ok(Limit { before })
}

/// Sets the limit on the size of files back when dropped, so that what the
/// test does afterwards, such as writing coverage data, is not limited
#[derive(Debug)]
pub struct Limit {
    before: Rlimit,
}

impl Drop for Limit {
    fn drop(&mut self) {
        // Nothing more can be done if it fails, and the process ends with
        // the test.
        let _ = setrlimit(Resource::Fsize, self.before);
    }
}

/// cargo-mutants leaves test code alone, so these check the helpers
/// themselves
mod tests {
    use super::*;

    /// A test that the child process does not run, here because there is
    /// none of that name, fails in the test process
    #[test]
    fn test_in_child_fails_for_a_test_that_did_not_run() {
        if env::var_os(CHILD).is_some() {
            return;
        }
        let error = in_child(module_path!(), "no_such_test").err();

        assert!(error.is_some_and(|error| error.to_string().contains("failed in a child process")),);
    }

    /// The test process cannot limit the size of files, as it runs other
    /// tests at the same time
    #[test]
    fn test_limit_refuses_the_test_process() {
        if env::var_os(CHILD).is_some() {
            return;
        }
        assert!(limit(1).is_err());
    }
}
