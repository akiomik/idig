//! The device's sync lock
//!
//! A host takes an exclusive lock on `/com.apple.itunes.lock_sync` over AFC while it
//! backs up or syncs a device, so that two hosts do not do so at once.
//! libimobiledevice's `idevicebackup2` follows the same convention.

use anyhow::{Context as _, Result};
use idevice::IdeviceError;
use idevice::IdeviceService as _;
use idevice::afc::AfcClient;
use idevice::afc::errors::AfcError;
use idevice::afc::file::OwnedFileDescriptor;
use idevice::afc::opcode::{AfcFopenMode, AfcLockOp};
use idevice::provider::UsbmuxdProvider;
use std::time::Duration;
use tokio::time::sleep;

/// File in the device's media directory that hosts lock while syncing
const SYNC_LOCK_PATH: &str = "/com.apple.itunes.lock_sync";

/// The device's sync lock, held until [`SyncLock::release`] is called or the
/// value is dropped (which closes the connection and frees the lock)
#[derive(Debug)]
#[non_exhaustive]
pub struct SyncLock {
    file: OwnedFileDescriptor,
}

impl SyncLock {
    /// Takes the sync lock, or returns `None` if another host holds it
    ///
    /// # Errors
    /// Returns an error if the lock file cannot be opened or locking fails for
    /// a reason other than the lock being held
    #[inline]
    pub async fn try_acquire(provider: &UsbmuxdProvider) -> Result<Option<Self>> {
        let client = AfcClient::connect(provider)
            .await
            .context("Failed to start the AFC service on the device")?;
        let mut file = client
            .open_owned(SYNC_LOCK_PATH, AfcFopenMode::Rw)
            .await
            .context("Failed to open the device's sync lock")?;

        match file.lock(AfcLockOp::ExclusiveLock).await {
            Ok(()) => Ok(Some(Self { file })),
            Err(error) => {
                // Best effort: dropping the connection releases the handle anyway.
                drop(file.close().await);
                if is_would_block(&error) {
                    Ok(None)
                } else {
                    Err(error).context("Failed to lock the device's sync lock")
                }
            }
        }
    }

    /// Takes the sync lock, retrying for a short while if another host holds it
    ///
    /// Returns `None` if the lock is still held after the last attempt.
    ///
    /// # Errors
    /// Returns an error if the lock cannot be attempted
    #[inline]
    pub async fn acquire_with_retry(
        provider: &UsbmuxdProvider,
        attempts: u32,
        interval: Duration,
    ) -> Result<Option<Self>> {
        for attempt in 0..attempts {
            if attempt > 0 {
                sleep(interval).await;
            }
            if let Some(lock) = Self::try_acquire(provider).await? {
                return Ok(Some(lock));
            }
        }
        Ok(None)
    }

    /// Releases the sync lock
    ///
    /// # Errors
    /// Returns an error if the device does not acknowledge the release; the
    /// lock is still freed when the connection closes
    #[inline]
    pub async fn release(mut self) -> Result<()> {
        let unlocked = self.file.lock(AfcLockOp::Unlock).await;
        let closed = self.file.close().await;
        unlocked.context("Failed to unlock the device's sync lock")?;
        closed.context("Failed to close the device's sync lock")?;
        Ok(())
    }
}

const fn is_would_block(error: &IdeviceError) -> bool {
    matches!(error, IdeviceError::Afc(AfcError::OpWouldBlock))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_would_block() {
        assert!(is_would_block(&IdeviceError::Afc(AfcError::OpWouldBlock)));
        assert!(!is_would_block(&IdeviceError::Afc(AfcError::PermDenied)));
        assert!(!is_would_block(&IdeviceError::NotFound));
    }
}
