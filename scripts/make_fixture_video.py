"""Write a version 0.2-style video holding an unencrypted ZIP with the given entry names.

Version 0.2 stored a 12-byte header (u64 payload size, u32 fps, little-endian) followed by
the raw ZIP, as 4x4 black-and-white blocks at 1280x720, least significant bit first. This
builds archives with names that release 0.2.2 on Linux can't produce itself, such as
Windows backslash paths and hostile `..` entries. The video is lossless (x264 -qp 0).

Usage: python3 -I scripts/make_fixture_video.py OUTPUT.mp4 NAME [NAME ...]
Each entry holds the text "legacy data for NAME".
"""
import io
import struct
import subprocess
import sys
import zipfile

WIDTH, HEIGHT, BLOCK = 1280, 720, 4
FRAME_BYTES = WIDTH * HEIGHT // (BLOCK * BLOCK * 8)


def main():
    output, names = sys.argv[1], sys.argv[2:]
    archive = io.BytesIO()
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as handle:
        for name in names:
            handle.writestr(name, b"legacy data for " + name.encode())
    data = archive.getvalue()
    payload = struct.pack("<QI", len(data), 30) + data
    payload += b"\0" * (-len(payload) % FRAME_BYTES)
    frames = bytearray()
    for start in range(0, len(payload), FRAME_BYTES):
        chunk = payload[start:start + FRAME_BYTES]
        for row in range(HEIGHT // BLOCK):
            line = bytearray()
            for column in range(WIDTH // BLOCK):
                bit = row * (WIDTH // BLOCK) + column
                line += (b"\xff" if chunk[bit // 8] >> (bit % 8) & 1 else b"\x00") * BLOCK
            frames += bytes(line) * BLOCK
    subprocess.run(
        ["ffmpeg", "-nostdin", "-v", "error", "-n", "-f", "rawvideo", "-pixel_format", "gray",
         "-video_size", f"{WIDTH}x{HEIGHT}", "-framerate", "30", "-i", "pipe:0",
         "-c:v", "libx264", "-qp", "0", "-pix_fmt", "yuv420p", output],
        input=bytes(frames), check=True)


if __name__ == "__main__":
    main()
