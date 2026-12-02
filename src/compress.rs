use crate::{
    constants::*,
    process::{Limits, Outcome, Watchdog, CANCELLED},
    Result,
};
use std::{
    io::{self, Write},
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

/// Decode up to one second of the soundtrack. A file that yields almost no audio would
/// make the looping encoder spin forever, so it is rejected before any work starts.
pub fn probe_soundtrack(audio: &Path) -> Result<()> {
    check_soundtrack(audio)?;
    let mut child = Command::new("ffmpeg")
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
        .arg(audio.canonicalize()?)
        .args([
            "-map", "0:a:0", "-t", "1", "-ac", "1", "-ar", "8000", "-f", "u8", "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    let limits = Limits {
        total: Some(Duration::from_secs(10)),
        stall: None,
    };
    let watchdog = Watchdog::start(child, limits, &CANCELLED);
    let mut samples = Vec::new();
    let read = io::Read::read_to_end(&mut stdout, &mut samples);
    drop(stdout);
    match watchdog.finish(Duration::from_secs(5))? {
        Outcome::Exited(status) if status.success() => {}
        Outcome::Exited(_) => {
            return Err(format!(
                "Cannot read the soundtrack {audio:?} (see the FFmpeg message above). \
                 Use a WAV, MP3, FLAC, M4A, AAC or Ogg file with an audio stream."
            )
            .into())
        }
        Outcome::Cancelled => return Err("Cancelled".into()),
        _ => return Err(format!("Reading the soundtrack {audio:?} took too long").into()),
    }
    read?;
    if samples.len() < MIN_AUDIO_BYTES {
        return Err(format!(
            "The soundtrack {audio:?} has less than 0.1 seconds of audio. Choose a longer \
             file or omit --audio."
        )
        .into());
    }
    Ok(())
}

/// Encode the payload into a new video at `output`. It is never overwritten.
pub fn encode(
    output: &Path,
    audio: Option<&Path>,
    fps: u32,
    size: u64,
    write_payload: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let total = size.checked_add(12).ok_or("Video payload too large")?;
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
        "1280x720",
        "-framerate",
        &fps.to_string(),
        "-i",
        "pipe:0",
    ]);
    if let Some(audio) = audio {
        check_soundtrack(audio)?;
        let duration = total.div_ceil(FRAME_BYTES as u64) as f64 / f64::from(fps);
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
            .arg(audio.canonicalize()?)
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
    let mut child = ffmpeg
        .args([
            "-c:v", "libx264", "-preset", "slow", "-crf", "18", "-pix_fmt", "yuv420p", "-f", "mp4",
        ])
        .arg(temp.path().canonicalize()?)
        .stdin(Stdio::piped())
        .spawn()?;
    let stdin = child.stdin.take().unwrap();
    let limits = Limits {
        total: None,
        stall: Some(STALL),
    };
    let watchdog = Watchdog::start(child, limits, &CANCELLED);
    let mut frames = FrameWriter::new(stdin, Some(&watchdog));
    let result = write_stream(&mut frames, size, fps, write_payload);
    // Closing stdin tells FFmpeg the video is complete.
    drop(frames);
    let pipe_closed = result.as_ref().is_err_and(|error| {
        error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
    });
    let outcome = if result.is_ok() {
        watchdog.finish(EXIT_GRACE)?
    } else if pipe_closed {
        // FFmpeg stopped reading; its exit status (and stderr above) explain why.
        watchdog.finish(Duration::from_secs(10))?
    } else {
        watchdog.abort()?
    };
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
    println!("Created {}", output.display());
    Ok(())
}

/// Write the 12-byte video header, then the payload, then pad the last frame.
fn write_stream<W: Write>(
    frames: &mut FrameWriter<W>,
    size: u64,
    fps: u32,
    write_payload: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    frames.write_all(&size.to_le_bytes())?;
    frames.write_all(&fps.to_le_bytes())?;
    let before = frames.written;
    write_payload(frames)?;
    let written = frames.written - before;
    if written != size {
        return Err(format!(
            "Internal error: the payload is {written} bytes, but the video header says {size}"
        )
        .into());
    }
    if frames.used != 0 {
        frames.bytes[frames.used..].fill(0);
        frames.write_frame()?;
    }
    Ok(())
}

struct FrameWriter<'a, W> {
    output: W,
    watchdog: Option<&'a Watchdog>,
    pixels: Vec<u8>,
    bytes: [u8; FRAME_BYTES],
    used: usize,
    /// Bytes accepted so far, header included.
    written: u64,
}

impl<'a, W: Write> FrameWriter<'a, W> {
    fn new(output: W, watchdog: Option<&'a Watchdog>) -> Self {
        Self {
            output,
            watchdog,
            pixels: vec![0; WIDTH * HEIGHT],
            bytes: [0; FRAME_BYTES],
            used: 0,
            written: 0,
        }
    }

    fn write_frame(&mut self) -> io::Result<()> {
        for (y, rows) in self.pixels.chunks_exact_mut(WIDTH * BLOCK).enumerate() {
            let (row, rest) = rows.split_at_mut(WIDTH);
            for (x, pixels) in row.chunks_exact_mut(BLOCK).enumerate() {
                let bit = y * (WIDTH / BLOCK) + x;
                let byte = self.bytes[bit / 8];
                pixels.fill(if byte & (1 << (bit % 8)) == 0 { 0 } else { 255 });
            }
            for other in rest.chunks_exact_mut(WIDTH) {
                other.copy_from_slice(row);
            }
        }
        self.output.write_all(&self.pixels)?;
        if let Some(watchdog) = self.watchdog {
            watchdog.progress();
        }
        Ok(())
    }
}

impl<W: Write> Write for FrameWriter<'_, W> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        let count = input.len().min(FRAME_BYTES - self.used);
        self.bytes[self.used..self.used + count].copy_from_slice(&input[..count]);
        self.used += count;
        self.written += count as u64;
        if self.used == FRAME_BYTES {
            self.write_frame()?;
            self.used = 0;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(size: u64, actual: usize) -> Result<Vec<u8>> {
        let mut frames = FrameWriter::new(Vec::new(), None);
        write_stream(&mut frames, size, 30, |output| {
            output.write_all(&vec![0xa5; actual])?;
            Ok(())
        })?;
        Ok(frames.output)
    }

    #[test]
    fn soundtrack_may_be_a_link_to_a_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("tone.wav");
        std::fs::write(&file, b"RIFF")?;
        let link = temp.path().join("link.wav");
        std::os::unix::fs::symlink(&file, &link)?;
        check_soundtrack(&link)?;
        let folder = temp.path().join("folder.wav");
        std::os::unix::fs::symlink(temp.path(), &folder)?;
        assert!(check_soundtrack(&folder).is_err());
        let dangling = temp.path().join("dangling.wav");
        std::os::unix::fs::symlink(temp.path().join("missing"), &dangling)?;
        assert!(check_soundtrack(&dangling)
            .unwrap_err()
            .to_string()
            .contains("Cannot open"));
        Ok(())
    }

    #[test]
    fn payload_must_match_the_header_size() -> Result<()> {
        // 12 header bytes + 7,200 payload bytes need two frames.
        let video = stream(FRAME_BYTES as u64, FRAME_BYTES)?;
        assert_eq!(video.len(), 2 * WIDTH * HEIGHT);
        for actual in [FRAME_BYTES - 1, FRAME_BYTES + 1] {
            let error = stream(FRAME_BYTES as u64, actual).unwrap_err().to_string();
            assert!(error.contains("header says"), "{error}");
        }
        Ok(())
    }
}
