#!/usr/bin/env bash
# End-to-end checks for a built binary with FFmpeg on PATH (Linux or macOS):
# round trips, soundtrack handling, early refusals and cancellation.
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

echo "Cancel file (used by the desktop interface)"
printf x | "$bin" --passphrase-stdin --cancel-file "$work/cancel" compress --file big.bin \
    --output big3.mp4 2>err.txt &
pid=$!
sleep 3
touch "$work/cancel"
status=0
wait "$pid" || status=$?
[ "$status" = 130 ] || fail "cancel-file exit status $status: $(cat err.txt)"
sleep 1
[ ! -e big3.mp4 ] || fail "cancel file left big3.mp4"
if pgrep -x ffmpeg >/dev/null; then fail "FFmpeg still running after cancel file"; fi

echo "e2e: all checks passed"
