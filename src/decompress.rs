use crate::{
    constants::*,
    process::{Limits, Outcome, Watchdog, CANCELLED},
    Result,
};
use std::{
    io::{self, Read},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

pub fn decode<T>(
    file: &Path,
    timeout_secs: u32,
    consume: impl FnOnce(u64, &mut dyn Read) -> Result<T>,
) -> Result<T> {
    let metadata = file.symlink_metadata()?;
    if !metadata.is_file() {
        return Err("Expected a local regular video file".into());
    }
    let mut child = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "mov,matroska,webm",
            "-threads",
            "1",
            "-max_pixels",
            "8294400",
            "-i",
        ])
        .arg(file.canonicalize()?)
        .args([
            "-map",
            "0:v:0",
            "-vf",
            "scale=1280:720",
            "-vsync",
            "0",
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
    let limits = Limits {
        total: Some(Duration::from_secs(u64::from(timeout_secs))),
        stall: None,
    };
    let watchdog = Watchdog::start(child, limits, &CANCELLED);
    let mut frames = Frames::new(&mut stdout);
    let mut header = None;
    let result = (|| {
        let mut bytes = [0; 12];
        frames.read_exact(&mut bytes)?;
        let size = u64::from_le_bytes(bytes[..8].try_into()?);
        let fps = u32::from_le_bytes(bytes[8..].try_into()?);
        header = Some((size, fps));
        if size < 8 || size.checked_add(12).is_none() {
            return Err(format!(
                "Not a backup video, or its header is damaged (payload length {size})"
            )
            .into());
        }
        let mut payload = (&mut frames).take(size);
        let archive = consume(size, &mut payload)?;
        if payload.limit() != 0 {
            return Err("Truncated video payload".into());
        }
        Ok(archive)
    })();
    let (frames_read, ended) = (frames.count, frames.ended);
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
    Err(match outcome {
        Outcome::TimedOut => format!("Decoding exceeded {timeout_secs} seconds").into(),
        Outcome::Cancelled => "Cancelled".into(),
        Outcome::Exited(status) if ended && !status.success() => format!(
            "FFmpeg could not decode the video after {frames_read} frames ({status}). \
             The file may be damaged or incomplete."
        )
        .into(),
        _ if ended => ended_early(frames_read, header),
        _ => error,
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

struct Frames<R> {
    input: R,
    pixels: Vec<u8>,
    bytes: [u8; FRAME_BYTES],
    offset: usize,
    /// Complete frames decoded so far.
    count: u64,
    /// The decoder output ended before a requested frame.
    ended: bool,
}

impl<R: Read> Frames<R> {
    fn new(input: R) -> Self {
        Self {
            input,
            pixels: vec![0; WIDTH * HEIGHT],
            bytes: [0; FRAME_BYTES],
            offset: FRAME_BYTES,
            count: 0,
            ended: false,
        }
    }
}

impl<R: Read> Read for Frames<R> {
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
