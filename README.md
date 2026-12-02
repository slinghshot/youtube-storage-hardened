# YouTube Storage

This Rust CLI encodes a file or folder into high-contrast video frames. Upload and download are manual. Platform re-encoding can corrupt a backup (see [Will a backup survive the upload?](#will-a-backup-survive-the-upload)), so verify that a downloaded copy restores before relying on it.

## Build

Install Rust 1.95 and FFmpeg 5.1 or later with the libx264 encoder. Use a current FFmpeg installation from a trusted source and ensure its executable is first on your PATH.

```sh
cargo build --release --locked
```

## Desktop interface

Open the built executable with no arguments to launch the desktop interface. The GUI requires Python 3 with Tk and FFmpeg on PATH. It runs `python3`. Without a desktop session, running the binary with no arguments prints help. CLI commands require only the binary and FFmpeg at runtime.

In **Create backup**, choose a file or folder, the output MP4, and optionally a local soundtrack. Enter and confirm your passphrase, then select **Create backup**. In **Restore backup**, choose the video and the parent directory for the new restore folder. You can edit the suggested folder name before selecting **Restore files**. Both tabs accept an optional temporary folder (see [Disk space and temporary files](#disk-space-and-temporary-files)). **Cancel** stops a running job and removes its partial output. The GUI supports passphrase-encrypted backups. Use the CLI for legacy ZIP recovery or custom restore limits.

## Create and restore a backup

```sh
youtube-storage compress --file ./documents
youtube-storage decompress --file ./documents.mp4 --output ./restored
```

To select a destination and include a soundtrack, use:

```sh
youtube-storage compress --file ./documents --audio ./narration.wav --output ./videos/backup.mp4
```

The soundtrack is audible to anyone who can play the video, without the backup passphrase. FFmpeg loops or trims it to the video duration and encodes it as AAC. WAV, MP3, FLAC, M4A, AAC and Ogg inputs with at least 0.1 seconds of audio are supported. Omit `--audio` for a video-only backup.

Compression prompts for a passphrase twice on the terminal. It encrypts the complete ZIP, including entry names, using Argon2id with a fresh random salt and chunked AES-256-GCM. The authentication tags bind each chunk to its position and the complete payload length. Use at least 12 characters, for example several random words: anyone who downloads the video can try to guess the passphrase offline, so shorter ones get a warning (the GUI asks before continuing). Keep the passphrase in a password manager. Restore verifies authentication before creating output files. The MP4 basename, video length, and the exact size of the encrypted archive remain visible. Compression refuses to overwrite an existing video, and both commands check their output paths before asking for the passphrase. Press Ctrl-C to cancel. The partial video or restore folder is removed.

Choose a trusted output parent directory and a new destination name. The restore root is owner-only. Files are created with mode 0600, or 0700 if the owner could execute them, and get back their modification times, as do folders. Older backups restore with mode 0600 and the restore time. Backups support regular files and folders with any name Linux allows, as long as it is valid UTF-8 and has no backslash (ZIP tools read a backslash as a folder separator). The error names the file to rename or move. Links and special files (sockets, pipes, devices) are skipped with a warning that lists them, and links are never followed. Avoid modifying the source tree during compression.

New backups use ZIP64 and have no fixed archive, expanded-data, or video file size cap. They hold up to 250,000 files and folders. Restores accept the same by default, or 4,096 for `--legacy`; `--max-entries` raises either limit. Archive processing uses fixed-size buffers. Encrypted chunks go directly to the video encoder.

Decode accepts local MP4/MOV and Matroska/WebM, with a frame limit of 8,294,400 pixels. Until the passphrase is verified, decoding may take up to 600 seconds. After that it continues as long as FFmpeg produces a frame at least every 300 seconds, however long the video. Time spent typing the passphrase doesn't count. `--decode-timeout-secs` sets a hard limit on top. Use `--max-restore-bytes` to enforce an upper bound on extracted bytes. At 30 fps each hour carries about 778 MB of payload before encryption overhead. The video platform's upload and duration limits still apply.

Existing `YTSTORE1` encrypted videos remain readable and retain their original 64 MiB encrypted payload limit.

## Disk space and temporary files

Both commands keep the complete ZIP in a temporary file. Compression needs space for it and for the output MP4. Restore needs space for it and for the extracted files. Both commands check free space before asking for the passphrase, and restore checks the destination again before extracting.

The temporary ZIP contains plaintext. By default it goes to the system temporary folder (`TMPDIR`, usually `/tmp`). On many Linux systems that folder is in RAM and limited to about half of it. Use `--temp-dir` to choose another folder, for example on a larger disk, or on an encrypted volume when the files require encryption at rest. The temporary folder can't be inside the folder being backed up.

## Will a backup survive the upload?

Each bit is stored as a 4×4 block in a 1280×720 frame. Backups have no error correction yet, so a single wrong bit makes the restore fail. In local tests that imitated platform re-encoding (VP9, AV1 and H.264 at typical 720p and 1080p bitrates), most re-encoded copies had a few wrong bits and could not be restored. Only copies upscaled to 4K at high bitrates restored. Download the highest quality available, and test the restore while you still have the original files.

Use at most 60 fps (`--fps`, default 30). Platforms drop frames above that, and a dropped or duplicated frame destroys the backup. If `ffprobe` is installed, restore warns when the downloaded video's frame rate differs from the backup's.

When a restore fails, the message points at the cause:

- **Incorrect passphrase, or the start of the video is damaged.** The first 1 MiB did not authenticate. Check the passphrase first.
- **The backup data is damaged at chunk N of M.** The passphrase is correct, but the video changed after it was created. Try a higher-quality download.
- **The video ended after N frames.** The download is incomplete, the platform changed the frame rate, or the header is damaged.
- **Not a recognized backup.** The file is not a backup, or its first frame is too damaged to read.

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
