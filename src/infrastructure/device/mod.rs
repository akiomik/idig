//! Access to devices connected through usbmuxd

pub mod afc_file_system;
pub mod backup;
pub mod device_repository_impl;
pub mod sync_lock;
pub mod usbmux;

pub use afc_file_system::AfcFileSystem;
pub use backup::DeviceBackup;
pub use device_repository_impl::DeviceRepositoryImpl;
pub use sync_lock::SyncLock;
pub use usbmux::provider_for;
