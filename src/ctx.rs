//! What a backup or restore needs from whoever runs it: a way to cancel, a place for
//! messages that aren't errors, and a progress counter. The CLI prints the messages; the
//! web interface keeps them in the job's log.

use std::{
    fmt, io,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

/// Cancellation for one operation. Clones share the same flag.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// An error once cancellation has been requested.
    pub fn check(&self) -> io::Result<()> {
        if self.is_cancelled() {
            Err(io::Error::other("Cancelled"))
        } else {
            Ok(())
        }
    }
}

/// Frames handled so far, out of the total once it is known.
#[derive(Debug, Default)]
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
}

impl Progress {
    pub fn start(&self, total: u64) {
        self.total.store(total, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
    }

    /// Set the frames done so far, e.g. after detection read a few.
    pub fn set_done(&self, done: u64) {
        self.done.store(done, Ordering::Relaxed);
    }

    pub fn advance(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    /// (done, total); total is 0 while unknown.
    #[allow(dead_code)] // Read by the web interface's job status.
    pub fn get(&self) -> (u64, u64) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }
}

/// How many skipped paths a notice lists.
pub const SHOWN: usize = 20;

/// Something worth telling the user that isn't an error.
#[derive(Clone, Debug, PartialEq)]
pub enum Notice {
    /// Links and special files left out of a backup.
    SkippedFiles { count: usize, examples: Vec<String> },
    /// Entries of a version 0.2 archive that weren't restored, with the reason for each.
    SkippedLegacyEntries { count: usize, examples: Vec<String> },
    /// What error correction did while reading a v3 video.
    Repair {
        profile: &'static str,
        frames: u64,
        corrected: u64,
        rebuilt: u64,
        worst_percent: u32,
    },
    /// The downloaded video's frame rate differs from the backup's (older formats).
    FrameRate { video: f64, backup: u32 },
    /// A new backup's passphrase is short.
    ShortPassphrase { length: usize },
    /// A line FFmpeg or ffprobe printed.
    #[allow(dead_code)] // Sent once child stderr is captured (next commit).
    Tool(String),
}

fn list(f: &mut fmt::Formatter<'_>, count: usize, examples: &[String]) -> fmt::Result {
    for example in examples {
        write!(f, "\n  {example}")?;
    }
    if count > examples.len() {
        write!(f, "\n  ...and {} more", count - examples.len())?;
    }
    Ok(())
}

impl fmt::Display for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Notice::SkippedFiles { count, examples } => {
                let noun = if *count == 1 {
                    "link or special file"
                } else {
                    "links and special files"
                };
                write!(
                    f,
                    "Warning: skipped {count} {noun}; only regular files and folders are backed up:"
                )?;
                list(f, *count, examples)
            }
            Notice::SkippedLegacyEntries { count, examples } => {
                write!(
                    f,
                    "Warning: skipped {count} entries from the legacy backup:"
                )?;
                list(f, *count, examples)
            }
            Notice::Repair {
                profile,
                frames,
                corrected: 0,
                rebuilt: 0,
                ..
            } => write!(f, "Read {frames} frames ({profile}): no damage found."),
            Notice::Repair {
                profile,
                frames,
                corrected,
                rebuilt,
                worst_percent,
            } => write!(
                f,
                "Read {frames} frames ({profile}). Error correction repaired {corrected} bytes \
                 and rebuilt {rebuilt} missing or unreadable frames; the most damaged part used \
                 {worst_percent}% of its capacity."
            ),
            Notice::FrameRate { video, backup } => write!(
                f,
                "Warning: the video plays at {video:.2} fps, but the backup was made at {backup} \
                 fps. A platform changed the frame rate, which usually makes the backup \
                 unrecoverable."
            ),
            Notice::ShortPassphrase { length } => write!(
                f,
                "Warning: the passphrase has only {length} characters. Anyone who downloads the \
                 video can try to guess it offline; use at least 12, for example several random \
                 words."
            ),
            Notice::Tool(line) => f.write_str(line),
        }
    }
}

/// Everything an operation needs from its caller.
pub struct Ctx<'a> {
    pub cancel: CancelToken,
    pub notice: &'a (dyn Fn(Notice) + Sync),
    pub progress: &'a Progress,
}

impl Ctx<'_> {
    pub fn notify(&self, notice: Notice) {
        (self.notice)(notice);
    }
}

#[cfg(test)]
static TEST_PROGRESS: std::sync::LazyLock<Progress> = std::sync::LazyLock::new(Progress::default);

/// A context for tests: never cancelled, notices dropped.
#[cfg(test)]
pub fn quiet() -> Ctx<'static> {
    Ctx {
        cancel: CancelToken::default(),
        notice: &|_| {},
        progress: &TEST_PROGRESS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_read_as_the_cli_always_printed_them() {
        let skipped = Notice::SkippedFiles {
            count: 22,
            examples: vec!["\"a\"".into(), "\"b\"".into()],
        };
        assert_eq!(
            skipped.to_string(),
            "Warning: skipped 22 links and special files; only regular files and folders are \
             backed up:\n  \"a\"\n  \"b\"\n  ...and 20 more"
        );
        let clean = Notice::Repair {
            profile: "2160p",
            frames: 96,
            corrected: 0,
            rebuilt: 0,
            worst_percent: 0,
        };
        assert_eq!(
            clean.to_string(),
            "Read 96 frames (2160p): no damage found."
        );
        let repaired = Notice::Repair {
            profile: "720p",
            frames: 158,
            corrected: 12,
            rebuilt: 2,
            worst_percent: 50,
        };
        assert!(repaired.to_string().contains("rebuilt 2 missing"));
    }

    #[test]
    fn progress_counts_frames() {
        let progress = Progress::default();
        progress.start(10);
        progress.set_done(3);
        progress.advance();
        assert_eq!(progress.get(), (4, 10));
    }

    #[test]
    fn cancel_tokens_share_their_flag() {
        let token = CancelToken::default();
        let clone = token.clone();
        assert!(clone.check().is_ok());
        token.cancel();
        assert!(clone.is_cancelled() && clone.check().is_err());
    }
}
