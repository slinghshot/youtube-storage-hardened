//! Supervises an FFmpeg child: an optional total deadline, stall detection,
//! cancellation, and whether the child exited on its own or was killed. Also the CLI's
//! Ctrl-C handling.

use crate::ctx::{CancelToken, Ctx, Notice};
use std::{
    io,
    process::{Child, ExitStatus},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
        Arc, LazyLock,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// The CLI's cancellation, set by Ctrl-C or a termination signal.
pub static CLI_CANCEL: LazyLock<CancelToken> = LazyLock::new(CancelToken::default);
/// Number of running sections that stop cleanly on cancellation.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Marks a section that notices cancellation and cleans up (kills FFmpeg, removes
/// partial output). Outside such sections a CLI cancel request exits immediately.
pub struct Busy(());

impl Busy {
    pub fn new() -> Self {
        ACTIVE.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Let the running section clean up and exit. A second request, or one while nothing can
/// clean up, exits at once.
fn request_cancel() {
    let repeated = CLI_CANCEL.is_cancelled();
    CLI_CANCEL.cancel();
    if repeated || ACTIVE.load(Ordering::SeqCst) == 0 {
        eprintln!("Cancelled");
        std::process::exit(130);
    }
    // The main thread may be blocked in a passphrase prompt; don't wait forever.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(5));
        eprintln!("Cancelled");
        std::process::exit(130);
    });
}

/// Cancel the CLI on Ctrl-C or a termination signal (the desktop interface's Cancel sends
/// SIGTERM). Only the CLI installs this: it may exit the process.
pub fn install_cancel_handler() {
    let _ = ctrlc::set_handler(request_cancel);
}

/// A reader that fails once its token is cancelled.
pub struct CancelReader<'a, R>(pub R, pub &'a CancelToken);

impl<R: io::Read> io::Read for CancelReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.1.check()?;
        self.0.read(buffer)
    }
}

/// How much of a child's stderr is kept: the end, where the reason for a failure is.
const STDERR_KEPT: usize = 64 * 1024;

/// Collects what a child prints on stderr, so it reaches the operation's notices (the CLI
/// prints them; the web interface keeps them in the job's log, never the server's).
pub struct Stderr(Option<JoinHandle<Vec<u8>>>);

impl Stderr {
    /// Start reading the child's stderr, which must have been piped.
    pub fn capture(child: &mut Child) -> Self {
        Self(child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut kept = Vec::new();
                let mut buffer = [0; 8192];
                while let Ok(count) = io::Read::read(&mut pipe, &mut buffer) {
                    if count == 0 {
                        break;
                    }
                    kept.extend_from_slice(&buffer[..count]);
                    if kept.len() > 2 * STDERR_KEPT {
                        kept.drain(..kept.len() - STDERR_KEPT);
                    }
                }
                let start = kept.len().saturating_sub(STDERR_KEPT);
                kept.split_off(start)
            })
        }))
    }

    /// Hand each line to the operation's notices. Call once the child has exited.
    pub fn report(mut self, ctx: &Ctx) {
        let Some(thread) = self.0.take() else {
            return;
        };
        let text = thread.join().unwrap_or_default();
        for line in String::from_utf8_lossy(&text).lines() {
            if !line.trim().is_empty() {
                ctx.notify(Notice::Tool(line.to_owned()));
            }
        }
    }
}

const POLL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Default)]
pub struct Limits {
    /// Maximum running time.
    pub total: Option<Duration>,
    /// Maximum time between progress reports.
    pub stall: Option<Duration>,
}

#[derive(Debug)]
pub enum Outcome {
    /// The child exited by itself.
    Exited(ExitStatus),
    /// The child was still running (after any grace period) and was killed because the
    /// caller was done with it.
    Killed,
    /// The total deadline passed.
    TimedOut,
    /// No progress was reported within the stall limit.
    Stalled,
    Cancelled,
}

enum Event {
    Pause,
    Resume,
    Total(Option<Duration>),
    /// Wait up to the grace period for the child to exit, then kill it.
    Finish(Duration),
}

pub struct Watchdog {
    events: Option<Sender<Event>>,
    progress: Arc<AtomicU64>,
    thread: Option<JoinHandle<io::Result<Outcome>>>,
}

impl Watchdog {
    pub fn start(child: Child, limits: Limits, cancelled: CancelToken) -> Self {
        let (events, receiver) = mpsc::channel();
        let progress = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&progress);
        let busy = Busy::new();
        let thread = std::thread::spawn(move || {
            let _busy = busy;
            supervise(child, limits, &cancelled, &counter, receiver)
        });
        Self {
            events: Some(events),
            progress,
            thread: Some(thread),
        }
    }

    /// Record that the child is still making progress (resets the stall timer).
    pub fn progress(&self) {
        self.progress.fetch_add(1, Ordering::Relaxed);
    }

    fn send(&self, event: Event) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }

    /// Stop both clocks, e.g. while the user types a passphrase.
    pub fn pause(&self) {
        self.send(Event::Pause);
    }

    pub fn resume(&self) {
        self.send(Event::Resume);
    }

    /// Replace the total deadline, measured in running (unpaused) time since the start.
    pub fn set_total(&self, total: Option<Duration>) {
        self.send(Event::Total(total));
    }

    /// Give the child up to `grace` to exit on its own, then kill it.
    pub fn finish(mut self, grace: Duration) -> io::Result<Outcome> {
        self.send(Event::Finish(grace));
        self.join()
    }

    /// Kill the child now unless it has already exited.
    pub fn abort(mut self) -> io::Result<Outcome> {
        self.join()
    }

    fn join(&mut self) -> io::Result<Outcome> {
        self.events.take();
        match self.thread.take() {
            Some(thread) => thread
                .join()
                .map_err(|_| io::Error::other("FFmpeg supervisor failed"))?,
            None => Ok(Outcome::Killed),
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        let _ = self.join();
    }
}

