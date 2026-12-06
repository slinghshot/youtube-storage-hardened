//! Fetching YouTube videos with yt-dlp, into a job's own temporary folder: the best video
//! stream to restore a backup from a link, or a playable copy to download to your computer.
//!
//! Only YouTube video links are accepted, and yt-dlp never sees the link as typed: it gets a
//! canonical `https://www.youtube.com/watch?v=ID` on stdin (so it isn't in any command line),
//! with its config files ignored, only the YouTube extractor, no playlists and a size limit.

use crate::{
    ctx::{Ctx, Progress},
    process::{Limits, Outcome, Stderr, Watchdog},
    Result,
};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

/// Longest yt-dlp may go without reporting progress.
const STALL: Duration = Duration::from_secs(300);

/// The 11-character id of a YouTube video link, or why the link isn't one.
pub fn video_id(link: &str) -> std::result::Result<String, &'static str> {
    let link = link.trim();
    let rest = link
        .strip_prefix("https://")
        .or_else(|| link.strip_prefix("http://"))
        .ok_or("Paste a YouTube link starting with https://")?;
    // A #fragment (a start time, say) isn't part of the address.
    let rest = rest.split('#').next().unwrap_or_default();
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.contains(['@', ':']) {
        return Err("That doesn't look like a YouTube link");
    }
    let host = host.to_ascii_lowercase();
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let candidate = match host.as_str() {
        "youtu.be" | "www.youtu.be" => path.split('/').next(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" => {
            match path.split('/').collect::<Vec<_>>().as_slice() {
                ["watch"] => query.split('&').find_map(|pair| pair.strip_prefix("v=")),
                ["shorts" | "live" | "embed" | "v", id]
                | ["shorts" | "live" | "embed" | "v", id, ""] => Some(*id),
                ["playlist"] => return Err("That is a playlist; paste the link to one video"),
                _ => None,
            }
        }
        _ => return Err("Only YouTube links are supported"),
    };
    let id = candidate.unwrap_or_default();
    if id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Ok(id.to_owned())
    } else {
        Err("That doesn't look like a link to a YouTube video")
    }
}

/// What to fetch.
#[derive(Clone, Copy, PartialEq)]
pub enum Fetch {
    /// The best video stream alone: what a restore reads.
    BackupVideo,
    /// The best video and audio, merged into one playable file.
    Playable,
}

/// A finished download.
pub struct Downloaded {
    pub file: PathBuf,
    /// The video's title, if yt-dlp reported it.
    pub title: Option<String>,
}

/// A title as part of a file name: no folders or control characters, and not too long.
pub fn file_title(title: &str) -> String {
    let clean: String = title
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .take(150)
        .collect();
    clean.trim().trim_start_matches('.').trim().to_owned()
}

/// The percentage in one of our progress lines.
fn percent(line: &str) -> Option<f64> {
    line.strip_prefix("progress ")?
        .trim()
        .trim_end_matches('%')
        .parse()
        .ok()
}

