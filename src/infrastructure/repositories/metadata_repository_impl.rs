use crate::application::stored_files::open_backup_file;
use crate::domain::entities::{Metadata, MetadataListing, MetadataLoadFailure};
use crate::domain::repositories::MetadataRepository;
use crate::domain::value_objects::MetadataId;
use crate::infrastructure::plist::bounded;
use crate::infrastructure::plist::entities::BackupInfo;
use anyhow::{Context as _, Result};
use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use tokio::fs;

/// Implementation of `MetadataRepository` for file-based backup storage
///
/// This implementation handles reading and parsing iPhone backup Info.plist files
/// from the file system using the plist crate for deserialization.
#[derive(Debug)]
#[non_exhaustive]
pub struct MetadataRepositoryImpl {
    /// Root directory containing backup folders
    backup_root: PathBuf,
}

impl MetadataRepositoryImpl {
    /// Creates a new instance with a specific backup root directory
    #[must_use]
    #[inline]
    pub fn new<P: AsRef<Path>>(backup_root: P) -> Self {
        Self {
            backup_root: backup_root.as_ref().to_path_buf(),
        }
    }

    /// Loads the metadata of the backup identified by `id` from a plist file content
    fn load_from_plist_content(plist_content: &[u8], id: MetadataId) -> Result<Metadata> {
        // Parse the plist content
        let plist_info: BackupInfo =
            bounded::from_bytes(plist_content).with_context(|| "Failed to parse plist content")?;

        // Convert to domain entity
        plist_info.to_domain(id)
    }
}

impl MetadataRepository for MetadataRepositoryImpl {
    #[inline]
    async fn find_by_id(&self, id: &MetadataId) -> Result<Metadata> {
        if !fs::try_exists(&self.backup_root)
            .await
            .with_context(|| format!("Failed to check {}", self.backup_root.display()))?
        {
            return Err(anyhow::anyhow!(
                "Backup root directory does not exist: {}",
                self.backup_root.display()
            ));
        }

        // Look for a directory with this ID
        let backup_dir = self.backup_root.join(id.value());
        if !fs::try_exists(&backup_dir)
            .await
            .with_context(|| format!("Failed to check {}", backup_dir.display()))?
        {
            return Err(anyhow::anyhow!(
                "Backup directory does not exist: {}",
                backup_dir.display()
            ));
        }

        self.find_by_backup_directory(&backup_dir).await
    }

    #[inline]
    async fn find_all(&self) -> Result<MetadataListing> {
        if !fs::try_exists(&self.backup_root)
            .await
            .with_context(|| format!("Failed to check {}", self.backup_root.display()))?
        {
            return Err(anyhow::anyhow!(
                "Backup root directory does not exist: {}",
                self.backup_root.display()
            ));
        }

        let mut entries = fs::read_dir(&self.backup_root).await.with_context(|| {
            format!(
                "Failed to read backup directory: {}",
                self.backup_root.display()
            )
        })?;

        let mut listing = MetadataListing::default();

        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();

            // Only files, and folders known to have no Info.plist (such as
            // other tools' data), are not backups. If a check fails, for
            // example for a link to a volume that is not mounted or a folder
            // that cannot be read, the entry may be a backup, so the error is
            // reported.
            match fs::metadata(&path).await {
                Ok(metadata) if !metadata.is_dir() => continue,
                Ok(_) => {
                    if is_missing(&path.join("Info.plist")).await {
                        continue;
                    }
                }
                Err(error) => {
                    listing.failures.push(MetadataLoadFailure::new(
                        path,
                        format!("Failed to open the folder: {error}"),
                    ));
                    continue;
                }
            }

            match self.find_by_backup_directory(&path).await {
                Ok(metadata) => listing.backups.push(metadata),
                Err(error) => listing
                    .failures
                    .push(MetadataLoadFailure::new(path, format!("{error:#}"))),
            }
        }

        listing.backups.sort_by(|a, b| a.id().cmp(b.id()));
        listing.failures.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(listing)
    }
}

