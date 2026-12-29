//! Display service for formatting and presenting search results

use crate::{
    BackupDevice, BackupProgressUpdate, BackupSummary, Device, DomainSummary, ExtractProgress,
    ExtractResult, File, FileLoadFailure, Metadata, MetadataListing, MetadataLoadFailure,
    PullResult,
};
use std::backtrace::BacktraceStatus;
use std::borrow::Cow;
use std::fmt::{self, Display, Write as _};
use std::fs;
use std::io::{self, LineWriter, Write as _};
use std::os::fd::AsFd as _;
use std::path::Path;
use std::time::Duration;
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
pub fn stdout() -> io::Result<Results<LineWriter<fs::File>>> {
    #[expect(
        clippy::disallowed_methods,
        reason = "this is the one place that reaches stdout, to duplicate it"
    )]
    let stdout = io::stdout();
    let duplicate = stdout.as_fd().try_clone_to_owned()?;
    Ok(Results(LineWriter::new(fs::File::from(duplicate))))
}

/// Where a command writes its results: stdout, from `stdout()`, outside
/// tests
///
/// Only this module can write to it, through the `display_` functions of
/// `DisplayService`, which show names from a backup or a device with
/// `escape_text`. So such a name reaches stdout only escaped (#163).
#[derive(Debug)]
pub struct Results<W>(W);

/// Text that idig writes to stderr, which only this module makes
///
/// Outside it, none can be made: the fixed messages are constants here, and
/// the others come from the `format_` functions. So a name from a backup or
/// a device reaches stderr only as this module shows it, with `escape_text`
/// (#163). A constructor that took a `&'static str` would not keep this, as
/// safe code can make one of any text, by leaking it or keeping it in a
/// static.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message(Cow<'static, str>);

impl Message {
    /// A line break, which ends the line that the progress of a backup is
    /// redrawn on, or the line that a signal stops idig in
    pub const LINE_BREAK: Self = Self::fixed("\n");

    /// What idig says before it unlocks an encrypted backup, which takes a
    /// few seconds
    pub const UNLOCKING: Self =
        Self::fixed("Unlocking the encrypted backup. This takes a few seconds.\n");

    /// The warning that the file list of an encrypted backup may be wrong,
    /// as a file that can hold or undo changes to it is beside it
    pub const LOG_NOT_READ: Self = Self::fixed(
        "Warning: a -wal or -journal file is beside Manifest.db. idig does not read it in an \
         encrypted backup, so the list of files may be wrong or incomplete.\n",
    );

    /// Returns idig's own fixed `text` as a message
    const fn fixed(text: &'static str) -> Self {
        Self(Cow::Borrowed(text))
    }

    /// Returns text that this module made as a message
    const fn shown(text: String) -> Self {
        Self(Cow::Owned(text))
    }
}

impl Display for Message {
    #[inline]
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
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

/// Writes `message` to stderr, ignoring a failure
///
/// What idig writes to stderr are messages about the command, not its
/// results, so a failure to write them, such as a reader that has gone, does
/// not stop it (#164). `println!` and `eprintln!` would panic instead.
#[inline]
pub fn print_message(message: &Message) {
    let _ = write!(stderr(), "{message}");
}

/// Returns stderr, for `print_message` and for `ProgressLine`, which writes
/// only what a `Message` holds
#[expect(
    clippy::disallowed_methods,
    reason = "this is the one place that reaches stderr"
)]
pub(super) fn stderr() -> io::Stderr {
    io::stderr()
}

/// Writes `message` and a newline to stderr, ignoring a failure, as
/// `print_message` does
#[inline]
pub fn print_line(message: &Message) {
    print_message(&Message::shown(format!("{message}\n")));
}

