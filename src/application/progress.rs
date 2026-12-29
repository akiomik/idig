//! Progress bars on the terminal for commands that take long

use super::display_service::format_bytes;
use super::extract_service::ExtractProgress;
use crate::domain::entities::BackupProgressUpdate;
use indicatif::{HumanDuration, ProgressBar, ProgressDrawTarget, ProgressState, ProgressStyle};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How long a command runs before its progress is shown, so that nothing
/// flashes by for a quick one
const DELAY: Duration = Duration::from_millis(500);

/// How often the bar is redrawn
const INTERVAL: Duration = Duration::from_millis(100);

/// How many bytes an entry counts for on top of its own, as creating a file
/// takes time whatever its length
///
/// Without it, the time left would be far off for an extraction of many
/// small files and a few large ones, whichever come first. It need only be
/// of the right order: the time that this many bytes take to copy.
const BYTES_PER_ENTRY: u64 = 65_536;

/// The length of the bar of a backup, whose progress the device gives in
/// percent, with a fraction
const BACKUP_LENGTH: u32 = 10_000;

/// A line that `indicatif` draws on stderr, which is erased once this is
/// dropped
///
/// It is drawn only if stderr is a terminal, so that a log or a pipe gets
/// none. `indicatif` writes to stderr itself, not as a `Message`, so nothing
/// but idig's own text and numbers goes into the line: a name from a backup
/// or a device would not be escaped (#147).
///
/// Drop it before anything else is written to the terminal.
#[derive(Debug)]
struct Line(ProgressBar);

impl Drop for Line {
    fn drop(&mut self) {
        self.0.finish_and_clear();
    }
}

/// Returns the style that `template` describes, which is one of idig's own
fn style(template: &str) -> ProgressStyle {
    ProgressStyle::with_template(template)
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars("#>-")
}

/// A progress bar of `extract` on stderr, with the time so far and the time
/// left
///
/// It is drawn only on a terminal, and erased once this is dropped, which it
/// should be before anything else is written there.
#[derive(Debug)]
pub struct ExtractBar {
    line: Line,
    /// The number of entries done, which the bar shows
    done: Arc<AtomicUsize>,
    started: Instant,
    delay: Duration,
    /// Where the bar is to be drawn, until it is
    target: Option<ProgressDrawTarget>,
}

impl ExtractBar {
    /// Starts to measure the time that an extraction takes, whose totals
    /// `progress` has
    #[must_use]
    #[inline]
    pub fn start(progress: &ExtractProgress) -> Self {
        Self::start_on(ProgressDrawTarget::stderr(), DELAY, progress)
    }

    /// Does what `start` does, to draw on `target` after `delay`
    fn start_on(target: ProgressDrawTarget, delay: Duration, progress: &ExtractProgress) -> Self {
        let done = Arc::new(AtomicUsize::new(0));
        let shown = Arc::clone(&done);
        let total = progress.total;
        #[expect(
            clippy::literal_string_with_formatting_args,
            reason = "it is a template of indicatif"
        )]
        let style =
            style("Extracting: {percent:>3}% [{bar:20}] {entries}, {elapsed}, about {eta} left")
                .with_key(
                    "entries",
                    move |_: &ProgressState, out: &mut dyn fmt::Write| {
                        let _ = write!(out, "{}/{total}", shown.load(Ordering::Relaxed));
                    },
                );
        let length = work(progress.total, progress.total_bytes);
        let bar = ProgressBar::with_draw_target(Some(length), ProgressDrawTarget::hidden())
            .with_style(style);
        Self {
            line: Line(bar),
            done,
            started: Instant::now(),
            delay,
            target: Some(target),
        }
    }

    /// Shows `progress`, once the extraction has taken a while
    #[inline]
    pub fn update(&mut self, progress: &ExtractProgress) {
        self.done.store(progress.done, Ordering::Relaxed);
        self.line
            .0
            .set_position(work(progress.done, progress.bytes));
        if self.started.elapsed().checked_sub(self.delay).is_none() {
            return;
        }
        if let Some(target) = self.target.take() {
            self.line.0.set_draw_target(target);
            // The time goes on also while nothing is written.
            self.line.0.enable_steady_tick(INTERVAL);
        }
    }
}

/// Returns how much work `entries` that hold `bytes` in all are
fn work(entries: usize, bytes: u64) -> u64 {
    u64::try_from(entries)
        .unwrap_or(u64::MAX)
        .saturating_mul(BYTES_PER_ENTRY)
        .saturating_add(bytes)
}

/// The progress of `device backup` on stderr: a bar, with the time so far and
/// the time left, once the device says how far the backup has come, and
/// until then only what was transferred
///
/// It is drawn only on a terminal, and erased once this is dropped, which it
/// should be before anything else is written there.
#[derive(Debug)]
pub struct BackupBar {
    line: Line,
    /// The number of bytes transferred, which the line shows
    transferred: Arc<AtomicU64>,
}

