//! Display service for formatting and presenting search results

// BackupEntry is no longer used since ListService only returns Metadata
use crate::{
    BackupDevice, BackupProgressUpdate, BackupSummary, Device, ExtractResult, File,
    FileLoadFailure, Metadata, MetadataListing, MetadataLoadFailure, PullResult,
};
use std::backtrace::BacktraceStatus;
use std::borrow::Cow;
use std::fmt::{self, Display, Write as _};
use std::fs;
use std::io::{self, LineWriter, Write as _};
use std::os::fd::AsFd as _;
use std::path::Path;
use tabled::{Table, Tabled, settings::Style};

/// Returns a writer to stdout that reports every failure, for results
///
/// It writes through a duplicate of descriptor 1. Rust's own stdout takes
/// EBADF for success, so results written to a stdout open only for reading,
/// as with `1</dev/null`, would be lost while the command still exits with 0
/// (#172). Writing to the duplicate fails with EBADF instead, which
/// `write_line` returns.
///
/// It is made only when the results are about to be written. So `extract`,
/// `device pull` and `device backup` still do their work, and only the
/// summary is lost, as with `ls`, which fails when it writes.
///
/// A closed stdout, as with `>&-`, is not caught. Rust opens `/dev/null` in
/// its place before `main`, for reading and writing, so results are thrown
/// away as with `>/dev/null`. That cannot be told apart from a stdout that a
/// service has set to `/dev/null` in the same way on purpose.
///
/// Each line is written when it ends, as Rust's stdout does.
///
/// # Errors
///
/// Returns a failure to duplicate descriptor 1, such as EMFILE when idig
/// has too many files open
#[inline]
pub fn stdout() -> io::Result<LineWriter<fs::File>> {
    #[expect(
        clippy::disallowed_methods,
        reason = "this is the one place that reaches stdout, to duplicate it"
    )]
    let stdout = io::stdout();
    let duplicate = stdout.as_fd().try_clone_to_owned()?;
    Ok(LineWriter::new(fs::File::from(duplicate)))
}

/// Writes `text` and a newline to `out`, which is `stdout()` outside tests
///
/// Rust ignores SIGPIPE, so once the reader of stdout has gone, as `head`
/// does when it has the lines it wants, writing fails with EPIPE instead of
/// ending idig, and `println!` would panic (#164). The rest of the output is
/// then dropped and the command goes on, so that it ends as it would have.
///
/// # Errors
///
/// Returns any other failure to write, such as a full disk
fn write_line(out: &mut impl io::Write, text: &impl Display) -> io::Result<()> {
    match writeln!(out, "{text}") {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

/// Writes `text` to stderr, ignoring a failure
///
/// What idig writes to stderr are messages about the command, not its
/// results, so a failure to write them, such as a reader that has gone, does
/// not stop it (#164). `println!` and `eprintln!` would panic instead.
#[inline]
pub fn print_message(text: &impl Display) {
    #[expect(
        clippy::disallowed_methods,
        reason = "this is the one place that writes to stderr"
    )]
    let mut stderr = io::stderr();
    let _ = write!(stderr, "{text}");
}

/// Returns `text` with the characters that could control a terminal, or
/// change how the text around them is laid out, escaped
///
/// Names from a backup or a device may have been crafted. Printed as they
/// are, control characters in them could send escape sequences to the
/// terminal, or add lines to a table to forge rows (#147). C0 and C1 controls
/// and DEL are shown as escapes such as `\u{1b}`, or as `\n`, `\r` and `\t`.
/// So are line and paragraph separators, and the format characters that
/// change the direction of text, which could make a name read as another.
/// Everything else, including a backslash, is shown as it is, so that
/// ordinary names stay readable. Other invisible characters, such as U+200B,
/// are left for #163.
#[must_use]
#[inline]
pub fn escape_controls(text: &str) -> Cow<'_, str> {
    if !text.chars().any(needs_escape) {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            _ if needs_escape(character) => escaped.extend(character.escape_unicode()),
            _ => escaped.push(character),
        }
    }
    Cow::Owned(escaped)
}

/// Returns whether `escape_controls` escapes `character`
const fn needs_escape(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            // Arabic letter mark, left-to-right and right-to-left marks
            '\u{061c}' | '\u{200e}' | '\u{200f}'
            // Line and paragraph separators, then embeddings and overrides
            | '\u{2028}'..='\u{202e}'
            // Isolates
            | '\u{2066}'..='\u{2069}'
        )
}

/// Returns the path `path` as `escape_controls` shows it
fn escape_path(path: &Path) -> String {
    escape_controls(&path.to_string_lossy()).into_owned()
}

/// Text from a backup or a device in a table, shown with `escape_controls`
struct Shown(String);

impl Shown {
    fn new(text: &str) -> Self {
        Self(escape_controls(text).into_owned())
    }
}

impl Display for Shown {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Text that a function writes as it is formatted. Tables with a row per file
/// are written this way, so that a large one is not held in memory whole.
struct Rendered<F>(F);

impl<F: Fn(&mut fmt::Formatter<'_>) -> fmt::Result> Display for Rendered<F> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        (self.0)(formatter)
    }
}

