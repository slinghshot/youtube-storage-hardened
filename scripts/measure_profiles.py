"""Measure how candidate video profiles survive YouTube-like re-encoding.

For each profile (output size and block size), this writes random black-and-white cell
grids as a video the way the tool does (one pixel per cell, enlarged with nearest-neighbour
scaling, x264), re-encodes that upload through bitrate-capped ladders similar to YouTube's,
decodes each result, and compares every cell with the original. The error maps are then
replayed through candidate Reed-Solomon interleavers (group depth D, parity bytes p) to show
whether every codeword would decode and how much margin is left.

Needs only Python 3 and FFmpeg with libx264, libvpx-vp9 and libsvtav1.

Usage: python3 -I scripts/measure_profiles.py WORKDIR [--frames N] [--only PROFILE ...]
Writes WORKDIR/results.json and prints a Markdown summary.
"""
import argparse
import json
import os
import subprocess
import sys
import time

# name: (output width, output height, grid width, grid height)
PROFILES = {
    "720p-b4": (1280, 720, 320, 180),
    "720p-b8": (1280, 720, 160, 90),
    "1080p-b6": (1920, 1080, 320, 180),
    "1080p-b4": (1920, 1080, 480, 270),
    "2160p-b12": (3840, 2160, 320, 180),
    "2160p-b8": (3840, 2160, 480, 270),
    "2160p-b6": (3840, 2160, 640, 360),
    "2160p-b16": (3840, 2160, 240, 135),
}

VP9 = ["-c:v", "libvpx-vp9", "-deadline", "good", "-cpu-used", "4", "-row-mt", "1"]


def vp9_cbr(rate):
    """VP9 held to a constant bitrate, so it can't overshoot the way VBR did on noise."""
    return VP9 + ["-b:v", rate, "-minrate", rate, "-maxrate", rate]


def h264_capped(rate):
    kbps = int(rate.rstrip("k"))
    return ["-c:v", "libx264", "-preset", "medium", "-b:v", rate, "-maxrate", rate,
            "-bufsize", f"{kbps * 2}k", "-pix_fmt", "yuv420p"]


def av1(rate):
    return ["-c:v", "libsvtav1", "-preset", "8", "-b:v", rate]


# Renditions to simulate for an upload of each height: (name, scale height or None, args).
# VP9 and AV1 can't compress random cells below a floor (even at their worst quality), so
# they often land above these targets; their rows show the error rate at that floor.
LADDERS = {
    720: [
        ("h264-720p-2.5M", None, h264_capped("2500k")),
        ("vp9-720p-1.8M", None, vp9_cbr("1800k")),
        ("av1-720p-1.2M", None, av1("1200k")),
    ],
    1080: [
        ("h264-1080p-4.5M", None, h264_capped("4500k")),
        ("vp9-1080p-3M", None, vp9_cbr("3000k")),
        ("av1-1080p-2M", None, av1("2000k")),
        ("vp9-720p-1.8M", 720, vp9_cbr("1800k")),
    ],
    2160: [
        ("vp9-2160p-12M", None, vp9_cbr("12000k")),
        ("av1-2160p-8M", None, av1("8000k")),
        ("vp9-1440p-6M", 1440, vp9_cbr("6000k")),
        ("vp9-1080p-3M", 1080, vp9_cbr("3000k")),
    ],
}

# Byte i of a frame is cells 8i..8i+7, horizontally adjacent, least significant bit first.
CELLS = [bytes(255 if value >> bit & 1 else 0 for bit in range(8)) for value in range(256)]
# Bytes per frame reserved for the frame header (48 data + 48 parity), left out of payload.
HEADER_BYTES = 96


def ffmpeg(args, **kwargs):
    return subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-y", *args], check=True, **kwargs)


