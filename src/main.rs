//! idig - A tool for extracting files from iPhone backups

// The methods in clippy.toml are disallowed in production code only.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "tests use them to set up and inspect files"
    )
)]

use anyhow::{Context as _, Result};
use clap::Parser as _;
use idig::application::display_service::print_message;
use idig::infrastructure::device::backup::ensure_outside_finder_backups;
use idig::infrastructure::device::provider_for;
use idig::infrastructure::encryption::{
    DecryptedManifest, EncryptedBackup, remove_decrypted_manifests,
};
use idig::infrastructure::plist::entities::BackupManifest;
use idig::{
    AfcFileSystem, Cli, Commands, DatabaseConnection, DeviceBackup, DeviceCommands,
    DeviceListService, DeviceRepositoryImpl, DisplayService, ExtractService, FileRepositoryImpl,
    ListService, MetadataRepositoryImpl, PullService, SearchParams, SearchService,
};
use libc::c_int;
use secrecy::SecretString;
use secrecy::zeroize::Zeroize as _;
use std::env;
use std::fs;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::process;
use std::ptr;
use std::sync::Arc;
use tokio::signal::unix::{SignalKind, signal};

/// Environment variable that supplies the password of an encrypted backup
/// instead of a prompt
const PASSWORD_VARIABLE: &str = "IDIG_BACKUP_PASSWORD";

/// The context of an error from writing the results to stdout
const STDOUT_FAILED: &str = "Failed to write to stdout";

#[tokio::main]
async fn main() -> process::ExitCode {
    let display_service = DisplayService::new();
    match run(&display_service).await {
        Ok(()) => process::ExitCode::SUCCESS,
        Err(error) => {
            // An error can quote names from a backup or a device (#147). As
            // when Rust prints an error returned from `main`, a failure to
            // write it is ignored, so that the exit code stays 1.
            print_message(&format_args!("{}\n", display_service.format_error(&error)));
            process::ExitCode::FAILURE
        }
    }
}

/// Runs the command given on the command line
async fn run(display_service: &DisplayService) -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::List { backups_root } => {
            // Create backup metadata repository and list service
            let backups_root_str = backups_root.to_string_lossy();
            let expanded_backups_root = shellexpand::tilde(&backups_root_str);
            let backups_path = PathBuf::from(expanded_backups_root.as_ref());
            let backup_repo = Arc::new(MetadataRepositoryImpl::new(backups_path));
            let backup_list_service = ListService::new(backup_repo);

            // List all backups
            let listing = backup_list_service
                .list_backups()
                .await
                .context("Error listing backups")?;

            display_service
                .display_metadata_listing(&mut io::stdout().lock(), &listing)
                .context(STDOUT_FAILED)?;
        }
        Commands::Search {
            backup_dir,
            domain_exact,
            domain_contains,
            path_exact,
            path_contains,
            or,
        } => {
            let backup = open_backup(&backup_dir).await?;
            let file_repo = FileRepositoryImpl::new(backup.db);
            let search_service = SearchService::new();

            let params =
                SearchParams::new(domain_exact, domain_contains, path_exact, path_contains, or);

            let listing = search_service.search(&file_repo, params).await?;
            // Rows of the file list that hold no valid file are warned about
            // on stderr, after the files found (#122).
            let warnings = display_service.format_file_load_failures(&listing.failures);
            display_service
                .display_search_results(&mut io::stdout().lock(), listing.files)
                .context(STDOUT_FAILED)?;
            print_message(&warnings);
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
            let backup = open_backup(&backup_dir).await?;
            let file_repo = FileRepositoryImpl::new(backup.db);
            let extract_service = ExtractService::new();

            let params =
                SearchParams::new(domain_exact, domain_contains, path_exact, path_contains, or);

            let result = match &backup.encryption {
                Some((encrypted, _)) => {
                    extract_service
                        .extract_from(&file_repo, encrypted, &output, params)
                        .await?
                }
                None => {
                    extract_service
                        .extract(&file_repo, &backup.path, &output, params)
                        .await?
                }
            };

            display_service
                .display_extract_results(&mut io::stdout().lock(), &result)
                .context(STDOUT_FAILED)?;
            // As `device pull` does, so that a script can tell an incomplete
            // extraction. Files skipped because the backup holds no data for
            // them, such as directories, do not count (#151), even one listed
            // with a size: see https://github.com/akiomik/idig/issues/178.
            if !result.errors.is_empty() {
                return Err(anyhow::anyhow!(
                    "{} file(s) could not be extracted; see the errors above",
                    result.errors.len()
                ));
            }
        }
        Commands::Device { command } => run_device_command(command, display_service).await?,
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
            display_service
                .display_device_list(&mut io::stdout().lock(), &devices)
                .context(STDOUT_FAILED)?;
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
            display_service
                .display_pull_results(&mut io::stdout().lock(), &result)
                .context(STDOUT_FAILED)?;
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

            print_message(&format_args!(
                "{}\n",
                display_service.format_backup_start(&device, &output)
            ));

            let summary = device_backup
                .run(&provider, device, &output, |update| {
                    let line = display_service.format_backup_progress(&update);
                    print_message(&format_args!("\r{line:<60}"));
                })
                .await;
            print_message(&"\n");

            display_service
                .display_backup_summary(&mut io::stdout().lock(), &summary?)
                .context(STDOUT_FAILED)?;
        }
    }

    Ok(())
}