/// Returns `text` as idig shows a name from a backup or a device
///
/// Such a name may have been crafted. Printed as they are, control
/// characters in it could send escape sequences to the terminal, or add
/// lines to a table to forge rows (#147). Characters that print as nothing,
/// or that change the direction of text, could hide in it, so that it reads
/// as another name (#163). So these are shown as escapes:
/// - C0 and C1 controls and DEL, as `\n`, `\r`, `\t` or `\u{1b}`;
/// - line and paragraph separators, U+FFF9–U+FFFB, and the default-ignorable
///   code points of Unicode, such as U+200B, U+FEFF and the marks,
///   embeddings, overrides and isolates that change the direction of text,
///   as `\u{200b}`;
/// - a backslash, as `\\`, so that every escape reads back to one text.
///
/// Some default-ignorable characters are kept where text needs them, and
/// only there, so that none is kept at the start or right after ASCII, and
/// no joiner right before ASCII or at the end:
/// - a zero width joiner between two pictographs, in an emoji sequence;
/// - a zero width joiner or non-joiner between two letters, or viramas, of
///   one script that uses them: Arabic, Syriac, the scripts of India and Sri
///   Lanka, Myanmar and Khmer;
/// - an emoji or text presentation selector after a pictograph;
/// - a standardized or ideographic variation selector after an ideograph,
///   and a Mongolian one after a Mongolian letter;
/// - tag characters in the flags of England, Scotland and Wales, the three
///   tag sequences that Unicode recommends. A terminal that does not know a
///   tag sequence shows only the black flag.
///
/// So within an emoji sequence, or a word in one of those scripts, or right
/// after one of those characters, a name can still hide a joiner or a
/// selector from a terminal that does not show it. Everything else is shown as it is, so that ordinary names stay
/// readable. Characters that look like others, such as U+00A0 and a space,
/// or Cyrillic and Latin letters, are not told apart. And letters that are
/// read from right to left can change places with the text beside them, in
/// a terminal that lays such text out; the README says so.
#[must_use]
fn escape_text(text: &str) -> Cow<'_, str> {
    let mut escaped: Option<String> = None;
    // The last character shown, as a joiner or selector after it sees it.
    // At the start, nothing that one could join or select is shown.
    let mut before = Before::Nothing;
    // The tag characters still to come in a flag that Unicode recommends
    let mut tags = 0_usize;
    for (index, character) in text.char_indices() {
        let rest = text
            .get(index.saturating_add(character.len_utf8())..)
            .unwrap_or_default();
        let keep = if tags > 0 {
            tags = tags.saturating_sub(1);
            true
        } else {
            !needs_escape(character, before, rest.chars().next())
        };
        if keep {
            if character == BLACK_FLAG {
                tags = recommended_tag_sequence_len(rest);
            }
            if let Some(shown) = &mut escaped {
                shown.push(character);
            }
            before = Before::shown(character);
            continue;
        }
        let shown = escaped.get_or_insert_with(|| {
            let mut shown = String::with_capacity(text.len().saturating_add(8));
            shown.push_str(text.get(..index).unwrap_or_default());
            shown
        });
        match character {
            '\n' => shown.push_str("\\n"),
            '\r' => shown.push_str("\\r"),
            '\t' => shown.push_str("\\t"),
            '\\' => shown.push_str("\\\\"),
            _ => shown.extend(character.escape_unicode()),
        }
        before = Before::Nothing;
    }
    escaped.map_or(Cow::Borrowed(text), Cow::Owned)
}

/// Returns `text` shown with `escape_text`, in double quotes
///
/// A quote in `text` is shown as `\u{22}`, so that it does not end the
/// quotes, and the name between them still reads back to one text. Quotes
/// show where a name that is empty, or ends in a space, begins and ends.
fn quoted(text: &str) -> String {
    format!("\"{}\"", escape_text(text).replace('"', "\\u{22}"))
}

/// The last character that `escape_text` showed, as a joiner or a selector
/// after it sees it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Before {
    /// Nothing that a joiner or a selector is kept after: the start, an
    /// escape, ASCII, a joiner or a selector, or any other character not
    /// below
    Nothing,
    /// A pictograph, which a presentation selector can follow, and a joiner
    /// can join to another
    Pictograph,
    /// A pictograph with its presentation selector, which a joiner can join
    /// to another
    Presented,
    /// An ideograph, which a variation selector can follow
    Ideograph,
    /// A Mongolian letter, which a Mongolian variation selector can follow
    Mongolian,
    /// A character of a script that joins its letters, which a joiner or
    /// non-joiner can join to or keep apart from another of the same script,
    /// named by the first code point of its block
    Joining(u32),
}

impl Before {
    /// Returns what a joiner or a selector sees once `character` is shown
    fn shown(character: char) -> Self {
        // Other joiners and selectors, and tag characters, are in none of the
        // ranges below, so nothing is kept after them.
        match character {
            '\u{fe0e}' | '\u{fe0f}' => Self::Presented,
            _ if is_pictograph(character) => Self::Pictograph,
            _ if is_ideograph(character) => Self::Ideograph,
            '\u{1820}'..='\u{18aa}' => Self::Mongolian,
            _ => joining_block(character).map_or(Self::Nothing, Self::Joining),
        }
    }
}

/// Returns whether `character` is in the blocks of pictographs and symbols
/// that emoji come from
///
/// This covers every pictograph that Unicode joins into an emoji sequence,
/// or gives an emoji form, and also symbols that are none. A joiner or a
/// selector between such symbols is kept too, but cannot make a name look
/// like one in letters.
const fn is_pictograph(character: char) -> bool {
    matches!(
        character,
        '\u{a9}'
            | '\u{ae}'
            | '\u{203c}'
            | '\u{2049}'
            | '\u{2122}'
            | '\u{2139}'
            | '\u{2190}'..='\u{21ff}'
            | '\u{2300}'..='\u{23ff}'
            | '\u{24c2}'
            | '\u{25a0}'..='\u{27bf}'
            | '\u{2900}'..='\u{297f}'
            | '\u{2b00}'..='\u{2bff}'
            | '\u{3030}'
            | '\u{303d}'
            | '\u{3297}'
            | '\u{3299}'
            | '\u{1f000}'..='\u{1faff}'
    )
}

