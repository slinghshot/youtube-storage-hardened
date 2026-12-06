#!/usr/bin/env bash
# Install the web interface as a service that starts on boot. Run once, with sudo:
#
#   sudo scripts/install-web.sh path/to/youtube-storage
#
# It installs the binary as /usr/local/bin/youtube-storage, creates a `youtube-storage` system
# user that owns /var/lib/youtube-storage, asks for the login password (first time only),
# and starts the service. Run it again to upgrade the binary; the password and history stay.
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "Run this with sudo." >&2
    exit 1
fi
binary=${1:?Usage: sudo scripts/install-web.sh path/to/youtube-storage}
root=$(cd "$(dirname "$0")/.." && pwd)
state=/var/lib/youtube-storage
user=youtube-storage

install -m 0755 "$binary" /usr/local/bin/youtube-storage
if ! id "$user" >/dev/null 2>&1; then
    useradd --system --home-dir "$state" --no-create-home --shell /usr/sbin/nologin "$user"
fi
install -d -m 0700 -o "$user" -g "$user" "$state"

# What the service needs, as it will see it (systemd's PATH, not yours).
service_path=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
if ! PATH=$service_path command -v ffmpeg >/dev/null; then
    echo "Warning: FFmpeg is not installed (for example: apt install ffmpeg)." >&2
fi
if ! PATH=$service_path command -v yt-dlp >/dev/null; then
    echo "Note: yt-dlp is not installed system-wide, so restoring from or downloading" \
        "YouTube links won't work. Install the yt-dlp binary and Deno (which YouTube" \
        "downloads need) into /usr/local/bin to enable them." >&2
fi

# Swap that isn't encrypted (or in RAM, like zram) can receive data the server holds in memory.
encrypted() {
    lsblk --inverse --noheadings --output TYPE "$1" 2>/dev/null | grep -q crypt
}
while read -r name type; do
    case "$name" in /dev/zram*) continue ;; esac
    device=$name
    if [ "$type" = file ]; then
        device=$(df --output=source "$name" | tail -n 1)
    fi
    if ! encrypted "$device"; then
        echo "Warning: swap $name is not encrypted. Data the server holds in memory could" \
            "reach the disk there. Consider zram or encrypted swap." >&2
    fi
done < <(swapon --noheadings --show=NAME,TYPE 2>/dev/null)

if [ ! -e "$state/config.json" ]; then
    echo "Choose the password for logging in to the web page."
    sudo -u "$user" env STATE_DIRECTORY="$state" /usr/local/bin/youtube-storage web --set-password
fi

install -m 0644 "$root/packaging/youtube-storage.service" /etc/systemd/system/youtube-storage.service
systemctl daemon-reload
systemctl enable youtube-storage.service >/dev/null
systemctl restart youtube-storage.service
sleep 1
if systemctl is-active --quiet youtube-storage.service; then
    echo "Running. Open http://$(hostname):8765 (or http://<this machine's IP address>:8765)."
    if command -v ufw >/dev/null && ufw status 2>/dev/null | grep -q "Status: active"; then
        echo "The ufw firewall is on: allow the page from your network, for example" \
            "'sudo ufw allow from 192.168.0.0/16 to any port 8765 proto tcp'."
    fi
else
    echo "The service didn't start; see 'journalctl -u youtube-storage'." >&2
    exit 1
fi