/// Expands a leading `~` in a user-supplied path
fn expand_tilde(path: &Path) -> PathBuf {
    let path_str = path.to_string_lossy();
    PathBuf::from(shellexpand::tilde(&path_str).as_ref())
}

/// A backup opened for `search` and `extract`
struct OpenedBackup {
    /// The backup directory, with `~` expanded
    path: PathBuf,
    db: DatabaseConnection,
    /// For an encrypted backup, its keys and the decrypted Manifest.db, which
    /// is deleted when this is dropped
    encryption: Option<(EncryptedBackup, DecryptedManifest)>,
}

/// Opens the `Manifest.db` of the backup in `backup_dir`, asking for the
/// password if the backup is encrypted
async fn open_backup(backup_dir: &Path) -> Result<OpenedBackup> {
    let backup_dir_str = backup_dir.to_string_lossy();
    let expanded_backup_dir = shellexpand::tilde(&backup_dir_str);
    let backup_path = PathBuf::from(expanded_backup_dir.as_ref());
    let manifest_path = backup_path.join("Manifest.db");
    // A link there is not followed, so a broken one is not missing: opening
    // the database refuses it (#145).
    match fs::symlink_metadata(&manifest_path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(anyhow::anyhow!(
                "Manifest.db not found in backup directory: {}",
                backup_path.display()
            ));
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to check {}", manifest_path.display()));
        }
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
        let password = read_password()?;
        // Installed after the prompt, which turns off echo on the terminal and
        // would leave it off if idig exited from the handler.
        remove_decrypted_manifests_on_signal()?;
        print_message(&"Unlocking the encrypted backup. This takes a few seconds.\n");
        let encrypted = EncryptedBackup::unlock(&backup_path, &password)?;
        let manifest = encrypted.decrypt_manifest()?;
        let db = DatabaseConnection::open(manifest.path()).await?;
        return Ok(OpenedBackup {
            path: backup_path,
            db,
            encryption: Some((encrypted, manifest)),
        });
    }

    let db = DatabaseConnection::open(&manifest_path).await?;
    Ok(OpenedBackup {
        path: backup_path,
        db,
        encryption: None,
    })
}

/// Removes the decrypted copy of Manifest.db and exits when idig is
/// interrupted or terminated, since destructors do not run then
///
/// The handler runs on a worker thread, so it responds even while the main
/// thread is busy extracting files.
fn remove_decrypted_manifests_on_signal() -> Result<()> {
    for (number, status) in signals_to_handle()? {
        // Registered here, before anything is decrypted, rather than in the task.
        let mut received = signal(SignalKind::from_raw(number))?;
        tokio::spawn(async move {
            if received.recv().await.is_some() {
                remove_decrypted_manifests();
                // A failure to write must not end this task before it exits.
                print_message(&"\n");
                process::exit(status);
            }
        });
    }
    Ok(())
}

/// The signals that would stop idig, each with the exit status a shell
/// reports for it (128 plus the signal number)
///
/// Signals that were ignored when idig started are left out, so they stay
/// ignored: `nohup` ignores SIGHUP, and shells start background jobs with
/// SIGINT and SIGQUIT ignored. Installing a handler would replace that.
fn signals_to_handle() -> Result<Vec<(c_int, i32)>> {
    let mut handled = Vec::new();
    for (number, status) in [
        (libc::SIGINT, 130),
        (libc::SIGTERM, 143),
        (libc::SIGHUP, 129),
        (libc::SIGQUIT, 131),
    ] {
        if !is_ignored(number)? {
            handled.push((number, status));
        }
    }
    Ok(handled)
}

