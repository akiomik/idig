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
use idig::application::display_service::{Message, print_line, print_message, stdout};
#[cfg(target_os = "macos")]
use idig::application::system::ensure_supported;
use idig::infrastructure::device::backup::ensure_outside_finder_backups;
use idig::infrastructure::device::provider_for;
use idig::infrastructure::encryption::{DecryptedManifest, EncryptedBackup};
use idig::infrastructure::plist::entities::{AppNames, BackupManifest};
use idig::infrastructure::private_files::remove_private_files;
use idig::{
    AfcFileSystem, BackupBar, BackupDir, Cli, Commands, DatabaseConnection, DeviceBackup,
    DeviceCommands, DeviceListService, DeviceRepositoryImpl, DisplayService, DomainListService,
    ExtractBar, ExtractService, FileRepositoryImpl, ListService, MetadataRepositoryImpl, Output,
    PullService, SearchParams, SearchService, UnlockSpinner,
};
use libc::c_int;
use secrecy::SecretString;
use secrecy::zeroize::Zeroize;
use std::env;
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
            print_line(&display_service.format_error(&error));
            process::ExitCode::FAILURE
        }
    }
}

/// Runs the command given on the command line
async fn run(display_service: &DisplayService) -> Result<()> {
    let cli = Cli::parse();
    // After the arguments are read, so that `--help` and `--version` work
    // anywhere
    #[cfg(target_os = "macos")]
    ensure_supported()?;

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
                .display_metadata_listing(&mut stdout().context(STDOUT_FAILED)?, &listing)
                .context(STDOUT_FAILED)?;
        }
        Commands::Domains { backup_dir } => list_domains(&backup_dir, display_service).await?,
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
                .display_search_results(&mut stdout().context(STDOUT_FAILED)?, listing.files)
                .context(STDOUT_FAILED)?;
            print_message(&warnings);
        }
        Commands::Extract {
            backup_dir,
            output,
            into_existing,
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
            let output = expand_tilde(Path::new(&output));
            let output = output_dir(&output, into_existing);

            // Started with the first file, once it is known how much there is
            let mut bar = None;
            let progress = |progress| {
                bar.get_or_insert_with(|| ExtractBar::start(&progress))
                    .update(&progress);
            };
            let result = match &backup.files {
                BackupFiles::Encrypted { backup, .. } => {
                    extract_service
                        .extract_from(&file_repo, backup, output, params, progress)
                        .await?
                }
                BackupFiles::Plain(dir) => {
                    extract_service
                        .extract(&file_repo, dir, output, params, progress)
                        .await?
                }
            };
            // Erased before the results are written
            drop(bar);

            display_service
                .display_extract_results(&mut stdout().context(STDOUT_FAILED)?, &result)
                .context(STDOUT_FAILED)?;
            // As `device pull` does, so that a script can tell an incomplete
            // extraction. Files skipped because the backup rightly holds no
            // data for them, directories, links and empty files, do not count
            // (#151). A file whose data is missing is an error (#178).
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

/// Lists the domains of the backup in `backup_dir`, with the names of their
/// apps
async fn list_domains(backup_dir: &Path, display_service: &DisplayService) -> Result<()> {
    let backup = open_backup(backup_dir).await?;
    let dir = match &backup.files {
        BackupFiles::Encrypted { backup, .. } => backup.dir(),
        BackupFiles::Plain(dir) => dir,
    };
    let file_repo = FileRepositoryImpl::new(backup.db);

    let listing = DomainListService::new().list_domains(&file_repo).await?;
    // The domains and their counts are complete without the names, so
    // they are shown before a failure to read those is reported.
    let bundle_ids = listing
        .domains
        .iter()
        .filter_map(|summary| summary.domain.app_bundle_id())
        .collect();
    let (app_names, failure) = match AppNames::load(dir, bundle_ids) {
        Ok(found) => (found, None),
        Err(error) => (AppNames::default(), Some(error)),
    };
    // As for `search`, on stderr after the domains found (#122)
    let warnings = display_service.format_file_load_failures(&listing.failures);
    display_service
        .display_domain_list(
            &mut stdout().context(STDOUT_FAILED)?,
            &listing.domains,
            &app_names.names,
        )
        .context(STDOUT_FAILED)?;
    print_message(&warnings);
    if let Some(error) = failure {
        return Err(error.context("The names of the apps could not be read"));
    }
    if app_names.unreadable > 0 {
        return Err(anyhow::anyhow!(
            "The names of {} app(s) in Info.plist could not be read",
            app_names.unreadable
        ));
    }
    Ok(())
}

/// The output directory `path` of `extract` or `device pull`: a new one,
/// unless `--into-existing` was given (#200)
const fn output_dir(path: &Path, into_existing: bool) -> Output<'_> {
    if into_existing {
        Output::Existing(path)
    } else {
        Output::New(path)
    }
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
                .display_device_list(&mut stdout().context(STDOUT_FAILED)?, &devices)
                .context(STDOUT_FAILED)?;
        }
        DeviceCommands::Pull {
            path,
            output,
            into_existing,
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

            let output = expand_tilde(&output);
            let result = PullService::new()
                .pull(&mut file_system, &path, output_dir(&output, into_existing))
                .await?;
            display_service
                .display_pull_results(&mut stdout().context(STDOUT_FAILED)?, &result)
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

            print_line(&display_service.format_backup_start(&device, &output));

            let bar = BackupBar::start();
            let summary = device_backup
                .run(&provider, device, &output, |update| bar.update(&update))
                .await;
            // Erased before the results, or an error, are written
            drop(bar);
            // A failed backup is reported as such, even where stdout could
            // not be reached either.
            let summary = summary?;

            display_service
                .display_backup_summary(&mut stdout().context(STDOUT_FAILED)?, &summary)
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

/// A backup opened for `domains`, `search` and `extract`
struct OpenedBackup {
    db: DatabaseConnection,
    /// Where `extract` reads the files from
    files: BackupFiles,
}

/// Where `extract` reads the files of an opened backup from
enum BackupFiles {
    /// An unencrypted backup's directory, with `~` expanded, opened once
    Plain(BackupDir),
    /// An encrypted backup, opened and unlocked
    Encrypted {
        backup: EncryptedBackup,
        /// The decrypted Manifest.db, kept until this is dropped, which
        /// deletes it
        _decrypted: DecryptedManifest,
    },
}

/// Opens the `Manifest.db` of the backup in `backup_dir`, asking for the
/// password if the backup is encrypted
async fn open_backup(backup_dir: &Path) -> Result<OpenedBackup> {
    let backup_dir_str = backup_dir.to_string_lossy();
    let expanded_backup_dir = shellexpand::tilde(&backup_dir_str);
    let backup_path = PathBuf::from(expanded_backup_dir.as_ref());
    let manifest_path = backup_path.join("Manifest.db");
    // The backup is opened once, and its files are read through it without
    // following a link (#145, #198). SQLite reads Manifest.db through it
    // too, or a copy of it when a `-wal` or `-journal` is beside it.
    let backup = BackupDir::open(&backup_path)?;
    if backup.open_file("Manifest.db")?.is_none() {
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
        && matches!(BackupManifest::load(&backup), Ok(Some(manifest)) if manifest.is_encrypted)
    {
        let password = read_password()?;
        // Installed after the prompt, which turns off echo on the terminal and
        // would leave it off if idig exited from the handler.
        remove_private_files_on_signal()?;
        let spinner = UnlockSpinner::start();
        if spinner.is_hidden() {
            print_message(&Message::UNLOCKING);
        }
        let encrypted = EncryptedBackup::unlock(backup, &password)?;
        drop(spinner);
        if encrypted.has_unread_log() {
            print_message(&Message::LOG_NOT_READ);
        }
        let manifest = encrypted.decrypt_manifest()?;
        let db = DatabaseConnection::open(manifest.path()).await?;
        return Ok(OpenedBackup {
            db,
            files: BackupFiles::Encrypted {
                backup: encrypted,
                _decrypted: manifest,
            },
        });
    }

    // The handler that removes the copy is set up only for a copy, so that
    // a signal otherwise stops idig as it always has.
    let db = DatabaseConnection::open_backup(&backup, remove_private_files_on_signal).await?;
    Ok(OpenedBackup {
        db,
        files: BackupFiles::Plain(backup),
    })
}

/// Removes idig's private files, such as the decrypted copy of an encrypted
/// backup's Manifest.db, and exits when idig is interrupted or terminated,
/// since destructors do not run then
///
/// The handler runs on a worker thread, so it responds even while the main
/// thread is busy extracting files.
fn remove_private_files_on_signal() -> Result<()> {
    for (number, status) in signals_to_handle()? {
        // Registered here, before anything is decrypted, rather than in the task.
        let mut received = signal(SignalKind::from_raw(number))?;
        tokio::spawn(async move {
            if received.recv().await.is_some() {
                remove_private_files();
                // A failure to write must not end this task before it exits.
                print_message(&Message::LINE_BREAK);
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
/// buffer instead. The original is wiped with `Zeroize`, which overwrites a
/// `String`'s whole buffer, also the bytes past its end, before clearing it.
/// It takes any such type, so that a test can check that it is wiped (#119).
fn take_password<P: AsRef<str> + Zeroize>(password: &mut P) -> SecretString {
    let secret = SecretString::from(password.as_ref());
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
    use std::ffi::OsStr;
    use std::time::Duration;
    use tokio::runtime;
    use tokio::time;

    /// Set in the child processes that [`test_signal_dispositions`] starts,
    /// to the signals that they start with ignored
    const SIGNAL_CHILD: &str = "IDIG_TEST_SIGNAL_CHILD";
    /// Set in those child processes to the signal that stops them
    const SIGNAL_TO_RAISE: &str = "IDIG_TEST_SIGNAL_TO_RAISE";
    /// Printed by a child once its checks have passed, before a signal stops
    /// it
    const CHECKED: &str = "signal dispositions checked";

    /// Unblocks the signal `number` in this thread, which may have inherited
    /// a mask that blocks it from whatever started the tests
    fn unblock(number: c_int) -> Result<()> {
        // SAFETY: `sigset_t` is a plain C type, valid when all zero.
        let mut set: libc::sigset_t = unsafe { mem::zeroed() };
        // SAFETY: `set` is valid for writes.
        unsafe { libc::sigemptyset(&raw mut set) };
        // SAFETY: `set` is initialized, and `number` is a valid signal.
        unsafe { libc::sigaddset(&raw mut set, number) };
        // SAFETY: `set` is initialized, and the old mask may be null.
        let result =
            unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, ptr::null_mut()) };
        anyhow::ensure!(result == 0, "Failed to unblock signal {number}: {result}");
        Ok(())
    }

    /// Sets the disposition of the signal `number` in this process
    fn set_disposition(number: c_int, handler: libc::sighandler_t) {
        // SAFETY: SIG_IGN and SIG_DFL install no handler code; this runs only
        // in the child process, which no other test shares.
        unsafe { libc::signal(number, handler) };
    }

    /// Checks which signals idig handles, starting from known dispositions
    ///
    /// Dispositions and signal masks are inherited from whatever started the
    /// tests (`nohup` or a background job ignores some). So the checks run in
    /// child processes, this test binary run again with only this test, which
    /// set every disposition and unblock every signal they rely on.
    #[test]
    fn test_signal_dispositions() -> Result<()> {
        if let (Some(ignored), Some(stop)) =
            (env::var_os(SIGNAL_CHILD), env::var(SIGNAL_TO_RAISE).ok())
        {
            return check_signal_dispositions(&ignored, stop.parse()?);
        }
        // Each signal starts ignored in one child and not in another. Each
        // handled signal stops a child, which then exits with its status.
        for (ignored, stop, status) in [
            // As under `nohup`
            ("SIGHUP", libc::SIGINT, 130),
            ("SIGHUP", libc::SIGTERM, 143),
            ("SIGHUP", libc::SIGQUIT, 131),
            // As a background job
            ("SIGINT SIGQUIT", libc::SIGTERM, 143),
            ("SIGINT SIGTERM SIGQUIT", libc::SIGHUP, 129),
        ] {
            let output = process::Command::new(env::current_exe()?)
                .args(["--exact", "tests::test_signal_dispositions", "--nocapture"])
                .env(SIGNAL_CHILD, ignored)
                .env(SIGNAL_TO_RAISE, stop.to_string())
                .output()?;

            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(status),
                "{ignored}, signal {stop}: {stdout}{stderr}"
            );
            // Make sure the child ran the checks rather than filtering them out.
            assert!(stdout.contains(CHECKED), "{ignored}: {stdout}{stderr}");
        }
        Ok(())
    }

    fn check_signal_dispositions(start_ignored: &OsStr, stop: c_int) -> Result<()> {
        let all = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];
        for number in all {
            set_disposition(number, libc::SIG_DFL);
            unblock(number)?;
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

        // Then the handlers are registered: only the signals that were not
        // ignored get one (#119). Handlers cannot be removed again, so each
        // child checks one start.
        let names = [
            ("SIGINT", libc::SIGINT),
            ("SIGTERM", libc::SIGTERM),
            ("SIGHUP", libc::SIGHUP),
            ("SIGQUIT", libc::SIGQUIT),
        ];
        let ignored = start_ignored
            .to_str()
            .context("The ignored signals are not UTF-8")?
            .split_whitespace()
            .map(|name| {
                names
                    .iter()
                    .find(|(known, _)| *known == name)
                    .map(|&(_, number)| number)
                    .with_context(|| format!("Unknown signal {name}"))
            })
            .collect::<Result<Vec<_>>>()?;
        let handled: Vec<c_int> = all
            .into_iter()
            .filter(|number| !ignored.contains(number))
            .collect();
        for number in all {
            set_disposition(number, libc::SIG_DFL);
        }
        for &number in &ignored {
            set_disposition(number, libc::SIG_IGN);
        }
        runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                remove_private_files_on_signal()?;
                for &number in &handled {
                    let current = disposition(number)?;
                    assert_ne!(current, libc::SIG_DFL, "signal {number} has no handler");
                    assert_ne!(current, libc::SIG_IGN, "signal {number} is ignored");
                }
                for &number in &ignored {
                    assert!(is_ignored(number)?, "signal {number} is no longer ignored");
                }
                assert!(handled.contains(&stop), "signal {stop} is not handled");
                // The handlers' tasks run meanwhile, and must wait for a
                // signal rather than exit.
                time::sleep(Duration::from_millis(50)).await;
                println!("{CHECKED}");

                // The handler exits with the signal's status, which the parent
                // checks.
                // SAFETY: `raise` only sends a signal to this thread, and this
                // child process runs no other test.
                unsafe { libc::raise(stop) };
                time::sleep(Duration::from_secs(10)).await;
                anyhow::bail!("signal {stop} did not stop the process")
            })
    }

    /// A typed password that records whether it was wiped
    struct Typed {
        text: String,
        wiped: bool,
    }

    impl AsRef<str> for Typed {
        fn as_ref(&self) -> &str {
            &self.text
        }
    }

    impl Zeroize for Typed {
        fn zeroize(&mut self) {
            self.text.zeroize();
            self.wiped = true;
        }
    }

    /// The typed password is wiped with `Zeroize`, which overwrites its bytes,
    /// rather than only forgotten, as `String::clear` would (#119). That
    /// `Zeroize` overwrites a `String`'s whole buffer is the `zeroize` crate's
    /// to ensure.
    #[test]
    fn test_take_password_wipes_the_original() {
        // Spaces are part of the password, so they are kept.
        let mut typed = Typed {
            text: " correct horse ".to_owned(),
            wiped: false,
        };

        let password = take_password(&mut typed);

        assert_eq!(password.expose_secret(), " correct horse ");
        assert!(typed.wiped);
        assert!(typed.text.is_empty(), "{:?}", typed.text);

        // A password deleted with Backspace is empty, but its bytes may still
        // be in the buffer, so it is wiped too.
        let mut deleted = Typed {
            text: "correct horse".to_owned(),
            wiped: false,
        };
        deleted.text.clear();

        let empty = take_password(&mut deleted);

        assert_eq!(empty.expose_secret(), "");
        assert!(deleted.wiped);
    }
}
