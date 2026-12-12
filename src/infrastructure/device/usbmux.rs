//! Device discovery and selection through usbmuxd

use anyhow::{Context as _, Result};
use idevice::provider::UsbmuxdProvider;
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection, UsbmuxdDevice};
use std::collections::BTreeSet;

use crate::domain::entities::ConnectionType;

/// Label sent to the device's lockdown service to identify this client
const CLIENT_LABEL: &str = "idig";

/// Lists every device connection usbmuxd currently knows about
///
/// # Errors
/// Returns an error if usbmuxd cannot be reached
#[inline]
pub async fn connected_devices() -> Result<Vec<UsbmuxdDevice>> {
    let mut connection = UsbmuxdConnection::default()
        .await
        .context("Failed to connect to usbmuxd. Is the device connected and trusted?")?;
    connection
        .get_devices()
        .await
        .context("Failed to list devices from usbmuxd")
}

/// Returns a provider for the device with `udid`, or for the only connected
/// device when `udid` is `None`
///
/// # Errors
/// Returns an error if usbmuxd cannot be reached or the device cannot be
/// selected unambiguously
#[inline]
pub async fn provider_for(udid: Option<&str>) -> Result<UsbmuxdProvider> {
    let devices = connected_devices().await?;
    let device = select_device(&devices, udid)?;
    Ok(device.to_provider(UsbmuxdAddr::default(), CLIENT_LABEL))
}

/// Maps a usbmuxd connection to the domain's connection type
#[must_use]
#[inline]
pub const fn connection_type(connection: &Connection) -> ConnectionType {
    match connection {
        Connection::Usb => ConnectionType::Usb,
        Connection::Network(_) => ConnectionType::Network,
        Connection::Unknown(_) => ConnectionType::Unknown,
    }
}

/// Picks the connection to use for `udid`, preferring USB over the network
///
/// When `udid` is `None`, exactly one device must be connected, although it
/// may be reachable over several connections.
///
/// # Errors
/// Returns an error if no device matches, or if `udid` is `None` and devices
/// with different UDIDs are connected
#[inline]
pub fn select_device<'a>(
    devices: &'a [UsbmuxdDevice],
    udid: Option<&str>,
) -> Result<&'a UsbmuxdDevice> {
    let candidates: Vec<&UsbmuxdDevice> = devices
        .iter()
        .filter(|device| udid.is_none_or(|wanted| device.udid.eq_ignore_ascii_case(wanted)))
        .collect();

    if candidates.is_empty() {
        return Err(udid.map_or_else(
            || anyhow::anyhow!("No device found. Connect a device and trust this computer."),
            |wanted| anyhow::anyhow!("Device not found: {wanted}"),
        ));
    }

    let udids: BTreeSet<&str> = candidates
        .iter()
        .map(|device| device.udid.as_str())
        .collect();
    if udids.len() > 1 {
        let list = udids.into_iter().collect::<Vec<_>>().join(", ");
        return Err(anyhow::anyhow!(
            "Multiple devices found ({list}). Choose one with --udid."
        ));
    }

    candidates
        .into_iter()
        .min_by_key(|device| connection_type(&device.connection_type))
        .context("No device found")
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::net::{IpAddr, Ipv4Addr};

    fn usb(udid: &str, device_id: u32) -> UsbmuxdDevice {
        UsbmuxdDevice {
            connection_type: Connection::Usb,
            udid: udid.to_owned(),
            device_id,
        }
    }

    fn network(udid: &str, device_id: u32) -> UsbmuxdDevice {
        UsbmuxdDevice {
            connection_type: Connection::Network(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            udid: udid.to_owned(),
            device_id,
        }
    }

    #[test]
    fn test_select_only_device_prefers_usb() -> Result<()> {
        let devices = vec![network("AAAA", 2), usb("AAAA", 1)];

        let selected = select_device(&devices, None)?;

        assert_eq!(selected.device_id, 1);
        Ok(())
    }

    #[test]
    fn test_select_network_only_device() -> Result<()> {
        let devices = vec![network("AAAA", 2)];

        let selected = select_device(&devices, None)?;

        assert_eq!(selected.device_id, 2);
        Ok(())
    }

    #[test]
    fn test_select_by_udid_ignores_case() -> Result<()> {
        let devices = vec![usb("AAAA", 1), usb("BBBB", 2)];

        let selected = select_device(&devices, Some("bbbb"))?;

        assert_eq!(selected.device_id, 2);
        Ok(())
    }

    #[test]
    fn test_select_requires_udid_for_multiple_devices() {
        let devices = vec![usb("AAAA", 1), usb("BBBB", 2)];

        let result = select_device(&devices, None);

        assert!(result.is_err());
        if let Err(error) = result {
            let message = error.to_string();
            assert!(message.contains("AAAA, BBBB"));
            assert!(message.contains("--udid"));
        }
    }

    #[test]
    fn test_select_unknown_udid() {
        let devices = vec![usb("AAAA", 1)];

        let result = select_device(&devices, Some("CCCC"));

        assert!(result.is_err());
        if let Err(error) = result {
            assert!(error.to_string().contains("CCCC"));
        }
    }

    #[test]
    fn test_select_no_devices() {
        let result = select_device(&[], None);

        assert!(result.is_err());
    }

    #[test]
    fn test_connection_type_mapping() {
        assert_eq!(connection_type(&Connection::Usb), ConnectionType::Usb);
        assert_eq!(
            connection_type(&Connection::Network(IpAddr::V4(Ipv4Addr::LOCALHOST))),
            ConnectionType::Network
        );
        assert_eq!(
            connection_type(&Connection::Unknown("x".to_owned())),
            ConnectionType::Unknown
        );
    }
}