/// Returns whether the signal `number` is currently ignored
fn is_ignored(number: c_int) -> Result<bool> {
    Ok(disposition(number)? == libc::SIG_IGN)
}

/// Returns the current disposition of the signal `number`: `SIG_DFL`,
/// `SIG_IGN` or a handler
fn disposition(number: c_int) -> Result<libc::sighandler_t> {
    // SAFETY: `sigaction` is a plain C struct, valid when all zero.
    let mut current: libc::sigaction = unsafe { mem::zeroed() };
    // SAFETY: with a null new action, `sigaction` only writes the current
    // action into `current`, which is valid for writes.
    let result = unsafe { libc::sigaction(number, ptr::null(), &raw mut current) };
    if result != 0 {
        return Err(io::Error::last_os_error().into());
    }
    // Read only the handler, which `sigaction` sets on success. The C library
    // need not leave the rest of the struct initialized (glibc copies parts
    // of a temporary), so the struct is never used as a whole.
    Ok(current.sa_sigaction)
}

/// Moves `password` into a `SecretString` and clears the original
///
/// `SecretString::from(String)` can reallocate when it shrinks the buffer,
/// leaving the old buffer uncleared, so this copies into an exactly sized
/// buffer instead.
fn take_password(password: &mut String) -> SecretString {
    let secret = SecretString::from(password.as_str());
    password.zeroize();
    secret
}

