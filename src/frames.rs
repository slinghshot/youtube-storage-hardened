//! Reading v3 frames: FFmpeg's Y4M output, cell sampling at any resolution, and profile
//! detection. Also renders cells for the encoder.

use crate::layout::{read_header, Header, Profile};
use std::io::{self, BufRead, Read};

/// Largest frame accepted: 4096×2160, the widest 4K format.
pub const MAX_PIXELS: usize = 4096 * 2160;

/// Draw frame bytes as cells, one pixel per cell: 8 horizontally adjacent cells per byte,
/// least significant bit first, white for 1.
pub fn render(bytes: &[u8], cells: &mut Vec<u8>) {
    cells.clear();
    for &byte in bytes {
        for bit in 0..8 {
            cells.push(if byte >> bit & 1 == 1 { 255 } else { 0 });
        }
    }
}

/// Frames from `ffmpeg -f yuv4mpegpipe -pix_fmt gray`.
pub struct Y4m<R> {
    input: R,
    pub width: usize,
    pub height: usize,
    pixels: Vec<u8>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

/// Read one line of at most `limit` bytes, without the newline. None at end of input.
fn line(input: &mut impl BufRead, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    input.take(limit).read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Ok(None);
    }
    if line.pop() != Some(b'\n') {
        return Err(invalid("malformed Y4M stream"));
    }
    Ok(Some(line))
}

impl<R: BufRead> Y4m<R> {
    pub fn new(mut input: R) -> io::Result<Self> {
        let header = line(&mut input, 1024)?.ok_or_else(|| invalid("no video frames"))?;
        let header = String::from_utf8(header).map_err(|_| invalid("malformed Y4M header"))?;
        let mut fields = header.split(' ');
        if fields.next() != Some("YUV4MPEG2") {
            return Err(invalid("malformed Y4M header"));
        }
        let (mut width, mut height, mut mono) = (0, 0, false);
        for field in fields {
            match field.split_at(field.len().min(1)) {
                ("W", value) => width = value.parse().unwrap_or(0),
                ("H", value) => height = value.parse().unwrap_or(0),
                ("C", value) => mono = value == "mono",
                _ => {}
            }
        }
        let pixels = usize::checked_mul(width, height).unwrap_or(usize::MAX);
        if !mono || width < 8 || height < 8 || pixels > MAX_PIXELS {
            return Err(invalid("unsupported video size or pixel format"));
        }
        Ok(Self {
            input,
            width,
            height,
            pixels: vec![0; width * height],
        })
    }

    /// The pixels of the frame `next_frame` returned last.
    pub fn last_frame(&self) -> &[u8] {
        &self.pixels
    }

    /// The next frame's pixels, or None at the end of the video.
    pub fn next_frame(&mut self) -> io::Result<Option<&[u8]>> {
        let Some(marker) = line(&mut self.input, 256)? else {
            return Ok(None);
        };
        if !marker.starts_with(b"FRAME") {
            return Err(invalid("malformed Y4M frame"));
        }
        self.input.read_exact(&mut self.pixels)?;
        Ok(Some(&self.pixels))
    }
}

/// Cells per threshold tile, in each direction.
const TILE: usize = 32;

/// Reads a profile's cell grid from frames of a given size, whatever the scaling.
pub struct Sampler {
    grid_w: usize,
    grid_h: usize,
    width: usize,
    /// The central half of each cell column and row, in pixels: [start, end).
    columns: Vec<(usize, usize)>,
    rows: Vec<(usize, usize)>,
    means: Vec<u8>,
}

/// The central half of cell `index` out of `cells` across `pixels`.
fn centre(index: usize, cells: usize, pixels: usize) -> (usize, usize) {
    let start = (4 * index + 1) * pixels / (4 * cells);
    let end = ((4 * index + 3) * pixels).div_ceil(4 * cells);
    (start, end.max(start + 1).min(pixels))
}

impl Sampler {
    pub fn new(profile: &Profile, width: usize, height: usize) -> Self {
        Self {
            grid_w: profile.grid_w,
            grid_h: profile.grid_h,
            width,
            columns: (0..profile.grid_w)
                .map(|i| centre(i, profile.grid_w, width))
                .collect(),
            rows: (0..profile.grid_h)
                .map(|i| centre(i, profile.grid_h, height))
                .collect(),
            means: vec![0; profile.grid_w * profile.grid_h],
        }
    }

    /// Read the frame's bytes into `bytes` (grid_w × grid_h / 8 of them).
    pub fn sample(&mut self, pixels: &[u8], bytes: &mut [u8]) {
        let mut sums = vec![0u32; self.grid_w];
        for (row, &(top, bottom)) in self.rows.iter().enumerate() {
            sums.fill(0);
            for y in top..bottom {
                let line = &pixels[y * self.width..(y + 1) * self.width];
                for (sum, &(left, right)) in sums.iter_mut().zip(&self.columns) {
                    *sum += line[left..right].iter().map(|&p| u32::from(p)).sum::<u32>();
                }
            }
            for (column, &(left, right)) in self.columns.iter().enumerate() {
                let count = ((bottom - top) * (right - left)) as u32;
                self.means[row * self.grid_w + column] = (sums[column] / count) as u8;
            }
        }
        let limits = self.thresholds();
        bytes.fill(0);
        for (cell, &mean) in self.means.iter().enumerate() {
            let (row, column) = (cell / self.grid_w, cell % self.grid_w);
            let tile = row / TILE * self.grid_w.div_ceil(TILE) + column / TILE;
            if mean > limits[tile] {
                bytes[cell / 8] |= 1 << (cell % 8);
            }
        }
    }