/// Download video `id` into `dir` (which this job owns), at most `max_bytes`.
pub fn download(
    id: &str,
    dir: &Path,
    max_bytes: u64,
    fetch: Fetch,
    progress: &Progress,
    ctx: &Ctx,
) -> Result<Downloaded> {
    let format = match fetch {
        Fetch::BackupVideo => "bv*/b",
        Fetch::Playable => "bv*+ba/b",
    };
    let child = Command::new("yt-dlp")
        .args([
            "--ignore-config",
            "--no-playlist",
            "--max-downloads",
            "1",
            "--use-extractors",
            "youtube",
            "--no-cache-dir",
            "--newline",
            "--progress",
            "--progress-template",
            "download:progress %(progress._percent_str)s",
            "--format",
            format,
            "--max-filesize",
            &max_bytes.to_string(),
            // Labelled, so the file and title can't be mistaken for each other.
            "--print",
            "after_move:file:%(filepath)s",
            "--print",
            "after_move:title:%(title)s",
            // The folder is given separately: --output is a template, where % is special.
            "--paths",
        ])
        .arg(dir)
        .arg("--output")
        .arg(format!("{id}.%(ext)s"))
        .args(["--batch-file", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let missing = "yt-dlp isn't installed on the server. Install it, and Deno, which \
                           YouTube downloads now need";
            return Err(match fetch {
                Fetch::BackupVideo => {
                    format!("{missing}. Or download the video yourself and upload it.")
                }
                Fetch::Playable => format!("{missing}."),
            }
            .into());
        }
        Err(error) => return Err(error.into()),
    };
    // The link goes in on stdin, so it never appears in a command line.
    if let Some(mut stdin) = child.stdin.take() {
        writeln!(stdin, "https://www.youtube.com/watch?v={id}")?;
    }
    let stdout = child.stdout.take().ok_or("yt-dlp has no output")?;
    let stderr = Stderr::capture(&mut child);
    let limits = Limits {
        total: None,
        stall: Some(STALL),
    };
    let watchdog = Watchdog::start(child, limits, ctx.cancel.clone());
    progress.start(100);
    let (mut file, mut title) = (None, None);
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        watchdog.progress();
        if let Some(percent) = percent(&line) {
            progress.set_done(percent.clamp(0.0, 100.0) as u64);
        } else if let Some(path) = line.strip_prefix("file:") {
            file = Some(PathBuf::from(path.trim()));
        } else if let Some(name) = line.strip_prefix("title:") {
            title = Some(name.trim().to_owned());
        }
    }
    let outcome = watchdog.finish(Duration::from_secs(10))?;
    stderr.report(ctx);
    match outcome {
        Outcome::Exited(status) if status.success() => {}
        Outcome::Cancelled => return Err("Cancelled".into()),
        Outcome::Stalled => return Err("The download stopped making progress".into()),
        _ => return Err("Downloading the video failed (see the log)".into()),
    }
    // Only a file yt-dlp put in this job's folder.
    let file = file.ok_or("yt-dlp didn't report a downloaded file")?;
    let canonical = file.canonicalize()?;
    if canonical.parent() != Some(&dir.canonicalize()?) || !canonical.is_file() {
        return Err("yt-dlp reported an unexpected file".into());
    }
    Ok(Downloaded {
        file: canonical,
        title,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_youtube_video_links_only() {
        for link in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com/watch?feature=share&v=dQw4w9WgXcQ&list=PL123",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ#t=10",
            "https://youtu.be/dQw4w9WgXcQ?si=abc",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ/",
            "http://WWW.YOUTUBE.COM/watch?v=dQw4w9WgXcQ",
            "  https://youtu.be/dQw4w9WgXcQ  ",
        ] {
            assert_eq!(video_id(link).as_deref(), Ok("dQw4w9WgXcQ"), "{link}");
        }
        for link in [
            "dQw4w9WgXcQ",
            "ftp://youtube.com/watch?v=dQw4w9WgXcQ",
            "https://evil.example/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ",
            "https://user@youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com:8080/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/playlist?list=PL123",
            "https://www.youtube.com/@channel",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch?v=dQw4w9WgXc;",
            "https://youtu.be/../etc/passwd",
            "https://www.youtube.com/watch?v=--exec=x1234",
        ] {
            assert!(video_id(link).is_err(), "{link}");
        }
    }

    #[test]
    fn titles_become_safe_file_names() {
        assert_eq!(file_title("My backup: part 1/2"), "My backup: part 1_2");
        assert_eq!(file_title("..\\..\\x\nend"), "_.._x_end");
        assert_eq!(file_title("  .hidden "), "hidden");
        assert_eq!(file_title(&"é".repeat(300)).chars().count(), 150);
    }

    #[test]
    fn reads_progress_lines() {
        assert_eq!(percent("progress  42.5%"), Some(42.5));
        assert_eq!(percent("progress 100.0%"), Some(100.0));
        assert_eq!(percent("/tmp/x/abc.webm"), None);
    }
}
