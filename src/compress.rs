use crate::{
    ctx::Ctx,
    frames,
    layout::{self, Profile},
    process::{Limits, Outcome, Stderr, Watchdog},
    Result,
};
use rand::{rngs::OsRng, RngCore};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

/// Longest FFmpeg may go without accepting a frame (key derivation runs in this window too).
const STALL: Duration = Duration::from_secs(300);
/// Longest FFmpeg may take to flush and exit after the last frame.
const EXIT_GRACE: Duration = Duration::from_secs(300);
/// FFmpeg demuxers accepted for the soundtrack (mov covers M4A).
const AUDIO_FORMATS: &str = "wav,mp3,flac,mov,aac,ogg";
/// The soundtrack must decode at least this much 8 kHz mono audio (0.1 s).
const MIN_AUDIO_BYTES: usize = 800;

/// The video path: the given destination, or `<source name>.mp4` in the current folder.
pub fn output_path(file: &Path, destination: Option<&Path>) -> Result<PathBuf> {
    if let Some(destination) = destination {
        return Ok(destination.to_owned());
    }
    let canonical = file
        .canonicalize()
        .map_err(|error| format!("Cannot open {file:?}: {error}"))?;
    let mut name = canonical.file_stem().ok_or("Missing filename")?.to_owned();
    name.push(".mp4");
    Ok(PathBuf::from(name))
}

/// The soundtrack must be a regular file, or a link to one.
pub fn check_soundtrack(audio: &Path) -> Result<()> {
    match audio.metadata() {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(format!("The soundtrack {audio:?} must be a regular file").into()),
        Err(error) => Err(format!("Cannot open the soundtrack {audio:?}: {error}").into()),
    }
}

/// A soundtrack: a local file (CLI), or one held only in memory (web uploads).
pub enum Audio {
    Path(PathBuf),
    /// A sealed memfd: never on disk. FFmpeg gets it as file descriptor 3.
    Memory(OwnedFd),
}

/// The file descriptor a soundtrack held in memory has in FFmpeg.
const AUDIO_FD: i32 = 3;

impl Audio {
    /// What FFmpeg opens, after checking a soundtrack file.
    fn input(&self) -> Result<PathBuf> {
        match self {
            Audio::Path(path) => {
                check_soundtrack(path)?;
                Ok(path.canonicalize()?)
            }
            // A seekable path to the inherited memfd, as -stream_loop needs.
            Audio::Memory(_) => Ok(PathBuf::from(format!("/proc/self/fd/{AUDIO_FD}"))),
        }
    }