/// Reads the password of an encrypted backup from `IDIG_BACKUP_PASSWORD`, or
/// asks for it on the terminal without echoing it
fn read_password() -> Result<SecretString> {
    if let Ok(mut password) = env::var(PASSWORD_VARIABLE) {
        return Ok(take_password(&mut password));
    }
    rpassword::prompt_password("Password for the encrypted backup: ")
        .map(|mut password| take_password(&mut password))
        .map_err(|error| {
            anyhow::anyhow!(
                "Failed to read the backup password ({error}). Run idig in a terminal, \
                 or set {PASSWORD_VARIABLE}."
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::ExposeSecret as _;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::slice;
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use tokio::runtime;

    /// The allocator of this test binary, which checks the buffer in
    /// [`WATCHED`] when it is freed
    #[global_allocator]
    static ALLOCATOR: WatchingAllocator = WatchingAllocator;

    /// The address of the buffer to check when it is freed, or 0
    static WATCHED: AtomicUsize = AtomicUsize::new(0);
    /// How many bytes at its start to check, all initialized before it was
    /// watched
    static WATCHED_LENGTH: AtomicUsize = AtomicUsize::new(0);
    /// What the check found: [`NOT_FREED`], [`FREED_ZEROED`] or
    /// [`FREED_WITH_DATA`]
    static WATCHED_STATE: AtomicU8 = AtomicU8::new(NOT_FREED);
    const NOT_FREED: u8 = 0;
    const FREED_ZEROED: u8 = 1;
    const FREED_WITH_DATA: u8 = 2;

    /// Forwards to the system allocator. When the watched buffer is freed, it
    /// records whether its first bytes were all zero, and stops watching,
    /// since its address may be reused.
    ///
    /// This observes a buffer only while it is still allocated, so it stays
    /// sound whatever the code under test does with it, unlike reading it
    /// through a pointer kept from before.
    struct WatchingAllocator;

    // SAFETY: every call is forwarded to `System` with the caller's arguments.
    // The check only reads the buffer being freed, before it is freed, and
    // allocates nothing.
    unsafe impl GlobalAlloc for WatchingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: the caller's guarantees for `alloc` hold for `System`.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            let address = ptr.addr();
            if address != 0
                && WATCHED
                    .compare_exchange(address, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                let length = WATCHED_LENGTH.load(Ordering::SeqCst).min(layout.size());
                // SAFETY: `ptr` is still allocated, with at least `length`
                // bytes. The test initialized them before it watched the
                // buffer, and safe code cannot make them uninitialized again.
                let bytes = unsafe { slice::from_raw_parts(ptr, length) };
                let state = if bytes.iter().all(|&byte| byte == 0) {
                    FREED_ZEROED
                } else {
                    FREED_WITH_DATA
                };
                WATCHED_STATE.store(state, Ordering::SeqCst);
            }
            // SAFETY: the caller's guarantees for `dealloc` hold for `System`.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    /// Set in the child process that [`test_signal_dispositions`] starts
    const SIGNAL_CHILD: &str = "IDIG_TEST_SIGNAL_CHILD";

    /// Sets the disposition of the signal `number` in this process
    fn set_disposition(number: c_int, handler: libc::sighandler_t) {
        // SAFETY: SIG_IGN and SIG_DFL install no handler code; this runs only
        // in the child process, which no other test shares.
        unsafe { libc::signal(number, handler) };
    }

    /// Checks which signals idig handles, starting from known dispositions
    ///
    /// Dispositions belong to the whole process and are inherited from
    /// whatever started the tests (`nohup` or a background job ignores
    /// some). So the checks run in a child process, this test binary run again
    /// with only this test, which sets every disposition it relies on.
    #[test]
    fn test_signal_dispositions() -> Result<()> {
        if env::var_os(SIGNAL_CHILD).is_some() {
            return check_signal_dispositions();
        }
        let output = process::Command::new(env::current_exe()?)
            .args(["--exact", "tests::test_signal_dispositions", "--nocapture"])
            .env(SIGNAL_CHILD, "1")
            .output()?;

        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // Make sure the child ran the checks rather than filtering them out.
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        Ok(())
    }

    fn check_signal_dispositions() -> Result<()> {
        let all = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];
        for number in all {
            set_disposition(number, libc::SIG_DFL);
        }
        set_disposition(libc::SIGUSR2, libc::SIG_DFL);
        assert!(!is_ignored(libc::SIGUSR2)?);
        set_disposition(libc::SIGUSR2, libc::SIG_IGN);
        assert!(is_ignored(libc::SIGUSR2)?);

        assert_eq!(
            signals_to_handle()?,
            [
                (libc::SIGINT, 130),
                (libc::SIGTERM, 143),
                (libc::SIGHUP, 129),
                (libc::SIGQUIT, 131)
            ]
        );

        // `nohup` starts idig with SIGHUP ignored, and a shell starts a
        // background job with SIGINT and SIGQUIT ignored.
        set_disposition(libc::SIGHUP, libc::SIG_IGN);
        assert_eq!(
            signals_to_handle()?,
            [
                (libc::SIGINT, 130),
                (libc::SIGTERM, 143),
                (libc::SIGQUIT, 131)
            ]
        );
        set_disposition(libc::SIGINT, libc::SIG_IGN);
        set_disposition(libc::SIGQUIT, libc::SIG_IGN);
        assert_eq!(signals_to_handle()?, [(libc::SIGTERM, 143)]);

        // Under `nohup`, every signal but SIGHUP gets a handler, and SIGHUP
        // stays ignored (#119). Handlers cannot be removed again, so this is
        // checked once.
        set_disposition(libc::SIGINT, libc::SIG_DFL);
        set_disposition(libc::SIGQUIT, libc::SIG_DFL);
        runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { remove_decrypted_manifests_on_signal() })?;
        for number in [libc::SIGINT, libc::SIGTERM, libc::SIGQUIT] {
            let handler = disposition(number)?;
            assert_ne!(handler, libc::SIG_DFL, "signal {number} has no handler");
            assert_ne!(handler, libc::SIG_IGN, "signal {number} is ignored");
        }
        assert!(is_ignored(libc::SIGHUP)?, "SIGHUP is no longer ignored");
        Ok(())
    }

    /// The typed password's bytes are overwritten, not only forgotten as
    /// `String::clear` would, also those deleted with Backspace, which remain
    /// past its end (#119)
    #[test]
    fn test_take_password_clears_the_original() {
        let mut typed = String::with_capacity(64);
        typed.push_str("correct horse battery");
        let written = typed.len();
        typed.truncate("correct horse".len());
        WATCHED_LENGTH.store(written, Ordering::SeqCst);
        WATCHED.store(typed.as_ptr().addr(), Ordering::SeqCst);

        let password = take_password(&mut typed);
        let emptied = typed.is_empty();
        drop(typed);

        assert_eq!(password.expose_secret(), "correct horse");
        assert!(emptied);
        assert_eq!(WATCHED_STATE.load(Ordering::SeqCst), FREED_ZEROED);
    }
}