/// Returns what `write` writes as text to display
const fn rendered<F: Fn(&mut fmt::Formatter<'_>) -> fmt::Result>(write: F) -> Rendered<F> {
    Rendered(write)
}

/// Returns a table of the counts of files done as `done`, skipped and failed
fn stats_table(done: &str, done_count: usize, skipped_count: usize, error_count: usize) -> Table {
    let rows = [
        ExtractionStatsRow {
            status: done.to_owned(),
            count: done_count,
        },
        ExtractionStatsRow {
            status: "Skipped".to_owned(),
            count: skipped_count,
        },
        ExtractionStatsRow {
            status: "Errors".to_owned(),
            count: error_count,
        },
    ];
    let mut table = Table::new(rows);
    table.with(Style::rounded());
    table
}

/// Returns a table of the paths in `errors` and their errors, or `None` if
/// there are none
fn error_table<'error>(
    errors: impl ExactSizeIterator<Item = (&'error str, &'error str)>,
) -> Option<Table> {
    if errors.len() == 0 {
        return None;
    }
    let rows: Vec<ExtractionErrorRow> = errors
        .map(|(path, error)| ExtractionErrorRow {
            path: Shown::new(path),
            error: Shown::new(error),
        })
        .collect();
    let mut table = Table::new(rows);
    table.with(Style::rounded());
    Some(table)
}

/// Returns the search results `results` as `search` prints them
fn search_results(results: Vec<File>) -> impl Display {
    let found = (!results.is_empty()).then(|| {
        let count = results.len();
        let rows: Vec<FileTableRow> = results
            .into_iter()
            .map(|file| FileTableRow {
                id: Shown::new(file.id().value()),
                domain: Shown::new(file.domain().value()),
                path: Shown::new(file.relative_path().value()),
            })
            .collect();
        let mut table = Table::new(rows);
        table.with(Style::rounded());
        (count, table)
    });
    rendered(move |formatter| match &found {
        None => formatter.write_str("No files found matching the search criteria."),
        Some((count, table)) => write!(formatter, "Found {count} file(s):\n{table}"),
    })
}

/// Returns the result `result` as `extract` prints it
fn extract_results(result: &ExtractResult) -> impl Display {
    let stats = stats_table(
        "Extracted",
        result.extracted_count,
        result.skipped_count,
        result.errors.len(),
    );
    let errors = error_table(
        result
            .errors
            .iter()
            .map(|error| (error.relative_path.as_str(), error.error.as_str())),
    );
    rendered(move |formatter| {
        write!(formatter, "Extraction completed:\n{stats}")?;
        if let Some(errors) = &errors {
            write!(formatter, "\n\nError details:\n{errors}")?;
        }
        Ok(())
    })
}

/// Returns the result `result` as `device pull` prints it
fn pull_results(result: &PullResult) -> impl Display {
    let stats = stats_table(
        "Pulled",
        result.pulled_count,
        result.skipped_count,
        result.errors.len(),
    );
    let errors = error_table(
        result
            .errors
            .iter()
            .map(|error| (error.path.as_str(), error.error.as_str())),
    );
    let total = format_bytes(result.total_bytes);
    rendered(move |formatter| {
        write!(formatter, "Pull completed ({total}):\n{stats}")?;
        if let Some(errors) = &errors {
            write!(formatter, "\nError details:\n{errors}")?;
        }
        Ok(())
    })
}

/// Represents a device connection for table display
#[derive(Tabled)]
struct DeviceTableRow {
    #[tabled(rename = "UDID")]
    udid: Shown,
    #[tabled(rename = "Connection")]
    connection: String,
    #[tabled(rename = "Name")]
    name: Shown,
    #[tabled(rename = "Model")]
    product_type: Shown,
    #[tabled(rename = "iOS")]
    product_version: Shown,
}

/// Represents a file for table display
#[derive(Tabled)]
struct FileTableRow {
    #[tabled(rename = "ID")]
    id: Shown,
    #[tabled(rename = "Domain")]
    domain: Shown,
    #[tabled(rename = "Path")]
    path: Shown,
}

/// Represents extraction statistics for table display
#[derive(Tabled)]
struct ExtractionStatsRow {
    #[tabled(rename = "Status")]
    status: String,
    #[tabled(rename = "Count")]
    count: usize,
}

/// Represents a metadata row for table display
#[derive(Tabled)]
struct MetadataTableRow {
    #[tabled(rename = "ID")]
    id: Shown,
    #[tabled(rename = "Device")]
    device_name: Shown,
    #[tabled(rename = "Product")]
    product_name: Shown,
    #[tabled(rename = "Last Backup")]
    last_backup_date: String,
}

/// Represents extraction errors for table display
#[derive(Tabled)]
struct ExtractionErrorRow {
    #[tabled(rename = "File Path")]
    path: Shown,
    #[tabled(rename = "Error")]
    error: Shown,
}

/// Service for handling result display operations
#[non_exhaustive]
pub struct DisplayService;

impl DisplayService {
    /// Create a new display service instance
    #[must_use]
    #[inline]
    pub const fn new() -> Self {
        Self
    }

