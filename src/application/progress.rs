//! A line on the terminal that shows how far a long command has come

use super::display_service::{Message, stderr};
use rustix::termios::tcgetwinsize;
use std::io;
use std::os::fd::AsFd;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long a command runs before its progress is shown, so that nothing
/// flashes by for a quick one
const DELAY: Duration = Duration::from_millis(500);

/// How often the line is redrawn
const INTERVAL: Duration = Duration::from_millis(100);

/// The width taken for a terminal that does not say how wide it is
const DEFAULT_COLUMNS: usize = 80;

/// A line on stderr that is redrawn with the latest progress until this is
/// dropped, which erases it
///
/// Nothing is written unless stderr is a terminal, so that a log or a pipe
/// gets no progress. The line is drawn by a thread of its own, so that the
/// time in it goes on while the command is busy with one large file.
///
/// Drop it before anything else is written to the terminal.
#[derive(Debug)]
pub struct ProgressLine<T> {
    latest: Arc<Mutex<T>>,
    /// The thread that draws, and what stops it once dropped, if stderr is
    /// a terminal
    drawer: Option<(Sender<()>, JoinHandle<()>)>,
}

impl<T: Send + 'static> ProgressLine<T> {
    /// Starts to show `progress`, and what `set` replaces it with, as
    /// `format` returns it, given the time since this call
    ///
    /// `format` returns one line, without a line break.
    #[must_use]
    #[inline]
    pub fn start(progress: T, format: fn(&T, Duration) -> Message) -> Self {
        Self::start_on(stderr(), DELAY, INTERVAL, progress, format)
    }

    /// Does what `start` does, on `out` rather than stderr, first after
    /// `delay` and then at every `interval`
    fn start_on<W: io::Write + AsFd + Send + 'static>(
        out: W,
        delay: Duration,
        interval: Duration,
        progress: T,
        format: fn(&T, Duration) -> Message,
    ) -> Self {
        let latest = Arc::new(Mutex::new(progress));
        let drawer = columns(&out).and_then(|_| {
            let (stop, stopped) = mpsc::channel();
            let shown = Arc::clone(&latest);
            // Without a thread, the command goes on without its progress.
            thread::Builder::new()
                .name("progress".to_owned())
                .spawn(move || draw(out, &stopped, delay, interval, &shown, format))
                .ok()
                .map(|thread| (stop, thread))
        });
        Self { latest, drawer }
    }
}

impl<T> ProgressLine<T> {
    /// Replaces the progress shown, from the next time the line is redrawn
    #[inline]
    pub fn set(&self, progress: T) {
        *lock(&self.latest) = progress;
    }
}

impl<T> Drop for ProgressLine<T> {
    /// Erases the line, and returns once nothing more is drawn
    #[inline]
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.drawer.take() {
            drop(stop);
            let _ = thread.join();
        }
    }
}

/// Locks `latest`, also after a thread that held it panicked, as a progress
/// is replaced whole
fn lock<T>(latest: &Mutex<T>) -> MutexGuard<'_, T> {
    latest.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Draws `latest` on `out` until the other end of `stopped` is dropped, then
/// erases it
fn draw<W: io::Write + AsFd, T>(
    mut out: W,
    stopped: &Receiver<()>,
    delay: Duration,
    interval: Duration,
    latest: &Mutex<T>,
    format: fn(&T, Duration) -> Message,
) {
    let started = Instant::now();
    let mut wait = delay;
    let mut drawn = 0;
    loop {
        match stopped.recv_timeout(wait) {
            Err(RecvTimeoutError::Timeout) => {
                let line = format(&lock(latest), started.elapsed()).to_string();
                drawn = redraw(&mut out, &line, drawn);
                wait = interval;
            }
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                if drawn > 0 {
                    redraw(&mut out, "", drawn);
                    let _ = out.write_all(b"\r");
                }
                return;
            }
        }
    }
}

/// Draws `line` over the last `drawn` characters drawn, and returns how many
/// characters of `line` were drawn
///
/// The line is cut to the width of the terminal, as `\r` returns only to the
/// start of the last row of a line that wraps. The last column is left free,
/// as some terminals wrap once it is written. Blanks cover the rest of the
/// earlier line, rather than an escape sequence, which not every terminal
/// knows. As for other messages, a failure to write is ignored (#164).
fn redraw<W: io::Write + AsFd>(out: &mut W, line: &str, drawn: usize) -> usize {
    let width = columns(out).unwrap_or(DEFAULT_COLUMNS).saturating_sub(1);
    let shown: String = line.chars().take(width).collect();
    let covered = drawn.min(width);
    let _ = out.write_all(format!("\r{shown:<covered$}").as_bytes());
    let _ = out.flush();
    shown.chars().count()
}

