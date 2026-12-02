//! The v3 video layout: how a byte stream becomes error-corrected frames, and back.
//!
//! Each frame is a grid of black or white cells; 8 horizontally adjacent cells form a byte
//! (least significant bit first), so a frame holds `frame_bytes()` bytes. Every frame starts
//! with a header codeword: magic, layout version, profile, a random stream id, the frame
//! index and the stream size, protected by an equal number of Reed–Solomon parity bytes and
//! spread evenly over the frame. Any intact frame therefore identifies the whole video.
//!
//! The remaining bytes carry the stream, cut into RS(255, 255 − parity) codewords that are
//! interleaved column-wise over a group of `depth` frames: position p = j·N + c holds byte j
//! of codeword c, and lives in frame p / F at payload slot p % F (F payload bytes per frame,
//! N codewords per group). Every codeword is spread across all frames of its group, so a
//! lost, unreadable or foreign frame only costs each codeword a few known erasures, and a
//! damaged patch of a frame hits many codewords lightly instead of one heavily.
//!
//! Every group is complete: the last one is padded with random bytes, as are the few slots
//! per group that don't fill a whole codeword, so frames always look like noise.

use crate::rs::Code;
use std::collections::VecDeque;

const MAGIC: &[u8; 4] = b"YTS3";
const LAYOUT_VERSION: u8 = 1;
/// magic, version, profile, stream id, frame index, stream size.
const HEADER_DATA: usize = 4 + 1 + 1 + 4 + 4 + 8;
/// Header parity: 100%, so up to 11 damaged header bytes are repaired.
const HEADER_PARITY: usize = HEADER_DATA;
const HEADER_LEN: usize = HEADER_DATA + HEADER_PARITY;

/// A frame format: the grid and the error-correction settings. The id is stored in every
/// frame header, so a profile's numbers must never change once videos use it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Profile {
    pub id: u8,
    pub name: &'static str,
    /// Size of the encoded video.
    pub width: u32,
    pub height: u32,
    /// Cells per row and per column. grid_w must be a multiple of 8.
    pub grid_w: usize,
    pub grid_h: usize,
    /// Frames per interleaving group.
    pub depth: usize,
    /// RS parity bytes per 255-byte codeword.
    pub parity: usize,
}

impl Profile {
    pub fn frame_bytes(&self) -> usize {
        self.grid_w * self.grid_h / 8
    }

    /// Payload bytes per frame (F).
    fn slots(&self) -> usize {
        self.frame_bytes() - HEADER_LEN
    }

    /// Codewords per group (N).
    fn codewords(&self) -> usize {
        self.depth * self.slots() / 255
    }

    /// Stream bytes per group.
    pub fn group_data(&self) -> usize {
        self.codewords() * (255 - self.parity)
    }

    /// Frames needed for a stream of `size` bytes: whole groups, at least one.
    pub fn frames_for(&self, size: u64) -> u64 {
        size.div_ceil(self.group_data() as u64).max(1) * self.depth as u64
    }

    /// Header positions spread evenly over the frame, then payload slots in order.
    fn positions(&self) -> (Vec<usize>, Vec<usize>) {
        let bytes = self.frame_bytes();
        let header: Vec<usize> = (0..HEADER_LEN).map(|k| k * bytes / HEADER_LEN).collect();
        let mut is_header = vec![false; bytes];
        for &position in &header {
            is_header[position] = true;
        }
        let payload = (0..bytes).filter(|&i| !is_header[i]).collect();
        (header, payload)
    }
}

/// Frames per interleaving group, and RS parity bytes per codeword, for every profile. A
/// codeword repairs 16 damaged bytes, or up to 4 lost frames per 32-frame group.
const DEPTH: usize = 32;
const PARITY: usize = 32;

const fn profile(id: u8, name: &'static str, height: u32, cell: usize) -> Profile {
    let width = height * 16 / 9;
    Profile {
        id,
        name,
        width,
        height,
        grid_w: width as usize / cell,
        grid_h: height as usize / cell,
        depth: DEPTH,
        parity: PARITY,
    }
}

