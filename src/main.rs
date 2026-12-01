mod compress;
mod constants;
mod decompress;
mod encryption;
mod process;
mod zip_utils;

use clap::{Parser, Subcommand};
use std::{
    io::{self, IsTerminal, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
    #[arg(long, global = true, hide = true)]
    passphrase_stdin: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Open the desktop interface
    Gui,
    /// Create an encrypted video backup
    Compress {
        #[arg(long)]
        file: PathBuf,
        /// Local soundtrack to loop or trim to the video duration
        #[arg(long)]
        audio: Option<PathBuf>,
        /// Destination MP4 file
        #[arg(long)]
        output: Option<PathBuf>,
        /// Frames per second (at most 60, since platforms drop frames above that)
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=60))]
        fps: u32,
    },
    /// Restore a backup into a new private directory
    Decompress {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Maximum bytes to extract (legacy default: 256 MiB)
        #[arg(long)]
        max_restore_bytes: Option<u64>,
        /// Maximum seconds FFmpeg may run
        #[arg(long, default_value_t = 1800, value_parser = clap::value_parser!(u32).range(1..))]
        decode_timeout_secs: u32,
        /// Accept an old unauthenticated ZIP backup
        #[arg(long)]
        legacy: bool,
        /// Prompt for the old ZipCrypto password
        #[arg(long, requires = "legacy")]
        password: bool,
    },
}

const MAX_PASSPHRASE: usize = 65536;

fn password(prompt: &str, piped: bool) -> Result<Zeroizing<String>> {
    // Sized up front so the secret is never copied by a reallocation.
    let mut value = Zeroizing::new(String::with_capacity(MAX_PASSPHRASE + 1));
    if piped {
        if io::stdin().is_terminal() {
            return Err("--passphrase-stdin expects the passphrase on piped input".into());
        }
        io::stdin()
            .take(MAX_PASSPHRASE as u64 + 1)
            .read_to_string(&mut value)?;
        if value.len() > MAX_PASSPHRASE {
            return Err("Passphrase too long".into());
        }
        trim_line_ending(&mut value);
    } else {
        *value = rpassword::prompt_password(prompt)?;
    }
    if value.is_empty() {
        return Err("Empty password".into());
    }
    Ok(value)
}

