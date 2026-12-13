//! Device list service for discovering connected devices

use crate::domain::entities::Device;
use crate::domain::repositories::DeviceRepository;
use anyhow::Result;

/// Application service for listing connected devices
#[derive(Debug)]
pub struct DeviceListService<R: DeviceRepository> {
    repository: R,
}

impl<R: DeviceRepository> DeviceListService<R> {
    /// Creates a new `DeviceListService` with the given repository
    #[inline]
    pub const fn new(repository: R) -> Self {
        Self { repository }
    }

    /// Lists connected devices, grouped by UDID with USB connections first
    ///
    /// # Errors
    /// Returns an error if the repository cannot reach the device multiplexer
    #[allow(
        clippy::future_not_send,
        reason = "Repository trait doesn't guarantee Send futures"
    )]
    #[inline]
    pub async fn list_devices(&self) -> Result<Vec<Device>> {
        let mut devices = self.repository.find_all().await?;
        devices.sort_by(|a, b| {
            a.udid()
                .cmp(b.udid())
                .then_with(|| a.connection_type().cmp(&b.connection_type()))
        });
        Ok(devices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entities::ConnectionType;
    use pretty_assertions::assert_eq;

    struct MockDeviceRepository {
        devices: Vec<Device>,
        should_fail: bool,
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "a test double answers at once, as the trait allows"
    )]
    impl DeviceRepository for MockDeviceRepository {
        async fn find_all(&self) -> Result<Vec<Device>> {
            if self.should_fail {
                return Err(anyhow::anyhow!("usbmuxd is not running"));
            }
            Ok(self.devices.clone())
        }
    }

    fn device(udid: &str, connection_type: ConnectionType) -> Device {
        Device::new(udid.to_owned(), connection_type, None, None, None)
    }

    #[tokio::test]
    async fn test_list_devices_sorts_by_udid_then_usb_first() -> Result<()> {
        let repository = MockDeviceRepository {
            devices: vec![
                device("B", ConnectionType::Network),
                device("A", ConnectionType::Network),
                device("B", ConnectionType::Usb),
                device("A", ConnectionType::Usb),
            ],
            should_fail: false,
        };
        let service = DeviceListService::new(repository);

        let devices = service.list_devices().await?;
        let summary: Vec<(&str, ConnectionType)> = devices
            .iter()
            .map(|d| (d.udid(), d.connection_type()))
            .collect();

        assert_eq!(
            summary,
            vec![
                ("A", ConnectionType::Usb),
                ("A", ConnectionType::Network),
                ("B", ConnectionType::Usb),
                ("B", ConnectionType::Network),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_list_devices_empty() -> Result<()> {
        let repository = MockDeviceRepository {
            devices: vec![],
            should_fail: false,
        };
        let service = DeviceListService::new(repository);

        let devices = service.list_devices().await?;
        assert!(devices.is_empty(), "{devices:?}");
        Ok(())
    }

    #[tokio::test]
    async fn test_list_devices_propagates_error() {
        let repository = MockDeviceRepository {
            devices: vec![],
            should_fail: true,
        };
        let service = DeviceListService::new(repository);

        let result = service.list_devices().await;
        assert!(result.is_err());
        if let Err(error) = result {
            assert!(error.to_string().contains("usbmuxd is not running"));
        }
    }
}