    /// Give FFmpeg a soundtrack held in memory as file descriptor 3.
    fn attach(&self, command: &mut Command) {
        if let Audio::Memory(fd) = self {
            let raw = fd.as_raw_fd();
            // SAFETY: runs in the child between fork and exec. dup2 and fcntl are
            // async-signal-safe and only change the child's descriptor table. dup2 clears
            // close-on-exec on the copy; if the memfd already is fd 3, clear it directly.
            unsafe {
                command.pre_exec(move || {
                    let result = if raw == AUDIO_FD {
                        libc::fcntl(raw, libc::F_SETFD, 0)
                    } else {
                        libc::dup2(raw, AUDIO_FD)
                    };
                    if result < 0 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
        }
    }

    fn describe(&self) -> String {
        match self {
            Audio::Path(path) => format!("{path:?}"),
            Audio::Memory(_) => "the uploaded soundtrack".into(),
        }
    }
}

/// Keep an uploaded soundtrack in memory only: a memfd of at most `max` bytes, sealed so it
/// can't change.
pub fn memory_soundtrack(input: impl Read, max: u64) -> Result<Audio> {
    use rustix::fs::{fcntl_add_seals, memfd_create, MemfdFlags, SealFlags};
    let fd = memfd_create(
        "soundtrack",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?;
    let mut file = File::from(fd);
    if io::copy(&mut input.take(max + 1), &mut file)? > max {
        return Err("The soundtrack is too large".into());
    }
    fcntl_add_seals(
        &file,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )?;
    Ok(Audio::Memory(file.into()))
}

/// Decode up to one second of the soundtrack. A file that yields almost no audio would
/// make the looping encoder spin forever, so it is rejected before any work starts.
pub fn probe_soundtrack(audio: &Audio, ctx: &Ctx) -> Result<()> {
    let input = audio.input()?;
    let mut command = Command::new("ffmpeg");
    audio.attach(&mut command);
    let mut child = command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            AUDIO_FORMATS,
            "-i",
        ])
        .arg(input)
        .args([
            "-map", "0:a:0", "-t", "1", "-ac", "1", "-ar", "8000", "-f", "u8", "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    let stderr = Stderr::capture(&mut child);
    let limits = Limits {
        total: Some(Duration::from_secs(10)),
        stall: None,
    };
    let watchdog = Watchdog::start(child, limits, ctx.cancel.clone());
    let mut samples = Vec::new();
    let read = io::Read::read_to_end(&mut stdout, &mut samples);
    drop(stdout);
    let outcome = watchdog.finish(Duration::from_secs(5))?;
    stderr.report(ctx);
    match outcome {
        Outcome::Exited(status) if status.success() => {}
        Outcome::Exited(_) => {
            return Err(format!(
                "Cannot read the soundtrack {} (see the FFmpeg message above). \
                 Use a WAV, MP3, FLAC, M4A, AAC or Ogg file with an audio stream.",
                audio.describe()
            )
            .into())
        }
        Outcome::Cancelled => return Err("Cancelled".into()),
        _ => {
            return Err(format!("Reading the soundtrack {} took too long", audio.describe()).into())
        }
    }
    read?;
    if samples.len() < MIN_AUDIO_BYTES {
        return Err(format!(
            "The soundtrack {} has less than 0.1 seconds of audio. Choose a longer \
             file or leave it out.",
            audio.describe()
        )
        .into());
    }
    Ok(())
}

/// Video bytes per byte of frame data, as measured for every profile with x264 CRF 18 (3.1 to
/// 3.4; see docs/format-v3.md), rounded up. Used for the free-space check.
const VIDEO_PER_FRAME_BYTE: u64 = 4;

/// Roughly how large the video for a stream of `size` bytes will be.
pub fn estimated_video_size(profile: &Profile, size: u64) -> u64 {
    profile
        .frames_for(size)
        .saturating_mul(profile.frame_bytes() as u64)
        .saturating_mul(VIDEO_PER_FRAME_BYTE)
}

/// Encode a stream of exactly `size` bytes into a new video at `output`, which is never
/// overwritten. `write_stream` writes the stream.
pub fn encode(
    output: &Path,
    audio: Option<&Audio>,
    fps: u32,
    profile: Profile,
    size: u64,
    ctx: &Ctx,
    write_stream: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let frame_count = profile.frames_for(size);
    if frame_count > u64::from(u32::MAX) {
        return Err("The backup is too large for one video".into());
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temp = tempfile::NamedTempFile::new_in(parent)?;
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg.args([
        "-nostdin",
        "-v",
        "error",
        "-y",
        "-protocol_whitelist",
        "pipe",
        "-f",
        "rawvideo",
        "-pixel_format",
        "gray",
        "-video_size",
        &format!("{}x{}", profile.grid_w, profile.grid_h),
        "-framerate",
        &fps.to_string(),
        "-i",
        "pipe:0",
    ]);
    if let Some(audio) = audio {
        let input = audio.input()?;
        audio.attach(&mut ffmpeg);
        let duration = frame_count as f64 / f64::from(fps);
        ffmpeg
            .args([
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                AUDIO_FORMATS,
                "-stream_loop",
                "-1",
                "-i",
            ])
            .arg(input)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-ar",
                "48000",
                "-b:a",
                "128k",
                "-af",
                &format!("atrim=duration={duration:.9}"),
            ]);
    }
    // Rust writes one pixel per cell; FFmpeg enlarges the cells without blurring them.
    let mut child = ffmpeg
        .arg("-vf")
        .arg(format!(
            "scale={}:{}:flags=neighbor",
            profile.width, profile.height
        ))
        .args([
            "-c:v", "libx264", "-preset", "medium", "-crf", "18", "-pix_fmt", "yuv420p", "-f",
            "mp4",
        ])
        .arg(temp.path().canonicalize()?)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdin = child.stdin.take().unwrap();
    let stderr = Stderr::capture(&mut child);
    let limits = Limits {
        total: None,
        stall: Some(STALL),
    };
    let watchdog = Watchdog::start(child, limits, ctx.cancel.clone());
    let mut stream_id = [0; 4];
    OsRng.try_fill_bytes(&mut stream_id)?;
    ctx.progress.start(frame_count);
    let on_frame = || {
        watchdog.progress();
        ctx.progress.advance();
    };
    let mut writer = StreamWriter::new(profile, stream_id, size, stdin, &on_frame);
    let result = (|| -> Result<()> {
        write_stream(&mut writer)?;
        writer.finish()?;
        Ok(())
    })();
    // Closing stdin tells FFmpeg the video is complete.
    drop(writer);
    let pipe_closed = result.as_ref().is_err_and(|error| {
        error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
    });
    let outcome = if result.is_ok() {
        watchdog.finish(EXIT_GRACE)?
    } else if pipe_closed {
        // FFmpeg stopped reading; its exit status (and its messages) explain why.
        watchdog.finish(Duration::from_secs(10))?
    } else {
        watchdog.abort()?
    };
    stderr.report(ctx);
    match (result, outcome) {
        (_, Outcome::Cancelled) => return Err("Cancelled".into()),
        (_, Outcome::Stalled) => {
            return Err(format!(
                "FFmpeg stopped accepting video frames for {} seconds",
                STALL.as_secs()
            )
            .into())
        }
        (_, Outcome::Exited(status)) if !status.success() => {
            return Err(format!("FFmpeg encoding failed ({status})").into())
        }
        (Err(error), _) => return Err(error),
        (Ok(()), Outcome::Exited(_)) => {}
        (Ok(()), _) => {
            return Err(format!(
                "FFmpeg did not finish within {} seconds after the last frame",
                EXIT_GRACE.as_secs()
            )
            .into())
        }
    }
    temp.persist_noclobber(output)?;
    Ok(())
}

/// Turns stream bytes into v3 frames and writes them to FFmpeg as one pixel per cell.
struct StreamWriter<'a, W> {
    encoder: Option<layout::Encoder>,
    output: W,
    /// Called after each frame (stall timer, progress).
    on_frame: &'a dyn Fn(),
    cells: Vec<u8>,
}

impl<'a, W: Write> StreamWriter<'a, W> {
    fn new(
        profile: Profile,
        stream_id: [u8; 4],
        size: u64,
        output: W,
        on_frame: &'a dyn Fn(),
    ) -> Self {
        Self {
            encoder: Some(layout::Encoder::new(profile, stream_id, size)),
            output,
            on_frame,
            cells: Vec::new(),
        }
    }

    fn emit(
        output: &mut W,
        on_frame: &dyn Fn(),
        cells: &mut Vec<u8>,
        frame: &[u8],
    ) -> io::Result<()> {
        frames::render(frame, cells);
        output.write_all(cells)?;
        on_frame();
        Ok(())
    }

    /// Pad and write the last group. Fails unless exactly `size` bytes were written.
    fn finish(&mut self) -> io::Result<u64> {
        let encoder = self
            .encoder
            .take()
            .ok_or_else(|| io::Error::other("finished twice"))?;
        let (output, on_frame, cells) = (&mut self.output, self.on_frame, &mut self.cells);
        encoder.finish(&mut |frame| Self::emit(output, on_frame, cells, frame))
    }
}

impl<W: Write> Write for StreamWriter<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| io::Error::other("finished"))?;
        let (output, on_frame, cells) = (&mut self.output, self.on_frame, &mut self.cells);
        encoder.write(data, &mut |frame| {
            Self::emit(output, on_frame, cells, frame)
        })?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST: Profile = layout::PROFILES[4]; // 720p: 160 × 90 cells