    /// A threshold per tile: midway between its dark and bright cells, found by clustering
    /// from the tile's own range, so a brightness drift across the frame doesn't matter.
    /// Tiles that don't hold both kinds of cell fall back to the frame's threshold, and that
    /// to 128.
    fn thresholds(&self) -> Vec<u8> {
        let frame = midpoint(&self.means).unwrap_or(128);
        let tiles_w = self.grid_w.div_ceil(TILE);
        let tiles_h = self.grid_h.div_ceil(TILE);
        let mut cells = Vec::with_capacity(TILE * TILE);
        (0..tiles_w * tiles_h)
            .map(|tile| {
                let (ty, tx) = (tile / tiles_w, tile % tiles_w);
                cells.clear();
                for row in ty * TILE..((ty + 1) * TILE).min(self.grid_h) {
                    let start = row * self.grid_w + tx * TILE;
                    let end = row * self.grid_w + ((tx + 1) * TILE).min(self.grid_w);
                    cells.extend_from_slice(&self.means[start..end]);
                }
                midpoint(&cells).unwrap_or(frame)
            })
            .collect()
    }
}

/// The threshold between dark and bright values (two-means clustering, started midway
/// between the extremes), or None unless each kind is at least a tenth of the values and
/// they are clearly apart.
fn midpoint(values: &[u8]) -> Option<u8> {
    let (low, high) = (*values.iter().min()?, *values.iter().max()?);
    if high - low < 32 {
        return None;
    }
    let mut threshold = (u16::from(low) + u16::from(high)) / 2;
    for _ in 0..3 {
        let (mut dark, mut bright, mut dark_n, mut bright_n) = (0u64, 0u64, 0u64, 0u64);
        for &value in values {
            if u16::from(value) > threshold {
                bright += u64::from(value);
                bright_n += 1;
            } else {
                dark += u64::from(value);
                dark_n += 1;
            }
        }
        let total = dark_n + bright_n;
        if dark_n * 10 < total || bright_n * 10 < total {
            return None;
        }
        threshold = ((dark / dark_n + bright / bright_n) / 2) as u16;
    }
    Some(threshold as u8)
}

/// Tries every profile's grid on frames until one has a readable header.
pub struct Detector<'a> {
    samplers: Vec<(&'a Profile, Sampler, Vec<u8>)>,
}

impl<'a> Detector<'a> {
    pub fn new(profiles: &'a [Profile], width: usize, height: usize) -> Self {
        Self {
            samplers: profiles
                .iter()
                .map(|profile| {
                    (
                        profile,
                        Sampler::new(profile, width, height),
                        vec![0; profile.frame_bytes()],
                    )
                })
                .collect(),
        }
    }