    /// Formats warnings for rows of the file list that hold no valid file
    ///
    /// The file ID and path are shown as stored, with quotes, and with
    /// control characters escaped, since they come from a backup that may
    /// have been crafted. The error can quote them too.
    #[must_use]
    #[inline]
    pub fn format_file_load_failures(&self, failures: &[FileLoadFailure]) -> String {
        let mut output = String::new();
        for failure in failures {
            output.push_str("Warning: skipped a row of Manifest.db");
            if let Some(path) = &failure.relative_path {
                let _ = write!(output, " for {path:?}");
            }
            if let Some(id) = &failure.file_id {
                let _ = write!(output, " with file ID {id:?}");
            }
            let _ = writeln!(output, ": {}", escape_controls(&failure.error));
        }
        output
    }

    /// Writes search results to `out`, which is stdout outside tests
    ///
    /// # Errors
    ///
    /// Returns a failure to write, other than the reader of `out` having gone
    /// (see `write_line`)
    #[inline]
    pub fn display_search_results(
        &self,
        out: &mut impl io::Write,
        results: Vec<File>,
    ) -> io::Result<()> {
        write_line(out, &search_results(results))
    }

    /// Writes extract results to `out`, which is stdout outside tests
    ///
    /// # Errors
    ///
    /// Returns a failure to write, other than the reader of `out` having gone
    /// (see `write_line`)
    #[inline]
    pub fn display_extract_results(
        &self,
        out: &mut impl io::Write,
        result: &ExtractResult,
    ) -> io::Result<()> {
        write_line(out, &extract_results(result))
    }

    /// Writes the backups in `listing` to `out`, which is stdout outside tests,
    /// then warns on stderr about backups whose metadata could not be loaded
    ///
    /// # Errors
    ///
    /// Returns a failure to write, other than the reader of `out` having gone
    /// (see `write_line`)
    #[inline]
    pub fn display_metadata_listing(
        &self,
        out: &mut impl io::Write,
        listing: &MetadataListing,
    ) -> io::Result<()> {
        self.display_metadata_list(out, &listing.backups)?;
        if !listing.failures.is_empty() {
            print_message(&self.format_metadata_load_failures(&listing.failures));
        }
        Ok(())
    }

    /// Formats warnings for backups whose metadata could not be loaded
    #[must_use]
    #[inline]
    pub fn format_metadata_load_failures(&self, failures: &[MetadataLoadFailure]) -> String {
        failures
            .iter()
            .map(|failure| {
                format!(
                    "Warning: could not read the backup in {}: {}\n",
                    escape_path(&failure.path),
                    escape_controls(&failure.error)
                )
            })
            .collect::<Vec<_>>()
            .concat()
    }

    /// Writes a list of metadata as a table (without directory paths) to `out`,
    /// which is stdout outside tests
    ///
    /// # Errors
    ///
    /// Returns a failure to write, other than the reader of `out` having gone
    /// (see `write_line`)
    #[inline]
    pub fn display_metadata_list(
        &self,
        out: &mut impl io::Write,
        metadata_list: &[Metadata],
    ) -> io::Result<()> {
        write_line(out, &self.format_metadata_list(metadata_list))
    }

    /// Formats a list of metadata as a table (without directory paths)
    #[must_use]
    #[inline]
    pub fn format_metadata_list(&self, metadata_list: &[Metadata]) -> String {
        if metadata_list.is_empty() {
            return "No backups found.".to_owned();
        }

        let rows: Vec<MetadataTableRow> = metadata_list
            .iter()
            .map(|metadata| MetadataTableRow {
                id: Shown::new(&metadata.id().to_string()),
                device_name: Shown::new(metadata.device_name()),
                product_name: Shown::new(metadata.product_name()),
                last_backup_date: metadata.last_backup_date().to_string(),
            })
            .collect();

        let table = Table::new(rows).with(Style::rounded()).to_string();
        format!("{table}\n\nFound {} backup(s)", metadata_list.len())
    }

    /// Format search results as a string (useful for testing)
    #[must_use]
    #[inline]
    pub fn format_search_results(&self, results: Vec<File>) -> String {
        search_results(results).to_string()
    }

    /// Format extract results as a string (useful for testing)
    #[must_use]
    #[inline]
    pub fn format_extract_results(&self, result: &ExtractResult) -> String {
        extract_results(result).to_string()
    }

    /// Writes connected devices to `out`, which is stdout outside tests
    ///
    /// # Errors
    ///
    /// Returns a failure to write, other than the reader of `out` having gone
    /// (see `write_line`)
    #[inline]
    pub fn display_device_list(
        &self,
        out: &mut impl io::Write,
        devices: &[Device],
    ) -> io::Result<()> {
        write_line(out, &self.format_device_list(devices))
    }

    /// Format connected devices as a string
    #[must_use]
    #[inline]
    pub fn format_device_list(&self, devices: &[Device]) -> String {
        if devices.is_empty() {
            return "No devices found.".to_owned();
        }

        let rows: Vec<DeviceTableRow> = devices
            .iter()
            .map(|device| DeviceTableRow {
                udid: Shown::new(device.udid()),
                connection: device.connection_type().to_string(),
                name: Shown::new(device.name().unwrap_or("-")),
                product_type: Shown::new(device.product_type().unwrap_or("-")),
                product_version: Shown::new(device.product_version().unwrap_or("-")),
            })
            .collect();
        let table = Table::new(rows).with(Style::rounded()).to_string();
        format!("{table}\n\nFound {} device connection(s)", devices.len())
    }