impl BackupBar {
    /// Starts to show the progress of a backup, which never ends so soon
    /// that the bar would only flash by
    #[must_use]
    #[inline]
    pub fn start() -> Self {
        Self::start_on(ProgressDrawTarget::stderr())
    }

    /// Does what `start` does, on `target`
    fn start_on(target: ProgressDrawTarget) -> Self {
        let transferred = Arc::new(AtomicU64::new(0));
        let bar = ProgressBar::with_draw_target(Some(BACKUP_LENGTH.into()), target)
            .with_style(Self::style(&transferred, false));
        bar.enable_steady_tick(INTERVAL);
        Self {
            line: Line(bar),
            transferred,
        }
    }

    /// Returns the style that shows `transferred`, with a bar if it is
    /// `known` how far the backup has come
    fn style(transferred: &Arc<AtomicU64>, known: bool) -> ProgressStyle {
        let shown = Arc::clone(transferred);
        #[expect(
            clippy::literal_string_with_formatting_args,
            reason = "these are templates of indicatif"
        )]
        let template = if known {
            "Backing up: {percent:>3}% [{bar:20}] {transferred} transferred, {elapsed}{left}"
        } else {
            "Backing up: {transferred} transferred, {elapsed}"
        };
        style(template)
            .with_key(
                "transferred",
                move |_: &ProgressState, out: &mut dyn fmt::Write| {
                    let _ = out.write_str(&format_bytes(shown.load(Ordering::Relaxed)));
                },
            )
            .with_key("left", |state: &ProgressState, out: &mut dyn fmt::Write| {
                // Before the first percent nothing is known, and at the last
                // one the device may still take a while to finish.
                if (1..BACKUP_LENGTH.into()).contains(&state.pos()) {
                    let _ = write!(out, ", about {:#} left", HumanDuration(state.eta()));
                }
            })
    }

    /// Shows `update`
    #[inline]
    pub fn update(&self, update: &BackupProgressUpdate) {
        self.transferred
            .store(update.bytes_transferred, Ordering::Relaxed);
        self.line
            .0
            .set_style(Self::style(&self.transferred, update.percent.is_some()));
        if let Some(percent) = update.percent {
            self.line.0.set_position(backup_position(percent));
        }
    }
}

/// Returns where a bar of `BACKUP_LENGTH` is at `percent`
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is between 0 and `BACKUP_LENGTH`"
)]
fn backup_position(percent: f64) -> u64 {
    (percent.clamp(0.0, 100.0) / 100.0 * f64::from(BACKUP_LENGTH)) as u64
}

/// A spinner on stderr while an encrypted backup is unlocked, with the time
/// so far
///
/// Deriving the key from the password is one call, which does not tell how
/// far it has come.
///
/// It is drawn only on a terminal, and erased once this is dropped, which it
/// should be before anything else is written there.
#[derive(Debug)]
pub struct UnlockSpinner(Line);

impl UnlockSpinner {
    /// Starts to show the spinner
    #[must_use]
    #[inline]
    pub fn start() -> Self {
        Self::start_on(ProgressDrawTarget::stderr())
    }

    /// Does what `start` does, on `target`
    fn start_on(target: ProgressDrawTarget) -> Self {
        let style = style("{spinner} Unlocking the encrypted backup, {elapsed}");
        let bar = ProgressBar::with_draw_target(None, target).with_style(style);
        bar.enable_steady_tick(INTERVAL);
        Self(Line(bar))
    }

    /// Returns whether nothing is drawn, as stderr is not a terminal
    #[must_use]
    #[inline]
    pub fn is_hidden(&self) -> bool {
        self.0.0.is_hidden()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, ensure};
    use indicatif::TermLike;
    use pretty_assertions::assert_eq;
    use std::io;
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::thread;

    /// A terminal of one line, which keeps every state of it
    #[derive(Debug, Clone, Default)]
    struct Screen(Arc<Mutex<Vec<String>>>);

    impl Screen {
        fn lines(&self) -> MutexGuard<'_, Vec<String>> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn target(&self) -> ProgressDrawTarget {
            ProgressDrawTarget::term_like(Box::new(self.clone()))
        }