impl MetadataRepositoryImpl {
    /// Private method to find metadata by backup directory
    /// This is an implementation detail and not part of the public interface
    async fn find_by_backup_directory<P: AsRef<Path> + Send>(
        &self,
        backup_directory: P,
    ) -> Result<Metadata> {
        let backup_directory = backup_directory.as_ref();

        let metadata = fs::metadata(backup_directory)
            .await
            .with_context(|| format!("Failed to check {}", backup_directory.display()))?;
        if !metadata.is_dir() {
            return Err(anyhow::anyhow!(
                "Path is not a directory: {}",
                backup_directory.display()
            ));
        }

        let folder_name = backup_directory
            .file_name()
            .and_then(OsStr::to_str)
            .with_context(|| {
                format!(
                    "Backup folder name is not valid UTF-8: {}",
                    backup_directory.display()
                )
            })?;
        let id = MetadataId::new(folder_name)?;

        let info_plist_path = backup_directory.join("Info.plist");
        let plist_content = read_backup_file(&info_plist_path)?
            .with_context(|| format!("Info.plist file not found: {}", info_plist_path.display()))?;

        Self::load_from_plist_content(&plist_content, id).with_context(|| {
            format!(
                "Failed to parse Info.plist file: {}",
                info_plist_path.display()
            )
        })
    }
}

/// Reads the backup's file at `path`, or returns `None` if nothing is there
///
/// # Errors
/// Returns an error if a symbolic link or something other than a regular file
/// is at `path`, or if it cannot be read
fn read_backup_file(path: &Path) -> Result<Option<Vec<u8>>> {
    let Some(mut file) = open_backup_file(path)? else {
        return Ok(None);
    };
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    Ok(Some(contents))
}