/// Every profile a video may use. See docs/format-v3.md for the measurements behind them.
/// Cells are 8 or 16 pixels so they line up with codecs' transform blocks; "dense" halves
/// the cell size for 4× the data, with much less margin against re-encoding.
pub const PROFILES: [Profile; 6] = [
    profile(1, "2160p", 2160, 16),
    profile(2, "2160p dense", 2160, 8),
    profile(3, "1080p", 1080, 8),
    profile(4, "1080p dense", 1080, 4),
    profile(5, "720p", 720, 8),
    profile(6, "720p dense", 720, 4),
];

/// The profile for an output height (2160, 1080 or 720) and density.
pub fn choose(height: u32, dense: bool) -> Option<Profile> {
    PROFILES
        .iter()
        .find(|p| p.height == height && p.name.ends_with("dense") == dense)
        .copied()
}

/// What every frame header says. All but `frame` are the same for every frame of a video.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Header {
    pub profile: u8,
    pub stream: [u8; 4],
    pub frame: u32,
    pub size: u64,
}

impl Header {
    fn to_bytes(self) -> [u8; HEADER_DATA] {
        let mut bytes = [0; HEADER_DATA];
        bytes[..4].copy_from_slice(MAGIC);
        bytes[4] = LAYOUT_VERSION;
        bytes[5] = self.profile;
        bytes[6..10].copy_from_slice(&self.stream);
        bytes[10..14].copy_from_slice(&self.frame.to_le_bytes());
        bytes[14..22].copy_from_slice(&self.size.to_le_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if &bytes[..4] != MAGIC || bytes[4] != LAYOUT_VERSION {
            return None;
        }
        Some(Self {
            profile: bytes[5],
            stream: bytes[6..10].try_into().ok()?,
            frame: u32::from_le_bytes(bytes[10..14].try_into().ok()?),
            size: u64::from_le_bytes(bytes[14..22].try_into().ok()?),
        })
    }

    /// The same video as `other`, apart from the frame index.
    fn same_video(&self, other: &Header) -> bool {
        (self.profile, self.stream, self.size) == (other.profile, other.stream, other.size)
    }
}

/// Read the header of a frame sampled with `profile`'s grid, repairing it if needed.
pub fn read_header(profile: &Profile, frame: &[u8]) -> Option<Header> {
    if frame.len() != profile.frame_bytes() {
        return None;
    }
    let (positions, _) = profile.positions();
    let mut codeword: Vec<u8> = positions.iter().map(|&i| frame[i]).collect();
    Code::new(HEADER_PARITY).decode(&mut codeword, &[]).ok()?;
    let header = Header::from_bytes(&codeword[..HEADER_DATA])?;
    (header.profile == profile.id).then_some(header)
}

/// A small, stable generator for padding, so the layout is reproducible in tests.
struct Padding(u64);

impl Padding {
    fn byte(&mut self) -> u8 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56) as u8
    }
}

/// Turns a stream of exactly `size` bytes into frames, handing each to `emit`.
pub struct Encoder {
    profile: Profile,
    header: Header,
    code: Code,
    header_code: Code,
    header_positions: Vec<usize>,
    payload_positions: Vec<usize>,
    group: Vec<u8>,
    written: u64,
    padding: Padding,
}

impl Encoder {
    pub fn new(profile: Profile, stream: [u8; 4], size: u64) -> Self {
        let (header_positions, payload_positions) = profile.positions();
        Self {
            profile,
            header: Header {
                profile: profile.id,
                stream,
                frame: 0,
                size,
            },
            code: Code::new(profile.parity),
            header_code: Code::new(HEADER_PARITY),
            header_positions,
            payload_positions,
            group: Vec::with_capacity(profile.group_data()),
            written: 0,
            padding: Padding(u64::from(u32::from_le_bytes(stream)) | 1 << 40),
        }
    }

