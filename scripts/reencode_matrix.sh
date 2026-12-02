#!/usr/bin/env bash
# Acceptance matrix: make a backup with every video profile, re-encode each one the way a
# video platform might, and try to restore every copy. Prints a Markdown table.
#
# VP9 and AV1 can't compress the cells below a floor, so their rows show what happens at
# that floor. The capped H.264 rows are a pessimistic stand-in for a platform that holds a
# bitrate budget. Local encoders are not YouTube: test a real upload before relying on it.
#
# Usage: scripts/reencode_matrix.sh path/to/youtube-storage [WORKDIR]
# Needs FFmpeg with libx264, libvpx-vp9 and libsvtav1. Takes about 20 minutes.
set -uo pipefail

bin="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
work="${2:-$(mktemp -d)}"
mkdir -p "$work"
cd "$work"
pass=matrix-passphrase

head -c 1000000 /dev/urandom >payload.bin

vp9() { echo -c:v libvpx-vp9 -deadline good -cpu-used 4 -row-mt 1 -b:v "$1" -minrate "$1" -maxrate "$1"; }
av1() { echo -c:v libsvtav1 -preset 8 -b:v "$1"; }
h264() { echo -c:v libx264 -preset medium -b:v "$1" -maxrate "$1" -bufsize "$1" -pix_fmt yuv420p; }

renditions() { # HEIGHT: lines of "name|filter|encoder arguments"
    case $1 in
    2160) cat <<EOF
vp9-2160p-12M||$(vp9 12M)
av1-2160p-8M||$(av1 8M)
vp9-1440p-6M|scale=-2:1440|$(vp9 6M)
vp9-1080p-3M|scale=-2:1080|$(vp9 3M)
h264cap-2160p-8M||$(h264 8M)
h264cap-1080p-3M|scale=-2:1080|$(h264 3M)
EOF
    ;;
    1080) cat <<EOF
vp9-1080p-3M||$(vp9 3M)
av1-1080p-2M||$(av1 2M)
h264cap-1080p-4.5M||$(h264 4500k)
vp9-720p-1.8M|scale=-2:720|$(vp9 1800k)
EOF
    ;;
    720) cat <<EOF
vp9-720p-1.8M||$(vp9 1800k)
av1-720p-1.2M||$(av1 1200k)
h264cap-720p-2.5M||$(h264 2500k)
h264cap-720p-1.5M||$(h264 1500k)
EOF
    ;;
    esac
}

# restore NAME VIDEO: prints "result | summary".
restore() {
    local out="restored-$1" result
    rm -rf "$out"
    if printf '%s' "$pass" | "$bin" --passphrase-stdin decompress --file "$2" --output "$out" \
        >/dev/null 2>"$1.err" && cmp -s payload.bin "$out/payload.bin"; then
        result=restored
    else
        result=FAILED
    fi
    rm -rf "$out"
    printf '%s | %s' "$result" "$(grep -v '^Warning' "$1.err" | tail -1 | sed 's/^Error: //; s/|/\\|/g')"
}

kbps() { # VIDEO FRAMES FPS
    echo $(($(stat -c %s "$1") * 8 * $3 / $2 / 1000))
}

echo "| Profile | Rendition | kbit/s | Result | What the restore said |"
echo "|---|---|---|---|---|"
for profile in "2160p" "2160p --dense" "1080p" "1080p --dense" "720p" "720p --dense"; do
    set -- $profile
    name="${1}${2:+-dense}"
    height=${1%p}
    start=$(date +%s)
    printf '%s' "$pass" | "$bin" --passphrase-stdin compress --file payload.bin --resolution $profile \
        --output "$name.mp4" >/dev/null 2>&1 || { echo "| $name | (encode failed) | | | |"; continue; }
    seconds=$(($(date +%s) - start))
    frames=$(ffprobe -v error -count_packets -select_streams v:0 -show_entries stream=nb_read_packets \
        -of csv=p=0 "$name.mp4")
    echo "| $name | upload ($frames frames, encoded in ${seconds}s) | $(kbps "$name.mp4" "$frames" 30) | $(restore "$name" "$name.mp4") |"
    while IFS='|' read -r rendition filter encoder; do
        copy="$name.$rendition.mkv"
        # shellcheck disable=SC2086
        ffmpeg -nostdin -v error -y -i "$name.mp4" ${filter:+-vf "$filter"} $encoder "$copy" ||
            { echo "| $name | $rendition | | (re-encode failed) | |"; continue; }
        echo "| $name | $rendition | $(kbps "$copy" "$frames" 30) | $(restore "$name.$rendition" "$copy") |"
    done < <(renditions "$height")
done

# Frame-level damage, on the 720p backup (lossless, so only the frames change).
ffmpeg -nostdin -v error -y -i 720p.mp4 -vf fps=60 -c:v libx264 -qp 0 fps60.mkv
echo "| 720p | converted to 60 fps (every frame twice) | | $(restore fps60 fps60.mkv) |"
ffmpeg -nostdin -v error -y -i 720p.mp4 -vf fps=24 -c:v libx264 -qp 0 fps24.mkv
echo "| 720p | converted to 24 fps (a fifth of frames lost) | | $(restore fps24 fps24.mkv) |"
ffmpeg -nostdin -v error -y -i 720p.mp4 -vf "select='not(between(n,40,43))',setpts=N/30/TB" \
    -fps_mode passthrough -c:v libx264 -qp 0 lost4.mkv
echo "| 720p | 4 consecutive frames lost | | $(restore lost4 lost4.mkv) |"
ffmpeg -nostdin -v error -y -i 720p.mp4 -frames:v 100 -c copy short.mp4
echo "| 720p | download cut short | | $(restore short short.mp4) |"
