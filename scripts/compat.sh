#!/usr/bin/env bash
# Restore every old-format fixture in tests/fixtures/videos and check the exact result.
# See tests/fixtures/README.md for how each video was made.
#
# Usage: scripts/compat.sh path/to/youtube-storage
set -euo pipefail

bin="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
fixtures="$(cd "$(dirname "$0")/../tests/fixtures" && pwd)"
videos="$fixtures/videos"
docs="$fixtures/source/docs"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

# restore NAME PASSPHRASE ARGS... : restore videos/NAME.mp4 into $work/NAME, passphrase on stdin.
restore() {
    local name=$1 secret=$2
    shift 2
    printf '%s' "$secret" | "$bin" --passphrase-stdin decompress \
        --file "$videos/$name.mp4" --output "$work/$name" "$@" 2>"$work/$name.err" ||
        fail "$name did not restore: $(cat "$work/$name.err")"
}

# The tree under $1 must hold exactly the files in tests/fixtures/source/docs.
same_as_docs() {
    diff -r "$docs" "$1" >/dev/null || fail "$1 differs from the fixture source"
}

echo "YTSTORE2"
restore v2 fixture-pass-2
same_as_docs "$work/v2/docs"

echo "YTSTORE2 made with echo (passphrase ends in a newline)"
restore v2-echo-newline fixture-pass-3
same_as_docs "$work/v2-echo-newline/docs"

echo "YTSTORE1"
restore v1 fixture-pass-1
same_as_docs "$work/v1/docs"

echo "Version 0.2.2: folder, password-protected, --file . and --file .."
restore v0.2-plain "" --legacy
same_as_docs "$work/v0.2-plain/docs"
restore v0.2-password fixture-zip-pw --legacy --password
same_as_docs "$work/v0.2-password/docs"
restore v0.2-dot "" --legacy
same_as_docs "$work/v0.2-dot"
restore v0.2-dotdot "" --legacy
same_as_docs "$work/v0.2-dotdot"

echo "Version 0.2 names from Windows, and a hostile entry"
restore v0.2-crafted "" --legacy
out="$work/v0.2-crafted"
for entry in "docs/win.txt:docs\\win.txt" "drive/x.txt:C:\\drive\\x.txt" \
    "kernel/aux.c:kernel/aux.c" "abs/root.txt:/abs/root.txt"; do
    path=${entry%%:*}
    [ "$(cat "$out/$path")" = "legacy data for ${entry#*:}" ] || fail "crafted entry $path"
done
[ "$(find "$out" -type f | wc -l)" = 4 ] || fail "unexpected files in $out"
[ ! -e "$work/escape.txt" ] && [ ! -e "$fixtures/escape.txt" ] || fail "an entry escaped"
grep -q 'a/../../escape.txt' "$work/v0.2-crafted.err" || fail "no warning for the skipped entry"

echo "compat: all fixtures restored"
