# YouTube Storage

This Rust CLI encodes a file or folder into encrypted, error-corrected black-and-white video frames meant to survive a video platform's re-encoding. Upload and download are manual. Local tests can't prove that a platform will keep a backup intact (see [Will a backup survive the upload?](#will-a-backup-survive-the-upload)), so verify that a downloaded copy restores before relying on it.

## Build

Install Rust 1.95 and FFmpeg 5.1 or later with the libx264 encoder. Use a current FFmpeg installation from a trusted source and ensure its executable is first on your PATH.

```sh
cargo build --release --locked
```

## Web interface

Run the tool on your Linux machine and use it from a browser on any device at home. After setup there is nothing to type.

```sh
youtube-storage web --set-password   # once: choose the login password
youtube-storage web                  # serves http://<this machine>:8765
```

Open `http://<this machine's name or IP address>:8765` and log in.

- **Create backup:** drop files or a folder onto the page, or choose them; pick the video size (4K unless you have a reason to change it) and an optional soundtrack; enter a passphrase twice. The files upload, the server makes the video, and the **Jobs** tab offers it for download. Upload that video to YouTube.
- **Restore:** choose a downloaded backup video and enter its passphrase. **Advanced** has the options for version 0.2 backups. You get the restored file, or a ZIP of the restored folder.
- **Download video:** paste a YouTube link and the server fetches the best quality (video and sound) with yt-dlp; **Jobs** then offers the file, named after the video's title. Use it to keep offline copies of your backup videos. Only download videos you have the right to keep.
- **Jobs:** progress, **Cancel**, what error correction repaired, and downloads. Backup videos stay a week and restored files a day; the list survives restarts.

The page needs FFmpeg on the server, and about 512 MiB of free memory per backup or restore. Restoring from or downloading a YouTube link also needs [yt-dlp](https://github.com/yt-dlp/yt-dlp) and [Deno](https://deno.com) on the server. Folder uploads leave out empty folders, and browsers don't send the executable bit.

### Start on boot

```sh
sudo scripts/install-web.sh path/to/youtube-storage
```

This installs the binary as `/usr/local/bin/youtube-storage`, creates a `youtube-storage` system user that owns `/var/lib/youtube-storage`, asks for the login password the first time, and starts a systemd service (`packaging/youtube-storage.service`) that comes back after every reboot. The service runs sandboxed: it can't read your home folder or change the system, and it has no special privileges. The script warns if FFmpeg or yt-dlp is missing or if swap isn't encrypted. Run it again to upgrade; the password and history stay. `journalctl -u youtube-storage` shows the service's log, which never contains file names.

### What is protected

- **Someone with access to the server's disk finds nothing readable.** Uploaded and restored files are only ever stored encrypted, under a random key that exists only in the running server's memory; they become unreadable when it stops. Soundtracks stay in memory. Backup videos are passphrase-encrypted and stored under random names. The job history (names, results) is encrypted under a key that only the login password unlocks. File names never reach the system log, and the server process can't be inspected or core-dumped by other users.
- **Someone on your network needs the login password.** Five wrong passwords lock logins for ten minutes. Sessions last 12 hours. Requests from other websites and from unknown host names are refused, and restored files always download instead of opening in the page.

What isn't protected:

- **The network.** The page uses plain HTTP, so anyone who can capture traffic on your network can see the files, passwords and session. Use it only on a home network you trust, or over a VPN such as Tailscale. `--listen 127.0.0.1:8765` accepts local connections only, for use over an SSH tunnel.
- **Root, or anyone who can run programs as the server's user,** can read the server's memory while it runs, and so the files it is working on.
- **Swap.** If swap isn't encrypted, data the server holds in memory can reach the disk.
- **Version 0.2 backups** contain unencrypted data. Restoring one through the page keeps the uploaded video on the server until its job ends.

The server keeps its settings, history, videos and temporary files in `~/.local/share/youtube-storage` (or `$STATE_DIRECTORY` under systemd), which must be readable only by its owner. Change the login password on the **Settings** page; `web --set-password` replaces it and clears the history.

## Create and restore a backup

```sh
youtube-storage compress --file ./documents
youtube-storage decompress --file ./documents.mp4 --output ./restored
```

To select a destination and include a soundtrack, use:

```sh
youtube-storage compress --file ./documents --audio ./narration.wav --output ./videos/backup.mp4
```

`--resolution 2160p` (the default), `1080p` or `720p` sets the video size, and `--dense` packs 4 times as much data into each frame with much less margin against re-encoding. `--fps` is 24, 25 or 30 (the default). See [Will a backup survive the upload?](#will-a-backup-survive-the-upload) for how much each holds.

The soundtrack is audible to anyone who can play the video, without the backup passphrase. FFmpeg loops or trims it to the video duration and encodes it as AAC. WAV, MP3, FLAC, M4A, AAC and Ogg inputs with at least 0.1 seconds of audio are supported. Omit `--audio` for a video-only backup.

Compression prompts for a passphrase twice on the terminal. It encrypts the complete ZIP, including entry names, using Argon2id (512 MiB, 3 passes, so restoring needs about 512 MiB of free memory) with a fresh random salt and chunked AES-256-GCM. The key settings are stored in the video, so later versions can strengthen them without breaking old backups. The authentication tags bind each chunk to its position and the complete payload length. Use at least 12 characters, for example several random words: anyone who downloads the video can try to guess the passphrase offline, so shorter ones get a warning (the web page asks before continuing). Keep the passphrase in a password manager. Restore verifies authentication before creating output files. The MP4 basename, video length, and the exact size of the encrypted archive remain visible. Compression refuses to overwrite an existing video, and both commands check their output paths before asking for the passphrase. Press Ctrl-C to cancel. The partial video or restore folder is removed.

Choose a trusted output parent directory and a new destination name. The restore root is owner-only. Files are created with mode 0600, or 0700 if the owner could execute them, and get back their modification times, as do folders. Older backups restore with mode 0600 and the restore time. Backups support regular files and folders with any name Linux allows, as long as it is valid UTF-8 and has no backslash (ZIP tools read a backslash as a folder separator). The error names the file to rename or move. Links and special files (sockets, pipes, devices) are skipped with a warning that lists them, and links are never followed. Avoid modifying the source tree during compression.

New backups use ZIP64 and have no fixed archive, expanded-data, or video file size cap. They hold up to 250,000 files and folders. Restores accept the same by default, or 4,096 for `--legacy`; `--max-entries` raises either limit. Archive processing uses fixed-size buffers. Encrypted chunks go directly to the video encoder.

Decode accepts local MP4/MOV and Matroska/WebM, up to 4096×2160. Until the passphrase is verified, decoding may take up to 600 seconds. After that it continues as long as FFmpeg produces a frame at least every 300 seconds, however long the video. Time spent typing the passphrase doesn't count. `--decode-timeout-secs` sets a hard limit on top. Use `--max-restore-bytes` to enforce an upper bound on extracted bytes. The video platform's upload and duration limits still apply.

## Disk space and temporary files

Both commands keep the complete ZIP in a temporary file. Compression needs space for it and for the output MP4. Restore needs space for it and for the extracted files. Both commands check free space before asking for the passphrase, and restore checks the destination again before extracting.

The temporary ZIP never touches the disk as plaintext: it is sealed with AES-256-GCM under a random key that exists only in the running program's memory, in a file with no name, so it is unreadable from the disk and gone when the program ends. By default it goes to the system temporary folder (`TMPDIR`, usually `/tmp`). On many Linux systems that folder is in RAM and limited to about half of it. Use `--temp-dir` to choose another folder, for example on a larger disk. The temporary folder can't be inside the folder being backed up. Restored files are, of course, written as ordinary files in the folder you choose.

## Will a backup survive the upload?

Every frame carries a header that identifies the backup and the frame's position, protected by error correction. The data is split into Reed–Solomon codewords spread across groups of 32 frames: each codeword repairs up to 16 damaged bytes, and a group survives up to 4 lost frames. Repeated frames are ignored, so a copy converted to 60 fps still restores, but converting to a lower frame rate (for example 30 to 24 fps) loses more frames than a group can spare; platforms keep 24, 25 and 30 fps as uploaded. A restore prints what it had to repair and how much of the correction capacity the worst spot used, so you can tell how close a download came to failing. [docs/format-v3.md](docs/format-v3.md) describes the format and the measurements behind it.

| Size | Cells | Backup per hour of video (30 fps) | Upload per hour of video |
|---|---|---|---|
| 2160p (default) | 16 px | 378 MB | about 1.4 GB |
| 2160p `--dense` | 8 px | 1.5 GB | about 4.9 GB |
| 1080p | 8 px | 378 MB | about 1.4 GB |
| 1080p `--dense` | 4 px | 1.5 GB | about 5.8 GB |
| 720p | 8 px | 166 MB | about 0.6 GB |
| 720p `--dense` | 4 px | 676 MB | about 2.6 GB |

Upload in 4K and download the best version the platform offers, for example with `yt-dlp -f 'bv*+ba/b'`. Platforms give 4K uploads their highest bitrates, and the default 2160p cells need only about 3 Mbit/s, so they have a wide margin; they even decoded from a 1080p H.264 copy at 3 Mbit/s in local tests. Dense cells need about 11 Mbit/s at 4K and fail in lower-quality copies. Local encoders behave differently from a platform's, so test a real upload before relying on any setting: upload a test backup, download it, and restore it.

When a restore fails, the message points at the cause:

- **Incorrect passphrase, or the start of the video is damaged.** The first 1 MiB did not authenticate. Check the passphrase first.
- **The video is too damaged to restore: frames N–M …** Those frames had more damage than error correction can repair. Try a higher-quality download.
- **The video ended after N frames, but the backup needs M.** The download is incomplete.
- **Not a recognized backup.** Neither a frame header nor an older backup header could be read: the file is not a backup, or it is badly damaged.

Backups made before error correction (`YTSTORE2`, and `YTSTORE1` with its 64 MiB limit) still restore. They have no error correction, so a single wrong bit makes them fail with **The backup data is damaged at chunk N of M** or **The video ended after N frames**; restore them from the best copy you have, and make a new backup to get error correction.

## Recover a backup made by version 0.2

```sh
youtube-storage decompress --legacy --file old.mp4 --output ./restored
youtube-storage decompress --legacy --password --file old-encrypted.mp4 --output ./restored-private
```

Use the second command for legacy ZipCrypto and enter the old password at the prompt. Legacy data lacks authenticated encryption. Recover trusted old backups into a new directory and re-encode them to migrate. Legacy ZIPs default to 64 MiB compressed and 256 MiB extracted. An explicit `--max-restore-bytes` sets both budgets for legacy recovery.

Version 0.2 stored names as the operating system wrote them. Backslash names from Windows (`docs\file.txt`) and names starting with `./` or `../` are restored inside the new folder. Entries that would leave it, or that clash with an earlier entry, are skipped with a warning.

## Verify a release download

Each release includes `SHA256SUMS` and a GitHub build-provenance attestation for every binary:

```sh
sha256sum --check --ignore-missing SHA256SUMS
gh attestation verify youtube-storage-linux-x64 --repo slinghshot/youtube-storage-hardened
```

Releases provide one x86-64 Linux binary. It is statically linked and runs on any x86-64 distribution.

## Disclaimer

> [!WARNING]
> This tool is for educational purposes. Review YouTube's Terms of Service before using for storage. The authors are not responsible for any account actions or data loss.