    /// Add stream bytes. More than `size` in total is an error.
    pub fn write(
        &mut self,
        mut data: &[u8],
        emit: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if self.written + data.len() as u64 > self.header.size {
            return Err(std::io::Error::other(
                "more stream data than the header size",
            ));
        }
        self.written += data.len() as u64;
        while !data.is_empty() {
            let take = data.len().min(self.profile.group_data() - self.group.len());
            self.group.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.group.len() == self.profile.group_data() {
                self.emit_group(emit)?;
            }
        }
        Ok(())
    }

    /// Pad and emit the last group. The stream must be complete.
    pub fn finish(
        mut self,
        emit: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
    ) -> std::io::Result<u64> {
        if self.written != self.header.size {
            return Err(std::io::Error::other("stream shorter than the header size"));
        }
        if !self.group.is_empty() || self.header.frame == 0 {
            while self.group.len() < self.profile.group_data() {
                let byte = self.padding.byte();
                self.group.push(byte);
            }
            self.emit_group(emit)?;
        }
        Ok(u64::from(self.header.frame))
    }

    fn emit_group(
        &mut self,
        emit: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let profile = self.profile;
        let (count, data_len) = (profile.codewords(), 255 - profile.parity);
        let slots = profile.slots();
        let mut frames = vec![vec![0u8; profile.frame_bytes()]; profile.depth];
        let mut codeword = vec![0u8; 255];
        for c in 0..count {
            codeword[..data_len].copy_from_slice(&self.group[c * data_len..(c + 1) * data_len]);
            let (data, parity) = codeword.split_at_mut(data_len);
            self.code.encode(data, parity);
            for (j, &byte) in codeword.iter().enumerate() {
                let position = j * count + c;
                frames[position / slots][self.payload_positions[position % slots]] = byte;
            }
        }
        for position in count * 255..profile.depth * slots {
            frames[position / slots][self.payload_positions[position % slots]] =
                self.padding.byte();
        }
        for frame in &mut frames {
            let mut header = [0u8; HEADER_LEN];
            let (data, parity) = header.split_at_mut(HEADER_DATA);
            data.copy_from_slice(&self.header.to_bytes());
            self.header_code.encode(data, parity);
            for (&position, &byte) in self.header_positions.iter().zip(&header) {
                frame[position] = byte;
            }
            emit(frame)?;
            self.header.frame += 1;
        }
        self.group.clear();
        Ok(())
    }
}

/// Totals for the summary printed after a restore.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    /// Bytes the error correction changed.
    pub corrected: u64,
    /// Frames that were missing, unreadable or from another video, and were rebuilt.
    pub rebuilt_frames: u64,
    /// Frames ignored because the same index had already been read.
    pub duplicates: u64,
    /// The largest share of a codeword's correction capacity used, in percent.
    pub worst_percent: u32,
}

/// Rebuilds the stream from frames sampled with one profile's grid.
pub struct Decoder {
    profile: Profile,
    first: Header,
    code: Code,
    payload_positions: Vec<usize>,
    groups: u64,
    /// The group being collected, and its frames by position.
    group: u64,
    frames: Vec<Option<Vec<u8>>>,
    output: VecDeque<u8>,
    /// Stream bytes not yet handed out.
    remaining: u64,
    pub stats: Stats,
}

/// Why the frames could not be turned back into the stream.
#[derive(Debug, PartialEq)]
pub enum Damage {
    /// A whole group of frames was missing.
    MissingGroup {
        group: u64,
        first_frame: u64,
        last_frame: u64,
    },
    /// A group had more damage than its error correction can repair.
    Group {
        group: u64,
        first_frame: u64,
        last_frame: u64,
        missing: usize,
    },
}

impl std::fmt::Display for Damage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Damage::MissingGroup {
                first_frame,
                last_frame,
                ..
            } => write!(
                f,
                "frames {first_frame}–{last_frame} are missing or unreadable"
            ),
            Damage::Group {
                first_frame,
                last_frame,
                missing,
                ..
            } => write!(
                f,
                "frames {first_frame}–{last_frame} are too damaged to repair \
                 ({missing} of them missing or unreadable)"
            ),
        }
    }
}