    /// Write a stream through StreamWriter and return the pixels FFmpeg would receive.
    fn render_stream(stream: &[u8], claimed: u64) -> io::Result<Vec<u8>> {
        let mut writer = StreamWriter::new(TEST, [1, 2, 3, 4], claimed, Vec::new(), &|| {});
        writer.write_all(stream)?;
        writer.finish()?;
        Ok(writer.output)
    }

    #[test]
    fn frames_read_back_into_the_stream() -> io::Result<()> {
        let stream: Vec<u8> = (0..70_000u32).map(|i| (i * 31 % 251) as u8).collect();
        let pixels = render_stream(&stream, stream.len() as u64)?;
        let cells = TEST.grid_w * TEST.grid_h;
        assert_eq!(
            pixels.len() as u64,
            TEST.frames_for(stream.len() as u64) * cells as u64
        );
        let mut sampler = frames::Sampler::new(&TEST, TEST.grid_w, TEST.grid_h);
        let mut bytes = vec![0; TEST.frame_bytes()];
        let mut decoder = None;
        let mut decoded = vec![0; stream.len()];
        for frame in pixels.chunks(cells) {
            sampler.sample(frame, &mut bytes);
            let decoder = decoder.get_or_insert_with(|| {
                layout::Decoder::new(TEST, layout::read_header(&TEST, &bytes).unwrap())
            });
            decoder.push(&bytes).unwrap();
        }
        let decoder = decoder.as_mut().unwrap();
        decoder.finish().unwrap();
        assert_eq!(decoder.read(&mut decoded), stream.len());
        assert_eq!(decoded, stream);
        Ok(())
    }

    #[test]
    fn stream_must_match_its_declared_size() {
        assert!(render_stream(&[7; 100], 101).is_err());
        assert!(render_stream(&[7; 100], 99).is_err());
        assert!(render_stream(&[7; 100], 100).is_ok());
    }
}