/// `echo` adds a newline that the terminal prompt and the GUI never send. Remove one.
fn trim_line_ending(value: &mut String) {
    let trimmed = value
        .strip_suffix("\r\n")
        .or_else(|| value.strip_suffix('\n'))
        .map(str::len);
    if let Some(len) = trimmed {
        // Truncation keeps the removed bytes inside the zeroized allocation.
        value.truncate(len);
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

fn run() -> Result<()> {
    let cli = Cli::parse();
    let piped = cli.passphrase_stdin;
    match cli.command.unwrap_or(Commands::Gui) {
        Commands::Gui => {
            let python = if cfg!(windows) { "pythonw" } else { "python3" };
            let status = std::process::Command::new(python)
                .args(["-I", "-c", include_str!("gui.py")])
                .arg(std::env::current_exe()?)
                .status()
                .map_err(|e| format!("Could not launch {python}. Install Python 3 with Tk: {e}"))?;
            if !status.success() {
                return Err(
                    "GUI failed to start. Check Python 3, Tk and the desktop display.".into(),
                );
            }
            Ok(())
        }
        Commands::Compress {
            file,
            fps,
            audio,
            output,
        } => {
            let output = compress::output_path(&file, output.as_deref())?;
            check_new_path(&output, "output video")?;
            if let Some(audio) = &audio {
                compress::probe_soundtrack(audio)?;
            }
            let secret = password("New backup passphrase: ", piped)?;
            if !piped && secret != password("Confirm passphrase: ", false)? {
                return Err("Passphrases differ".into());
            }
            let zip = zip_utils::create_zip(&file)?;
            let size = zip.metadata()?.len();
            compress::encode(
                &output,
                audio.as_deref(),
                fps,
                encryption::encrypted_size(size)?,
                |output| encryption::encrypt(zip, size, &secret, output),
            )
        }
        Commands::Decompress {
            file,
            output,
            legacy,
            password: old_password,
            max_restore_bytes,
            decode_timeout_secs,
        } => {
            check_new_path(&output, "restore folder")?;
            let mut zip = tempfile::tempfile()?;
            let authenticated = decompress::decode(&file, decode_timeout_secs, |size, input| {
                let mut magic = [0; 8];
                input.read_exact(&mut magic)?;
                match classify(&magic, legacy)? {
                    Format::V2 => {
                        let secret = password("Backup passphrase: ", piped)?;
                        let candidates = v2_candidates(&secret);
                        let candidates = candidates.each_ref().map(|c| c.as_str());
                        encryption::decrypt(input, size, &candidates, &mut zip)?;
                        Ok(true)
                    }
                    Format::V1 => {
                        if size > constants::LEGACY_MAX_PAYLOAD as u64 {
                            return Err("Version 1 encrypted payload exceeds 64 MiB".into());
                        }
                        let secret = password("Backup passphrase: ", piped)?;
                        let mut data = Vec::new();
                        input.read_to_end(&mut data)?;
                        zip.write_all(&encryption::decrypt_v1(&data, &secret)?)?;
                        Ok(true)
                    }
                    Format::Legacy => {
                        let limit =
                            max_restore_bytes.unwrap_or(constants::LEGACY_MAX_PAYLOAD as u64);
                        if size > limit {
                            return Err("Legacy ZIP exceeds the restore byte limit".into());
                        }
                        zip.write_all(&magic)?;
                        io::copy(input, &mut zip)?;
                        Ok(false)
                    }
                }
            })?;
            zip.seek(SeekFrom::Start(0))?;
            let secret = (!authenticated && old_password)
                .then(|| password("Legacy ZIP password: ", piped))
                .transpose()?;
            let limit = max_restore_bytes.unwrap_or(if authenticated {
                u64::MAX
            } else {
                constants::LEGACY_MAX_EXPANDED
            });
            zip_utils::restore(
                zip,
                &output,
                secret.as_ref().map(|p| p.as_str()),
                limit,
                !authenticated,
            )
        }
    }
}

/// Fail before any slow work if `path` exists (even as a dangling link) or its folder doesn't.
fn check_new_path(path: &Path, what: &str) -> Result<()> {
    match path.symlink_metadata() {
        Ok(_) => {
            return Err(format!("The {what} {path:?} already exists. Choose a new name.").into())
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(format!("Cannot check the {what} {path:?}: {error}").into())
        }
        Err(_) => {}
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !parent.is_dir() {
        return Err(format!("The folder {parent:?} for the {what} does not exist").into());
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Format {
    V2,
    V1,
    Legacy,
}

/// Identify the payload from its first eight bytes.
fn classify(magic: &[u8; 8], legacy: bool) -> Result<Format> {
    if magic == encryption::MAGIC {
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

fn main() {
    process::install_cancel_handler();
    if let Err(error) = run() {
        eprintln!("Error: {error}");
        let cancelled = process::CANCELLED.load(std::sync::atomic::Ordering::SeqCst);
        std::process::exit(if cancelled { 130 } else { 1 });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_paths_must_not_exist_and_need_a_folder() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let existing = temp.path().join("existing.mp4");
        std::fs::write(&existing, b"")?;
        assert!(check_new_path(&existing, "output video")
            .unwrap_err()
            .to_string()
            .contains("already exists"));
        let orphan = temp.path().join("missing").join("out");
        assert!(check_new_path(&orphan, "restore folder")
            .unwrap_err()
            .to_string()
            .contains("does not exist"));
        #[cfg(unix)]
        {
            let dangling = temp.path().join("dangling");
            std::os::unix::fs::symlink(temp.path().join("nowhere"), &dangling)?;
            assert!(check_new_path(&dangling, "output video").is_err());
        }
        check_new_path(&temp.path().join("new.mp4"), "output video")
    }

    #[test]
    fn trims_one_line_ending() {
        for (input, expected) in [
            ("pw\n", "pw"),
            ("pw\r\n", "pw"),
            ("pw", "pw"),
            ("pw\n\n", "pw\n"),
            (" pw ", " pw "),
        ] {
            let mut value = input.to_owned();
            trim_line_ending(&mut value);
            assert_eq!(value, expected);
        }
    }

    #[test]
    fn classifies_backup_formats() {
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
}