impl Decoder {
    /// Start from the first header that was read.
    pub fn new(profile: Profile, first: Header) -> Self {
        Self {
            profile,
            first,
            code: Code::new(profile.parity),
            payload_positions: profile.positions().1,
            groups: profile.frames_for(first.size) / profile.depth as u64,
            group: 0,
            frames: vec![None; profile.depth],
            output: VecDeque::new(),
            remaining: first.size,
            stats: Stats::default(),
        }
    }

    /// The stream is complete once every group has been decoded.
    pub fn done(&self) -> bool {
        self.group >= self.groups
    }

    /// Add the next frame as sampled. Frames that aren't part of this video, or whose
    /// header can't be read, count as missing.
    pub fn push(&mut self, frame: &[u8]) -> Result<(), Damage> {
        let Some(header) = read_header(&self.profile, frame) else {
            return Ok(());
        };
        if !header.same_video(&self.first) {
            return Ok(());
        }
        let index = u64::from(header.frame);
        let group = index / self.profile.depth as u64;
        if group >= self.groups || group < self.group {
            self.stats.duplicates += u64::from(group < self.group);
            return Ok(());
        }
        while group > self.group {
            self.finish_group()?;
        }
        let slot = &mut self.frames[(index % self.profile.depth as u64) as usize];
        if slot.is_some() {
            self.stats.duplicates += 1;
        } else {
            *slot = Some(frame.to_vec());
        }
        if self.frames.iter().all(Option::is_some) {
            self.finish_group()?;
        }
        Ok(())
    }

    /// The video ended: decode what is left.
    pub fn finish(&mut self) -> Result<(), Damage> {
        while !self.done() {
            self.finish_group()?;
        }
        Ok(())
    }

    /// Take decoded stream bytes into `buffer`; returns how many.
    pub fn read(&mut self, buffer: &mut [u8]) -> usize {
        let count = buffer.len().min(self.output.len());
        for (slot, byte) in buffer.iter_mut().zip(self.output.drain(..count)) {
            *slot = byte;
        }
        count
    }

    pub fn buffered(&self) -> usize {
        self.output.len()
    }

    fn finish_group(&mut self) -> Result<(), Damage> {
        let profile = self.profile;
        let depth = profile.depth as u64;
        let (first_frame, last_frame) = (self.group * depth, self.group * depth + depth - 1);
        let missing = self.frames.iter().filter(|frame| frame.is_none()).count();
        if missing == profile.depth {
            return Err(Damage::MissingGroup {
                group: self.group,
                first_frame,
                last_frame,
            });
        }
        let (count, slots) = (profile.codewords(), profile.slots());
        let data_len = 255 - profile.parity;
        let mut data = Vec::with_capacity(profile.group_data());
        let mut codeword = vec![0u8; 255];
        let mut erasures = Vec::new();
        for c in 0..count {
            erasures.clear();
            for (j, byte) in codeword.iter_mut().enumerate() {
                let position = j * count + c;
                match &self.frames[position / slots] {
                    Some(frame) => *byte = frame[self.payload_positions[position % slots]],
                    None => {
                        *byte = 0;
                        erasures.push(j);
                    }
                }
            }
            let before = codeword.clone();
            let changed =
                self.code
                    .decode(&mut codeword, &erasures)
                    .map_err(|_| Damage::Group {
                        group: self.group,
                        first_frame,
                        last_frame,
                        missing,
                    })?;
            let errors = (0..255)
                .filter(|&j| codeword[j] != before[j] && !erasures.contains(&j))
                .count();
            let used = (2 * errors + erasures.len()) * 100 / profile.parity;
            self.stats.worst_percent = self.stats.worst_percent.max(used as u32);
            self.stats.corrected += changed as u64;
            data.extend_from_slice(&codeword[..data_len]);
        }
        self.stats.rebuilt_frames += missing as u64;
        let keep = (data.len() as u64).min(self.remaining) as usize;
        self.output.extend(&data[..keep]);
        self.remaining -= keep as u64;
        self.frames.iter_mut().for_each(|frame| *frame = None);
        self.group += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, seq::SliceRandom, Rng, SeedableRng};