    /// Writes pull results to `out`, which is stdout outside tests
    ///
    /// # Errors
    ///
    /// Returns a failure to write, other than the reader of `out` having gone
    /// (see `write_line`)
    #[inline]
    pub fn display_pull_results(
        &self,
        out: &mut impl io::Write,
        result: &PullResult,
    ) -> io::Result<()> {
        write_line(out, &pull_results(result))
    }

    /// Format pull results as a string
    #[must_use]
    #[inline]
    pub fn format_pull_results(&self, result: &PullResult) -> String {
        pull_results(result).to_string()
    }

    /// Formats the lines shown before a backup of `device` to `output` starts
    #[must_use]
    #[inline]
    pub fn format_backup_start(&self, device: &BackupDevice, output: &Path) -> String {
        format!(
            "Backing up {} ({}) to {}\nKeep the device connected until the backup finishes.",
            escape_controls(&device.name),
            escape_controls(&device.udid),
            escape_path(output)
        )
    }

    /// Formats an error that ended idig, as anyhow shows it, with each
    /// message shown with `escape_controls`, since errors can quote names
    /// from a backup or a device
    #[must_use]
    #[inline]
    pub fn format_error(&self, error: &anyhow::Error) -> String {
        let mut output = format!("Error: {}", escape_controls(&error.to_string()));
        let causes: Vec<String> = error.chain().skip(1).map(ToString::to_string).collect();
        if !causes.is_empty() {
            output.push_str("\n\nCaused by:");
            for (index, cause) in causes.iter().enumerate() {
                if causes.len() == 1 {
                    let _ = write!(output, "\n    {}", escape_controls(cause));
                } else {
                    let _ = write!(output, "\n{index:>5}: {}", escape_controls(cause));
                }
            }
        }
        // As anyhow shows it, when `RUST_BACKTRACE` asks for it. It names
        // only idig's own code.
        let backtrace = error.backtrace();
        if backtrace.status() == BacktraceStatus::Captured {
            let backtrace = backtrace.to_string();
            let frames = backtrace
                .strip_prefix("stack backtrace:\n")
                .unwrap_or(&backtrace);
            let _ = write!(output, "\n\nStack backtrace:\n{}", frames.trim_end());
        }
        output
    }

    /// Format a backup progress line, meant to be redrawn in place on stderr
    #[must_use]
    #[inline]
    pub fn format_backup_progress(&self, update: &BackupProgressUpdate) -> String {
        let transferred = format_bytes(update.bytes_transferred);
        update.percent.map_or_else(
            || format!("Backing up: {transferred} transferred"),
            |percent| format!("Backing up: {percent:5.1}% ({transferred} transferred)"),
        )
    }

    /// Writes the result of a successful backup to `out`, which is stdout
    /// outside tests
    ///
    /// # Errors
    ///
    /// Returns a failure to write, other than the reader of `out` having gone
    /// (see `write_line`)
    #[inline]
    pub fn display_backup_summary(
        &self,
        out: &mut impl io::Write,
        summary: &BackupSummary,
    ) -> io::Result<()> {
        write_line(out, &self.format_backup_summary(summary))
    }

    /// Format the result of a successful backup as a string
    #[must_use]
    #[inline]
    pub fn format_backup_summary(&self, summary: &BackupSummary) -> String {
        let mut output = format!(
            "Backup completed: {} ({})\n  {}",
            escape_controls(&summary.device.name),
            escape_controls(&summary.device.udid),
            escape_path(&summary.backup_dir)
        );
        if summary.device.will_encrypt {
            output.push_str(
                "\n\nNote: this device encrypts its backups. \
                 `idig search` and `idig extract` ask for the backup password.",
            );
        }
        output
    }
}

/// Formats a byte count with a binary unit, such as `1.5 GiB`
#[allow(
    clippy::cast_precision_loss,
    reason = "Approximate sizes are fine for display"
)]
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len().saturating_sub(1) {
        value /= 1024.0;
        unit = unit.saturating_add(1);
    }
    let label = UNITS.get(unit).copied().unwrap_or("B");
    if unit == 0 {
        format!("{bytes} {label}")
    } else {
        format!("{value:.1} {label}")
    }
}

impl Default for DisplayService {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::*;
    use crate::{
        BackupDevice, ConnectionType, Domain, ExtractError, FileFlags, FileId, PullError,
        RelativePath,
    };
    use std::path::PathBuf;

    fn create_test_file(id: &str, domain: &str, path: &str) -> Result<File> {
        // Create a valid 40-character SHA1 hash by padding the id
        let padded_id = format!("{id:0<40}");
        Ok(File::new(
            FileId::new(&padded_id)?,
            Domain::new(domain.to_owned())?,
            RelativePath::new(path.to_owned())?,
            FileFlags::default(),
            vec![], // empty file metadata
        ))
    }

    #[test]
    fn test_format_search_results_empty() {
        let service = DisplayService::new();
        let results = vec![];

        let output = service.format_search_results(results);
        assert_eq!(output, "No files found matching the search criteria.");
    }

