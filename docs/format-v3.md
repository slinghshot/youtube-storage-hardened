# Backup format v3

Version 3 adds error correction, so a backup can survive the damage a video platform's re-encoding does, and stores its key-derivation settings. Readers still accept every older format (`YTSTORE2`, `YTSTORE1`, version 0.2 ZIPs). `tests/fixtures` holds samples of each, made by the old code.

A backup has four layers.

## 1. Archive

A ZIP64 archive of the file or folder, as in version 0.3. Entries record a modification time (extended timestamp) and whether the owner may execute them.

## 2. Encryption: `YTSTORE3`

| Bytes | Field |
|---|---|
| 8 | `YTSTORE3` |
| 4 | Argon2id memory in KiB (u32, little-endian) |
| 4 | Argon2id passes (u32) |
| 4 | Argon2id lanes (u32) |
| 16 | random salt |
| … | records |

- **Key derivation.** Argon2id version 0x13 derives a 32-byte AES-256 key from the passphrase and salt. New backups use 512 MiB, 3 passes and 1 lane, which takes about a second here.
- **Limits on read.** Readers accept at most 1 GiB, 64 passes and 4 lanes, with memory × passes ≤ 4 GiB. They check the settings, and that enough memory is free, before asking for the passphrase.
- **Records.** The ZIP is cut into 1 MiB chunks, sealed with AES-256-GCM. Each chunk is followed by its 16-byte tag. The nonce is 4 zero bytes followed by the chunk index (u64, little-endian).
- **Authenticated data.** Every record authenticates the 36-byte header plus the total stream size (u64). A changed setting, salt, size, order or chunk therefore fails authentication.

## 3. Video layer

A frame is a grid of `grid_w × grid_h` black or white cells. Each byte is 8 horizontally adjacent cells, least significant bit first, with white for 1. A frame holds `B = grid_w × grid_h / 8` bytes.

**Frame header.** Every frame carries the same 22 data bytes:

| Bytes | Field |
|---|---|
| 4 | `YTS3` |
| 1 | layout version, 1 |
| 1 | profile id |
| 4 | stream id, random per backup |
| 4 | frame index (u32) |
| 8 | stream size in bytes (u64) |

- **Protection.** The 22 bytes get 22 Reed–Solomon parity bytes, forming a 44-byte codeword. Byte k of that codeword sits at frame position ⌊k·B/44⌋, so a header survives 11 damaged bytes.
- **Detection.** Readers try each profile's grid on the first 90 frames, and treat the first readable header as the video's identity. Frames whose header names another stream, size or profile are ignored as foreign.

**Payload.** The other `F = B − 44` bytes of each frame carry the stream. Frames form groups of `D = 32`.
- **Codewords.** A group holds `N = ⌊D·F / 255⌋` RS(255, 223) codewords. Each carries 223 stream bytes in order, followed by 32 parity bytes.
- **Interleaving.** Byte j of codeword c sits at group position `p = j·N + c`, which is frame `p div F`, payload slot `p mod F`. Every codeword is therefore spread over all 32 frames of its group:
  - A lost, unreadable, foreign or duplicated frame costs each codeword about 8 bytes, as known erasures.
  - A damaged patch of a frame touches many codewords lightly instead of one heavily.
  - A codeword can be repaired when 2 × errors + erasures ≤ 32: 16 damaged bytes, or 4 lost frames per group.
- **Padding.** Slots beyond `N·255`, and everything after the end of the stream, hold pseudo-random padding, so every frame looks like noise. That keeps the decoder's thresholds working.
- **Length.** A video has `⌈size / (N·223)⌉ · 32` frames, and at least 32.

**Reed–Solomon conventions.** These match QR codes: GF(2^8) with polynomial 0x11D, generator α = 2, and first consecutive root α^0. Codes are systematic, with parity last. Codewords shorter than 255 bytes are shortened codes.

**Reading.** The decoder takes each cell as the mean of its central half, at whatever resolution was downloaded, then thresholds it per 32×32-cell tile. It decodes group by group. A restore reports the bytes repaired, the frames rebuilt, and the largest share of a codeword's capacity used.

## 4. Video

Rust writes one pixel per cell. FFmpeg enlarges the frame with nearest-neighbour scaling to the profile's size, then encodes it with x264 (preset medium, CRF 18, yuv420p) into MP4, at 24, 25 or 30 fps.

| Id | Profile | Video | Cell | Grid | Stream per frame | Per hour at 30 fps |
|---|---|---|---|---|---|---|
| 1 | 2160p (default) | 3840×2160 | 16 px | 240×135 | 3,498 B | 378 MB |
| 2 | 2160p dense | 3840×2160 | 8 px | 480×270 | 14,126 B | 1.5 GB |
| 3 | 1080p | 1920×1080 | 8 px | 240×135 | 3,498 B | 378 MB |
| 4 | 1080p dense | 1920×1080 | 4 px | 480×270 | 14,126 B | 1.5 GB |
| 5 | 720p | 1280×720 | 8 px | 160×90 | 1,533 B | 166 MB |
| 6 | 720p dense | 1280×720 | 4 px | 320×180 | 6,258 B | 676 MB |

A profile's numbers must never change once videos use its id.

## Why these numbers

