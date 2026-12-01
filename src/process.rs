//! Supervises an FFmpeg child: an optional total deadline, stall detection,
//! cancellation, and whether the child exited on its own or was killed.

use std::{
    io,
    process::{Child, ExitStatus},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
        Arc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Set by the Ctrl-C/termination handler. Supervised children are killed when it is set.
pub static CANCELLED: AtomicBool = AtomicBool::new(false);
/// Number of running sections that stop cleanly on cancellation.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Marks a section that notices `CANCELLED` and cleans up (kills FFmpeg, removes
/// partial output). Outside such sections a cancel request exits immediately.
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
    if CANCELLED.swap(true, Ordering::SeqCst) || ACTIVE.load(Ordering::SeqCst) == 0 {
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

/// Cancel on Ctrl-C or a termination signal.
pub fn install_cancel_handler() {
    let _ = ctrlc::set_handler(request_cancel);
}

/// Cancel when `path` appears. The desktop interface uses this: on Windows a windowless
/// GUI can't send console control events to the command it started.
pub fn watch_cancel_file(path: std::path::PathBuf) {
    std::thread::spawn(move || loop {
        if path.exists() {
            request_cancel();
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    });
}

/// A reader that fails once cancellation has been requested.
pub struct CancelReader<R>(pub R);

impl<R: io::Read> io::Read for CancelReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if CANCELLED.load(Ordering::Relaxed) {
            return Err(io::Error::other("Cancelled"));
        }
        self.0.read(buffer)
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
    pub fn start(child: Child, limits: Limits, cancelled: &'static AtomicBool) -> Self {
        let (events, receiver) = mpsc::channel();
        let progress = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&progress);
        let busy = Busy::new();
        let thread = std::thread::spawn(move || {
            let _busy = busy;
            supervise(child, limits, cancelled, &counter, receiver)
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
    cancelled: &AtomicBool,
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
                    if cancelled.load(Ordering::Relaxed) {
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
        if cancelled.load(Ordering::Relaxed) {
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

    static NOT_CANCELLED: AtomicBool = AtomicBool::new(false);

    fn sleeper() -> Child {
        Command::new("sleep").arg("30").spawn().unwrap()
    }

    #[test]
    fn total_deadline_kills() {
        let limits = Limits {
            total: Some(Duration::from_millis(300)),
            stall: None,
        };
        let watchdog = Watchdog::start(sleeper(), limits, &NOT_CANCELLED);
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
        let watchdog = Watchdog::start(sleeper(), limits, &NOT_CANCELLED);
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
        let watchdog = Watchdog::start(sleeper(), limits, &NOT_CANCELLED);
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
        let watchdog = Watchdog::start(sleeper(), limits, &NOT_CANCELLED);
        watchdog.set_total(None);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(matches!(watchdog.abort().unwrap(), Outcome::Killed));
    }

    #[test]
    fn reports_own_exit_status() {
        let child = Command::new("sh").args(["-c", "exit 3"]).spawn().unwrap();
        let watchdog = Watchdog::start(child, Limits::default(), &NOT_CANCELLED);
        match watchdog.finish(Duration::from_secs(5)).unwrap() {
            Outcome::Exited(status) => assert_eq!(status.code(), Some(3)),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn cancellation_kills() {
        static CANCEL: AtomicBool = AtomicBool::new(false);
        let watchdog = Watchdog::start(sleeper(), Limits::default(), &CANCEL);
        CANCEL.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(matches!(watchdog.abort().unwrap(), Outcome::Cancelled));
    }
}
