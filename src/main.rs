mod backup;
mod compress;
mod constants;
mod ctx;
mod decompress;
mod encrypted_temp;
mod encryption;
mod frames;
mod layout;
mod process;
mod rs;
mod space;
mod web;
mod zip_utils;

use clap::{CommandFactory, Parser, Subcommand};
use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[cfg(not(unix))]
compile_error!("youtube-storage supports Linux only.");

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Back up a file or folder as encrypted black-and-white video frames, and restore it.
///
/// Run with no command to open the desktop interface.
#[derive(Parser)]
#[command(version, about)]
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
    /// Serve the web interface on the home network (set a login password first)
    Web {
        /// Address and port to listen on
        #[arg(long, default_value = "0.0.0.0:8765")]
        listen: std::net::SocketAddr,
        /// Set the login password, then exit. This also clears the job history.
        #[arg(long)]
        set_password: bool,
    },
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
        /// Folder for the temporary plaintext archive (default: the system temporary folder)
        #[arg(long)]
        temp_dir: Option<PathBuf>,
        /// Video height: 2160p survives re-encoding best; YouTube serves 4K uploads at the
        /// highest bitrates
        #[arg(long, default_value = "2160p", value_parser = ["2160p", "1080p", "720p"])]
        resolution: String,
        /// Smaller cells: 4 times the data per frame, but much less margin against
        /// re-encoding. Check that a downloaded copy restores.
        #[arg(long)]
        dense: bool,
        /// Frames per second: 24, 25 or 30 (rates every YouTube version keeps)
        #[arg(long, default_value_t = 30, value_parser = frame_rate)]
        fps: u32,
    },
    /// Restore a backup into a new private directory
    Decompress {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Folder for the temporary plaintext archive (default: the system temporary folder)
        #[arg(long)]
        temp_dir: Option<PathBuf>,
        /// Maximum bytes to extract (legacy default: 256 MiB)
        #[arg(long)]
        max_restore_bytes: Option<u64>,
        /// Maximum files and folders to restore (default 250,000; 4,096 with --legacy)
        #[arg(long)]
        max_entries: Option<usize>,
        /// Maximum seconds decoding may take (default: no limit once the passphrase is
        /// verified, as long as frames keep arriving)
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        decode_timeout_secs: Option<u32>,
        /// Accept an old unauthenticated ZIP backup
        #[arg(long)]
        legacy: bool,
        /// Prompt for the old ZipCrypto password
        #[arg(long, requires = "legacy")]
        password: bool,
    },
}

fn frame_rate(value: &str) -> std::result::Result<u32, String> {
    match value.parse() {
        Ok(fps @ (24 | 25 | 30)) => Ok(fps),
        _ => Err("use 24, 25 or 30".into()),
    }
}

const MAX_PASSPHRASE: usize = 65536;
/// Shorter passphrases get a warning when a backup is created (the GUI uses the same number).
const RECOMMENDED_PASSPHRASE: usize = 12;

/// The warning for a new backup's passphrase, if it is short. The video may be public, so
/// anyone can try to guess the passphrase offline.
pub(crate) fn short_passphrase_notice(secret: &str) -> Option<ctx::Notice> {
    let length = secret.chars().count();
    (length < RECOMMENDED_PASSPHRASE).then_some(ctx::Notice::ShortPassphrase { length })
}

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

/// The CLI asks for a restore's passphrase on the terminal, or reads it from stdin.
struct Prompt {
    piped: bool,
}

