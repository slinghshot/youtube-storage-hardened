use crate::{
    constants::*,
    process::{Limits, Outcome, Watchdog, CANCELLED},
    space, Result,
};
use std::{
    cell::Cell,
    io::{self, Read},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

/// Before the payload size is authenticated, decoding only has to reach the end of the first
/// encrypted chunk (about 150 frames), so a short deadline bounds hostile input.
const BEFORE_AUTHENTICATION: Duration = Duration::from_secs(600);
/// FFmpeg must produce a frame at least this often (time at a passphrase prompt excluded).
const STALL: Duration = Duration::from_secs(300);

/// Lets the payload consumer steer the decoder's clocks.
pub struct Control<'a> {
    watchdog: &'a Watchdog,
    cap: Option<Duration>,
    deadline: Cell<Option<Duration>>,
}

impl Control<'_> {
    fn set(&self, deadline: Option<Duration>) {
        self.deadline.set(deadline);
        self.watchdog.set_total(deadline);
    }

    /// Stop the clocks while waiting for the user.
    pub fn pause(&self) {
        self.watchdog.pause();
    }

    pub fn resume(&self) {
        self.watchdog.resume();
    }

    /// The payload length is now authenticated, so only the stall check (and any explicit
    /// --decode-timeout-secs) still applies.
    pub fn authenticated(&self) {
        self.set(self.cap);
    }

    /// For formats without streaming authentication: allow time in proportion to the size.
    pub fn allow_for(&self, size: u64) {
        let frames = size.saturating_add(12).div_ceil(FRAME_BYTES as u64);
        let proportional = Duration::from_secs((frames / 3).max(1800));
        self.set(Some(
            self.cap.map_or(proportional, |cap| cap.min(proportional)),
        ));
    }
}

/// What ffprobe reports about the video, when it is installed.
struct Probe {
    /// Average frame rate of the video stream.
    rate: f64,
    /// Container duration in seconds, if known.
    duration: Option<f64>,
}

impl Probe {
    /// Roughly the most payload this video can hold.
    fn capacity(&self) -> Option<u64> {
        let frames = (self.duration? * self.rate).ceil();
        (frames.is_finite() && frames >= 0.0)
            .then(|| (frames as u64 + 2).saturating_mul(FRAME_BYTES as u64))
    }
}

fn probe(file: &Path) -> Option<Probe> {
    let mut child = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            VIDEO_FORMATS,
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=avg_frame_rate:format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let limits = Limits {
        total: Some(Duration::from_secs(15)),
        stall: None,
    };
    let watchdog = Watchdog::start(child, limits, &CANCELLED);
    let mut text = String::new();
    let read = stdout.take(256).read_to_string(&mut text);
    let finished = watchdog.finish(Duration::from_secs(5));
    if read.is_err() || !matches!(finished, Ok(Outcome::Exited(status)) if status.success()) {
        return None;
    }
    let mut lines = text.lines();
    let (numerator, denominator) = lines.next()?.trim().split_once('/')?;
    let rate = numerator.parse::<f64>().ok()? / denominator.parse::<f64>().ok()?;
    let duration = lines
        .next()
        .and_then(|line| line.trim().parse::<f64>().ok())
        .filter(|duration| duration.is_finite() && *duration > 0.0);
    (rate.is_finite() && rate > 0.0).then_some(Probe { rate, duration })
}

const VIDEO_FORMATS: &str = "mov,matroska,webm";

