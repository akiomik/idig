use std::fmt;

/// How a device is connected to the host
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum ConnectionType {
    /// Connected over USB
    Usb,
    /// Connected over the network (Wi-Fi sync)
    Network,
    /// Connected through a transport usbmuxd did not identify
    Unknown,
}

impl fmt::Display for ConnectionType {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Usb => "USB",
            Self::Network => "Network",
            Self::Unknown => "Unknown",
        };
        f.write_str(label)
    }
}

/// Device Entity - An iOS device reachable through usbmuxd
///
/// The same physical device appears once per connection, so a device that is
/// plugged in over USB and also reachable over Wi-Fi yields two entities with
/// the same UDID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// Unique Device Identifier
    udid: String,
    /// How the device is connected
    connection_type: ConnectionType,
    /// User-assigned device name, if the device reported it
    name: Option<String>,
    /// Hardware model identifier such as `iPhone17,5`, if the device reported it
    product_type: Option<String>,
    /// iOS version, if the device reported it
    product_version: Option<String>,
}

impl Device {
    /// Creates a new `Device`
    #[must_use]
    #[inline]
    pub const fn new(
        udid: String,
        connection_type: ConnectionType,
        name: Option<String>,
        product_type: Option<String>,
        product_version: Option<String>,
    ) -> Self {
        Self {
            udid,
            connection_type,
            name,
            product_type,
            product_version,
        }
    }

    /// Returns the UDID
    #[must_use]
    #[inline]
    pub fn udid(&self) -> &str {
        &self.udid
    }

    /// Returns how the device is connected
    #[must_use]
    #[inline]
    pub const fn connection_type(&self) -> ConnectionType {
        self.connection_type
    }

    /// Returns the device name
    #[must_use]
    #[inline]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Returns the hardware model identifier
    #[must_use]
    #[inline]
    pub fn product_type(&self) -> Option<&str> {
        self.product_type.as_deref()
    }

    /// Returns the iOS version
    #[must_use]
    #[inline]
    pub fn product_version(&self) -> Option<&str> {
        self.product_version.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn test_device_getters() {
        let device = Device::new(
            "00008140-001234567890801E".to_owned(),
            ConnectionType::Usb,
            Some("My iPhone".to_owned()),
            Some("iPhone17,5".to_owned()),
            Some("27.2.1".to_owned()),
        );

        assert_eq!(device.udid(), "00008140-001234567890801E");
        assert_eq!(device.connection_type(), ConnectionType::Usb);
        assert_eq!(device.name(), Some("My iPhone"));
        assert_eq!(device.product_type(), Some("iPhone17,5"));
        assert_eq!(device.product_version(), Some("27.2.1"));
    }

    #[test]
    fn test_device_without_details() {
        let device = Device::new(
            "00008140-001234567890801E".to_owned(),
            ConnectionType::Network,
            None,
            None,
            None,
        );

        assert_eq!(device.name(), None);
        assert_eq!(device.product_type(), None);
        assert_eq!(device.product_version(), None);
    }

    #[test]
    fn test_connection_type_display() {
        assert_eq!(ConnectionType::Usb.to_string(), "USB");
        assert_eq!(ConnectionType::Network.to_string(), "Network");
        assert_eq!(ConnectionType::Unknown.to_string(), "Unknown");
    }

    #[test]
    fn test_connection_type_orders_usb_first() {
        assert!(ConnectionType::Usb < ConnectionType::Network);
        assert!(ConnectionType::Network < ConnectionType::Unknown);
    }
}