`scripts/measure_profiles.py` measures candidate grids without the tool:
1. It writes random cells and encodes them the way the tool does.
2. It re-encodes them as a platform might.
3. It compares every cell with the original.
4. It replays the error maps through candidate interleavers.

`scripts/reencode_matrix.sh` then runs the real tool end to end.

**Encoders have a floor.** Random cells have so much detail that VP9 and AV1 can't go below a certain bitrate, even at their worst quality setting. For 720p with 4-pixel cells, VP9 at `-crf 63` still needs about 4.5 Mbit/s. Re-encodes that target less come out at the floor and lose almost nothing.

x264 does honour bitrate caps, because it quantizes harder than VP9 or AV1 allow. It is also less efficient than they are. Capped H.264 is therefore a pessimistic stand-in for a platform that holds to a bitrate budget.

How much bitrate each candidate needs, and whether it survived capped H.264 (128 frames, 30 fps). "Failed" means 10–30% of cells came back wrong. "Repaired" means a handful of bytes per codeword were wrong, well within what error correction fixes.

| Candidate | Upload (x264 CRF 18) | Capped H.264 at its own size | Capped H.264 at a lower size |
|---|---|---|---|
| 2160p, 16 px (default) | 3.2 Mbit/s | 6 Mbit/s: repaired (at most 7 bytes per codeword) | 1080p at 3 Mbit/s: no errors |
| 2160p, 12 px | 13 Mbit/s | 12 Mbit/s: no errors; 8 Mbit/s: failed | 1080p at 4.5 Mbit/s: failed |
| 2160p, 8 px (dense) | 10.9 Mbit/s | 12 Mbit/s: repaired; 8 Mbit/s: failed | 1080p at 4.5 Mbit/s: failed |
| 2160p, 6 px | 81 Mbit/s | (VP9 and AV1 only, at their floors: repaired) | 1080p VP9: repaired (9 bytes per codeword) |
| 1080p, 6 px | 20 Mbit/s | 4.5 Mbit/s: failed | |
| 1080p, 4 px (dense) | 13 Mbit/s | 4.5 Mbit/s: failed | |
| 720p, 8 px | 1.2 Mbit/s | 2.5 and 1.5 Mbit/s: repaired | |
| 720p, 4 px (dense) | 5.8 Mbit/s | 2.5 Mbit/s: failed | |

Every candidate restored, or was repairable, from VP9 and AV1 copies at their floors.

The results drove these choices:
- **Cell sizes are 8 or 16 pixels.** Cells that don't line up with codecs' 8×8 transform blocks (6 and 12 pixels) cost much more bitrate for the same data.
- **4K with 16-pixel cells is the default.** It needs about 3 Mbit/s, roughly a quarter of what platforms typically give 4K, and it still decodes from a 1080p copy. Dense cells carry 4 times as much but need about 11 Mbit/s, so they are opt-in.
- **Error correction: 32 parity bytes per codeword, 32-frame groups.** In every survivable case the worst codeword had at most 9 damaged bytes, well under 16. Damage beyond capacity was always catastrophic (10–30% of cells), where more parity wouldn't help. Groups of 32 frames turn a lost frame into 8 erasures per codeword.

Local encoders are not YouTube. Its encoders, bitrate ladders and processing may differ, so test a real upload before relying on a setting.

## Acceptance

`scripts/reencode_matrix.sh` makes a 1 MB backup with every profile, re-encodes it, and restores each copy with the real tool. "Margin used" is the restore's own report: the largest share of a codeword's correction capacity the damage took.

| Profile | Upload | VP9 / AV1 copies | Capped H.264 copies |
|---|---|---|---|
| 2160p (default) | 3.1 Mbit/s, 288 frames encoded in 11 s | 2160p VP9 and AV1, 1440p and 1080p VP9: restored, margin used at most 6% | 2160p at 8 Mbit/s: restored (347 bytes repaired, 18% used); 1080p at 3 Mbit/s: restored (6%) |
| 2160p dense | 11 Mbit/s | all restored, no damage | 2160p at 8 Mbit/s and 1080p at 3 Mbit/s: **failed** |
| 1080p | 2.7 Mbit/s | 1080p VP9 and AV1, 720p VP9: restored (at most 6%) | 1080p at 4.5 Mbit/s: restored, no damage |
| 1080p dense | 12.7 Mbit/s | restored; the 720p VP9 copy used 31% | 1080p at 4.5 Mbit/s: **failed** |
| 720p | 1.2 Mbit/s | restored (at most 6%) | 2.5 and 1.5 Mbit/s: restored (at most 12%) |
| 720p dense | 5.7 Mbit/s | restored (at most 12%) | 2.5 and 1.5 Mbit/s: **failed** |

Frame-level damage, on the 720p backup:

| Damage | Result |
|---|---|
| Converted to 60 fps (every frame shown twice) | restored: repeated frames are ignored |
| 4 consecutive frames lost | restored, using 100% of the capacity in that group |
| Converted to 24 fps (a fifth of the frames lost) | **failed**: 6 frames per group, beyond the 4 a group can lose. Upload at 24, 25 or 30 fps, which platforms keep. |
| Download cut short | failed with "The video ended after 100 frames, but the backup needs 672" |

The default profiles restored from every copy, including the pessimistic H.264 ones; the dense profiles fail whenever a copy is squeezed below what they need. Before version 3, 720p backups failed from most of these copies, because a single wrong bit ended the restore.
