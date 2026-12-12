//! idig - A tool for extracting files from iPhone backups

use anyhow::Result;
use clap::Parser as _;
use idig::infrastructure::device::backup::ensure_outside_finder_backups;
use idig::infrastructure::device::provider_for;
use idig::infrastructure::plist::entities::BackupManifest;
use idig::{
    AfcFileSystem, Cli, Commands, DatabaseConnection, DeviceBackup, DeviceCommands,
    DeviceListService, DeviceRepositoryImpl, DisplayService, ExtractService, FileRepositoryImpl,
    ListService, MetadataRepositoryImpl, PullService, SearchParams, SearchService,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let display_service = DisplayService::new();

    match cli.command {
        Commands::List { backups_root } => {
            // Create backup metadata repository and list service
            let backups_root_str = backups_root.to_string_lossy();
            let expanded_backups_root = shellexpand::tilde(&backups_root_str);
            let backups_path = PathBuf::from(expanded_backups_root.as_ref());
            let backup_repo = Arc::new(MetadataRepositoryImpl::new(backups_path));
            let backup_list_service = ListService::new(backup_repo);

            // List all backups
            let metadata_list = backup_list_service
                .list_backups()
                .await
                .map_err(|e| anyhow::anyhow!("Error listing backups: {e}"))?;

            display_service.display_metadata_list(&metadata_list);
        }
        Commands::Search {
            backup_dir,
            domain_exact,
            domain_contains,
            path_exact,
            path_contains,
            or,
        } => {
            let (_, db) = open_backup_database(&backup_dir).await?;
            let file_repo = FileRepositoryImpl::new(db);
            let search_service = SearchService::new();

            let params =
                SearchParams::new(domain_exact, domain_contains, path_exact, path_contains, or);

            let results = search_service.search(&file_repo, params).await?;
            display_service.display_search_results(results);
        }
        Commands::Extract {
            backup_dir,
            output,
            domain_exact,
            domain_contains,
            path_exact,
            path_contains,
            or,
        } => {
            let (backup_path, db) = open_backup_database(&backup_dir).await?;
            let file_repo = FileRepositoryImpl::new(db);
            let extract_service = ExtractService::new();

            let params =
                SearchParams::new(domain_exact, domain_contains, path_exact, path_contains, or);

            let result = extract_service
                .extract(&file_repo, backup_path, &output, params)
                .await?;

            display_service.display_extract_results(&result);
        }
        Commands::Device { command } => run_device_command(command, &display_service).await?,
    }

    Ok(())
}

async fn run_device_command(
    command: DeviceCommands,
    display_service: &DisplayService,
) -> Result<()> {
    match command {
        DeviceCommands::List => {
            let device_list_service = DeviceListService::new(DeviceRepositoryImpl::new());
            let devices = device_list_service.list_devices().await?;
            display_service.display_device_list(&devices);
        }
        DeviceCommands::Pull {
            path,
            output,
            app,
            udid,
        } => {
            let provider = provider_for(udid.as_deref()).await?;
            let mut file_system = match app.as_deref() {
                Some(bundle_id) => {
                    AfcFileSystem::connect_app_documents(&provider, bundle_id).await?
                }
                None => AfcFileSystem::connect_media(&provider).await?,
            };

            let result = PullService::new()
                .pull(&mut file_system, &path, expand_tilde(&output))
                .await?;
            display_service.display_pull_results(&result);
            if !result.errors.is_empty() {
                return Err(anyhow::anyhow!(
                    "{} item(s) could not be pulled; see the errors above",
                    result.errors.len()
                ));
            }
        }
        DeviceCommands::Backup { output, udid } => {
            let output = expand_tilde(&output);
            ensure_outside_finder_backups(&output)?;
            let provider = provider_for(udid.as_deref()).await?;
            let device_backup = DeviceBackup::new();
            let device = device_backup.device_details(&provider).await?;

            eprintln!(
                "Backing up {} ({}) to {}",
                device.name,
                device.udid,
                output.display()
            );
            eprintln!("Keep the device connected until the backup finishes.");

            let summary = device_backup
                .run(&provider, device, &output, |update| {
                    let line = display_service.format_backup_progress(&update);
                    eprint!("\r{line:<60}");
                })
                .await;
            eprintln!();

            display_service.display_backup_summary(&summary?);
        }
    }

    Ok(())
}

/// Expands a leading `~` in a user-supplied path
fn expand_tilde(path: &Path) -> PathBuf {
    let path_str = path.to_string_lossy();
    PathBuf::from(shellexpand::tilde(&path_str).as_ref())
}

/// Opens the `Manifest.db` of the backup in `backup_dir`, returning the
/// expanded backup path alongside the connection
async fn open_backup_database(backup_dir: &Path) -> Result<(PathBuf, DatabaseConnection)> {
    let backup_dir_str = backup_dir.to_string_lossy();
    let expanded_backup_dir = shellexpand::tilde(&backup_dir_str);
    let backup_path = PathBuf::from(expanded_backup_dir.as_ref());
    let manifest_path = backup_path.join("Manifest.db");
    if !manifest_path.exists() {
        return Err(anyhow::anyhow!(
            "Manifest.db not found in backup directory: {}",
            backup_path.display()
        ));
    }

    // An encrypted backup's Manifest.db is encrypted as well, and SQLite would
    // only report "file is not a database". Refuse the backup only if the
    // database is not SQLite and Manifest.plist says it is encrypted: tools
    // that decrypt a backup leave IsEncrypted set. These checks only improve
    // the error message, so when either is inconclusive, idig tries the
    // database as before.
    if DatabaseConnection::has_non_sqlite_header(&manifest_path)
        && matches!(BackupManifest::load(&backup_path), Ok(Some(manifest)) if manifest.is_encrypted)
    {
        return Err(anyhow::anyhow!(
            "This backup is encrypted, and idig cannot read encrypted backups yet: {}",
            backup_path.display()
        ));
    }

    let db_url = format!("sqlite://{}", manifest_path.display());
    let db = DatabaseConnection::new(&db_url).await?;
    Ok((backup_path, db))
}
