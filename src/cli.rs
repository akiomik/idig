//! CLI configuration and command definitions

use clap::{Parser, Subcommand, ValueHint};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "idig")]
#[command(about = "A tool for extracting files from iPhone backups")]
#[command(version)]
#[non_exhaustive]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
#[allow(
    clippy::exhaustive_enums,
    reason = "Commands enum is intentionally exhaustive for CLI definition"
)]
pub enum Commands {
    /// List all available backups
    #[clap(visible_alias = "ls")]
    List {
        /// Root directory containing multiple backup folders
        #[arg(long, value_hint = ValueHint::DirPath, default_value="~/Library/Application Support/MobileSync/Backup")]
        backups_root: PathBuf,
    },

    /// List the domains in a backup, to search or extract by
    Domains {
        /// iPhone backup directory path (containing Manifest.db)
        #[arg(short = 'b', long, value_hint = ValueHint::DirPath)]
        backup_dir: PathBuf,
    },

    /// Search for files based on various criteria
    Search {
        /// iPhone backup directory path (containing Manifest.db)
        #[arg(short = 'b', long, value_hint = ValueHint::DirPath)]
        backup_dir: PathBuf,

        /// Exact domain match
        #[arg(long)]
        domain_exact: Option<String>,

        /// Partial domain match
        #[arg(long)]
        domain_contains: Option<String>,

        /// Exact path match
        #[arg(long)]
        path_exact: Option<String>,

        /// Partial path match
        #[arg(long)]
        path_contains: Option<String>,

        /// Use OR logic instead of AND (default is AND)
        #[arg(long)]
        or: bool,
    },
    /// Extract files based on search criteria
    Extract {
        /// iPhone backup directory path (containing Manifest.db)
        #[arg(short = 'b', long, value_hint = ValueHint::DirPath)]
        backup_dir: PathBuf,

        /// Output directory to create for extracted files
        #[arg(short, long, value_hint = ValueHint::DirPath)]
        output: String,

        /// Write into an existing output directory, replacing files
        #[arg(long)]
        into_existing: bool,

        /// Exact domain match
        #[arg(long)]
        domain_exact: Option<String>,

        /// Partial domain match
        #[arg(long)]
        domain_contains: Option<String>,

        /// Exact path match
        #[arg(long)]
        path_exact: Option<String>,

        /// Partial path match
        #[arg(long)]
        path_contains: Option<String>,

        /// Use OR logic instead of AND (default is AND)
        #[arg(long)]
        or: bool,
    },

    /// Work with devices connected over USB or Wi-Fi
    Device {
        #[command(subcommand)]
        command: DeviceCommands,
    },
}

#[derive(Subcommand)]
#[allow(
    clippy::exhaustive_enums,
    reason = "DeviceCommands enum is intentionally exhaustive for CLI definition"
)]
pub enum DeviceCommands {
    /// List connected devices
    #[clap(visible_alias = "ls")]
    List,

    /// Copy files from a device's media directory or an app's documents
    Pull {
        /// Path on the device, such as /DCIM or /Downloads (with --app, such as /Documents)
        path: String,

        /// Output directory to create for pulled files
        #[arg(short, long, value_hint = ValueHint::DirPath)]
        output: PathBuf,

        /// Write into an existing output directory, replacing files
        #[arg(long)]
        into_existing: bool,

        /// Pull from the documents of the app with this bundle ID instead of the media directory
        #[arg(long)]
        app: Option<String>,

        /// UDID of the device (required when several devices are connected)
        #[arg(short, long)]
        udid: Option<String>,
    },

    /// Create a backup of a device
    Backup {
        /// Directory to store backups in; each device gets a subdirectory named after its UDID
        #[arg(short, long, value_hint = ValueHint::DirPath)]
        output: PathBuf,

        /// UDID of the device (required when several devices are connected)
        #[arg(short, long)]
        udid: Option<String>,
    },
}