    /// The profile and header of this frame, if any profile's header reads.
    pub fn detect(&mut self, pixels: &[u8]) -> Option<(Profile, Header)> {
        self.samplers
            .iter_mut()
            .find_map(|(profile, sampler, bytes)| {
                sampler.sample(pixels, bytes);
                read_header(profile, bytes).map(|header| (**profile, header))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Encoder;
    use rand::{rngs::StdRng, Rng, SeedableRng};

    const PROFILE: Profile = Profile {
        id: 210,
        name: "test",
        width: 384,
        height: 216,
        grid_w: 96,
        grid_h: 54,
        depth: 4,
        parity: 32,
    };

    /// Draw cells as blocks of `block` pixels with the given levels.
    fn draw(bytes: &[u8], profile: &Profile, block: usize, dark: u8, bright: u8) -> Vec<u8> {
        let mut cells = Vec::new();
        render(bytes, &mut cells);
        let width = profile.grid_w * block;
        let mut pixels = vec![0; width * profile.grid_h * block];
        for (index, &cell) in cells.iter().enumerate() {
            let (row, column) = (index / profile.grid_w, index % profile.grid_w);
            for y in 0..block {
                let start = (row * block + y) * width + column * block;
                pixels[start..start + block].fill(if cell == 255 { bright } else { dark });
            }
        }
        pixels
    }

    /// Area-average `pixels` (width × height) down or up to new_w × new_h.
    fn resize(pixels: &[u8], width: usize, height: usize, new_w: usize, new_h: usize) -> Vec<u8> {
        let mut out = vec![0; new_w * new_h];
        for y in 0..new_h {
            for x in 0..new_w {
                let (x0, x1) = (x * width / new_w, ((x + 1) * width).div_ceil(new_w));
                let (y0, y1) = (y * height / new_h, ((y + 1) * height).div_ceil(new_h));
                let mut sum = 0u32;
                for yy in y0..y1 {
                    for xx in x0..x1 {
                        sum += u32::from(pixels[yy * width + xx]);
                    }
                }
                out[y * new_w + x] = (sum / ((x1 - x0) * (y1 - y0)) as u32) as u8;
            }
        }
        out
    }

    fn random_frame(rng: &mut StdRng) -> Vec<u8> {
        (0..PROFILE.frame_bytes()).map(|_| rng.gen()).collect()
    }

    #[test]
    fn reads_cells_at_their_own_size_and_after_scaling() {
        let mut rng = StdRng::seed_from_u64(1);
        let bytes = random_frame(&mut rng);
        let source = draw(&bytes, &PROFILE, 8, 0, 255);
        let (width, height) = (PROFILE.grid_w * 8, PROFILE.grid_h * 8);
        // Native, then scaled by non-integer factors: 1.5×, 2.25× smaller, and 1.33× larger.
        for (new_w, new_h) in [(width, height), (512, 288), (341, 192), (1024, 576)] {
            let mut pixels = resize(&source, width, height, new_w, new_h);
            for pixel in pixels.iter_mut() {
                *pixel = (i32::from(*pixel) + rng.gen_range(-30..=30)).clamp(0, 255) as u8;
            }
            let mut sampled = vec![0; PROFILE.frame_bytes()];
            Sampler::new(&PROFILE, new_w, new_h).sample(&pixels, &mut sampled);
            assert!(sampled == bytes, "{new_w}×{new_h}");
        }
    }

    #[test]
    fn thresholds_follow_brightness_drift_across_the_frame() {
        let mut rng = StdRng::seed_from_u64(2);
        let bytes = random_frame(&mut rng);
        let mut pixels = draw(&bytes, &PROFILE, 4, 0, 120);
        let width = PROFILE.grid_w * 4;
        // Brightness rises steadily from left to right, until the dark cells on the right
        // are brighter than the bright cells on the left: one threshold can't fit both.
        for (index, pixel) in pixels.iter_mut().enumerate() {
            *pixel += (130 * (index % width) / width) as u8;
        }
        let mut sampled = vec![0; PROFILE.frame_bytes()];
        Sampler::new(&PROFILE, width, PROFILE.grid_h * 4).sample(&pixels, &mut sampled);
        assert!(sampled == bytes);
    }

    #[test]
    fn detects_the_profile_from_any_frame() {
        let mut frames = Vec::new();
        let mut encoder = Encoder::new(PROFILE, [5, 5, 5, 5], 3);
        let mut emit = |frame: &[u8]| {
            frames.push(frame.to_vec());
            Ok(())
        };
        encoder.write(b"abc", &mut emit).unwrap();
        encoder.finish(&mut emit).unwrap();
        let other = Profile {
            id: 211,
            grid_w: 48,
            grid_h: 27,
            ..PROFILE
        };
        let profiles = [other, PROFILE];
        let pixels = resize(&draw(&frames[2], &PROFILE, 4, 16, 235), 384, 216, 640, 360);
        let (profile, header) = Detector::new(&profiles, 640, 360).detect(&pixels).unwrap();
        assert_eq!((profile, header.frame, header.size), (PROFILE, 2, 3));
        // A v2-style frame of random bits is not mistaken for any profile.
        let mut rng = StdRng::seed_from_u64(3);
        let noise = draw(&random_frame(&mut rng), &PROFILE, 4, 0, 255);
        assert!(Detector::new(&profiles, 384, 216).detect(&noise).is_none());
    }

    #[test]
    fn parses_y4m_and_rejects_other_formats() -> io::Result<()> {
        let mut stream = b"YUV4MPEG2 W16 H8 F30:1 Ip A1:1 Cmono XCOLORRANGE=FULL\n".to_vec();
        for value in [10u8, 20] {
            stream.extend_from_slice(b"FRAME\n");
            stream.extend(std::iter::repeat_n(value, 16 * 8));
        }
        let mut y4m = Y4m::new(&stream[..])?;
        assert_eq!((y4m.width, y4m.height), (16, 8));
        assert_eq!(y4m.next_frame()?.map(|p| p[0]), Some(10));
        assert_eq!(y4m.next_frame()?.map(|p| p[0]), Some(20));
        assert!(y4m.next_frame()?.is_none());
        // A truncated frame is an error, not a short frame.
        let mut y4m = Y4m::new(&stream[..stream.len() - 1])?;
        y4m.next_frame()?;
        assert!(y4m.next_frame().is_err());
        for header in [
            &b"YUV4MPEG2 W16 H8 C420jpeg\n"[..],
            b"YUV4MPEG2 W100000 H100000 Cmono\n",
            b"YUV4MPEG2 W18446744073709551615 H18446744073709551615 Cmono\n",
            b"YUV4MPEG2 W16 H8 Cmono",
            b"RIFF",
        ] {
            assert!(Y4m::new(header).is_err());
        }
        Ok(())
    }
}
