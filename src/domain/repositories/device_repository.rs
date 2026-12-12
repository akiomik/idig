use anyhow::Result;

use crate::domain::entities::Device;

/// Repository trait for discovering connected devices
pub trait DeviceRepository {
    /// Lists every device currently reachable, one entry per connection
    ///
    /// # Errors
    /// Returns an error if the device multiplexer cannot be reached
    #[allow(
        async_fn_in_trait,
        reason = "This trait is only used internally and Send bounds are handled explicitly"
    )]
    async fn find_all(&self) -> Result<Vec<Device>>;
}
