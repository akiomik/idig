//! Disk images with other file systems, for tests of how idig behaves on
//! them
#![cfg(target_os = "macos")]

use anyhow::Result;
use assert_fs::TempDir;
use std::path::PathBuf;
use std::process::Command;

/// A disk image with the file system `fs`, such as `MS-DOS` or `ExFAT`,
/// attached at a temporary mount point, and detached when dropped
pub struct DiskImage {
    pub mount: PathBuf,
    _temp: TempDir,
}

impl DiskImage {
    pub fn attach(fs: &str) -> Result<Self> {
        let temp = TempDir::new()?;
        let mount = temp.path().join("mount");
        Self::attach_at(fs, mount, temp)
    }

    /// Attaches a new image at `mount`, keeping it in `temp`
    pub fn attach_at(fs: &str, mount: PathBuf, temp: TempDir) -> Result<Self> {
        let image = temp.path().join("volume.dmg");
        let created = Command::new("hdiutil")
            .args([
                "create", "-quiet", "-size", "16m", "-fs", fs, "-volname", "IDIGTEST",
            ])
            .arg(&image)
            .status()?;
        anyhow::ensure!(created.success(), "hdiutil create failed for {fs}");
        let attached = Command::new("hdiutil")
            .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
            .arg(&mount)
            .arg(&image)
            .status()?;
        anyhow::ensure!(attached.success(), "hdiutil attach failed for {fs}");
        Ok(Self { mount, _temp: temp })
    }
}

impl Drop for DiskImage {
    fn drop(&mut self) {
        let detached = Command::new("hdiutil")
            .args(["detach", "-quiet", "-force"])
            .arg(&self.mount)
            .status();
        if !detached.is_ok_and(|status| status.success()) {
            eprintln!("{}: hdiutil detach failed", self.mount.display());
        }
    }
}