    /// A small profile so tests run fast: 288-byte frames in groups of 8. A lost frame costs
    /// each codeword about 32 erasures, so one lost frame per group plus some errors repairs.
    const TEST: Profile = Profile {
        id: 200,
        name: "test",
        width: 64,
        height: 36,
        grid_w: 64,
        grid_h: 36,
        depth: 8,
        parity: 64,
    };

    fn encode(profile: Profile, stream: &[u8]) -> Vec<Vec<u8>> {
        encode_as(profile, [9, 8, 7, 6], stream)
    }

    fn encode_as(profile: Profile, id: [u8; 4], stream: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        let mut emit = |frame: &[u8]| {
            frames.push(frame.to_vec());
            Ok(())
        };
        let mut encoder = Encoder::new(profile, id, stream.len() as u64);
        for chunk in stream.chunks(100) {
            encoder.write(chunk, &mut emit).unwrap();
        }
        let count = encoder.finish(&mut emit).unwrap();
        assert_eq!(count, frames.len() as u64);
        assert_eq!(count, profile.frames_for(stream.len() as u64));
        frames
    }

    fn decode(profile: Profile, frames: &[Vec<u8>]) -> Result<(Vec<u8>, Stats), Damage> {
        let first = frames
            .iter()
            .find_map(|frame| read_header(&profile, frame))
            .expect("no readable header");
        let mut decoder = Decoder::new(profile, first);
        let mut stream = Vec::new();
        let mut buffer = [0u8; 50];
        for frame in frames {
            decoder.push(frame)?;
            while decoder.buffered() > 0 {
                let count = decoder.read(&mut buffer);
                stream.extend_from_slice(&buffer[..count]);
            }
        }
        decoder.finish()?;
        while decoder.buffered() > 0 {
            let count = decoder.read(&mut buffer);
            stream.extend_from_slice(&buffer[..count]);
        }
        assert!(decoder.done());
        Ok((stream, decoder.stats))
    }

    fn random_stream(rng: &mut StdRng, length: usize) -> Vec<u8> {
        (0..length).map(|_| rng.gen()).collect()
    }

    #[test]
    fn round_trips_streams_of_every_size() {
        let mut rng = StdRng::seed_from_u64(1);
        let group = TEST.group_data();
        for length in [0, 1, group - 1, group, group + 1, 5 * group + 17] {
            let stream = random_stream(&mut rng, length);
            let frames = encode(TEST, &stream);
            let (decoded, stats) = decode(TEST, &frames).unwrap();
            assert_eq!(decoded, stream, "length {length}");
            assert_eq!(stats, Stats::default());
        }
    }