impl backup::Secrets for Prompt {
    fn passphrase(&mut self) -> Result<Zeroizing<String>> {
        password("Backup passphrase: ", self.piped)
    }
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

fn run() -> Result<()> {
    let cli = Cli::parse();
    let progress = ctx::Progress::default();
    let print = |notice: ctx::Notice| eprintln!("{notice}");
    let ctx = ctx::Ctx {
        cancel: process::CLI_CANCEL.clone(),
        notice: &print,
        progress: &progress,
    };
    let piped = cli.passphrase_stdin;
    let command = match cli.command {
        Some(command) => command,
        // Without a desktop session the GUI can't open, so show the commands instead.
        None if !display_available() => {
            Cli::command().print_help()?;
            return Ok(());
        }
        None => Commands::Gui,
    };
    match command {
        Commands::Web {
            listen,
            set_password,
        } => {
            if set_password {
                let state = web::state_dir()?;
                let secret = password("New login password: ", piped)?;
                if !piped && secret != password("Confirm login password: ", false)? {
                    return Err("Passwords differ".into());
                }
                web::set_password(&state, &secret)?;
                println!("Login password set in {}", state.display());
                return Ok(());
            }
            web::serve(listen)
        }
        Commands::Gui => {
            let status = std::process::Command::new("python3")
                .args(["-I", "-c", include_str!("gui.py")])
                .arg(std::env::current_exe()?)
                .status()
                .map_err(|e| format!("Could not launch Python. Install Python 3 with Tk: {e}"))?;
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
            temp_dir,
            resolution,
            dense,
        } => {
            let height = resolution.trim_end_matches('p').parse()?;
            let profile = layout::choose(height, dense).ok_or("Unsupported resolution")?;
            let output = compress::output_path(&file, output.as_deref())?;
            check_new_path(&output, "output video")?;
            let temp_dir = temp_folder(temp_dir)?;
            let audio = audio.map(compress::Audio::Path);
            if let Some(audio) = &audio {
                compress::probe_soundtrack(audio, &ctx)?;
            }
            let scan = zip_utils::scan(&file, constants::MAX_ENTRIES)?;
            if let Some(notice) = scan.skipped_notice() {
                ctx.notify(notice);
            }
            check_temp_outside(&temp_dir, &file)?;
            let archive = backup::archive_estimate(scan.bytes, scan.entries as u64);
            space::require(&temp_dir, archive, "the temporary archive")?;
            let video = compress::estimated_video_size(&profile, encryption::v3_size(archive)?);
            space::require(parent_of(&output), video, "the video")?;
            let secret = password("New backup passphrase: ", piped)?;
            if !piped && secret != password("Confirm passphrase: ", false)? {
                return Err("Passphrases differ".into());
            }
            if let Some(warning) = short_passphrase_notice(&secret) {
                ctx.notify(warning);
            }
            let zip = zip_utils::create_zip(&file, constants::MAX_ENTRIES, &temp_dir, &ctx.cancel)?;
            let size = zip.len();
            let options = backup::VideoOptions {
                profile,
                fps,
                audio,
            };
            backup::write_video(zip, size, &output, &options, &secret, &ctx)?;
            println!("Created {}", output.display());
            Ok(())
        }
        Commands::Decompress {
            file,
            output,
            legacy,
            password: old_password,
            max_restore_bytes,
            max_entries,
            decode_timeout_secs,
            temp_dir,
        } => {
            check_new_path(&output, "restore folder")?;
            let temp_dir = temp_folder(temp_dir)?;
            // The decrypted archive is kept encrypted under a key that only exists in memory.
            let mut zip = encrypted_temp::EncryptedTemp::new(&temp_dir)?;
            let options = backup::ReadOptions {
                legacy,
                max_restore_bytes,
                decode_timeout_secs,
            };
            let mut secrets = Prompt { piped };
            let authenticated =
                backup::read_video(&file, &temp_dir, &options, &mut secrets, &mut zip, &ctx)?;
            let zip = zip.finish()?;
            let secret = (!authenticated && old_password)
                .then(|| password("Legacy ZIP password: ", piped))
                .transpose()?;
            let (limit, entries) =
                backup::restore_limits(authenticated, max_restore_bytes, max_entries);
            zip_utils::restore(
                zip,
                &output,
                secret.as_ref().map(|p| p.as_str()),
                limit,
                !authenticated,
                entries,
                &ctx,
            )
        }
    }
}

fn display_available() -> bool {
    cfg!(target_os = "macos")
        || ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// The folder for the plaintext temporary archive: `--temp-dir`, else the system default
/// (TMPDIR, or /tmp).
fn temp_folder(choice: Option<PathBuf>) -> Result<PathBuf> {
    let folder = choice.unwrap_or_else(std::env::temp_dir);
    if !folder.is_dir() {
        return Err(format!("The temporary folder {folder:?} does not exist").into());
    }
    Ok(folder)
}

/// Some platforms keep open temporary files visible, so the archive could contain itself.
fn check_temp_outside(temp_dir: &Path, source: &Path) -> Result<()> {
    let (temp, source) = (temp_dir.canonicalize()?, source.canonicalize()?);
    if source.is_dir() && temp.starts_with(&source) {
        return Err(format!(
            "The temporary folder {temp:?} is inside the folder being backed up. Use \
             --temp-dir to choose another one."
        )
        .into());
    }
    Ok(())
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

fn main() {
    process::install_cancel_handler();
    if let Err(error) = run() {
        eprintln!("Error: {error}");
        let cancelled = process::CLI_CANCEL.is_cancelled();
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
        let dangling = temp.path().join("dangling");
        std::os::unix::fs::symlink(temp.path().join("nowhere"), &dangling)?;
        assert!(check_new_path(&dangling, "output video").is_err());
        check_new_path(&temp.path().join("new.mp4"), "output video")
    }

    #[test]
    fn warns_about_short_passphrases() {
        assert!(short_passphrase_notice("eleven-char").is_some());
        assert!(short_passphrase_notice("twelve-chars").is_none());
        // Characters, not bytes: 11 two-byte characters are still short.
        assert!(short_passphrase_notice(&"é".repeat(11)).is_some());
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
    fn temporary_folder_must_be_outside_the_source() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        std::fs::create_dir_all(source.join("tmp"))?;
        assert!(check_temp_outside(&source.join("tmp"), &source).is_err());
        assert!(check_temp_outside(&source, &source).is_err());
        check_temp_outside(temp.path(), &source)?;
        assert!(temp_folder(Some(temp.path().join("missing"))).is_err());
        Ok(())
    }
}