fn stop(child: &mut Child, outcome: Outcome) -> io::Result<Outcome> {
    if let Some(status) = child.try_wait()? {
        // It exited before we got to it; report its own status unless a limit fired.
        return Ok(match outcome {
            Outcome::Killed => Outcome::Exited(status),
            other => other,
        });
    }
    let _ = child.kill();
    child.wait()?;
    Ok(outcome)
}

fn supervise(
    mut child: Child,
    limits: Limits,
    cancelled: &CancelToken,
    progress: &AtomicU64,
    events: mpsc::Receiver<Event>,
) -> io::Result<Outcome> {
    let mut total = limits.total;
    // Running time, and running time since the last progress report; pauses don't count.
    let (mut active, mut idle) = (Duration::ZERO, Duration::ZERO);
    let (mut paused, mut seen, mut last) = (false, 0, Instant::now());
    loop {
        let event = events.recv_timeout(POLL);
        let now = Instant::now();
        if !paused {
            active += now - last;
            idle += now - last;
        }
        last = now;
        match event {
            Ok(Event::Pause) => paused = true,
            Ok(Event::Resume) => {
                paused = false;
                idle = Duration::ZERO;
            }
            Ok(Event::Total(limit)) => total = limit,
            Ok(Event::Finish(grace)) => {
                let deadline = Instant::now() + grace;
                while Instant::now() < deadline {
                    if let Some(status) = child.try_wait()? {
                        return Ok(Outcome::Exited(status));
                    }
                    if cancelled.is_cancelled() {
                        return stop(&mut child, Outcome::Cancelled);
                    }
                    std::thread::sleep(
                        POLL.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                return stop(&mut child, Outcome::Killed);
            }
            Err(RecvTimeoutError::Disconnected) => return stop(&mut child, Outcome::Killed),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if cancelled.is_cancelled() {
            return stop(&mut child, Outcome::Cancelled);
        }
        let count = progress.load(Ordering::Relaxed);
        if count != seen {
            (seen, idle) = (count, Duration::ZERO);
        }
        if paused {
            continue;
        }
        if total.is_some_and(|limit| active >= limit) {
            return stop(&mut child, Outcome::TimedOut);
        }
        if limits.stall.is_some_and(|limit| idle >= limit) {
            return stop(&mut child, Outcome::Stalled);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Command;

    fn sleeper() -> Child {
        Command::new("sleep").arg("30").spawn().unwrap()
    }

    #[test]
    fn total_deadline_kills() {
        let limits = Limits {
            total: Some(Duration::from_millis(300)),
            stall: None,
        };
        let watchdog = Watchdog::start(sleeper(), limits, CancelToken::default());
        // Generous margins: the supervisor thread may be starved on a loaded machine.
        std::thread::sleep(Duration::from_millis(2000));
        assert!(matches!(watchdog.abort().unwrap(), Outcome::TimedOut));
    }

    #[test]
    fn stall_without_progress_kills() {
        let limits = Limits {
            total: None,
            stall: Some(Duration::from_millis(400)),
        };
        let watchdog = Watchdog::start(sleeper(), limits, CancelToken::default());
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(150));
            watchdog.progress();
        }
        std::thread::sleep(Duration::from_millis(2500));
        assert!(matches!(watchdog.abort().unwrap(), Outcome::Stalled));
    }

    #[test]
    fn paused_time_does_not_count() {
        let limits = Limits {
            total: Some(Duration::from_millis(600)),
            stall: Some(Duration::from_millis(600)),
        };
        let watchdog = Watchdog::start(sleeper(), limits, CancelToken::default());
        watchdog.pause();
        std::thread::sleep(Duration::from_millis(1500));
        watchdog.resume();
        assert!(matches!(watchdog.abort().unwrap(), Outcome::Killed));
    }

    #[test]
    fn deadline_can_be_lifted() {
        let limits = Limits {
            total: Some(Duration::from_millis(600)),
            stall: None,
        };
        let watchdog = Watchdog::start(sleeper(), limits, CancelToken::default());
        watchdog.set_total(None);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(matches!(watchdog.abort().unwrap(), Outcome::Killed));
    }

    #[test]
    fn reports_own_exit_status() {
        let child = Command::new("sh").args(["-c", "exit 3"]).spawn().unwrap();
        let watchdog = Watchdog::start(child, Limits::default(), CancelToken::default());
        match watchdog.finish(Duration::from_secs(5)).unwrap() {
            Outcome::Exited(status) => assert_eq!(status.code(), Some(3)),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn cancellation_kills() {
        let cancel = CancelToken::default();
        let watchdog = Watchdog::start(sleeper(), Limits::default(), cancel.clone());
        cancel.cancel();
        std::thread::sleep(Duration::from_millis(1500));
        assert!(matches!(watchdog.abort().unwrap(), Outcome::Cancelled));
    }
}
