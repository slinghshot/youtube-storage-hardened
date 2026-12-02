use crate::{
    constants::*,
    ctx::{Ctx, Notice},
    frames::{Detector, Sampler, Y4m, MAX_PIXELS},
    layout::Stats,
    layout::{Damage, Decoder, Profile, PROFILES},
    process::{Limits, Outcome, Stderr, Watchdog},
    space, Result,
};
use std::{
    cell::Cell,
    io::{self, BufReader, Read},
    path::Path,
    process::{ChildStdout, Command, Stdio},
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

fn probe(file: &Path, ctx: &Ctx) -> Option<Probe> {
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
    let watchdog = Watchdog::start(child, limits, ctx.cancel.clone());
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

/// Frames to read looking for a v3 frame header before trying the older format.
const DETECT_FRAMES: u64 = 90;

/// Decode a backup video and hand its stream to `consume` (with the stream's size).
/// v3 videos are recognised by their frame headers; anything else goes to the older
/// (YTSTORE2, YTSTORE1, version 0.2) decoder, which is unchanged.
pub fn decode<T, F>(file: &Path, cap_secs: Option<u32>, ctx: &Ctx, consume: F) -> Result<T>
where
    F: FnOnce(u64, &mut dyn Read, &Control) -> Result<T>,
{
    let metadata = file.symlink_metadata()?;
    if !metadata.is_file() {
        return Err("Expected a local regular video file".into());
    }
    let file = file.canonicalize()?;
    match decode_v3(&file, cap_secs, ctx, consume)? {
        Ok(result) => Ok(result),
        Err(consume) => decode_v2(&file, cap_secs, ctx, consume).map_err(|error| {
            let error = error.to_string();
            // Errors that mean the older decoder couldn't recognise the video either.
            let unrecognised = [
                "Not a",
                "The video has no frames",
                "The backup header is damaged",
            ]
            .iter()
            .any(|start| error.starts_with(start))
                || error.contains("header may be damaged");
            if unrecognised {
                format!(
                    "{error}. No error-corrected (v3) frame header was found in the first \
                     {DETECT_FRAMES} frames either."
                )
                .into()
            } else {
                error.into()
            }
        }),
    }
}

/// The stream of a v3 video, read frame by frame and error-corrected group by group.
struct V3Stream<'a> {
    progress: &'a crate::ctx::Progress,
    y4m: Y4m<BufReader<ChildStdout>>,
    sampler: Sampler,
    bytes: Vec<u8>,
    decoder: Decoder,
    watchdog: &'a Watchdog,
    /// Frames read, including those before the first readable header.
    frames: u64,
    ended: bool,
    damage: Option<Damage>,
}

impl V3Stream<'_> {
    fn push(&mut self) -> io::Result<()> {
        self.sampler.sample(self.y4m.last_frame(), &mut self.bytes);
        let result = self.decoder.push(&self.bytes);
        result.map_err(|damage| self.fail(damage))
    }

    fn fail(&mut self, damage: Damage) -> io::Error {
        self.damage = Some(damage);
        io::Error::other("the video is too damaged to restore")
    }
}

impl Read for V3Stream<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.decoder.buffered() > 0 || buffer.is_empty() {
                return Ok(self.decoder.read(buffer));
            }
            if self.decoder.done() {
                return Ok(0);
            }
            if self.ended {
                let result = self.decoder.finish();
                result.map_err(|damage| self.fail(damage))?;
                continue;
            }
            match self.y4m.next_frame()? {
                Some(_) => {
                    self.frames += 1;
                    self.watchdog.progress();
                    self.progress.advance();
                    self.push()?;
                }
                None => self.ended = true,
            }
        }
    }
}

/// Explain why a v3 video couldn't be restored.
fn damage_message(
    damage: &Damage,
    profile: &Profile,
    size: u64,
    frames: u64,
    ended: bool,
) -> String {
    let total = profile.frames_for(size);
    match damage {
        _ if ended && frames < total => format!(
            "The video ended after {frames} frames, but the backup needs {total}. The \
             download is probably incomplete."
        ),
        _ => {
            let first = match damage {
                Damage::MissingGroup { first_frame, .. } | Damage::Group { first_frame, .. } => {
                    *first_frame
                }
            };
            let before = if first > 0 {
                " Everything before them was repaired."
            } else {
                ""
            };
            format!(
                "The video is too damaged to restore: {damage}.{before} Try the \
                 highest-quality download available."
            )
        }
    }
}

