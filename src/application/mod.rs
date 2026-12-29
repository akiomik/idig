//! Application layer containing business logic and services

pub(crate) mod confined;
pub mod device_list_service;
pub mod display_service;
pub mod domain_list_service;
pub mod extract_service;
pub mod list_service;
pub(crate) mod output_dir;
pub mod progress;
pub mod pull_service;
pub mod search_service;
pub(crate) mod stored_files;
#[cfg(target_os = "macos")]
pub mod system;
#[cfg(test)]
mod test_acl;
#[cfg(test)]
mod test_disk_image;

pub use device_list_service::DeviceListService;
pub use display_service::DisplayService;
pub use domain_list_service::DomainListService;
pub use extract_service::{ExtractError, ExtractProgress, ExtractResult, ExtractService};
pub use list_service::ListService;
pub use output_dir::Output;
pub use progress::{BackupBar, ExtractBar, UnlockSpinner};
pub use pull_service::{PullError, PullResult, PullService};
pub use search_service::{SearchParams, SearchService};
pub use stored_files::BackupDir;