/// Returns whether `character` is a CJK ideograph, which a variation
/// selector can select a form of
const fn is_ideograph(character: char) -> bool {
    matches!(
        character,
        '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{20000}'..='\u{3ffff}'
    )
}

/// Returns the first code point of the block of `character`, if it is a
/// letter, or a virama, of a script whose letters a joiner or a non-joiner
/// joins or keeps apart: Arabic, with its supplements and presentation
/// forms, Syriac, the scripts of India and Sri Lanka from Devanagari to
/// Sinhala, a block each, Myanmar and Khmer
///
/// Letters are what Rust calls alphabetic, which takes in the vowel signs.
/// Digits and punctuation are not letters, so a joiner is not kept next to
/// them.
fn joining_block(character: char) -> Option<u32> {
    if !character.is_alphabetic() && !VIRAMAS.contains(&character) {
        return None;
    }
    match character {
        '\u{600}'..='\u{6ff}'
        | '\u{750}'..='\u{77f}'
        | '\u{870}'..='\u{8ff}'
        | '\u{fb50}'..='\u{fdff}'
        | '\u{fe70}'..='\u{fefe}' => Some(0x600),
        '\u{700}'..='\u{74f}' => Some(0x700),
        '\u{900}'..='\u{dff}' => Some(u32::from(character) & !0x7f),
        '\u{1000}'..='\u{109f}' => Some(0x1000),
        '\u{1780}'..='\u{17ff}' => Some(0x1780),
        _ => None,
    }
}

/// The viramas of the scripts that `joining_block` names, which a joiner or
/// a non-joiner follows to choose how two consonants join, and which Rust
/// does not call alphabetic: from Devanagari to Malayalam, Sinhala's
/// al-lakuna, Myanmar's virama and asat, and Khmer's coeng
const VIRAMAS: [char; 13] = [
    '\u{94d}', '\u{9cd}', '\u{a4d}', '\u{acd}', '\u{b4d}', '\u{bcd}', '\u{c4d}', '\u{ccd}',
    '\u{d4d}', '\u{dca}', '\u{1039}', '\u{103a}', '\u{17d2}',
];

/// U+1F3F4, the black flag that starts an emoji tag sequence
const BLACK_FLAG: char = '\u{1f3f4}';

/// The tag sequences that Unicode recommends after the black flag, each the
/// code of a subdivision in tag letters, and the cancel tag
const RECOMMENDED_FLAGS: [&str; 3] = [
    // England, `gbeng`
    "\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
    // Scotland, `gbsct`
    "\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}",
    // Wales, `gbwls`
    "\u{e0067}\u{e0062}\u{e0077}\u{e006c}\u{e0073}\u{e007f}",
];

/// Returns how many tag characters the flag at the start of `rest` has, after
/// the black flag, if it is one that Unicode recommends, or 0
fn recommended_tag_sequence_len(rest: &str) -> usize {
    RECOMMENDED_FLAGS
        .iter()
        .find(|flag| rest.starts_with(**flag))
        .map_or(0, |flag| flag.chars().count())
}

/// Returns whether `escape_text` escapes `character`, which comes after what
/// `before` says and before `next`
fn needs_escape(character: char, before: Before, next: Option<char>) -> bool {
    // `next` is shown as it is wherever a joiner is kept before it: no
    // pictograph nor letter that a joiner joins is escaped, as a test checks.
    let joins_script =
        || matches!(before, Before::Joining(block) if next.and_then(joining_block) == Some(block));
    match character {
        '\\' => true,
        // Zero width joiner, in an emoji sequence or a word
        '\u{200d}' => {
            let joins_pictographs = matches!(before, Before::Pictograph | Before::Presented)
                && next.is_some_and(is_pictograph);
            !joins_pictographs && !joins_script()
        }
        // Zero width non-joiner
        '\u{200c}' => !joins_script(),
        // Text and emoji presentation selectors
        '\u{fe0e}' | '\u{fe0f}' => before != Before::Pictograph,
        // Standardized and ideographic variation selectors
        '\u{fe00}'..='\u{fe0d}' | '\u{e0100}'..='\u{e01ef}' => before != Before::Ideograph,
        // Mongolian free variation selectors
        '\u{180b}'..='\u{180d}' | '\u{180f}' => before != Before::Mongolian,
        _ => {
            character.is_control()
                || is_default_ignorable(character)
                // Line and paragraph separators, and the interlinear
                // annotation characters
                || matches!(character, '\u{2028}' | '\u{2029}' | '\u{fff9}'..='\u{fffb}')
        }
    }
}