/// Decode a v3 video, or give `consume` back if the file isn't one.
fn decode_v3<T, F>(
    file: &Path,
    cap_secs: Option<u32>,
    ctx: &Ctx,
    consume: F,
) -> Result<std::result::Result<T, F>>
where
    F: FnOnce(u64, &mut dyn Read, &Control) -> Result<T>,
{
    let mut child = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            VIDEO_FORMATS,
            "-max_pixels",
            &MAX_PIXELS.to_string(),
            "-i",
        ])
        .arg(file)
        .args([
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "gray",
            "-f",
            "yuv4mpegpipe",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = BufReader::with_capacity(1 << 20, child.stdout.take().unwrap());
    // Reported only for a v3 video: otherwise the older decoder runs FFmpeg again.
    let stderr = Stderr::capture(&mut child);
    let cap = cap_secs.map(|secs| Duration::from_secs(u64::from(secs)));
    let first = cap.map_or(BEFORE_AUTHENTICATION, |cap| cap.min(BEFORE_AUTHENTICATION));
    let limits = Limits {
        total: Some(first),
        stall: Some(STALL),
    };
    let watchdog = Watchdog::start(child, limits, ctx.cancel.clone());
    let control = Control {
        watchdog: &watchdog,
        cap,
        deadline: Cell::new(Some(first)),
    };
    // Look for a frame header. Anything that isn't a v3 video goes to the older decoder.
    let found = (|| -> io::Result<_> {
        let mut y4m = Y4m::new(stdout)?;
        let mut detector = Detector::new(&PROFILES, y4m.width, y4m.height);
        for frames in 1..=DETECT_FRAMES {
            let Some(pixels) = y4m.next_frame()? else {
                break;
            };
            watchdog.progress();
            if let Some((profile, header)) = detector.detect(pixels) {
                return Ok(Some((y4m, profile, header, frames)));
            }
        }
        Ok(None)
    })();
    let Ok(Some((y4m, profile, header, frames))) = found else {
        if ctx.cancel.is_cancelled() {
            watchdog.abort()?;
            return Err("Cancelled".into());
        }
        watchdog.abort()?;
        return Ok(Err(consume));
    };
    let (width, height) = (y4m.width, y4m.height);
    ctx.progress.start(profile.frames_for(header.size));
    ctx.progress.set_done(frames);
    let mut stream = V3Stream {
        progress: ctx.progress,
        y4m,
        sampler: Sampler::new(&profile, width, height),
        bytes: vec![0; profile.frame_bytes()],
        decoder: Decoder::new(profile, header),
        watchdog: &watchdog,
        frames,
        ended: false,
        damage: None,
    };
    let result = stream
        .push()
        .map_err(|error| error.into())
        .and_then(|()| consume(header.size, &mut stream, &control));
    let deadline = control.deadline.get();
    let (frames, ended, damage, stats) = (
        stream.frames,
        stream.ended,
        stream.damage.take(),
        stream.decoder.stats,
    );
    drop(stream);
    let error = match result {
        Ok(result) => {
            watchdog.abort()?;
            stderr.report(ctx);
            ctx.notify(repair_notice(&profile, frames, &stats));
            return Ok(Ok(result));
        }
        Err(error) => error,
    };
    let outcome = if ended {
        watchdog.finish(Duration::from_secs(5))?
    } else {
        watchdog.abort()?
    };
    stderr.report(ctx);
    Err(match outcome {
        Outcome::TimedOut => timed_out(deadline, cap),
        Outcome::Stalled => format!(
            "FFmpeg produced no frames for {} seconds after frame {frames}",
            STALL.as_secs()
        )
        .into(),
        Outcome::Cancelled => "Cancelled".into(),
        Outcome::Exited(status) if ended && !status.success() => format!(
            "FFmpeg could not decode the video after {frames} frames ({status}). The file \
             may be damaged or incomplete."
        )
        .into(),
        _ => match damage {
            Some(damage) => damage_message(&damage, &profile, header.size, frames, ended).into(),
            None => error,
        },
    })
}

/// What error correction had to do, for the user.
fn repair_notice(profile: &Profile, frames: u64, stats: &Stats) -> Notice {
    Notice::Repair {
        profile: profile.name,
        frames,
        corrected: stats.corrected,
        rebuilt: stats.rebuilt_frames,
        worst_percent: stats.worst_percent,
    }
}

fn timed_out(deadline: Option<Duration>, cap: Option<Duration>) -> Box<dyn std::error::Error> {
    match deadline {
        Some(limit) if Some(limit) == cap => {
            format!("Decoding exceeded {} seconds", limit.as_secs()).into()
        }
        Some(limit) => format!(
            "Decoding exceeded {} seconds. Use --decode-timeout-secs to allow more.",
            limit.as_secs()
        )
        .into(),
        None => "Decoding timed out".into(),
    }
}

/// The decoder for YTSTORE2, YTSTORE1 and version 0.2 videos, unchanged.
fn decode_v2<T>(
    file: &Path,
    cap_secs: Option<u32>,
    ctx: &Ctx,
    consume: impl FnOnce(u64, &mut dyn Read, &Control) -> Result<T>,
) -> Result<T> {
    let file = file.to_path_buf();
    let probe = probe(&file, ctx);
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
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    let stderr = Stderr::capture(&mut child);
    let cap = cap_secs.map(|secs| Duration::from_secs(u64::from(secs)));
    let first = cap.map_or(BEFORE_AUTHENTICATION, |cap| cap.min(BEFORE_AUTHENTICATION));
    let limits = Limits {
        total: Some(first),
        stall: Some(STALL),
    };
    let watchdog = Watchdog::start(child, limits, ctx.cancel.clone());
    let control = Control {
        watchdog: &watchdog,
        cap,
        deadline: Cell::new(Some(first)),
    };
    let on_frame = || {
        watchdog.progress();
        ctx.progress.advance();
    };
    let mut frames = Frames::new(&mut stdout, &on_frame);
    let mut header = None;
    let mut changed_rate = None;
    let result = (|| {
        let mut bytes = [0; 12];
        frames.read_exact(&mut bytes)?;
        let size = u64::from_le_bytes(bytes[..8].try_into()?);
        let fps = u32::from_le_bytes(bytes[8..].try_into()?);
        header = Some((size, fps));
        ctx.progress
            .start(size.saturating_add(12).div_ceil(FRAME_BYTES as u64));
        ctx.progress.set_done(1);
        if let Some(rate) =
            rate.filter(|rate| (1..=120).contains(&fps) && (rate - f64::from(fps)).abs() > 0.5)
        {
            ctx.notify(Notice::FrameRate {
                video: rate,
                backup: fps,
            });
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
            stderr.report(ctx);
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
    stderr.report(ctx);
    let error: Box<dyn std::error::Error> = match outcome {
        Outcome::TimedOut => timed_out(deadline, cap),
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
    /// Called after each frame (stall timer, progress).
    on_frame: &'a dyn Fn(),
    pixels: Vec<u8>,
    bytes: [u8; FRAME_BYTES],
    offset: usize,
    /// Complete frames decoded so far.
    count: u64,
    /// The decoder output ended before a requested frame.
    ended: bool,
}

impl<'a, R: Read> Frames<'a, R> {
    fn new(input: R, on_frame: &'a dyn Fn()) -> Self {
        Self {
            input,
            on_frame,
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
            (self.on_frame)();
            sample_frame(&self.pixels, &mut self.bytes);
            self.offset = 0;
        }
        let count = output.len().min(FRAME_BYTES - self.offset);
        output[..count].copy_from_slice(&self.bytes[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

/// Read each 4×4 block as one bit: set when the mean of its 4 centre pixels is above 128.
/// The edges are skipped because re-encoding blurs them into the neighbouring blocks.
fn sample_frame(pixels: &[u8], bytes: &mut [u8; FRAME_BYTES]) {
    for (index, byte) in bytes.iter_mut().enumerate() {
        let y = index / (WIDTH / (BLOCK * 8)) * BLOCK;
        let x = index % (WIDTH / (BLOCK * 8)) * BLOCK * 8;
        *byte = 0;
        for bit in 0..8 {
            let i = y * WIDTH + x + bit * BLOCK;
            let centre = [
                i + WIDTH + 1,
                i + WIDTH + 2,
                i + 2 * WIDTH + 1,
                i + 2 * WIDTH + 2,
            ];
            if centre.iter().map(|&k| u32::from(pixels[k])).sum::<u32>() > 128 * 4 {
                *byte |= 1 << bit;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, Rng, SeedableRng};

    /// Draw `bytes` as 4×4 blocks, with the given dark and bright levels.
    fn render(bytes: &[u8; FRAME_BYTES], dark: u8, bright: u8) -> Vec<u8> {
        let mut pixels = vec![0; WIDTH * HEIGHT];
        for bit in 0..FRAME_BYTES * 8 {
            let (row, column) = (bit / (WIDTH / BLOCK), bit % (WIDTH / BLOCK));
            let value = if bytes[bit / 8] >> (bit % 8) & 1 == 1 {
                bright
            } else {
                dark
            };
            for y in 0..BLOCK {
                let start = (row * BLOCK + y) * WIDTH + column * BLOCK;
                pixels[start..start + BLOCK].fill(value);
            }
        }
        pixels
    }

    #[test]
    fn sampler_reads_noisy_blocks() {
        let mut rng = StdRng::seed_from_u64(7);
        let mut bytes = [0; FRAME_BYTES];
        rng.fill(&mut bytes[..]);
        let mut pixels = render(&bytes, 40, 215);
        for pixel in pixels.iter_mut() {
            *pixel = (i32::from(*pixel) + rng.gen_range(-35..=35)).clamp(0, 255) as u8;
        }
        // Damage that stays on the block edges must not matter.
        for row in (0..HEIGHT).step_by(BLOCK) {
            for pixel in &mut pixels[row * WIDTH..(row + 1) * WIDTH] {
                *pixel = 255 - *pixel;
            }
        }
        let mut sampled = [0; FRAME_BYTES];
        sample_frame(&pixels, &mut sampled);
        assert!(sampled == bytes);
    }

    #[test]
    fn sampler_weighs_centre_pixels_equally() {
        // One bright centre pixel among three dark ones reads as dark. The old sampler
        // counted that pixel twice and read the block as bright.
        let mut pixels = render(&[0; FRAME_BYTES], 60, 60);
        pixels[2 * WIDTH + 2] = 255;
        let mut sampled = [0xff; FRAME_BYTES];
        sample_frame(&pixels, &mut sampled);
        assert_eq!(sampled[0], 0);
    }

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
