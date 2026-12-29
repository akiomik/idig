use anyhow::Result;

use crate::domain::entities::Device;

/// Repository trait for discovering connected devices
pub trait DeviceRepository {
    /// Lists every device currently reachable, one entry per connection
    ///
    /// # Errors
    /// Returns an error if the device multiplexer cannot be reached
    async fn find_all(&self) -> Result<Vec<Device>>;
}