/// Returns whether `character` is a default-ignorable code point of Unicode
/// 16.0, one that a terminal shows as nothing if it does not know what to do
/// with it (`Default_Ignorable_Code_Point` in `DerivedCoreProperties.txt`)
///
/// This includes the code points that Unicode has kept unassigned for such
/// characters.
const fn is_default_ignorable(character: char) -> bool {
    matches!(
        character,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fff8}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// Returns the path `path` as `escape_text` shows it
fn escape_path(path: &Path) -> String {
    escape_text(&path.to_string_lossy()).into_owned()
}

/// Text from a backup or a device in a table, shown with `escape_text`
struct Shown(String);

impl Shown {
    fn new(text: &str) -> Self {
        Self(escape_text(text).into_owned())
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

/// Represents a domain for table display
#[derive(Tabled)]
struct DomainTableRow {
    #[tabled(rename = "Domain")]
    domain: Shown,
    #[tabled(rename = "Files")]
    file_count: u64,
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
    /// The file ID and path are shown in quotes, with `quoted`, since they
    /// come from a backup that may have been crafted. The error can quote
    /// them too.
    #[must_use]
    #[inline]
    pub fn format_file_load_failures(&self, failures: &[FileLoadFailure]) -> Message {
        let mut output = String::new();
        for failure in failures {
            output.push_str("Warning: skipped a row of Manifest.db");
            if let Some(path) = &failure.relative_path {
                let _ = write!(output, " for {}", quoted(path));
            }
            if let Some(id) = &failure.file_id {
                let _ = write!(output, " with file ID {}", quoted(id));
            }
            let _ = writeln!(output, ": {}", escape_text(&failure.error));
        }
        Message::shown(output)
    }

    /// Writes the domains of a backup to `out`, which is stdout outside tests
    ///
    /// # Errors
    ///
    /// Returns a failure to write, other than the reader of `out` having gone
    /// (see `write_line`)
    #[inline]
    pub fn display_domain_list(
        &self,
        out: &mut Results<impl io::Write>,
        domains: &[DomainSummary],
    ) -> io::Result<()> {
        write_line(&mut out.0, &self.format_domain_list(domains))
    }

    /// Formats the domains of a backup as a table
    #[must_use]
    #[inline]
    pub fn format_domain_list(&self, domains: &[DomainSummary]) -> String {
        if domains.is_empty() {
            return "No domains found.".to_owned();
        }
        let rows = domains.iter().map(|summary| DomainTableRow {
            domain: Shown::new(summary.domain.value()),
            file_count: summary.file_count,
        });
        let table = Table::new(rows).with(Style::rounded()).to_string();
        format!("Found {} domain(s):\n{table}", domains.len())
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
        out: &mut Results<impl io::Write>,
        results: Vec<File>,
    ) -> io::Result<()> {
        write_line(&mut out.0, &search_results(results))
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
        out: &mut Results<impl io::Write>,
        result: &ExtractResult,
    ) -> io::Result<()> {
        write_line(&mut out.0, &extract_results(result))
    }

    /// Formats how far an extraction has come after `elapsed`, as one line
    #[must_use]
    #[inline]
    pub fn format_extract_progress(
        &self,
        progress: &ExtractProgress,
        elapsed: Duration,
    ) -> Message {
        let &ExtractProgress { done, total } = progress;
        // Rounded down, so that 100% is shown only at the end
        let share = |of: usize| {
            done.saturating_mul(of)
                .checked_div(total)
                .unwrap_or_default()
        };
        let percent = share(100);
        let bar = "#".repeat(share(20));
        let time = format_elapsed(elapsed);
        Message::shown(format!(
            "Extracting: {percent:3}% [{bar:-<20}] {done}/{total}, {time}"
        ))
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
        out: &mut Results<impl io::Write>,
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
    pub fn format_metadata_load_failures(&self, failures: &[MetadataLoadFailure]) -> Message {
        Message::shown(
            failures
                .iter()
                .map(|failure| {
                    format!(
                        "Warning: could not read the backup in {}: {}\n",
                        escape_path(&failure.path),
                        escape_text(&failure.error)
                    )
                })
                .collect::<Vec<_>>()
                .concat(),
        )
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
        out: &mut Results<impl io::Write>,
        metadata_list: &[Metadata],
    ) -> io::Result<()> {
        write_line(&mut out.0, &self.format_metadata_list(metadata_list))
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
        out: &mut Results<impl io::Write>,
        devices: &[Device],
    ) -> io::Result<()> {
        write_line(&mut out.0, &self.format_device_list(devices))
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
        out: &mut Results<impl io::Write>,
        result: &PullResult,
    ) -> io::Result<()> {
        write_line(&mut out.0, &pull_results(result))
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
    pub fn format_backup_start(&self, device: &BackupDevice, output: &Path) -> Message {
        Message::shown(format!(
            "Backing up {} ({}) to {}\nKeep the device connected until the backup finishes.",
            escape_text(&device.name),
            escape_text(&device.udid),
            escape_path(output)
        ))
    }

    /// Formats an error that ended idig, as anyhow shows it, with each
    /// message shown with `escape_text`, since errors can quote names
    /// from a backup or a device
    #[must_use]
    #[inline]
    pub fn format_error(&self, error: &anyhow::Error) -> Message {
        let mut output = format!("Error: {}", escape_text(&error.to_string()));
        let causes: Vec<String> = error.chain().skip(1).map(ToString::to_string).collect();
        if !causes.is_empty() {
            output.push_str("\n\nCaused by:");
            for (index, cause) in causes.iter().enumerate() {
                if causes.len() == 1 {
                    let _ = write!(output, "\n    {}", escape_text(cause));
                } else {
                    let _ = write!(output, "\n{index:>5}: {}", escape_text(cause));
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
        Message::shown(output)
    }

    /// Format a backup progress line, to be redrawn in place on stderr
    ///
    /// It starts with a carriage return, and is padded to 60 characters, so
    /// that it covers the line before it.
    #[must_use]
    #[inline]
    pub fn format_backup_progress(&self, update: &BackupProgressUpdate) -> Message {
        let transferred = format_bytes(update.bytes_transferred);
        let line = update.percent.map_or_else(
            || format!("Backing up: {transferred} transferred"),
            |percent| format!("Backing up: {percent:5.1}% ({transferred} transferred)"),
        );
        Message::shown(format!("\r{line:<60}"))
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
        out: &mut Results<impl io::Write>,
        summary: &BackupSummary,
    ) -> io::Result<()> {
        write_line(&mut out.0, &self.format_backup_summary(summary))
    }

    /// Format the result of a successful backup as a string
    #[must_use]
    #[inline]
    pub fn format_backup_summary(&self, summary: &BackupSummary) -> String {
        let mut output = format!(
            "Backup completed: {} ({})\n  {}",
            escape_text(&summary.device.name),
            escape_text(&summary.device.udid),
            escape_path(&summary.backup_dir)
        );
        if let Some(failed) = &summary.failed_request {
            output.push_str(
                "\n\nWarning: the device reported the backup as complete, but a request from \
                 it failed, which may have left a file out: ",
            );
            output.push_str(&escape_text(failed));
        }
        if summary.device.will_encrypt {
            output.push_str(
                "\n\nNote: this device encrypts its backups. \
                 `idig search` and `idig extract` ask for the backup password.",
            );
        }
        output
    }
}

/// Formats a length of time, such as `1:05` or `1:02:05`
fn format_elapsed(elapsed: Duration) -> String {
    let split = |count: u64| {
        (
            count.checked_div(60).unwrap_or_default(),
            count.checked_rem(60).unwrap_or_default(),
        )
    };
    let (all_minutes, seconds) = split(elapsed.as_secs());
    let (hours, minutes) = split(all_minutes);
    if hours == 0 {
        format!("{minutes}:{seconds:02}")
    } else {
        format!("{hours}:{minutes:02}:{seconds:02}")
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
    use std::collections::HashSet;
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

    /// Names are escaped, as in the other tables
    #[test]
    fn test_format_domain_list() -> Result<()> {
        let service = DisplayService::new();
        let domains = [
            DomainSummary::new(Domain::new("AppDomain-com.example".to_owned())?, 412),
            DomainSummary::new(Domain::new("Home\nDomain".to_owned())?, 3),
        ];

        assert_eq!(service.format_domain_list(&[]), "No domains found.");
        assert_eq!(
            service.format_domain_list(&domains),
            "Found 2 domain(s):
╭───────────────────────┬───────╮
│ Domain                │ Files │
├───────────────────────┼───────┤
│ AppDomain-com.example │ 412   │
│ Home\\nDomain          │ 3     │
╰───────────────────────┴───────╯"
        );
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
        assert!(!output.contains("Error details"), "{output}");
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

        // The header and the rows, so that each value is checked to stand
        // under its own heading
        let cells: Vec<Vec<&str>> = output
            .lines()
            .filter(|line| line.starts_with('│'))
            .map(|line| line.trim_matches('│').split('│').map(str::trim).collect())
            .collect();
        let udid = "00008140-001234567890801E";
        assert_eq!(
            cells,
            [
                ["UDID", "Connection", "Name", "Model", "iOS"],
                [udid, "USB", "My iPhone", "iPhone17,5", "27.2.1"],
                [udid, "Network", "-", "-", "-"],
            ],
            "{output}"
        );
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
    fn test_format_extract_progress() {
        let shown = |done, total, seconds| {
            DisplayService::new()
                .format_extract_progress(
                    &ExtractProgress { done, total },
                    Duration::from_secs(seconds),
                )
                .to_string()
        };

        assert_eq!(
            shown(0, 3, 59),
            "Extracting:   0% [--------------------] 0/3, 0:59"
        );
        assert_eq!(
            shown(1999, 2000, 65),
            "Extracting:  99% [###################-] 1999/2000, 1:05"
        );
        assert_eq!(
            shown(3, 3, 3725),
            "Extracting: 100% [####################] 3/3, 1:02:05"
        );
    }

    #[test]
    fn test_format_backup_progress() {
        let service = DisplayService::new();

        let known = service
            .format_backup_progress(&BackupProgressUpdate {
                percent: Some(42.25),
                bytes_transferred: 1536,
            })
            .to_string();
        let unknown = service
            .format_backup_progress(&BackupProgressUpdate {
                percent: None,
                bytes_transferred: 10,
            })
            .to_string();

        assert_eq!(
            known,
            format!("\r{:<60}", "Backing up:  42.2% (1.5 KiB transferred)")
        );
        assert_eq!(unknown, format!("\r{:<60}", "Backing up: 10 B transferred"));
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
            failed_request: None,
        };
        let unencrypted = BackupSummary {
            device: BackupDevice {
                will_encrypt: false,
                ..device
            },
            backup_dir: "/backups/00008140-001234567890801E".into(),
            failed_request: None,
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
                Some("not a \"file\" ID".to_owned()),
                Some("/notes\u{1b}[2J\u{3164}.txt".to_owned()),
                "Invalid FileId".to_owned(),
            ),
            FileLoadFailure::new(None, None, "unexpected null".to_owned()),
        ];

        let output = service.format_file_load_failures(&failures).to_string();

        // As other names are shown, with a quote shown so that it does not
        // end the quotes around the name (#163)
        assert_eq!(
            output,
            "Warning: skipped a row of Manifest.db for \"/notes\\u{1b}[2J\\u{3164}.txt\" with \
             file ID \"not a \\u{22}file\\u{22} ID\": Invalid FileId\n\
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
            failed_request: None,
        };
        let with_failure = BackupSummary {
            failed_request: Some(format!("Failed to move {CRAFTED}")),
            ..summary.clone()
        };

        let output = service.format_backup_summary(&summary);
        let failure = service.format_backup_summary(&with_failure);

        assert_eq!(
            output,
            format!("Backup completed: {SHOWN} ({SHOWN})\n  /backups/{SHOWN}")
        );
        assert_eq!(
            failure,
            format!(
                "Backup completed: {SHOWN} ({SHOWN})\n  /backups/{SHOWN}\n\nWarning: the \
                 device reported the backup as complete, but a request from it failed, which \
                 may have left a file out: Failed to move {SHOWN}"
            )
        );
    }

    #[test]
    fn test_format_load_failures_escape_text() {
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

        let file_output = service.format_file_load_failures(&files).to_string();
        let backup_output = service.format_metadata_load_failures(&backups).to_string();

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
    fn test_escape_text() {
        let ordinary = "Library/日本語 🍎\u{3000}\u{a0}.txt";
        let c0_and_c1 = "a\u{0}b\u{7}\t\r\n\u{1b}[2J\u{7f}\u{85}\u{9b}";
        let layout = "\u{61c}\u{200e}\u{200f}\u{2028}\u{2029}\u{202a}\u{202e}\u{2066}\u{2069}";

        assert!(matches!(escape_text(ordinary), Cow::Borrowed(text) if text == ordinary));
        assert_eq!(
            escape_text(c0_and_c1),
            "a\\u{0}b\\u{7}\\t\\r\\n\\u{1b}[2J\\u{7f}\\u{85}\\u{9b}"
        );
        assert_eq!(
            escape_text(layout),
            "\\u{61c}\\u{200e}\\u{200f}\\u{2028}\\u{2029}\\u{202a}\\u{202e}\\u{2066}\\u{2069}"
        );
        assert_eq!(escape_text(CRAFTED), SHOWN);
    }

    /// Characters that print as nothing are escaped, so that a name cannot
    /// look like another, and so is a backslash, so that every escape reads
    /// back to one name (#163)
    #[test]
    fn test_escape_invisible_characters_and_backslashes() {
        let cases = [
            ("sms\u{200b}.db", "sms\\u{200b}.db"),
            ("a\\b", "a\\\\b"),
            ("\\n", "\\\\n"),
            // Default-ignorable code points, also unassigned ones, and the
            // interlinear annotation characters
            (
                "\u{ad}\u{34f}\u{115f}\u{1160}\u{17b4}\u{180e}\u{2060}\u{2064}\u{2065}",
                "\\u{ad}\\u{34f}\\u{115f}\\u{1160}\\u{17b4}\\u{180e}\\u{2060}\\u{2064}\\u{2065}",
            ),
            (
                "\u{206a}\u{206f}\u{3164}\u{feff}\u{ffa0}\u{fff0}\u{fff9}\u{fffb}",
                "\\u{206a}\\u{206f}\\u{3164}\\u{feff}\\u{ffa0}\\u{fff0}\\u{fff9}\\u{fffb}",
            ),
            (
                "\u{1bca0}\u{1d173}\u{e0000}\u{e0001}\u{e0fff}",
                "\\u{1bca0}\\u{1d173}\\u{e0000}\\u{e0001}\\u{e0fff}",
            ),
            // Joiners and selectors at the start, after ASCII, or after an
            // escape, which ends in ASCII
            ("sms\u{200d}.db", "sms\\u{200d}.db"),
            ("\u{200c}a", "\\u{200c}a"),
            ("1\u{fe0f}\u{20e3}", "1\\u{fe0f}\u{20e3}"),
            ("a\u{e0100}", "a\\u{e0100}"),
            ("\u{200b}\u{200d}", "\\u{200b}\\u{200d}"),
            // Joiners that join nothing that needs them: after a letter of a
            // script that does not use them, before ASCII or at the end,
            // between two scripts, or twice
            ("é\u{200d}x", "é\\u{200d}x"),
            ("é\u{200d}é", "é\\u{200d}é"),
            ("日\u{200c}本", "日\\u{200c}本"),
            ("👨\u{200d}", "👨\\u{200d}"),
            ("👨\u{200d}a", "👨\\u{200d}a"),
            ("👨\u{200d}\u{200d}👩", "👨\\u{200d}\\u{200d}👩"),
            ("ب\u{200c}", "ب\\u{200c}"),
            ("ب\u{200c}a", "ب\\u{200c}a"),
            ("ب\u{200c}क", "ب\\u{200c}क"),
            ("क\u{200c}ক", "क\\u{200c}ক"),
            ("ܐ\u{200c}ب", "ܐ\\u{200c}ب"),
            // Joiners next to a character that is escaped, or that is not a
            // letter: digits and punctuation of a joining script
            ("ب\u{200c}\u{61c}", "ب\\u{200c}\\u{61c}"),
            ("ក\u{200c}\u{17b4}", "ក\\u{200c}\\u{17b4}"),
            ("١\u{200c}٢", "١\\u{200c}٢"),
            ("ب\u{200c}،", "ب\\u{200c}،"),
            ("क\u{200d}१", "क\\u{200d}१"),
            ("ب\u{200d}👩", "ب\\u{200d}👩"),
            // Selectors after a character they do not select a form of, or
            // twice
            ("é\u{fe0f}", "é\\u{fe0f}"),
            ("é\u{fe00}", "é\\u{fe00}"),
            ("👍\u{fe0f}\u{fe0f}", "👍\u{fe0f}\\u{fe0f}"),
            ("あ\u{e0100}", "あ\\u{e0100}"),
            ("葛\u{e0100}\u{e0101}", "葛\u{e0100}\\u{e0101}"),
            ("é\u{180b}", "é\\u{180b}"),
            ("葛\u{fe0f}", "葛\\u{fe0f}"),
            // Tag characters outside the three flags that Unicode recommends:
            // a terminal that does not know a tag sequence shows only the
            // black flag
            ("a\u{e0067}\u{e007f}", "a\\u{e0067}\\u{e007f}"),
            ("🏴\u{e0067}\u{e0062}", "🏴\\u{e0067}\\u{e0062}"),
            ("🏴\u{e007f}", "🏴\\u{e007f}"),
            ("🏴\u{e0020}\u{e007f}", "🏴\\u{e0020}\\u{e007f}"),
            (
                "🏴\u{e0075}\u{e0073}\u{e0063}\u{e0061}\u{e007f}",
                "🏴\\u{e0075}\\u{e0073}\\u{e0063}\\u{e0061}\\u{e007f}",
            ),
            (
                "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}",
                "🏴\\u{e0067}\\u{e0062}\\u{e0065}\\u{e006e}\\u{e0067}",
            ),
        ];
        for (text, shown) in cases {
            assert_eq!(escape_text(text), shown, "{text:?}");
        }
    }

    /// Characters that emoji and some scripts need are kept (#163)
    #[test]
    fn test_escape_keeps_what_names_need() {
        for text in [
            // A family, a thumb with its emoji form, a rainbow flag, a
            // couple with a heart, and a technologist with a skin tone
            "👨\u{200d}👩\u{200d}👧",
            "👍\u{fe0f}",
            "🏳\u{fe0f}\u{200d}🌈",
            "👩\u{200d}❤\u{fe0f}\u{200d}👨",
            "🧑\u{1f3fd}\u{200d}💻",
            "❤\u{fe0f}",
            // A selector belongs to the character before it, whatever follows
            "❤\u{fe0f}.jpg",
            // Persian, Devanagari, Syriac, Myanmar and Khmer
            "می\u{200c}خواهم",
            "क्\u{200d}ष",
            "র\u{200d}্য",
            "ܐ\u{200c}ܒ",
            "က\u{200c}ခ",
            "ក\u{200c}ខ",
            // Ideographic, standard and Mongolian variations
            "葛\u{e0100}",
            "神\u{fe00}",
            "ᠠ\u{180b}",
            // The flags of England, Scotland and Wales
            "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
            "🏴\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}",
            "🏴\u{e0067}\u{e0062}\u{e0077}\u{e006c}\u{e0073}\u{e007f}",
            // Spaces that show as spaces
            "a\u{3000}b\u{a0}c",
        ] {
            assert!(
                matches!(escape_text(text), Cow::Borrowed(shown) if shown == text),
                "{text:?}"
            );
        }
    }

    /// Reads back text that `escape_text` showed
    fn unescape(shown: &str) -> String {
        let mut text = String::new();
        let mut rest = shown;
        while let Some(index) = rest.find('\\') {
            text.push_str(&rest[..index]);
            let escape = &rest[index..];
            let (character, len) = match escape.as_bytes().get(1) {
                Some(b'\\') => ('\\', 2),
                Some(b'n') => ('\n', 2),
                Some(b'r') => ('\r', 2),
                Some(b't') => ('\t', 2),
                Some(b'u') => {
                    let end = escape.find('}').unwrap_or_default();
                    let code = u32::from_str_radix(&escape[3..end], 16).unwrap_or_default();
                    (
                        char::from_u32(code).unwrap_or_default(),
                        end.saturating_add(1),
                    )
                }
                _ => panic!("not an escape: {escape:?}"),
            };
            text.push(character);
            rest = &escape[len..];
        }
        text.push_str(rest);
        text
    }

    /// Every text of up to three characters from a set chosen to meet each
    /// rule of `escape_text` reads back from how it is shown, is shown
    /// differently from every other, and keeps a character that prints as
    /// nothing only after a character that is not ASCII, and a joiner only
    /// before one too (#163)
    #[test]
    fn test_escape_short_texts() {
        let characters = [
            'a',
            'é',
            '\\',
            'n',
            'u',
            '{',
            '}',
            '\n',
            '\u{1b}',
            '\u{200b}',
            '\u{200c}',
            '\u{200d}',
            '\u{fe0f}',
            '\u{e0100}',
            '\u{180b}',
            '👨',
            'ب',
            '葛',
            'ᠠ',
            '🏴',
            '\u{e0067}',
            '\u{e007f}',
            '\u{61c}',
            '١',
        ];
        let mut texts = vec![String::new()];
        let mut last = vec![String::new()];
        for _ in 0..3 {
            last = last
                .iter()
                .flat_map(|text| {
                    characters
                        .iter()
                        .map(move |&character| format!("{text}{character}"))
                })
                .collect();
            texts.extend(last.iter().cloned());
        }
        let mut shown_texts = HashSet::new();
        for text in &texts {
            let shown = escape_text(text);
            assert_eq!(unescape(&shown), *text, "{text:?}");
            assert!(shown_texts.insert(shown.clone().into_owned()), "{text:?}");
            let shown: Vec<char> = shown.chars().collect();
            for (index, &character) in shown.iter().enumerate() {
                if is_default_ignorable(character) {
                    let before = index.checked_sub(1).and_then(|before| shown.get(before));
                    assert!(before.is_some_and(|before| !before.is_ascii()), "{text:?}");
                }
                if matches!(character, '\u{200c}' | '\u{200d}') {
                    let after = shown.get(index.saturating_add(1));
                    assert!(after.is_some_and(|after| !after.is_ascii()), "{text:?}");
                }
            }
        }
        assert_eq!(texts.len(), 1 + 24 + 24 * 24 + 24 * 24 * 24);
    }

    /// No character that a joiner joins, nor any that a joiner or a selector
    /// is kept after, is escaped, so a kept one is never next to an escape
    /// (#163)
    #[test]
    fn test_joined_characters_are_shown() {
        for character in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            if matches!(
                Before::shown(character),
                Before::Pictograph | Before::Ideograph | Before::Mongolian | Before::Joining(_)
            ) {
                assert!(
                    !needs_escape(character, Before::Nothing, None),
                    "{character:?}"
                );
            }
        }
    }

    /// Every escape reads back to the one text it came from (#163)
    #[test]
    fn test_escape_can_be_read_back() {
        let texts = [
            CRAFTED,
            "a\\b",
            "\\n",
            "\n",
            "\\u{1b}",
            "\u{1b}",
            "sms\u{200b}.db\\",
            "\\u{200b}",
            "1\u{fe0f}\u{20e3}",
            "🏴\u{e0067}\u{e0062}",
        ];
        for text in texts {
            assert_eq!(unescape(&escape_text(text)), text, "{text:?}");
        }
        for (index, text) in texts.iter().enumerate() {
            for other in &texts[index + 1..] {
                assert_ne!(escape_text(text), escape_text(other), "{text:?}");
            }
        }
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
            without_backtrace(service.format_error(&single).to_string()),
            format!("Error: Failed to open {SHOWN}")
        );
        assert_eq!(
            without_backtrace(service.format_error(&one_cause).to_string()),
            format!("Error: Failed to search\n\nCaused by:\n    Failed to read {SHOWN}")
        );
        assert_eq!(
            without_backtrace(service.format_error(&causes).to_string()),
            format!("Error: top {SHOWN}\n\nCaused by:\n    0: middle\n    1: root")
        );
        assert_eq!(
            service.format_error(&plain).to_string(),
            format!("Error: {plain:?}")
        );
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

        let output = service
            .format_backup_start(&device, &PathBuf::from("/backups"))
            .to_string();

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

        let output = service.format_metadata_load_failures(&failures).to_string();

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
    fn written(display: impl FnOnce(&mut Results<Vec<u8>>) -> io::Result<()>) -> Result<String> {
        let mut out = Results(Vec::new());
        display(&mut out)?;
        Ok(String::from_utf8(out.0)?)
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
            failed_request: None,
        };

        assert_eq!(
            written(|out| service.display_search_results(out, files))?,
            found
        );
        assert_eq!(
            written(|out| service.display_domain_list(out, &[]))?,
            "No domains found.\n"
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