    #[test]
    fn test_format_search_results_single_file() -> Result<()> {
        let service = DisplayService::new();
        let file = create_test_file("123", "com.apple.test", "Documents/test.txt")?;
        let results = vec![file];

        let output = service.format_search_results(results);
        // Test that the output contains the expected data in table format
        assert!(output.contains("Found 1 file(s):"));
        assert!(output.contains("1230000000000000000000000000000000000000"));
        assert!(output.contains("com.apple.test"));
        assert!(output.contains("Documents/test.txt"));
        assert!(output.contains("ID"));
        assert!(output.contains("Domain"));
        assert!(output.contains("Path"));
        Ok(())
    }

    #[test]
    fn test_format_search_results_multiple_files() -> Result<()> {
        let service = DisplayService::new();
        let file1 = create_test_file("123", "com.apple.test", "Documents/test1.txt")?;
        let file2 = create_test_file("456", "com.apple.photos", "Library/photo.jpg")?;
        let results = vec![file1, file2];

        let output = service.format_search_results(results);
        // Test that the output contains the expected data in table format
        assert!(output.contains("Found 2 file(s):"));
        assert!(output.contains("1230000000000000000000000000000000000000"));
        assert!(output.contains("4560000000000000000000000000000000000000"));
        assert!(output.contains("com.apple.test"));
        assert!(output.contains("com.apple.photos"));
        assert!(output.contains("Documents/test1.txt"));
        assert!(output.contains("Library/photo.jpg"));
        Ok(())
    }

    #[test]
    fn test_format_extract_results_success_only() {
        let service = DisplayService::new();
        let result = ExtractResult {
            extracted_count: 5,
            skipped_count: 2,
            errors: vec![],
        };

        let output = service.format_extract_results(&result);
        // Test that the output contains the expected data in table format
        assert!(output.contains("Extraction completed:"));
        assert!(output.contains("Extracted"));
        assert!(output.contains('5'));
        assert!(output.contains("Skipped"));
        assert!(output.contains('2'));
        assert!(output.contains("Errors"));
        assert!(output.contains('0'));
    }

    #[test]
    fn test_format_extract_results_with_errors() {
        let service = DisplayService::new();
        let result = ExtractResult {
            extracted_count: 3,
            skipped_count: 1,
            errors: vec![
                ExtractError {
                    file_id: "abc123".to_owned(),
                    relative_path: "Documents/test.txt".to_owned(),
                    error: "Permission denied".to_owned(),
                },
                ExtractError {
                    file_id: "def456".to_owned(),
                    relative_path: "Photos/image.jpg".to_owned(),
                    error: "Disk full".to_owned(),
                },
            ],
        };

        let output = service.format_extract_results(&result);
        // Test that the output contains the expected data in table format
        assert!(output.contains("Extraction completed:"));
        assert!(output.contains('3'));
        assert!(output.contains('1'));
        assert!(output.contains('2'));
        assert!(output.contains("╯\n\nError details:\n╭"), "{output}");
        assert!(output.contains("Documents/test.txt"));
        assert!(output.contains("Permission denied"));
        assert!(output.contains("Photos/image.jpg"));
        assert!(output.contains("Disk full"));
    }
    #[test]
    fn test_format_device_list() {
        let service = DisplayService::new();
        let devices = vec![
            Device::new(
                "00008140-001234567890801E".to_owned(),
                ConnectionType::Usb,
                Some("My iPhone".to_owned()),
                Some("iPhone17,5".to_owned()),
                Some("27.2.1".to_owned()),
            ),
            Device::new(
                "00008140-001234567890801E".to_owned(),
                ConnectionType::Network,
                None,
                None,
                None,
            ),
        ];

        let output = service.format_device_list(&devices);

        assert!(output.contains("00008140-001234567890801E"));
        assert!(output.contains("USB"));
        assert!(output.contains("Network"));
        assert!(output.contains("My iPhone"));
        assert!(output.contains("iPhone17,5"));
        assert!(output.contains("27.2.1"));
        assert!(output.contains("Found 2 device connection(s)"));
    }

    #[test]
    fn test_format_device_list_empty() {
        let service = DisplayService::new();

        assert_eq!(service.format_device_list(&[]), "No devices found.");
    }

    #[test]
    fn test_format_pull_results() {
        let service = DisplayService::new();
        let result = PullResult {
            pulled_count: 3,
            skipped_count: 1,
            total_bytes: 3 * 1024 * 1024,
            errors: vec![PullError {
                path: "/DCIM/100APPLE/IMG_0001.HEIC".to_owned(),
                error: "Permission denied".to_owned(),
            }],
        };

        let output = service.format_pull_results(&result);

        assert!(
            output.starts_with("Pull completed (3.0 MiB):\n╭"),
            "{output}"
        );
        assert!(output.contains("Pulled"));
        assert!(output.contains("╯\nError details:\n╭"), "{output}");
        assert!(output.contains("/DCIM/100APPLE/IMG_0001.HEIC"));
        assert!(output.contains("Permission denied"));
    }

    #[test]
    fn test_format_backup_progress() {
        let service = DisplayService::new();

        let known = service.format_backup_progress(&BackupProgressUpdate {
            percent: Some(42.25),
            bytes_transferred: 1536,
        });
        let unknown = service.format_backup_progress(&BackupProgressUpdate {
            percent: None,
            bytes_transferred: 10,
        });

        assert_eq!(known, "Backing up:  42.2% (1.5 KiB transferred)");
        assert_eq!(unknown, "Backing up: 10 B transferred");
    }