pub fn decode<T>(
    file: &Path,
    cap_secs: Option<u32>,
    consume: impl FnOnce(u64, &mut dyn Read, &Control) -> Result<T>,
) -> Result<T> {
    let metadata = file.symlink_metadata()?;
    if !metadata.is_file() {
        return Err("Expected a local regular video file".into());
    }
    let file = file.canonicalize()?;
    let probe = probe(&file);
    let rate = probe.as_ref().map(|probe| probe.rate);
    let mut child = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            VIDEO_FORMATS,
            "-threads",
            "1",
            "-max_pixels",
            "8294400",
            "-i",
        ])
        .arg(&file)
        .args([
            "-map",
            "0:v:0",
            "-vf",
            "scale=1280:720",
            // Pass every decoded frame through unchanged (FFmpeg 5.1 or later).
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "gray",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    let cap = cap_secs.map(|secs| Duration::from_secs(u64::from(secs)));
    let first = cap.map_or(BEFORE_AUTHENTICATION, |cap| cap.min(BEFORE_AUTHENTICATION));
    let limits = Limits {
        total: Some(first),
        stall: Some(STALL),
    };
    let watchdog = Watchdog::start(child, limits, &CANCELLED);
    let control = Control {
        watchdog: &watchdog,
        cap,
        deadline: Cell::new(Some(first)),
    };
    let mut frames = Frames::new(&mut stdout, &watchdog);
    let mut header = None;
    let mut changed_rate = None;
    let result = (|| {
        let mut bytes = [0; 12];
        frames.read_exact(&mut bytes)?;
        let size = u64::from_le_bytes(bytes[..8].try_into()?);
        let fps = u32::from_le_bytes(bytes[8..].try_into()?);
        header = Some((size, fps));
        if let Some(rate) =
            rate.filter(|rate| (1..=120).contains(&fps) && (rate - f64::from(fps)).abs() > 0.5)
        {
            eprintln!(
                "Warning: the video plays at {rate:.2} fps, but the backup was made at {fps} fps. \
                 A platform changed the frame rate, which usually makes the backup unrecoverable."
            );
            changed_rate = Some((rate, fps));
        }
        // A flipped high bit in the unauthenticated length shows up here, before any free-space
        // check or passphrase prompt would act on it.
        if let Some(capacity) = probe.as_ref().and_then(Probe::capacity) {
            if size > capacity.saturating_mul(2).saturating_add(1 << 20) {
                return Err(format!(
                    "The backup header is damaged: it claims {} of data, but this video can \
                     hold at most about {}.",
                    space::human(size),
                    space::human(capacity)
                )
                .into());
            }
        }
        if size < 8 || size.checked_add(12).is_none() {
            return Err(format!(
                "Not a backup video, or its header is damaged (payload length {size})"
            )
            .into());
        }
        let mut payload = (&mut frames).take(size);
        let archive = consume(size, &mut payload, &control)?;
        if payload.limit() != 0 {
            return Err("Truncated video payload".into());
        }
        Ok(archive)
    })();
    let (frames_read, ended) = (frames.count, frames.ended);
    let deadline = control.deadline.get();
    // A payload that was read and authenticated completely wins over a late timer.
    let error = match result {
        Ok(archive) => {
            drop(stdout);
            watchdog.abort()?;
            return Ok(archive);
        }
        Err(error) => error,
    };
    // When the frames ran out, let FFmpeg finish so its own exit status is visible.
    let outcome = if ended {
        watchdog.finish(Duration::from_secs(5))?
    } else {
        drop(stdout);
        watchdog.abort()?
    };
    let error: Box<dyn std::error::Error> = match outcome {
        Outcome::TimedOut => match deadline {
            Some(limit) if Some(limit) == cap => {
                format!("Decoding exceeded {} seconds", limit.as_secs()).into()
            }
            Some(limit) => format!(
                "Decoding exceeded {} seconds. Use --decode-timeout-secs to allow more.",
                limit.as_secs()
            )
            .into(),
            None => "Decoding timed out".into(),
        },
        Outcome::Stalled => format!(
            "FFmpeg produced no frames for {} seconds after frame {frames_read}",
            STALL.as_secs()
        )
        .into(),
        Outcome::Cancelled => "Cancelled".into(),
        Outcome::Exited(status) if ended && !status.success() => format!(
            "FFmpeg could not decode the video after {frames_read} frames ({status}). \
             The file may be damaged or incomplete."
        )
        .into(),
        _ if ended => ended_early(frames_read, header),
        _ => error,
    };
    Err(match changed_rate {
        Some((rate, fps)) => {
            let error = error.to_string();
            let separator = if error.ends_with('.') { " " } else { ". " };
            format!(
                "{error}{separator}The video plays at {rate:.2} fps but the backup was made at \
                 {fps} fps, so frames were probably dropped or duplicated."
            )
            .into()
        }
        None => error,
    })
}

fn ended_early(frames: u64, header: Option<(u64, u32)>) -> Box<dyn std::error::Error> {
    let Some((size, fps)) = header else {
        return "The video has no frames. It is not a backup video.".into();
    };
    let available = (frames * FRAME_BYTES as u64).saturating_sub(12).min(size);
    let damaged = if (1..=120).contains(&fps) {
        ""
    } else {
        " The backup header looks damaged."
    };
    format!(
        "The video ended after {frames} frames, with {available} of {size} payload bytes. \
         The download may be incomplete, the platform may have changed the frame rate, \
         or the backup header may be damaged.{damaged}"
    )
    .into()
}

struct Frames<'a, R> {
    input: R,
    watchdog: &'a Watchdog,
    pixels: Vec<u8>,
    bytes: [u8; FRAME_BYTES],
    offset: usize,
    /// Complete frames decoded so far.
    count: u64,
    /// The decoder output ended before a requested frame.
    ended: bool,
}

impl<'a, R: Read> Frames<'a, R> {
    fn new(input: R, watchdog: &'a Watchdog) -> Self {
        Self {
            input,
            watchdog,
            pixels: vec![0; WIDTH * HEIGHT],
            bytes: [0; FRAME_BYTES],
            offset: FRAME_BYTES,
            count: 0,
            ended: false,
        }
    }
}

impl<R: Read> Read for Frames<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.offset == FRAME_BYTES {
            if let Err(error) = self.input.read_exact(&mut self.pixels) {
                self.ended |= error.kind() == io::ErrorKind::UnexpectedEof;
                return Err(error);
            }
            self.count += 1;
            self.watchdog.progress();
            for (index, byte) in self.bytes.iter_mut().enumerate() {
                let y = index / (WIDTH / (BLOCK * 8)) * BLOCK;
                let x = index % (WIDTH / (BLOCK * 8)) * BLOCK * 8;
                *byte = 0;
                for bit in 0..8 {
                    let i = y * WIDTH + x + bit * BLOCK;
                    let samples = [
                        i + 2 * WIDTH + 2,
                        i + WIDTH + 1,
                        i + WIDTH + 2,
                        i + 2 * WIDTH + 1,
                        i + 2 * WIDTH + 2,
                    ];
                    if samples
                        .iter()
                        .map(|&k| u32::from(self.pixels[k]))
                        .sum::<u32>()
                        > 128 * 5
                    {
                        *byte |= 1 << bit;
                    }
                }
            }
            self.offset = 0;
        }
        let count = output.len().min(FRAME_BYTES - self.offset);
        output[..count].copy_from_slice(&self.bytes[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_follows_duration_and_rate() {
        let probe = Probe {
            rate: 30.0,
            duration: Some(4.633333),
        };
        // 139 frames plus a margin of two.
        assert_eq!(probe.capacity(), Some(141 * FRAME_BYTES as u64));
        let unknown = Probe {
            rate: 30.0,
            duration: None,
        };
        assert_eq!(unknown.capacity(), None);
    }
}
