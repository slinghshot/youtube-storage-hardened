#!/usr/bin/env bash
# End-to-end checks for a built binary with FFmpeg on PATH (Linux):
# round trips, error correction, soundtrack handling, early refusals and cancellation.
#
# Usage: scripts/e2e.sh path/to/youtube-storage
set -euo pipefail

bin="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cd "$work"

fail() {
    echo "FAIL: $*" >&2
    exit 1
}
# run PASSPHRASE ARGS... — pipes the passphrase without a newline, as the GUI does.
run() {
    printf '%s' "$1" | "$bin" --passphrase-stdin "${@:2}"
}
expect_failure() { # MESSAGE PASSPHRASE ARGS...
    local message=$1
    shift
    if run "$@" 2>err.txt; then fail "succeeded but expected: $message"; fi
    grep -q "$message" err.txt || fail "expected '$message', got: $(cat err.txt)"
}

mkdir -p src/docs/sub src/docs/empty
head -c 300000 /dev/urandom >src/docs/data.bin
echo hello >src/docs/sub/note.txt

echo "Folder round trip"
run e2e-pass compress --file src/docs --output docs.mp4
run e2e-pass decompress --file docs.mp4 --output restored
diff -r src/docs restored/docs || fail "restored folder differs"
[ -d restored/docs/empty ] || fail "empty folder was not restored"

echo "Wrong passphrase"
expect_failure "incorrect passphrase" wrong decompress --file docs.mp4 --output bad
[ ! -e bad ] || fail "a failed restore left output behind"

echo "Piped trailing newline"
echo e2e-pass | "$bin" --passphrase-stdin decompress --file docs.mp4 --output newline
diff -r src/docs newline/docs || fail "newline restore differs"

echo "Error correction: a lossy re-encode"
head -c 200000 /dev/urandom >ec.bin
run e2e-pass compress --file ec.bin --resolution 720p --output ec.mp4 2>/dev/null
ffmpeg -nostdin -v error -i ec.mp4 -c:v libvpx-vp9 -deadline good -cpu-used 5 -row-mt 1 \
    -b:v 1500k ec-vp9.webm
run e2e-pass decompress --file ec-vp9.webm --output ec-vp9 2>err.txt || fail "$(cat err.txt)"
cmp ec.bin ec-vp9/ec.bin || fail "re-encoded backup differs"

echo "Error correction: lost and repeated frames"
# Frames 40 and 41 are lost; 100 and 101 appear twice.
ffmpeg -nostdin -v error -i ec.mp4 -filter_complex \
    "[0:v]trim=end_frame=40,setpts=PTS-STARTPTS[a];
     [0:v]trim=start_frame=42:end_frame=102,setpts=PTS-STARTPTS[b];
     [0:v]trim=start_frame=100,setpts=PTS-STARTPTS[c];
     [a][b][c]concat=n=3:v=1[out]" -map "[out]" -c:v libx264 -qp 0 ec-frames.mkv
run e2e-pass decompress --file ec-frames.mkv --output ec-frames 2>err.txt || fail "$(cat err.txt)"
cmp ec.bin ec-frames/ec.bin || fail "backup with lost frames differs"
grep -q "rebuilt 2 missing" err.txt || fail "unexpected summary: $(cat err.txt)"

echo "Error correction: a truncated download is reported as one"
ffmpeg -nostdin -v error -i ec.mp4 -frames:v 70 -c copy ec-short.mp4
expect_failure "ended after 70 frames" e2e-pass decompress --file ec-short.mp4 --output short
[ ! -e short ] || fail "a failed restore left output behind"

echo "Soundtrack"
ffmpeg -nostdin -v error -f lavfi -i "sine=duration=2" tone.wav
run e2e-pass compress --file src/docs/sub/note.txt --audio tone.wav --output tone.mp4
run e2e-pass decompress --file tone.mp4 --output tone-out
cmp src/docs/sub/note.txt tone-out/note.txt || fail "soundtrack backup differs"

echo "Empty soundtrack is refused instead of hanging"
ffmpeg -nostdin -v error -f lavfi -i anullsrc=r=48000:cl=stereo -t 0 empty.wav
if printf x | timeout 30 "$bin" --passphrase-stdin compress --file src/docs/sub/note.txt \
    --audio empty.wav --output empty.mp4 2>err.txt; then
    fail "empty soundtrack accepted"
fi
grep -q "less than 0.1 seconds" err.txt || fail "unexpected error: $(cat err.txt)"

echo "Existing outputs are refused"
expect_failure "already exists" e2e-pass compress --file src/docs --output docs.mp4
expect_failure "already exists" e2e-pass decompress --file docs.mp4 --output restored

echo "Cancellation cleans up"
head -c 30000000 /dev/urandom >big.bin
printf x | "$bin" --passphrase-stdin compress --file big.bin --output big.mp4 2>err.txt &
pid=$!
sleep 3
kill -TERM "$pid"
status=0
wait "$pid" || status=$?
[ "$status" = 130 ] || fail "cancel exit status $status: $(cat err.txt)"
sleep 1
[ ! -e big.mp4 ] || fail "cancel left big.mp4"
if ls -a | grep -q '^\.tmp'; then fail "cancel left a temporary file"; fi
if pgrep -x ffmpeg >/dev/null; then fail "FFmpeg still running after cancel"; fi

echo "e2e: all checks passed"
