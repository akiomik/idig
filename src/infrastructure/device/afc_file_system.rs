//! `DeviceFileSystem` backed by AFC (Apple File Conduit)

use anyhow::{Context as _, Result};
use idevice::IdeviceService as _;
use idevice::afc::AfcClient;
use idevice::afc::opcode::AfcFopenMode;
use idevice::house_arrest::HouseArrestClient;
use idevice::provider::UsbmuxdProvider;
use std::path::Path;
use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt as _;

use crate::domain::repositories::DeviceFileSystem;
use crate::domain::value_objects::DeviceEntryKind;

/// Bytes requested from the device per AFC read
///
/// Matches the transfer size libimobiledevice uses. AFC answers each read in a
/// separate round trip, so small reads make large files slow to copy.
const READ_CHUNK_SIZE: usize = 1024 * 1024;

/// A device file system reached over AFC
///
/// Depending on how it was connected, the root is either the device's media
/// directory (`/var/mobile/Media`) or an app's container.
#[derive(Debug)]
#[non_exhaustive]
pub struct AfcFileSystem {
    client: AfcClient,
}

impl AfcFileSystem {
    /// Connects to the device's media directory, which holds the camera roll
    /// (`/DCIM`), `/Downloads`, `/Books` and similar
    ///
    /// # Errors
    /// Returns an error if the AFC service cannot be started
    #[inline]
    pub async fn connect_media(provider: &UsbmuxdProvider) -> Result<Self> {
        let client = AfcClient::connect(provider)
            .await
            .context("Failed to start the AFC service on the device")?;
        Ok(Self { client })
    }

    /// Connects to the `/Documents` directory of the app with `bundle_id`
    ///
    /// Only apps that enable file sharing (`UIFileSharingEnabled`) allow this.
    ///
    /// # Errors
    /// Returns an error if the app does not exist or does not share its documents
    #[inline]
    pub async fn connect_app_documents(
        provider: &UsbmuxdProvider,
        bundle_id: &str,
    ) -> Result<Self> {
        let house_arrest = HouseArrestClient::connect(provider)
            .await
            .context("Failed to start the house_arrest service on the device")?;
        let client = house_arrest
            .vend_documents(bundle_id)
            .await
            .with_context(|| {
                format!(
                    "Failed to access the documents of {bundle_id}. \
                     The app must be installed and have file sharing enabled."
                )
            })?;
        Ok(Self { client })
    }
}

impl DeviceFileSystem for AfcFileSystem {
    #[inline]
    async fn entry_kind(&mut self, path: &str) -> Result<DeviceEntryKind> {
        let info = self
            .client
            .get_file_info(path)
            .await
            .with_context(|| format!("Failed to stat {path}"))?;
        Ok(match info.st_ifmt.as_str() {
            "S_IFREG" => DeviceEntryKind::File,
            "S_IFDIR" => DeviceEntryKind::Directory,
            "S_IFLNK" => DeviceEntryKind::Symlink,
            _ => DeviceEntryKind::Other,
        })
    }

    #[inline]
    async fn list_dir(&mut self, path: &str) -> Result<Vec<String>> {
        let mut names = self
            .client
            .list_dir(path)
            .await
            .with_context(|| format!("Failed to list {path}"))?;
        names.retain(|name| name != "." && name != "..");
        Ok(names)
    }

    #[inline]
    async fn copy_file(&mut self, path: &str, destination: &Path) -> Result<u64> {
        let mut file = self
            .client
            .open(path, AfcFopenMode::RdOnly)
            .await
            .with_context(|| format!("Failed to open {path}"))?;

        let copied = async {
            #[expect(
                clippy::disallowed_methods,
                reason = "`create_new` refuses whatever is at the path, a link included"
            )]
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(destination)
                .await
                .with_context(|| format!("Failed to create {}", destination.display()))?;
            let mut total: u64 = 0;
            loop {
                let chunk = file
                    .read_n(READ_CHUNK_SIZE)
                    .await
                    .with_context(|| format!("Failed to read {path}"))?;
                if chunk.is_empty() {
                    break;
                }
                output
                    .write_all(&chunk)
                    .await
                    .with_context(|| format!("Failed to write {}", destination.display()))?;
                total = total.saturating_add(u64::try_from(chunk.len())?);
            }
            output.flush().await?;
            Ok::<u64, anyhow::Error>(total)
        }
        .await;

        // Close the handle even if the copy failed, so the device does not
        // keep it open for the rest of the session. If the close fails,
        // idevice prints `path` itself, as it is, which is why `device pull`
        // refuses names with control characters (#162).
        let closed = file.close().await;
        let total = copied?;
        closed.with_context(|| format!("Failed to close {path}"))?;
        Ok(total)
    }
}
