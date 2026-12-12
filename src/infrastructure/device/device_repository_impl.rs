//! `DeviceRepository` backed by usbmuxd and lockdownd

use anyhow::Result;
use idevice::IdeviceService as _;
use idevice::lockdown::LockdownClient;
use idevice::usbmuxd::{UsbmuxdAddr, UsbmuxdDevice};
use std::time::Duration;
use tokio::time::timeout;

use super::usbmux::{connected_devices, connection_type};
use crate::domain::entities::Device;
use crate::domain::repositories::DeviceRepository;

/// How long to wait for a device to answer lockdown queries
///
/// Network connections to a sleeping device can stall, and listing devices
/// should not hang on one of them.
const LOCKDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Implementation of `DeviceRepository` that asks usbmuxd for connected
/// devices and lockdownd for their details
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct DeviceRepositoryImpl;

impl DeviceRepositoryImpl {
    /// Creates a new `DeviceRepositoryImpl`
    #[must_use]
    #[inline]
    pub const fn new() -> Self {
        Self
    }

    /// Builds a `Device`, filling in details the device is willing to share
    ///
    /// Details are best effort: a device that does not answer in time is still
    /// listed, without them.
    async fn to_domain(device: &UsbmuxdDevice) -> Device {
        let details = timeout(LOCKDOWN_TIMEOUT, Self::fetch_details(device))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();

        Device::new(
            device.udid.clone(),
            connection_type(&device.connection_type),
            details.name,
            details.product_type,
            details.product_version,
        )
    }

    async fn fetch_details(device: &UsbmuxdDevice) -> Result<DeviceDetails> {
        let provider = device.to_provider(UsbmuxdAddr::default(), "idig");
        let mut lockdown = LockdownClient::connect(&provider).await?;

        // These values are readable without a pairing session.
        let mut string_value = async |key: &str| {
            lockdown
                .get_value(Some(key), None)
                .await
                .ok()
                .and_then(plist::Value::into_string)
        };
        let name = string_value("DeviceName").await;
        let product_type = string_value("ProductType").await;
        let product_version = string_value("ProductVersion").await;

        Ok(DeviceDetails {
            name,
            product_type,
            product_version,
        })
    }
}

impl DeviceRepository for DeviceRepositoryImpl {
    #[inline]
    async fn find_all(&self) -> Result<Vec<Device>> {
        let devices = connected_devices().await?;
        let mut result = Vec::with_capacity(devices.len());
        for device in &devices {
            result.push(Self::to_domain(device).await);
        }
        Ok(result)
    }
}

#[derive(Debug, Default)]
struct DeviceDetails {
    name: Option<String>,
    product_type: Option<String>,
    product_version: Option<String>,
}