    #[test]
    fn test_format_backup_summary_warns_about_encryption() {
        let service = DisplayService::new();
        let device = BackupDevice {
            udid: "00008140-001234567890801E".to_owned(),
            name: "My iPhone".to_owned(),
            product_type: "iPhone17,5".to_owned(),
            product_version: "27.2.1".to_owned(),
            build_version: "24C101".to_owned(),
            will_encrypt: true,
        };
        let summary = BackupSummary {
            device: device.clone(),
            backup_dir: "/backups/00008140-001234567890801E".into(),
        };
        let unencrypted = BackupSummary {
            device: BackupDevice {
                will_encrypt: false,
                ..device
            },
            backup_dir: "/backups/00008140-001234567890801E".into(),
        };

        let output = service.format_backup_summary(&summary);

        assert!(output.contains("Backup completed: My iPhone (00008140-001234567890801E)"));
        assert!(output.contains("/backups/00008140-001234567890801E"));
        assert!(output.contains("ask for the backup password"));
        assert!(
            !service
                .format_backup_summary(&unencrypted)
                .contains("encrypts its backups")
        );
    }

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024 * 1024), "5.0 GiB");
    }

    /// The file ID and path come from a backup that may have been crafted, so
    /// control characters in them are escaped
    #[test]
    fn test_format_file_load_failures() {
        let service = DisplayService::new();
        let failures = vec![
            FileLoadFailure::new(
                Some("not a file ID".to_owned()),
                Some("/notes\u{1b}[2J.txt".to_owned()),
                "Invalid FileId".to_owned(),
            ),
            FileLoadFailure::new(None, None, "unexpected null".to_owned()),
        ];

        let output = service.format_file_load_failures(&failures);

        assert_eq!(
            output,
            "Warning: skipped a row of Manifest.db for \"/notes\\u{1b}[2J.txt\" with file ID \
             \"not a file ID\": Invalid FileId\n\
             Warning: skipped a row of Manifest.db: unexpected null\n"
        );
    }

    /// Characters that would control the terminal, or break a table's lines,
    /// in what `output` shows from a backup or a device. Only the newlines
    /// that the output itself puts between lines are left.
    fn unescaped_controls(output: &str) -> Vec<char> {
        output
            .chars()
            .filter(|&character| {
                character != '\n'
                    && (character.is_control()
                        || matches!(
                            character,
                            '\u{061c}'
                                | '\u{200e}'
                                | '\u{200f}'
                                | '\u{2028}'..='\u{202e}'
                                | '\u{2066}'..='\u{2069}'
                        ))
            })
            .collect()
    }

    /// A name crafted to set the terminal's title, clear the screen with a
    /// C1 control, add a line to a table, and reverse the text after it
    const CRAFTED: &str = "a\u{1b}]0;title\u{7}b\u{9b}2J\nc\u{202e}d";
    /// How `CRAFTED` is shown
    const SHOWN: &str = "a\\u{1b}]0;title\\u{7}b\\u{9b}2J\\nc\\u{202e}d";

    /// Names from a backup may have been crafted, so the characters in them
    /// that could control the terminal are escaped (#147)
    #[test]
    fn test_format_search_results_escapes_controls() -> Result<()> {
        let service = DisplayService::new();
        let file = create_test_file("123", CRAFTED, &format!("Documents/{CRAFTED}"))?;

        let output = service.format_search_results(vec![file]);

        assert_eq!(unescaped_controls(&output), Vec::<char>::new(), "{output}");
        assert_eq!(output.matches(SHOWN).count(), 2, "{output}");
        assert!(output.contains(&format!("Documents/{SHOWN}")), "{output}");
        // The heading, then the table's borders, header and one row
        assert_eq!(output.lines().count(), 6, "{output}");
        Ok(())
    }

    /// An error can quote the path too
    #[test]
    fn test_format_extract_results_escapes_controls() {
        let service = DisplayService::new();
        let result = ExtractResult {
            extracted_count: 0,
            skipped_count: 0,
            errors: vec![ExtractError {
                file_id: "abc123".to_owned(),
                relative_path: CRAFTED.to_owned(),
                error: format!("Failed to create {CRAFTED}"),
            }],
        };

        let output = service.format_extract_results(&result);

        assert_eq!(unescaped_controls(&output), Vec::<char>::new(), "{output}");
        assert_eq!(output.matches(SHOWN).count(), 2, "{output}");
        assert!(
            output.contains(&format!("Failed to create {SHOWN}")),
            "{output}"
        );
        // The error table's borders, header and one row
        let error_table = output.split("Error details:\n").nth(1).unwrap_or_default();
        assert_eq!(error_table.lines().count(), 5, "{output}");
    }

    /// A device can send any name, and so can a backup's Info.plist
    #[test]
    fn test_format_device_list_escapes_controls() {
        let service = DisplayService::new();
        let devices = vec![Device::new(
            CRAFTED.to_owned(),
            ConnectionType::Usb,
            Some(CRAFTED.to_owned()),
            Some(CRAFTED.to_owned()),
            Some(CRAFTED.to_owned()),
        )];

        let output = service.format_device_list(&devices);

        assert_eq!(unescaped_controls(&output), Vec::<char>::new(), "{output}");
        assert_eq!(output.matches(SHOWN).count(), 4, "{output}");
        // The table's borders, header and one row, then the count
        assert_eq!(output.lines().count(), 7, "{output}");
    }

    #[test]
    fn test_format_pull_results_escapes_controls() {
        let service = DisplayService::new();
        let result = PullResult {
            pulled_count: 0,
            skipped_count: 0,
            total_bytes: 0,
            errors: vec![PullError {
                path: CRAFTED.to_owned(),
                error: format!("Failed to read {CRAFTED}"),
            }],
        };

        let output = service.format_pull_results(&result);

        assert_eq!(unescaped_controls(&output), Vec::<char>::new(), "{output}");
        assert_eq!(output.matches(SHOWN).count(), 2, "{output}");
        assert!(
            output.contains(&format!("Failed to read {SHOWN}")),
            "{output}"
        );
        // The error table's borders, header and one row
        let error_table = output.split("Error details:\n").nth(1).unwrap_or_default();
        assert_eq!(error_table.lines().count(), 5, "{output}");
    }

    #[test]
    fn test_format_backup_summary_escapes_controls() {
        let service = DisplayService::new();
        let summary = BackupSummary {
            device: BackupDevice {
                udid: CRAFTED.to_owned(),
                name: CRAFTED.to_owned(),
                product_type: "iPhone17,5".to_owned(),
                product_version: "27.2.1".to_owned(),
                build_version: "24C101".to_owned(),
                will_encrypt: false,
            },
            backup_dir: PathBuf::from("/backups").join(CRAFTED),
        };

        let output = service.format_backup_summary(&summary);

        assert_eq!(
            output,
            format!("Backup completed: {SHOWN} ({SHOWN})\n  /backups/{SHOWN}")
        );
    }

    #[test]
    fn test_format_load_failures_escape_controls() {
        let service = DisplayService::new();
        let files = vec![FileLoadFailure::new(
            None,
            None,
            format!("Invalid FileId: {CRAFTED}"),
        )];
        let backups = vec![MetadataLoadFailure::new(
            PathBuf::from("/backups").join(CRAFTED),
            format!("Failed to parse {CRAFTED}"),
        )];

        let file_output = service.format_file_load_failures(&files);
        let backup_output = service.format_metadata_load_failures(&backups);

        assert_eq!(
            file_output,
            format!("Warning: skipped a row of Manifest.db: Invalid FileId: {SHOWN}\n")
        );
        assert_eq!(
            backup_output,
            format!(
                "Warning: could not read the backup in /backups/{SHOWN}: Failed to parse {SHOWN}\n"
            )
        );
    }

    #[test]
    fn test_escape_controls() {
        let ordinary = "Library/日本語 🍎 a\\b\u{200d}.txt";
        let c0_and_c1 = "a\u{0}b\u{7}\t\r\n\u{1b}[2J\u{7f}\u{85}\u{9b}";
        let layout = "\u{61c}\u{200e}\u{200f}\u{2028}\u{2029}\u{202a}\u{202e}\u{2066}\u{2069}";

        assert!(matches!(escape_controls(ordinary), Cow::Borrowed(text) if text == ordinary));
        assert_eq!(
            escape_controls(c0_and_c1),
            "a\\u{0}b\\u{7}\\t\\r\\n\\u{1b}[2J\\u{7f}\\u{85}\\u{9b}"
        );
        assert_eq!(
            escape_controls(layout),
            "\\u{61c}\\u{200e}\\u{200f}\\u{2028}\\u{2029}\\u{202a}\\u{202e}\\u{2066}\\u{2069}"
        );
        assert_eq!(escape_controls(CRAFTED), SHOWN);
    }

    /// An error that ends idig is shown as Rust shows an error returned from
    /// `main`, with its messages escaped
    #[test]
    fn test_format_error() {
        let service = DisplayService::new();
        let single = anyhow::anyhow!("Failed to open {CRAFTED}");
        let one_cause = anyhow::anyhow!("Failed to read {CRAFTED}").context("Failed to search");
        let causes = anyhow::anyhow!("root")
            .context("middle")
            .context(format!("top {CRAFTED}"));
        let plain = anyhow::anyhow!("root").context("middle").context("top");
        // A backtrace follows when `RUST_BACKTRACE` asks for one.
        let without_backtrace = |output: String| {
            output
                .split("\n\nStack backtrace:")
                .next()
                .unwrap_or_default()
                .to_owned()
        };

        assert_eq!(
            without_backtrace(service.format_error(&single)),
            format!("Error: Failed to open {SHOWN}")
        );
        assert_eq!(
            without_backtrace(service.format_error(&one_cause)),
            format!("Error: Failed to search\n\nCaused by:\n    Failed to read {SHOWN}")
        );
        assert_eq!(
            without_backtrace(service.format_error(&causes)),
            format!("Error: top {SHOWN}\n\nCaused by:\n    0: middle\n    1: root")
        );
        assert_eq!(service.format_error(&plain), format!("Error: {plain:?}"));
    }

    #[test]
    fn test_format_backup_start_escapes_controls() {
        let service = DisplayService::new();
        let device = BackupDevice {
            udid: CRAFTED.to_owned(),
            name: CRAFTED.to_owned(),
            product_type: "iPhone17,5".to_owned(),
            product_version: "27.2.1".to_owned(),
            build_version: "24C101".to_owned(),
            will_encrypt: false,
        };

        let output = service.format_backup_start(&device, &PathBuf::from("/backups"));

        assert_eq!(
            output,
            format!(
                "Backing up {SHOWN} ({SHOWN}) to /backups\n\
                 Keep the device connected until the backup finishes."
            )
        );
    }

    #[test]
    fn test_format_metadata_list() -> Result<()> {
        use crate::domain::value_objects::MetadataId;
        use chrono::{DateTime, Utc};
        let service = DisplayService::new();
        let date: DateTime<Utc> = "2026-12-13T01:02:03Z".parse()?;
        let metadata = vec![Metadata::new(
            MetadataId::new(CRAFTED)?,
            "00008140-001234567890801E".to_owned(),
            CRAFTED.to_owned(),
            CRAFTED.to_owned(),
            date,
        )];

        let output = service.format_metadata_list(&metadata);

        assert_eq!(service.format_metadata_list(&[]), "No backups found.");
        assert_eq!(unescaped_controls(&output), Vec::<char>::new(), "{output}");
        assert_eq!(output.matches(SHOWN).count(), 3, "{output}");
        assert!(output.contains("2026-12-13 01:02:03 UTC"), "{output}");
        // The table's borders, header and one row, then the count
        assert_eq!(output.lines().count(), 7, "{output}");
        assert!(output.ends_with("\n\nFound 1 backup(s)"), "{output}");
        Ok(())
    }

    #[test]
    fn test_format_metadata_load_failures() {
        let service = DisplayService::new();
        let failures = vec![
            MetadataLoadFailure::new(
                PathBuf::from("/backups/broken"),
                "Failed to parse Info.plist file".to_owned(),
            ),
            MetadataLoadFailure::new(PathBuf::from("/backups/other"), "Bad date".to_owned()),
        ];

        let output = service.format_metadata_load_failures(&failures);

        assert_eq!(
            output,
            "Warning: could not read the backup in /backups/broken: Failed to parse Info.plist file\n\
             Warning: could not read the backup in /backups/other: Bad date\n"
        );
    }

    /// A writer whose writes all fail with an error of `kind`
    struct Failing(io::ErrorKind);

    impl io::Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Once the reader of stdout has gone, the rest of the output is dropped,
    /// while other failures to write are returned (#164)
    #[test]
    fn test_write_line_drops_output_only_once_the_reader_has_gone() {
        let broken = write_line(&mut Failing(io::ErrorKind::BrokenPipe), &"text");
        let full = write_line(&mut Failing(io::ErrorKind::StorageFull), &"text");

        assert!(broken.is_ok(), "{broken:?}");
        assert_eq!(
            full.err().map(|error| error.kind()),
            Some(io::ErrorKind::StorageFull)
        );
    }

    /// What `display` writes
    fn written(display: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> Result<String> {
        let mut out = Vec::new();
        display(&mut out)?;
        Ok(String::from_utf8(out)?)
    }

    /// Each display function writes what the matching format function
    /// returns, and a newline (#164)
    #[test]
    fn test_display_functions_write_the_formatted_output() -> Result<()> {
        let service = DisplayService::new();
        let file = || create_test_file("123", "com.apple.test", "Documents/test.txt");
        let found = format!("{}\n", service.format_search_results(vec![file()?]));
        let files = vec![file()?];
        let extracted = ExtractResult {
            extracted_count: 5,
            skipped_count: 2,
            errors: vec![],
        };
        let pulled = PullResult {
            pulled_count: 3,
            skipped_count: 1,
            total_bytes: 1024,
            errors: vec![],
        };
        let summary = BackupSummary {
            device: BackupDevice {
                udid: "00008140-001234567890801E".to_owned(),
                name: "My iPhone".to_owned(),
                product_type: "iPhone17,5".to_owned(),
                product_version: "27.2.1".to_owned(),
                build_version: "24C101".to_owned(),
                will_encrypt: true,
            },
            backup_dir: "/backups/00008140-001234567890801E".into(),
        };

        assert_eq!(
            written(|out| service.display_search_results(out, files))?,
            found
        );
        assert_eq!(
            written(|out| service.display_extract_results(out, &extracted))?,
            format!("{}\n", service.format_extract_results(&extracted))
        );
        assert_eq!(
            written(|out| service.display_metadata_listing(out, &MetadataListing::default()))?,
            "No backups found.\n"
        );
        assert_eq!(
            written(|out| service.display_metadata_list(out, &[]))?,
            "No backups found.\n"
        );
        assert_eq!(
            written(|out| service.display_device_list(out, &[]))?,
            "No devices found.\n"
        );
        assert_eq!(
            written(|out| service.display_pull_results(out, &pulled))?,
            format!("{}\n", service.format_pull_results(&pulled))
        );
        assert_eq!(
            written(|out| service.display_backup_summary(out, &summary))?,
            format!("{}\n", service.format_backup_summary(&summary))
        );
        Ok(())
    }
}