def make_upload(path, profile, frames, seed_dir):
    """Write random grids; return (originals, seconds, bytes)."""
    width, height, grid_w, grid_h = PROFILES[profile]
    per_frame = grid_w * grid_h // 8
    originals = [os.urandom(per_frame) for _ in range(frames)]
    with open(os.path.join(seed_dir, profile + ".bits"), "wb") as handle:
        for frame in originals:
            handle.write(frame)
    raw = b"".join(b"".join(CELLS[value] for value in frame) for frame in originals)
    start = time.time()
    ffmpeg(["-f", "rawvideo", "-pixel_format", "gray", "-video_size", f"{grid_w}x{grid_h}",
            "-framerate", "30", "-i", "pipe:0", "-vf", f"scale={width}:{height}:flags=neighbor",
            "-c:v", "libx264", "-preset", "medium", "-crf", "18", "-pix_fmt", "yuv420p", path],
           input=raw)
    return originals, time.time() - start, os.path.getsize(path)


def sample(path, grid_w, grid_h, frames):
    """Decode to 4x4 pixels per cell (area scaling), and sum each cell's central 2x2."""
    width = grid_w * 4
    raw = subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-i", path, "-vf",
         f"scale={width}:{grid_h * 4}:flags=area", "-fps_mode", "passthrough",
         "-pix_fmt", "gray", "-f", "rawvideo", "pipe:1"],
        check=True, stdout=subprocess.PIPE).stdout
    size = width * grid_h * 4
    decoded = []
    for index in range(len(raw) // size):
        frame = memoryview(raw)[index * size:(index + 1) * size]
        sums = []
        for row in range(grid_h):
            top = frame[(4 * row + 1) * width:(4 * row + 2) * width]
            bottom = frame[(4 * row + 2) * width:(4 * row + 3) * width]
            sums.extend(map(sum, zip(top[1::4], top[2::4], bottom[1::4], bottom[2::4])))
        decoded.append(sums)
    if len(decoded) != frames:
        raise SystemExit(f"{path}: decoded {len(decoded)} frames, expected {frames}")
    return decoded


def threshold(sums):
    """Midpoint of the dark and bright clusters, falling back to the middle (4 x 128)."""
    dark = [value for value in sums if value <= 512]
    bright = [value for value in sums if value > 512]
    if len(dark) < len(sums) // 10 or len(bright) < len(sums) // 10:
        return 512
    return (sum(dark) / len(dark) + sum(bright) / len(bright)) / 2


def byte_errors(originals, decoded, adaptive):
    """Per frame, a bytearray with 1 where a byte (8 cells) has any wrong cell; plus cell errors."""
    maps, cells = [], 0
    for original, sums in zip(originals, decoded):
        limit = threshold(sums) if adaptive else 512
        wrong = bytearray(len(original))
        for index, value in enumerate(original):
            got = 0
            for bit in range(8):
                if sums[index * 8 + bit] > limit:
                    got |= 1 << bit
            difference = got ^ value
            if difference:
                wrong[index] = 1
                cells += bin(difference).count("1")
        maps.append(wrong)
    return maps, cells


def replay(maps, depth, parity, drop_frame=False):
    """Worst symbol errors in any RS(255, 255 - parity) codeword, and whether all decode.

    Codewords are interleaved column-wise across groups of `depth` frames: position
    j * N + c holds byte j of codeword c, and position p is byte p % F of frame p // F.
    With drop_frame, the first frame of each group is lost (known erasures).
    """
    per_frame = len(maps[0]) - HEADER_BYTES
    count = depth * per_frame // 255
    worst, ok = 0, True
    for group in range(len(maps) // depth):
        frames = maps[group * depth:(group + 1) * depth]
        errors = [0] * count
        erasures = [0] * count
        for position in range(count * 255):
            frame, offset = divmod(position, per_frame)
            codeword = position % count
            if drop_frame and frame == 0:
                erasures[codeword] += 1
            elif frames[frame][HEADER_BYTES + offset]:
                errors[codeword] += 1
        for e, s in zip(errors, erasures):
            worst = max(worst, e)
            ok &= 2 * e + s <= parity
    return worst, ok


# A pessimistic stand-in for a platform that holds its bitrate budget: x264 obeys caps (it
# can quantize harder than VP9 or AV1 allow), and is less efficient than they are.
CAPS = {
    720: [(f"h264cap-720p-{rate}", None, h264_capped(rate)) for rate in ("2500k", "1500k")],
    2160: [(f"h264cap-2160p-{rate}", None, h264_capped(rate))
           for rate in ("16000k", "12000k", "8000k", "6000k")]
    + [(f"h264cap-1080p-{rate}", 1080, h264_capped(rate)) for rate in ("4500k", "3000k")],
}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("workdir")
    parser.add_argument("--frames", type=int, default=128)
    parser.add_argument("--only", nargs="*", default=list(PROFILES))
    parser.add_argument("--caps", action="store_true",
                        help="use bitrate-capped H.264 renditions instead of the YouTube-like ladder")
    args = parser.parse_args()
    os.makedirs(args.workdir, exist_ok=True)
    results = []
    for profile in args.only:
        width, height, grid_w, grid_h = PROFILES[profile]
        upload = os.path.join(args.workdir, profile + ".mp4")
        originals, seconds, size = make_upload(upload, profile, args.frames, args.workdir)
        payload = args.frames * (grid_w * grid_h // 8 - HEADER_BYTES)
        print(f"{profile}: upload {size / 1e6:.1f} MB for {payload / 1e6:.2f} MB of frame payload, "
              f"encoded at {args.frames / seconds:.1f} fps", file=sys.stderr)
        ladder = (CAPS if args.caps else LADDERS)[height]
        for name, scale_height, encoder in [("upload", None, None), *ladder]:
            if encoder is None:
                path = upload
                kbps = size * 8 / (args.frames / 30) / 1000
            else:
                path = os.path.join(args.workdir, f"{profile}.{name}.mkv")
                scale = ["-vf", f"scale=-2:{scale_height}:flags=bicubic"] if scale_height else []
                ffmpeg(["-i", upload, *scale, *encoder, path])
                kbps = os.path.getsize(path) * 8 / (args.frames / 30) / 1000
            decoded = sample(path, grid_w, grid_h, args.frames)
            row = {"profile": profile, "rendition": name, "kbps": round(kbps),
                   "upload_fps": round(args.frames / seconds, 1),
                   "video_bytes_per_payload_byte": round(size / payload, 2)}
            for adaptive in (False, True):
                maps, cells = byte_errors(originals, decoded, adaptive)
                key = "adaptive" if adaptive else "fixed"
                row[f"cell_errors_{key}"] = cells
                row[f"byte_error_rate_{key}"] = sum(map(sum, maps)) / (len(maps) * len(maps[0]))
                if adaptive:
                    for depth in (1, 8, 16, 32):
                        for parity in (32, 64):
                            worst, ok = replay(maps, depth, parity)
                            _, ok_drop = replay(maps, depth, parity, drop_frame=True)
                            row[f"D{depth}p{parity}"] = {"worst": worst, "ok": ok, "ok_with_drop": ok_drop}
            results.append(row)
            print(f"  {name}: {row['kbps']} kbit/s, cell errors {row['cell_errors_fixed']} fixed / "
                  f"{row['cell_errors_adaptive']} adaptive, D16p32 {row['D16p32']}", file=sys.stderr)
            with open(os.path.join(args.workdir, "results.json"), "w") as handle:
                json.dump(results, handle, indent=1)
    cells_total = {p: args.frames * PROFILES[p][2] * PROFILES[p][3] for p in PROFILES}
    print("| Profile | Rendition | kbit/s | Cell error rate | Worst bytes/codeword D16 | D16 p32 | D16 p64 | D32 p64, 1 frame lost |")
    print("|---|---|---|---|---|---|---|---|")
    for row in results:
        rate = row["cell_errors_adaptive"] / cells_total[row["profile"]]
        print(f"| {row['profile']} | {row['rendition']} | {row['kbps']} | {rate:.2e} | "
              f"{row['D16p32']['worst']} | {'ok' if row['D16p32']['ok'] else 'FAIL'} | "
              f"{'ok' if row['D16p64']['ok'] else 'FAIL'} | {'ok' if row['D32p64']['ok_with_drop'] else 'FAIL'} |")


if __name__ == "__main__":
    main()