/// Returns whether nothing, not even a broken link, is at `path`
#[expect(
    clippy::disallowed_methods,
    reason = "reading the backup moves onto `Root` in step 2 of #198"
)]
async fn is_missing(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .await
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;
    use pretty_assertions::assert_eq;
    #[cfg(unix)]
    use std::fs::{Permissions, set_permissions};
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    // Helper to create a valid Info.plist content
    fn create_valid_plist_content() -> String {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Device Name</key>
    <string>iPhone 15 Pro</string>
    <key>Last Backup Date</key>
    <string>2024-01-15T10:30:00Z</string>
    <key>Product Name</key>
    <string>iPhone16,1</string>
    <key>Unique Identifier</key>
    <string>a1b2c3d4e5f67890123456789</string>
</dict>
</plist>"#.to_owned()
    }

    // Helper to create an invalid plist content
    fn create_invalid_plist_content() -> String {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Device Name</key>
    <string>iPhone 15 Pro</string>
    <key>Last Backup Date</key>
    <string>invalid-date</string>
    <key>Product Name</key>
    <string>iPhone16,1</string>
    <key>Unique Identifier</key>
    <string>invalid-id</string>
</dict>
</plist>"#.to_owned()
    }

    // Helper to create a malformed plist content
    fn create_malformed_plist_content() -> String {
        "This is not a valid plist file".to_owned()
    }

    #[test]
    fn test_metadata_repository_impl_new() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let repo = MetadataRepositoryImpl::new(temp_dir.path());

        // Verify the backup_root is set correctly
        assert_eq!(repo.backup_root, temp_dir.path().to_path_buf());
        Ok(())
    }

    #[test]
    fn test_load_from_plist_content_success() -> Result<()> {
        let plist_content = create_valid_plist_content();
        let id = MetadataId::new("backup-folder")?;
        let metadata =
            MetadataRepositoryImpl::load_from_plist_content(plist_content.as_bytes(), id)?;

        assert_eq!(metadata.id().value(), "backup-folder");
        assert_eq!(metadata.udid(), "a1b2c3d4e5f67890123456789");
        assert_eq!(metadata.device_name(), "iPhone 15 Pro");
        assert_eq!(metadata.product_name(), "iPhone16,1");

        Ok(())
    }

    #[test]
    fn test_load_from_plist_content_malformed_plist() -> Result<()> {
        let malformed_content = create_malformed_plist_content();
        let id = MetadataId::new("backup-folder")?;
        let result =
            MetadataRepositoryImpl::load_from_plist_content(malformed_content.as_bytes(), id);

        assert!(result.is_err());
        if let Err(error) = result {
            let error_message = error.to_string();
            assert!(error_message.contains("Failed to parse plist content"));
        }
        Ok(())
    }

    /// A property list that expands far beyond its size is refused (#170)
    #[test]
    fn test_load_from_plist_content_refuses_a_list_that_expands() -> Result<()> {
        use crate::infrastructure::plist::bounded::tests::{expanding, refuses_expansion};
        let id = MetadataId::new("backup-folder")?;

        let error = MetadataRepositoryImpl::load_from_plist_content(&expanding(20)?, id).err();

        assert!(error.as_ref().is_some_and(refuses_expansion), "{error:?}");
        Ok(())
    }

    #[test]
    fn test_load_from_plist_content_invalid_metadata() -> Result<()> {
        let invalid_content = create_invalid_plist_content();
        let id = MetadataId::new("backup-folder")?;
        let result =
            MetadataRepositoryImpl::load_from_plist_content(invalid_content.as_bytes(), id);

        assert!(result.is_err());
        // The error should come from BackupInfo::to_domain validation
        Ok(())
    }

    #[tokio::test]
    async fn test_find_by_id_success() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let metadata_id = "a1b2c3d4e5f67890123456789";

        // Create backup directory structure
        temp_dir
            .child(metadata_id)
            .child("Info.plist")
            .write_str(&create_valid_plist_content())?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let id = MetadataId::new(metadata_id)?;
        let metadata = repo.find_by_id(&id).await?;

        assert_eq!(metadata.id().value(), metadata_id);
        assert_eq!(metadata.device_name(), "iPhone 15 Pro");
        assert_eq!(metadata.product_name(), "iPhone16,1");

        Ok(())
    }

    #[tokio::test]
    async fn test_find_by_id_backup_root_not_exists() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let temp_path = temp_dir.path().to_path_buf(); // Copy the path before closing
        temp_dir.close()?; // Remove the directory

        let repo = MetadataRepositoryImpl::new(temp_path);
        let id = MetadataId::new("a1b2c3d4e5f67890123456789")?;
        let result = repo.find_by_id(&id).await;

        assert!(result.is_err());
        if let Err(error) = result {
            let error_message = error.to_string();
            assert!(error_message.contains("Backup root directory does not exist"));
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_find_by_id_backup_dir_not_exists() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let metadata_id = "a1b2c3d4e5f67890123456789";

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let id = MetadataId::new(metadata_id)?;
        let result = repo.find_by_id(&id).await;

        assert!(result.is_err());
        if let Err(error) = result {
            let error_message = error.to_string();
            assert!(error_message.contains("Backup directory does not exist"));
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_find_by_id_info_plist_not_exists() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let metadata_id = "a1b2c3d4e5f67890123456789";

        // Create backup directory but no Info.plist
        temp_dir.child(metadata_id).create_dir_all()?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let id = MetadataId::new(metadata_id)?;
        let result = repo.find_by_id(&id).await;

        assert!(result.is_err());
        if let Err(error) = result {
            let error_message = error.to_string();
            assert!(error_message.contains("Info.plist file not found"));
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_find_by_id_invalid_plist() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let metadata_id = "a1b2c3d4e5f67890123456789";

        // Create backup directory with invalid plist
        temp_dir
            .child(metadata_id)
            .child("Info.plist")
            .write_str(&create_malformed_plist_content())?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let id = MetadataId::new(metadata_id)?;
        let result = repo.find_by_id(&id).await;

        assert!(result.is_err());
        if let Err(error) = result {
            let error_message = error.to_string();
            assert!(error_message.contains("Failed to parse Info.plist file"));
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_find_all_success() -> Result<()> {
        let temp_dir = TempDir::new()?;

        // Create multiple backup directories
        let backup1_id = "a1b2c3d4e5f67890123456789";
        let backup2_id = "b2c3d4e5f67890123456789ab";

        temp_dir
            .child(backup1_id)
            .child("Info.plist")
            .write_str(&create_valid_plist_content())?;

        // Create second backup with different device name
        let plist2 = create_valid_plist_content()
            .replace("iPhone 15 Pro", "iPad Pro")
            .replace("a1b2c3d4e5f67890123456789", backup2_id);

        temp_dir
            .child(backup2_id)
            .child("Info.plist")
            .write_str(&plist2)?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let listing = repo.find_all().await?;

        // Backups are sorted by ID
        let device_names: Vec<&str> = listing.backups.iter().map(Metadata::device_name).collect();
        assert_eq!(device_names, vec!["iPhone 15 Pro", "iPad Pro"]);
        assert!(listing.failures.is_empty(), "{:?}", listing.failures);

        Ok(())
    }

    #[tokio::test]
    async fn test_find_all_with_invalid_directories() -> Result<()> {
        let temp_dir = TempDir::new()?;

        // Create valid backup
        let valid_backup_id = "a1b2c3d4e5f67890123456789";
        temp_dir
            .child(valid_backup_id)
            .child("Info.plist")
            .write_str(&create_valid_plist_content())?;

        // Create invalid backup (no Info.plist)
        temp_dir.child("invalid_backup").create_dir_all()?;

        // Create regular file (should be skipped)
        temp_dir
            .child("regular_file.txt")
            .write_str("not a directory")?;

        // Create backup with invalid plist
        temp_dir
            .child("invalid_plist_backup")
            .child("Info.plist")
            .write_str(&create_malformed_plist_content())?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let listing = repo.find_all().await?;

        // Should return the valid backup, and report the one with an invalid
        // plist instead of hiding it. Folders without Info.plist are not backups.
        let device_names: Vec<&str> = listing.backups.iter().map(Metadata::device_name).collect();
        assert_eq!(device_names, vec!["iPhone 15 Pro"]);
        let failed: Vec<PathBuf> = listing.failures.iter().map(|f| f.path.clone()).collect();
        assert_eq!(failed, vec![temp_dir.path().join("invalid_plist_backup")]);
        assert!(
            listing
                .failures
                .iter()
                .all(|f| f.error.contains("Failed to parse Info.plist file"))
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_find_all_identifies_backups_by_folder() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let plist = create_valid_plist_content()
            .replace("a1b2c3d4e5f67890123456789", "00008110-000A1B2C3D4E801E");
        let current = "00008110-000A1B2C3D4E801E";
        let archived = "00008110-000A1B2C3D4E801E-20260101-120000";
        for folder in [current, archived] {
            temp_dir
                .child(folder)
                .child("Info.plist")
                .write_str(&plist)?;
        }

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let listing = repo.find_all().await?;

        let ids: Vec<&str> = listing.backups.iter().map(|m| m.id().value()).collect();
        assert_eq!(ids, vec![current, archived]);
        assert!(
            listing
                .backups
                .iter()
                .all(|m| m.udid() == "00008110-000A1B2C3D4E801E")
        );

        // The ID is the folder name, so it finds the backup again.
        let found = repo.find_by_id(&MetadataId::new(archived)?).await?;
        assert_eq!(found.id().value(), archived);

        Ok(())
    }

    #[tokio::test]
    async fn test_find_all_lists_40_character_udids() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let udid = "0123456789ABCDEF0123456789ABCDEF01234567";
        let plist = create_valid_plist_content().replace("a1b2c3d4e5f67890123456789", udid);
        temp_dir.child(udid).child("Info.plist").write_str(&plist)?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let listing = repo.find_all().await?;

        let udids: Vec<&str> = listing.backups.iter().map(Metadata::udid).collect();
        assert_eq!(udids, vec![udid]);
        assert!(listing.failures.is_empty(), "{:?}", listing.failures);

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_find_all_reports_info_plist_that_cannot_be_checked() -> Result<()> {
        let temp_dir = TempDir::new()?;
        temp_dir
            .child("a1b2c3d4e5f67890123456789")
            .child("Info.plist")
            .write_str(&create_valid_plist_content())?;
        // Checking for this Info.plist fails, because its folder cannot be
        // read, as for a backup made with sudo. It may be a backup, so it
        // must not be skipped like a folder without Info.plist.
        let unreadable = temp_dir.child("unreadable");
        unreadable
            .child("Info.plist")
            .write_str(&create_valid_plist_content())?;
        set_permissions(unreadable.path(), Permissions::from_mode(0o000))?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let listing = repo.find_all().await;
        set_permissions(unreadable.path(), Permissions::from_mode(0o755))?;
        let listing = listing?;

        assert_eq!(listing.backups.len(), 1);
        let failed: Vec<PathBuf> = listing.failures.iter().map(|f| f.path.clone()).collect();
        assert_eq!(failed, vec![unreadable.path().to_path_buf()]);
        // The cause is shown, not a claim that Info.plist is missing.
        let error = &listing.failures[0].error;
        assert!(error.contains("Permission denied"), "{error}");

        Ok(())
    }

    /// A crafted backup could store a link to another of your files at
    /// `Info.plist`. It is refused, not read (#145).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_find_by_id_refuses_a_linked_info_plist() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let metadata_id = "a1b2c3d4e5f67890123456789";
        temp_dir
            .child("elsewhere.plist")
            .write_str(&create_valid_plist_content())?;
        temp_dir.child(metadata_id).create_dir_all()?;
        symlink(
            temp_dir.path().join("elsewhere.plist"),
            temp_dir.path().join(metadata_id).join("Info.plist"),
        )?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let result = repo.find_by_id(&MetadataId::new(metadata_id)?).await;

        let message = result.err().map_or_default(|error| format!("{error:#}"));
        assert!(message.contains("is a symbolic link"), "{message}");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_find_all_follows_links_to_backups() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let root = temp_dir.child("root");
        root.create_dir_all()?;
        let archive = temp_dir.child("external/archive");
        archive
            .child("Info.plist")
            .write_str(&create_valid_plist_content())?;
        let file = temp_dir.child("notes.txt");
        file.write_str("not a backup")?;
        symlink(archive.path(), root.path().join("archive"))?;
        symlink(file.path(), root.path().join("notes"))?;

        let repo = MetadataRepositoryImpl::new(root.path());
        let listing = repo.find_all().await?;

        let ids: Vec<&str> = listing.backups.iter().map(|m| m.id().value()).collect();
        assert_eq!(ids, vec!["archive"]);
        assert!(listing.failures.is_empty(), "{:?}", listing.failures);

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_find_all_reports_entries_that_cannot_be_checked() -> Result<()> {
        let temp_dir = TempDir::new()?;
        // A link to a backup on a volume that is not mounted
        symlink(
            temp_dir.path().join("unmounted/archive"),
            temp_dir.path().join("archive"),
        )?;
        // A backup whose Info.plist is a link that leads nowhere, which is
        // refused like any link there (#145)
        let broken = temp_dir.child("broken");
        broken.create_dir_all()?;
        symlink(
            temp_dir.path().join("unmounted/Info.plist"),
            broken.path().join("Info.plist"),
        )?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let listing = repo.find_all().await?;

        assert!(listing.backups.is_empty(), "{:?}", listing.backups);
        let failed: Vec<PathBuf> = listing.failures.iter().map(|f| f.path.clone()).collect();
        assert_eq!(
            failed,
            vec![
                temp_dir.path().join("archive"),
                temp_dir.path().join("broken"),
            ]
        );
        assert!(
            listing.failures[1].error.contains("is a symbolic link"),
            "{}",
            listing.failures[1].error
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_find_all_empty_directory() -> Result<()> {
        let temp_dir = TempDir::new()?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let listing = repo.find_all().await?;

        assert!(listing.backups.is_empty(), "{:?}", listing.backups);
        assert!(listing.failures.is_empty(), "{:?}", listing.failures);

        Ok(())
    }

    #[tokio::test]
    async fn test_find_all_backup_root_not_exists() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let temp_path = temp_dir.path().to_path_buf(); // Copy the path before closing
        temp_dir.close()?; // Remove the directory

        let repo = MetadataRepositoryImpl::new(temp_path);
        let result = repo.find_all().await;

        assert!(result.is_err());
        if let Err(error) = result {
            let error_message = error.to_string();
            assert!(error_message.contains("Backup root directory does not exist"));
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_find_by_backup_directory_success() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let backup_dir = temp_dir.child("test_backup");

        backup_dir
            .child("Info.plist")
            .write_str(&create_valid_plist_content())?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let metadata = repo.find_by_backup_directory(backup_dir.path()).await?;

        assert_eq!(metadata.device_name(), "iPhone 15 Pro");

        Ok(())
    }

    #[tokio::test]
    async fn test_find_by_backup_directory_not_directory() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let file_path = temp_dir.child("not_a_directory.txt");
        file_path.write_str("this is a file")?;

        let repo = MetadataRepositoryImpl::new(temp_dir.path());
        let result = repo.find_by_backup_directory(file_path.path()).await;

        assert!(result.is_err());
        if let Err(error) = result {
            let error_message = error.to_string();
            assert!(error_message.contains("Path is not a directory"));
        }

        Ok(())
    }
}
