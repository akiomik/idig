//! idig
//! ====
//!
//! A tool for extracting files from iPhone backups.

// The methods in clippy.toml are disallowed in production code only.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests use them to set up and inspect files"
    )
)]

pub mod application;
pub mod cli;
pub mod domain;
pub mod infrastructure;
#[cfg(test)]
mod test_file_size;

// Re-exports for convenience
pub use application::{
    BackupDir, DeviceListService, DisplayService, DomainListService, ExtractError, ExtractProgress,
    ExtractResult, ExtractService, ListService, Output, ProgressLine, PullError, PullResult,
    PullService, SearchParams, SearchService,
};
pub use cli::{Cli, Commands, DeviceCommands};
pub use domain::entities::{
    BackupDevice, BackupProgressUpdate, BackupSummary, ConnectionType, Device, DomainListing,
    DomainSummary, File, FileListing, FileLoadFailure, Metadata, MetadataListing,
    MetadataLoadFailure,
};
pub use domain::queries::{BasicQuery, CompositeQuery, FileQuery};
pub use domain::repositories::{
    DeviceFileSystem, DeviceRepository, FileRepository, MetadataRepository,
};
pub use domain::value_objects::{DeviceEntryKind, Domain, FileFlags, FileId, RelativePath};
pub use infrastructure::database::DatabaseConnection;
pub use infrastructure::device::{AfcFileSystem, DeviceBackup, DeviceRepositoryImpl};
pub use infrastructure::repositories::{FileRepositoryImpl, MetadataRepositoryImpl};
