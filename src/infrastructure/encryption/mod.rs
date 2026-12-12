//! Reading encrypted backups
//!
//! In an encrypted backup, Manifest.db and every file are encrypted with
//! their own keys. Those keys are wrapped with class keys from the backup's
//! keybag, and the class keys are wrapped with a key derived from the backup
//! password.

pub mod cipher;
pub mod encrypted_backup;
pub mod file_key;
pub mod keybag;

pub use encrypted_backup::{DecryptedManifest, EncryptedBackup, remove_decrypted_manifests};
