//! The steps of a backup and a restore that the CLI and the web interface share: turning a
//! finished archive into a video, and a video back into its archive.

use crate::{
    compress, constants, ctx::Ctx, decompress, encryption, layout::Profile, space, Result,
};
use std::{
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

/// How a new video is made.
pub struct VideoOptions {
    pub profile: Profile,
    pub fps: u32,
    pub audio: Option<PathBuf>,
}

/// Room to reserve for the archive of `bytes` of files in `entries` files and folders:
/// Deflate barely grows incompressible data, so 1% plus per-entry headers.
pub fn archive_estimate(bytes: u64, entries: u64) -> u64 {
    bytes + bytes / 100 + entries * 512 + (1 << 20)
}

/// Encrypt a finished archive of `zip_size` bytes and encode it as a new video at
/// `output`, which is never overwritten.
pub fn write_video(
    zip: impl Read,
    zip_size: u64,
    output: &Path,
    options: &VideoOptions,
    passphrase: &str,
    ctx: &Ctx,
) -> Result<()> {
    compress::encode(
        output,
        options.audio.as_deref(),
        options.fps,
        options.profile,
        encryption::v3_size(zip_size)?,
        ctx,
        |stream| encryption::encrypt_v3(zip, zip_size, passphrase, stream),
    )
}

/// Where a restore's passphrase comes from: a prompt (CLI) or the request (web).
pub trait Secrets {
    /// The backup passphrase. The decoder's clocks are stopped while this runs.
    fn passphrase(&mut self) -> Result<Zeroizing<String>>;
}

/// A passphrase given up front.
#[cfg_attr(not(test), allow(dead_code))] // Used by the web interface.
pub struct Given(pub Zeroizing<String>);

impl Secrets for Given {
    fn passphrase(&mut self) -> Result<Zeroizing<String>> {
        Ok(self.0.clone())
    }
}

pub struct ReadOptions {
    /// Accept an unauthenticated version 0.2 ZIP.
    pub legacy: bool,
    pub max_restore_bytes: Option<u64>,
    pub decode_timeout_secs: Option<u32>,
}

#[derive(Debug, PartialEq)]
enum Format {
    V3,
    V2,
    V1,
    Legacy,
}

/// Identify the payload from its first eight bytes.
fn classify(magic: &[u8; 8], legacy: bool) -> Result<Format> {
    if magic == encryption::V3_MAGIC {
        Ok(Format::V3)
    } else if magic == encryption::MAGIC {
        Ok(Format::V2)
    } else if magic == encryption::V1_MAGIC {
        Ok(Format::V1)
    } else if !magic.starts_with(b"PK") {
        Err(format!(
            "Not a recognized backup, or the start of the video is too damaged to read \
             (found \"{}\")",
            magic.escape_ascii()
        )
        .into())
    } else if legacy {
        Ok(Format::Legacy)
    } else {
        Err(
            "This is an unencrypted backup from version 0.2 or earlier. Restore it with \
             --legacy into a new folder. Its contents are not authenticated."
                .into(),
        )
    }
}

/// YTSTORE2 backups made with `echo pass | ... --passphrase-stdin` before newline stripping
/// was added used the newline as part of the passphrase. Try those variants too.
fn v2_candidates(secret: &str) -> [Zeroizing<String>; 3] {
    [
        Zeroizing::new(secret.to_owned()),
        Zeroizing::new(format!("{secret}\n")),
        Zeroizing::new(format!("{secret}\r\n")),
    ]
}

/// Ask for the passphrase with the decoder's clocks stopped.
fn ask(control: &decompress::Control, secrets: &mut dyn Secrets) -> Result<Zeroizing<String>> {
    control.pause();
    let secret = secrets.passphrase();
    control.resume();
    secret
}

/// Decode a backup video and write its decrypted archive to `zip`. Returns whether the
/// archive is authenticated (false for an unencrypted version 0.2 ZIP).
pub fn read_video(
    video: &Path,
    temp_dir: &Path,
    options: &ReadOptions,
    secrets: &mut dyn Secrets,
    zip: &mut dyn Write,
    ctx: &Ctx,
) -> Result<bool> {
    decompress::decode(
        video,
        options.decode_timeout_secs,
        ctx,
        |size, input, control| {
            let mut magic = [0; 8];
            input.read_exact(&mut magic)?;
            let format = classify(&magic, options.legacy)?;
            space::require(temp_dir, size, "the temporary archive")?;
            match format {
                Format::V3 => {
                    // Checked before the prompt: bounded settings, enough memory.
                    let header = encryption::V3Header::read(&mut *input)?;
                    let secret = ask(control, secrets)?;
                    let authenticated = || control.authenticated();
                    header.decrypt(input, size, &secret, authenticated, zip)?;
                    Ok(true)
                }
                Format::V2 => {
                    let secret = ask(control, secrets)?;
                    let candidates = v2_candidates(&secret);
                    let candidates = candidates.each_ref().map(|c| c.as_str());
                    let authenticated = || control.authenticated();
                    encryption::decrypt_with(input, size, &candidates, authenticated, zip)?;
                    Ok(true)
                }
                Format::V1 => {
                    if size > constants::LEGACY_MAX_PAYLOAD as u64 {
                        return Err("Version 1 encrypted payload exceeds 64 MiB".into());
                    }
                    control.allow_for(size);
                    let secret = ask(control, secrets)?;
                    let mut data = Vec::new();
                    input.read_to_end(&mut data)?;
                    zip.write_all(&encryption::decrypt_v1(&data, &secret)?)?;
                    Ok(true)
                }
                Format::Legacy => {
                    let limit = options
                        .max_restore_bytes
                        .unwrap_or(constants::LEGACY_MAX_PAYLOAD as u64);
                    if size > limit {
                        return Err("Legacy ZIP exceeds the restore byte limit".into());
                    }
                    control.allow_for(size);
                    zip.write_all(&magic)?;
                    io::copy(input, zip)?;
                    Ok(false)
                }
            }
        },
    )
}

/// The bytes and entries a restore may expand to: unlimited for authenticated backups
/// unless asked, and the version 0.2 defaults for legacy ones.
pub fn restore_limits(
    authenticated: bool,
    max_restore_bytes: Option<u64>,
    max_entries: Option<usize>,
) -> (u64, usize) {
    if authenticated {
        (
            max_restore_bytes.unwrap_or(u64::MAX),
            max_entries.unwrap_or(constants::MAX_ENTRIES),
        )
    } else {
        (
            max_restore_bytes.unwrap_or(constants::LEGACY_MAX_EXPANDED),
            max_entries.unwrap_or(constants::LEGACY_MAX_ENTRIES),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ctx::quiet, layout::PROFILES};

    #[test]
    fn classifies_backup_formats() {
        assert_eq!(classify(b"YTSTORE3", false).unwrap(), Format::V3);
        assert_eq!(classify(b"YTSTORE2", false).unwrap(), Format::V2);
        assert_eq!(classify(b"YTSTORE1", false).unwrap(), Format::V1);
        assert_eq!(
            classify(b"PK\x03\x04\0\0\0\0", true).unwrap(),
            Format::Legacy
        );
        let legacy = classify(b"PK\x03\x04\0\0\0\0", false).unwrap_err();
        assert!(legacy.to_string().contains("--legacy"));
        let damaged = classify(b"YTSTORE\xb2", true).unwrap_err();
        assert!(damaged.to_string().contains("too damaged"), "{damaged}");
        assert!(!damaged.to_string().contains("--legacy"));
    }

    #[test]
    fn legacy_restores_keep_their_default_limits() {
        assert_eq!(
            restore_limits(true, None, None),
            (u64::MAX, constants::MAX_ENTRIES)
        );
        assert_eq!(
            restore_limits(false, None, None),
            (
                constants::LEGACY_MAX_EXPANDED,
                constants::LEGACY_MAX_ENTRIES
            )
        );
        assert_eq!(restore_limits(false, Some(9), Some(3)), (9, 3));
    }

    #[test]
    #[ignore = "needs FFmpeg; run with --release -- --ignored"]
    fn archives_round_trip_through_a_video() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let archive: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let video = temp.path().join("backup.mp4");
        let options = VideoOptions {
            profile: PROFILES[4],
            fps: 30,
            audio: None,
        };
        write_video(
            &archive[..],
            archive.len() as u64,
            &video,
            &options,
            "library test",
            &quiet(),
        )?;
        let mut restored = Vec::new();
        let read = ReadOptions {
            legacy: false,
            max_restore_bytes: None,
            decode_timeout_secs: None,
        };
        let mut secrets = Given(Zeroizing::new("library test".into()));
        let authenticated = read_video(
            &video,
            temp.path(),
            &read,
            &mut secrets,
            &mut restored,
            &quiet(),
        )?;
        assert!(authenticated);
        assert!(restored == archive);
        let mut wrong = Given(Zeroizing::new("wrong".into()));
        let error = read_video(
            &video,
            temp.path(),
            &read,
            &mut wrong,
            &mut Vec::new(),
            &quiet(),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("incorrect passphrase"),
            "{error}"
        );
        Ok(())
    }
}