        /// Waits until a line that `matches` accepts was shown
        fn wait_for(&self, matches: impl Fn(&str) -> bool) -> Result<()> {
            let started = Instant::now();
            while !self.lines().iter().any(|line| matches(line)) {
                ensure!(
                    started.elapsed() < Duration::from_secs(10),
                    "{:?}",
                    self.lines().last()
                );
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
    }

    impl TermLike for Screen {
        fn width(&self) -> u16 {
            100
        }

        fn move_cursor_up(&self, _: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_down(&self, _: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_right(&self, _: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_left(&self, _: usize) -> io::Result<()> {
            Ok(())
        }

        fn write_line(&self, text: &str) -> io::Result<()> {
            self.write_str(text)
        }

        fn write_str(&self, text: &str) -> io::Result<()> {
            let mut lines = self.lines();
            let line = lines.last().cloned().unwrap_or_default();
            lines.push(line + text);
            drop(lines);
            Ok(())
        }

        fn clear_line(&self) -> io::Result<()> {
            self.lines().push(String::new());
            Ok(())
        }

        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    const fn progress(done: usize, bytes: u64) -> ExtractProgress {
        ExtractProgress {
            done,
            total: 4,
            bytes,
            total_bytes: 4 * BYTES_PER_ENTRY,
        }
    }

    #[test]
    fn test_bar_is_redrawn_and_erased() -> Result<()> {
        let screen = Screen::default();
        let mut bar = ExtractBar::start_on(screen.target(), Duration::ZERO, &progress(0, 0));

        // An entry done and its bytes are a quarter of the work, and one's
        // bytes alone an eighth.
        bar.update(&progress(1, BYTES_PER_ENTRY));
        screen.wait_for(|line| {
            line.starts_with("Extracting:  25% [#####>--------------] 1/4, ")
                && line.contains(", about ")
                && line.trim_end().ends_with(" left")
        })?;
        bar.update(&progress(1, 3 * BYTES_PER_ENTRY));
        screen
            .wait_for(|line| line.starts_with("Extracting:  50% [##########>---------] 1/4, "))?;
        // `indicatif` erases the bar with the last clone of it, but the thread
        // that draws can hold one, and `drop` must not leave it to that.
        let clone = bar.line.0.clone();
        drop(bar);

        assert!(clone.is_finished());
        assert_eq!(screen.lines().last().map(|line| line.trim()), Some(""));
        Ok(())
    }

    #[test]
    fn test_nothing_is_drawn_before_the_delay() {
        let screen = Screen::default();
        let mut bar =
            ExtractBar::start_on(screen.target(), Duration::from_secs(3600), &progress(0, 0));

        bar.update(&progress(1, BYTES_PER_ENTRY));
        thread::sleep(Duration::from_millis(50));
        drop(bar);

        assert_eq!(*screen.lines(), Vec::<String>::new());
    }

    const fn update(percent: Option<f64>, bytes_transferred: u64) -> BackupProgressUpdate {
        BackupProgressUpdate {
            percent,
            bytes_transferred,
        }
    }

    #[test]
    fn test_backup_shows_a_bar_once_the_percent_is_known() -> Result<()> {
        let screen = Screen::default();
        let bar = BackupBar::start_on(screen.target());

        screen.wait_for(|line| line.trim_end() == "Backing up: 0 B transferred, 0s")?;
        bar.update(&update(None, 10));
        screen.wait_for(|line| line.starts_with("Backing up: 10 B transferred, "))?;
        bar.update(&update(Some(0.0), 20));
        screen.wait_for(|line| {
            line.starts_with("Backing up:   0% [--------------------] 20 B transferred, ")
                && line.trim_end().ends_with('s')
        })?;
        bar.update(&update(Some(25.25), 1536));
        screen.wait_for(|line| {
            line.starts_with("Backing up:  25% [#####>--------------] 1.5 KiB transferred, ")
                && line.contains(", about ")
                && line.trim_end().ends_with(" left")
        })?;
        bar.update(&update(Some(100.0), 2048));
        screen.wait_for(|line| {
            line.starts_with("Backing up: 100% [####################] 2.0 KiB transferred, ")
                && !line.contains("left")
        })?;
        drop(bar);

        assert_eq!(screen.lines().last().map(|line| line.trim()), Some(""));
        Ok(())
    }

    #[test]
    fn test_backup_position() {
        for (percent, position) in [(0.0, 0), (42.25, 4225), (100.0, 10_000), (101.0, 10_000)] {
            assert_eq!(backup_position(percent), position, "{percent}");
        }
    }

    #[test]
    fn test_spinner_shows_the_time_and_is_erased() -> Result<()> {
        let screen = Screen::default();
        let spinner = UnlockSpinner::start_on(screen.target());

        screen.wait_for(|line| line.contains(" Unlocking the encrypted backup, 0s"))?;
        assert!(!spinner.is_hidden());
        drop(spinner);

        assert_eq!(screen.lines().last().map(|line| line.trim()), Some(""));
        assert!(UnlockSpinner::start_on(ProgressDrawTarget::hidden()).is_hidden());
        Ok(())
    }
}
