//! Supervises an FFmpeg child: optional total deadline, cancellation, and reporting whether the child exited on its own or was killed.

use std::{
    io,
    process::{Child, ExitStatus},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Set by the Ctrl-C/termination handler. Supervised children are killed when it is set.
pub static CANCELLED: AtomicBool = AtomicBool::new(false);

const POLL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Default)]
pub struct Limits {
    /// Maximum running time.
    pub total: Option<Duration>,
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
    Cancelled,
}

enum Event {
    /// Wait up to the grace period for the child to exit, then kill it.
    Finish(Duration),
}

pub struct Watchdog {
    events: Option<Sender<Event>>,
    thread: Option<JoinHandle<io::Result<Outcome>>>,
}

impl Watchdog {
    pub fn start(child: Child, limits: Limits, cancelled: &'static AtomicBool) -> Self {
        let (events, receiver) = mpsc::channel();
        let thread = std::thread::spawn(move || supervise(child, limits, cancelled, receiver));
        Self {
            events: Some(events),
            thread: Some(thread),
        }
    }

    fn send(&self, event: Event) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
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
    events: mpsc::Receiver<Event>,
) -> io::Result<Outcome> {
    let start = Instant::now();
    loop {
        match events.recv_timeout(POLL) {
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
        if limits.total.is_some_and(|limit| start.elapsed() >= limit) {
            return stop(&mut child, Outcome::TimedOut);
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
        };
        let watchdog = Watchdog::start(sleeper(), limits, &NOT_CANCELLED);
        std::thread::sleep(Duration::from_millis(700));
        assert!(matches!(watchdog.abort().unwrap(), Outcome::TimedOut));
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
        std::thread::sleep(Duration::from_millis(300));
        assert!(matches!(watchdog.abort().unwrap(), Outcome::Cancelled));
    }
}