/// Returns how many columns the terminal `out` has, or `None` if it is not a
/// terminal
fn columns(out: &impl AsFd) -> Option<usize> {
    let columns = usize::from(tcgetwinsize(out).ok()?.ws_col);
    // A terminal whose size was never set, as on a serial line, says 0.
    Some(if columns == 0 {
        DEFAULT_COLUMNS
    } else {
        columns
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DisplayService, ExtractProgress};
    use anyhow::{Result, ensure};
    use pretty_assertions::assert_eq;
    use std::fs::File;
    use std::os::fd::{BorrowedFd, FromRawFd as _, OwnedFd};
    use std::ptr;

    /// A pseudoterminal, whose size alone the tests use
    struct Terminal {
        /// Kept open, as the terminal hangs up without it
        _controller: OwnedFd,
        terminal: OwnedFd,
    }

    impl Terminal {
        fn new(columns: u16) -> Result<Self> {
            let mut controller = -1;
            let mut terminal = -1;
            let mut size = libc::winsize {
                ws_row: 24,
                ws_col: columns,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: the descriptors and the size are valid for the call,
            // and the name and the settings may be null.
            let result = unsafe {
                libc::openpty(
                    &raw mut controller,
                    &raw mut terminal,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &raw mut size,
                )
            };
            ensure!(result == 0, io::Error::last_os_error());
            // SAFETY: `openpty` succeeded, so both are open, and nothing
            // else owns them.
            let (controller, terminal) = unsafe {
                (
                    OwnedFd::from_raw_fd(controller),
                    OwnedFd::from_raw_fd(terminal),
                )
            };
            Ok(Self {
                _controller: controller,
                terminal,
            })
        }
    }

    /// Keeps what is written to it, and has the size of `file`
    struct Recorder {
        file: OwnedFd,
        written: Arc<Mutex<String>>,
    }

    impl AsFd for Recorder {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.file.as_fd()
        }
    }

    impl io::Write for Recorder {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            // Slow, so that a line still being erased when `drop` returns is
            // seen as such
            thread::sleep(Duration::from_millis(20));
            lock(&self.written).push_str(&String::from_utf8_lossy(bytes));
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    const HOUR: Duration = Duration::from_secs(3600);

    /// Formats without the time, so that the text is known
    fn format(progress: &ExtractProgress, _elapsed: Duration) -> Message {
        DisplayService::new().format_extract_progress(progress, Duration::ZERO)
    }

    /// Starts a line on `file`, and returns it with what is written to it
    fn start(
        file: OwnedFd,
        delay: Duration,
        done: usize,
    ) -> (ProgressLine<ExtractProgress>, Arc<Mutex<String>>) {
        let written = Arc::new(Mutex::new(String::new()));
        let recorder = Recorder {
            file,
            written: Arc::clone(&written),
        };
        let line = ProgressLine::start_on(
            recorder,
            delay,
            Duration::from_millis(1),
            ExtractProgress { done, total: 200 },
            format,
        );
        (line, written)
    }

    /// Waits until `text` was written
    fn wait_for(written: &Mutex<String>, text: &str) -> Result<()> {
        let started = Instant::now();
        while !lock(written).contains(text) {
            ensure!(started.elapsed() < Duration::from_secs(10), "no {text:?}");
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    #[test]
    fn test_line_is_redrawn_and_erased() -> Result<()> {
        let terminal = Terminal::new(100)?;
        let (line, written) = start(terminal.terminal.try_clone()?, Duration::ZERO, 100);
        let first = "\rExtracting:  50% [##########----------] 100/200, 0:00";
        let second = "\rExtracting:   4% [--------------------] 9/200, 0:00";

        wait_for(&written, first)?;
        line.set(ExtractProgress {
            done: 9,
            total: 200,
        });
        wait_for(&written, second)?;
        drop(line);

        let text = lock(&written).clone();
        // The shorter line covers the longer one.
        assert!(text.contains(&format!("{second}  \r")), "{text:?}");
        let blank = " ".repeat(second.len().saturating_sub(1));
        assert!(text.ends_with(&format!("\r{blank}\r")), "{text:?}");
        Ok(())
    }

    #[test]
    fn test_nothing_is_drawn_before_the_delay() -> Result<()> {
        let terminal = Terminal::new(100)?;
        let (line, written) = start(terminal.terminal.try_clone()?, HOUR, 1);

        assert!(line.drawer.is_some());
        thread::sleep(Duration::from_millis(50));
        drop(line);

        assert_eq!(*lock(&written), "");
        Ok(())
    }

    #[test]
    fn test_nothing_is_drawn_without_a_terminal() -> Result<()> {
        let (line, written) = start(File::open("/dev/null")?.into(), Duration::ZERO, 1);

        thread::sleep(Duration::from_millis(50));
        drop(line);

        assert_eq!(*lock(&written), "");
        Ok(())
    }

    #[test]
    fn test_line_is_cut_to_the_terminal() -> Result<()> {
        let terminal = Terminal::new(20)?;
        let (line, written) = start(terminal.terminal.try_clone()?, Duration::ZERO, 100);

        wait_for(&written, "\rExtracting:  50% [#\r")?;
        drop(line);

        let text = lock(&written).clone();
        let longest = text.split('\r').map(str::len).max();
        assert_eq!(longest, Some(19), "{text:?}");
        Ok(())
    }

    #[test]
    fn test_columns() -> Result<()> {
        assert_eq!(columns(&Terminal::new(132)?.terminal), Some(132));
        assert_eq!(columns(&Terminal::new(0)?.terminal), Some(80));
        assert_eq!(columns(&File::open("/dev/null")?), None);
        Ok(())
    }
}