    #[test]
    fn layout_is_stable() {
        // Changing this hash means videos written with this layout version no longer decode.
        let stream: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        let frames = encode(TEST, &stream);
        let hash = frames
            .iter()
            .flatten()
            .fold(0xcbf2_9ce4_8422_2325u64, |hash, &byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
            });
        assert_eq!((frames.len(), hash), (8, LAYOUT_HASH));
    }
    const LAYOUT_HASH: u64 = 4_893_478_723_253_559_099;

    #[test]
    fn repairs_scattered_damage() {
        let mut rng = StdRng::seed_from_u64(2);
        let stream = random_stream(&mut rng, 3 * TEST.group_data());
        let mut frames = encode(TEST, &stream);
        // About 3% of bytes damaged: well within 32 errors per codeword.
        let mut damaged = 0;
        for frame in &mut frames {
            for byte in frame.iter_mut() {
                if rng.gen_ratio(3, 100) {
                    *byte ^= rng.gen_range(1..=255u8);
                    damaged += 1;
                }
            }
        }
        let (decoded, stats) = decode(TEST, &frames).unwrap();
        assert_eq!(decoded, stream);
        assert!(stats.corrected > 0 && stats.corrected <= damaged);
        assert!(stats.worst_percent > 0 && stats.worst_percent <= 100);
    }

    #[test]
    fn rebuilds_lost_duplicated_and_foreign_frames() {
        let mut rng = StdRng::seed_from_u64(3);
        let stream = random_stream(&mut rng, 2 * TEST.group_data() + 5);
        let frames = encode(TEST, &stream);
        assert_eq!(frames.len(), 24);
        // Frame 4 of a video with another stream id.
        let foreign = encode_as(TEST, [1, 1, 1, 1], &stream)[4].clone();
        let mut received = Vec::new();
        for (index, frame) in frames.iter().enumerate() {
            match index {
                1 | 14 => {} // lost
                9 => {
                    received.push(frame.clone());
                    received.push(frame.clone()); // duplicated
                }
                20 => received.push(random_stream(&mut rng, frame.len())), // unreadable
                4 => {
                    received.push(foreign.clone()); // ignored
                    received.push(frame.clone());
                }
                _ => received.push(frame.clone()),
            }
        }
        let (decoded, stats) = decode(TEST, &received).unwrap();
        assert_eq!(decoded, stream);
        assert_eq!((stats.rebuilt_frames, stats.duplicates), (3, 1));
    }

    #[test]
    fn repairs_a_damaged_header() {
        let mut rng = StdRng::seed_from_u64(4);
        let stream = random_stream(&mut rng, 100);
        let mut frames = encode(TEST, &stream);
        let (positions, _) = TEST.positions();
        for &position in positions.choose_multiple(&mut rng, HEADER_PARITY / 2) {
            frames[0][position] ^= 0x5a;
        }
        assert_eq!(read_header(&TEST, &frames[0]).unwrap().frame, 0);
        assert_eq!(decode(TEST, &frames).unwrap().0, stream);
    }

    #[test]
    fn reports_where_damage_is_beyond_repair() {
        let mut rng = StdRng::seed_from_u64(5);
        let stream = random_stream(&mut rng, 3 * TEST.group_data());
        let frames = encode(TEST, &stream);
        // Three of eight frames lost: about 96 erasures per codeword, more than 64 parity.
        let damaged: Vec<_> = frames
            .iter()
            .enumerate()
            .filter(|(i, _)| !(9..=11).contains(i))
            .map(|(_, f)| f.clone())
            .collect();
        assert_eq!(
            decode(TEST, &damaged).unwrap_err(),
            Damage::Group {
                group: 1,
                first_frame: 8,
                last_frame: 15,
                missing: 3
            }
        );
        // A truncated video: the last group never arrives.
        assert_eq!(
            decode(TEST, &frames[..16]).unwrap_err(),
            Damage::MissingGroup {
                group: 2,
                first_frame: 16,
                last_frame: 23
            }
        );
        assert_eq!(
            Damage::MissingGroup {
                group: 2,
                first_frame: 16,
                last_frame: 23
            }
            .to_string(),
            "frames 16–23 are missing or unreadable"
        );
    }

    #[test]
    fn profiles_are_valid_and_distinct() {
        for (index, p) in PROFILES.iter().enumerate() {
            assert_eq!(p.id as usize, index + 1);
            assert_eq!(
                (p.grid_w % 8, p.width as usize % p.grid_w),
                (0, 0),
                "{}",
                p.name
            );
            assert!(p.codewords() > 0 && p.group_data() > 0);
        }
        let grids: Vec<_> = PROFILES.iter().map(|p| (p.grid_w, p.grid_h)).collect();
        assert_eq!(
            grids,
            [
                (240, 135),
                (480, 270),
                (240, 135),
                (480, 270),
                (160, 90),
                (320, 180)
            ]
        );
        assert_eq!(choose(2160, false).unwrap().name, "2160p");
        assert_eq!(choose(720, true).unwrap().name, "720p dense");
        assert!(choose(1440, false).is_none());
    }

    #[test]
    fn headers_only_match_their_own_profile() {
        let frames = encode(TEST, b"abc");
        let other = Profile { id: 201, ..TEST };
        assert!(read_header(&TEST, &frames[0]).is_some());
        assert!(read_header(&other, &frames[0]).is_none());
        let mut rng = StdRng::seed_from_u64(6);
        for _ in 0..1000 {
            let noise = random_stream(&mut rng, TEST.frame_bytes());
            assert!(read_header(&TEST, &noise).is_none());
        }
    }
}
