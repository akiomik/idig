//! Progress bars on the terminal for commands that take long

use super::extract_service::ExtractProgress;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressState, ProgressStyle};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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

/// A progress bar of `extract` on stderr, with the time so far and the time
/// left, which is erased once this is dropped
///
/// `indicatif` draws it, and only if stderr is a terminal, so that a log or
/// a pipe gets none. It writes to stderr itself, not as a `Message`, so
/// nothing but numbers goes into the bar: a name from a backup would not be
/// escaped (#147).
///
/// Drop it before anything else is written to the terminal.
#[derive(Debug)]
pub struct ExtractBar {
    bar: ProgressBar,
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
        let style = ProgressStyle::with_template(
            "Extracting: {percent:>3}% [{bar:20}] {entries}, {elapsed}, about {eta} left",
        )
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars("#>-")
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
            bar,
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
        self.bar.set_position(work(progress.done, progress.bytes));
        if self.started.elapsed().checked_sub(self.delay).is_none() {
            return;
        }
        if let Some(target) = self.target.take() {
            self.bar.set_draw_target(target);
            // The time goes on also while nothing is written.
            self.bar.enable_steady_tick(INTERVAL);
        }
    }
}

impl Drop for ExtractBar {
    #[inline]
    fn drop(&mut self) {
        self.bar.finish_and_clear();
    }
}

/// Returns how much work `entries` that hold `bytes` in all are
fn work(entries: usize, bytes: u64) -> u64 {
    u64::try_from(entries)
        .unwrap_or(u64::MAX)
        .saturating_mul(BYTES_PER_ENTRY)
        .saturating_add(bytes)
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
                    self.lines()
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
        let clone = bar.bar.clone();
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
}
