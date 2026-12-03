//! Backup and restore jobs run by the web interface: one at a time, on a blocking thread,
//! with progress, cancellation, a log, and a download when done. Outputs never sit on disk
//! in the clear: videos are passphrase-encrypted, restored archives stay in an
//! EncryptedTemp until the job is deleted.

use crate::{
    backup::{self, Given, ReadOptions, VideoOptions},
    ctx::{CancelToken, Ctx, Notice, Progress},
    encrypted_temp::{EncryptedReader, EncryptedTemp},
    layout::Profile,
    zip_utils::{entry_path, legacy_path, recorded_time, with_time},
    Result,
};
use serde::Serialize;
use std::{
    collections::HashSet,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

/// Log lines kept per job.
const LOG_LINES: usize = 500;

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Backup,
    Restore,
    /// A YouTube video fetched for download.
    Download,
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "lowercase", tag = "state", content = "error")]
pub enum State {
    Running,
    Done,
    Failed(String),
    Cancelled,
}

/// What a finished job offers for download.
pub enum Output {
    /// A new backup video, passphrase-encrypted, in the videos folder.
    Video { path: PathBuf, size: u64 },
    /// A video fetched from YouTube, in the videos folder, and its download name.
    File {
        path: PathBuf,
        size: u64,
        name: String,
    },
    /// A restored archive, kept encrypted under an in-memory key.
    Archive {
        archive: Box<EncryptedReader>,
        /// The one file a single-file backup holds.
        single: Option<Single>,
    },
}

/// The one file of a single-file backup, downloaded as itself.
#[derive(Clone)]
pub struct Single {
    pub index: usize,
    pub size: u64,
    /// Its file name, without folders.
    pub name: String,
}

pub struct Job {
    pub id: String,
    pub kind: Kind,
    /// The backup's name, as shown on the page and used for the download.
    pub name: String,
    pub created: SystemTime,
    pub started: Instant,
    pub cancel: CancelToken,
    pub progress: Progress,
    pub phase: Mutex<&'static str>,
    pub state: Mutex<State>,
    pub log: Mutex<Vec<String>>,
    pub output: Mutex<Option<Output>>,
}

impl Job {
    pub fn new(id: String, kind: Kind, name: String) -> Arc<Self> {
        Arc::new(Self {
            id,
            kind,
            name,
            created: SystemTime::now(),
            started: Instant::now(),
            cancel: CancelToken::default(),
            progress: Progress::default(),
            phase: Mutex::new("Starting"),
            state: Mutex::new(State::Running),
            log: Mutex::new(Vec::new()),
            output: Mutex::new(None),
        })
    }

    pub fn running(&self) -> bool {
        *self.state.lock().unwrap() == State::Running
    }

    fn note(&self, line: String) {
        let mut log = self.log.lock().unwrap();
        if log.len() < LOG_LINES {
            log.push(line);
        }
    }

    pub fn set_phase(&self, phase: &'static str) {
        *self.phase.lock().unwrap() = phase;
    }

    /// Run `work` with this job's context, and record how it ended.
    pub fn run(&self, work: impl FnOnce(&Ctx) -> Result<Output>) {
        let notice = |notice: Notice| self.note(notice.to_string());
        let ctx = Ctx {
            cancel: self.cancel.clone(),
            notice: &notice,
            progress: &self.progress,
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&ctx)));
        let state = match result {
            Ok(Ok(output)) => {
                *self.output.lock().unwrap() = Some(output);
                State::Done
            }
            Ok(Err(_)) if self.cancel.is_cancelled() => State::Cancelled,
            Ok(Err(error)) => State::Failed(error.to_string()),
            Err(_) => State::Failed("The job stopped unexpectedly".into()),
        };
        *self.state.lock().unwrap() = state;
        self.set_phase("Finished");
    }

    /// What the page shows.
    pub fn summary(&self) -> serde_json::Value {
        let (done, total) = self.progress.get();
        let download = self
            .output
            .lock()
            .unwrap()
            .as_ref()
            .map(|output| match output {
                Output::Video { size, .. } => {
                    serde_json::json!({ "size": size, "file": self.download_name(output) })
                }
                Output::File { size, name, .. } => {
                    serde_json::json!({ "size": size, "file": name })
                }
                Output::Archive { archive, single } => serde_json::json!({
                    "size": single.as_ref().map_or(archive.len(), |single| single.size),
                    "file": self.download_name(output),
                }),
            });
        serde_json::json!({
            "id": self.id,
            "kind": self.kind,
            "name": self.name,
            "created": self.created.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            "status": *self.state.lock().unwrap(),
            "phase": *self.phase.lock().unwrap(),
            "done": done,
            "total": total,
            "log": *self.log.lock().unwrap(),
            "download": download,
        })
    }

    /// The file name a download gets.
    pub fn download_name(&self, output: &Output) -> String {
        match output {
            Output::Video { .. } => format!("{}.mp4", self.name),
            Output::File { name, .. } => name.clone(),
            Output::Archive {
                single: Some(single),
                ..
            } => single.name.clone(),
            Output::Archive { single: None, .. } => format!("{}.zip", self.name),
        }
    }
}

/// Encode a staged upload as a new video in `videos`.
pub fn back_up(
    job: &Job,
    archive: EncryptedReader,
    options: VideoOptions,
    passphrase: Zeroizing<String>,
    video: PathBuf,
    ctx: &Ctx,
) -> Result<Output> {
    if let Some(notice) = crate::short_passphrase_notice(&passphrase) {
        ctx.notify(notice);
    }
    if let Some(audio) = &options.audio {
        job.set_phase("Checking the soundtrack");
        crate::compress::probe_soundtrack(audio, ctx)?;
    }
    job.set_phase("Encoding the video");
    let size = archive.len();
    backup::write_video(archive, size, &video, &options, &passphrase, ctx)?;
    let size = std::fs::metadata(&video)?.len();
    Ok(Output::Video { path: video, size })
}

pub struct RestoreOptions {
    pub passphrase: Zeroizing<String>,
    pub legacy: bool,
    pub zip_password: Option<Zeroizing<String>>,
    pub max_restore_bytes: Option<u64>,
    pub max_entries: Option<usize>,
}

/// Decode an uploaded video into an encrypted archive and check it like a restore would.
/// The uploaded video is deleted afterwards, whatever happens.
pub fn restore(
    job: &Job,
    video: &Path,
    tmp: &Path,
    options: RestoreOptions,
    ctx: &Ctx,
) -> Result<Output> {
    struct Remove<'a>(&'a Path);
    impl Drop for Remove<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0);
        }
    }
    let _remove = Remove(video);
    job.set_phase("Reading the video");
    let read = ReadOptions {
        legacy: options.legacy,
        max_restore_bytes: options.max_restore_bytes,
        decode_timeout_secs: None,
    };
    let mut zip = EncryptedTemp::new(tmp)?;
    let mut secrets = Given(options.passphrase);
    let authenticated = backup::read_video(video, tmp, &read, &mut secrets, &mut zip, ctx)?;
    let archive = zip.finish()?;
    job.set_phase("Checking the restored files");
    let (max_bytes, max_entries) = backup::restore_limits(
        authenticated,
        options.max_restore_bytes,
        options.max_entries,
    );
    if authenticated {
        let single = check(&archive, max_bytes, max_entries)?;
        Ok(Output::Archive {
            archive: Box::new(archive),
            single,
        })
    } else {
        let password = options.zip_password.as_ref().map(|p| p.as_str());
        let rebuilt = rebuild_legacy(archive, tmp, password, max_bytes, max_entries, ctx)?;
        let single = check(&rebuilt, max_bytes, max_entries)?;
        Ok(Output::Archive {
            archive: Box::new(rebuilt),
            single,
        })
    }
}

/// Check an authenticated archive like a restore does: names, links, counts and size.
/// Returns the one file of a single-file backup.
fn check(archive: &EncryptedReader, max_bytes: u64, max_entries: usize) -> Result<Option<Single>> {
    let mut zip = ZipArchive::new(archive.try_clone()?)?;
    if zip.len() > max_entries {
        return Err(format!(
            "The backup has {} files and folders, more than the limit of {max_entries}",
            zip.len()
        )
        .into());
    }
    let (mut total, mut files) = (0u64, Vec::new());
    for index in 0..zip.len() {
        let entry = zip.by_index_raw(index)?;
        let name = entry.name()?.into_owned();
        entry_path(&name).map_err(|reason| format!("Unsafe path in backup {name:?}: {reason}"))?;
        if entry.is_symlink() {
            return Err(format!("Links are unsupported ({name:?})").into());
        }
        if !entry.is_dir() {
            total = total.saturating_add(entry.size());
            let file = name.rsplit('/').next().unwrap_or(&name).to_owned();
            files.push(Single {
                index,
                size: entry.size(),
                name: file,
            });
        }
    }
    if total > max_bytes {
        return Err("The restored files exceed the size limit".into());
    }
    Ok(match files.len() {
        1 => files.pop(),
        _ => None,
    })
}

/// Rebuild an unauthenticated version 0.2 archive with cleaned-up names (the same mapping as
/// a CLI restore), skipping entries that would escape or clash, and decrypting ZipCrypto.
fn rebuild_legacy(
    archive: EncryptedReader,
    tmp: &Path,
    password: Option<&str>,
    max_bytes: u64,
    max_entries: usize,
    ctx: &Ctx,
) -> Result<EncryptedReader> {
    let mut zip = ZipArchive::new(archive)?;
    if zip.len() > max_entries {
        return Err(format!(
            "The backup has {} entries, more than the limit of {max_entries}",
            zip.len()
        )
        .into());
    }
    let mut writer = ZipWriter::new_stream(EncryptedTemp::new(tmp)?);
    let (mut seen, mut skipped, mut remaining) = (HashSet::new(), Vec::new(), max_bytes);
    for index in 0..zip.len() {
        ctx.cancel.check()?;
        let mut entry = match password {
            Some(password) => zip.by_index_decrypt(index, password.as_bytes())?,
            None => zip.by_index(index)?,
        };
        let name = entry.name()?.into_owned();
        if entry.is_dir() || entry.is_symlink() {
            continue;
        }
        let path = match legacy_path(&name) {
            Ok(path) if path.as_os_str().is_empty() => continue,
            Ok(path) => path,
            Err(reason) => {
                skipped.push(format!("{name:?} ({reason})"));
                continue;
            }
        };
        let path = path.to_string_lossy().into_owned();
        let clashes = path
            .match_indices('/')
            .any(|(at, _)| seen.contains(&path[..at]));
        if !seen.insert(path.clone()) || clashes {
            skipped.push(format!("{name:?} (conflicts with an earlier entry)"));
            continue;
        }
        let modified = recorded_time(&entry)
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|age| u32::try_from(age.as_secs()).ok());
        let options = with_time(
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o600)
                .large_file(true),
            modified,
        )?;
        writer.start_file(path, options)?;
        let copied = io::copy(
            &mut (&mut entry).take(remaining.saturating_add(1)),
            &mut writer,
        )?;
        remaining = remaining
            .checked_sub(copied)
            .ok_or("The restored files exceed the size limit")?;
    }
    if !skipped.is_empty() {
        ctx.notify(Notice::SkippedLegacyEntries {
            count: skipped.len(),
            examples: skipped.into_iter().take(crate::ctx::SHOWN).collect(),
        });
    }
    Ok(writer.finish()?.into_inner().finish()?)
}

/// The profile for the page's choice.
pub fn profile(resolution: &str, dense: bool) -> Option<Profile> {
    let height = resolution.strip_suffix('p')?.parse().ok()?;
    crate::layout::choose(height, dense)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::quiet;
    use std::io::Write;

    fn archive_of(entries: &[(&str, &[u8])]) -> EncryptedReader {
        let mut writer = ZipWriter::new_stream(EncryptedTemp::new(&std::env::temp_dir()).unwrap());
        for (name, data) in entries {
            writer
                .start_file(*name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner().finish().unwrap()
    }

    #[test]
    fn checks_authenticated_archives() -> Result<()> {
        let single = check(&archive_of(&[("docs/one.txt", b"abc")]), 100, 10)?.unwrap();
        assert_eq!(
            (single.index, single.size, single.name.as_str()),
            (0, 3, "one.txt")
        );
        assert!(check(&archive_of(&[("a", b"x"), ("b", b"y")]), 100, 10)?.is_none());
        assert!(check(&archive_of(&[("../x", b"x")]), 100, 10).is_err());
        assert!(check(&archive_of(&[("big", &[0; 200])]), 100, 10).is_err());
        assert!(check(&archive_of(&[("a", b""), ("b", b"")]), 100, 1).is_err());
        Ok(())
    }

    #[test]
    fn rebuilds_legacy_archives_with_safe_names() -> Result<()> {
        let legacy = archive_of(&[
            ("docs\\win.txt", b"w"),
            ("./dot.txt", b"d"),
            ("a/../../escape.txt", b"e"),
            ("dot.txt", b"again"),
        ]);
        let lines = Mutex::new(Vec::new());
        let notice = |n: Notice| lines.lock().unwrap().push(n.to_string());
        let ctx = Ctx {
            notice: &notice,
            ..quiet()
        };
        let rebuilt = rebuild_legacy(legacy, &std::env::temp_dir(), None, 1000, 100, &ctx)?;
        let mut zip = ZipArchive::new(rebuilt)?;
        let names = zip
            .file_names()
            .map(|name| name.map(|name| name.into_owned()))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(names, ["docs/win.txt", "dot.txt"]);
        let mut text = String::new();
        zip.by_name("dot.txt")?.read_to_string(&mut text)?;
        assert_eq!(text, "d");
        let log = lines.lock().unwrap().join("\n");
        assert!(
            log.contains("escape.txt") && log.contains("conflicts"),
            "{log}"
        );
        Ok(())
    }

    #[test]
    fn jobs_record_failure_panics_and_cancellation() {
        let job = Job::new("1".into(), Kind::Backup, "b".into());
        job.run(|_| Err("no".into()));
        assert!(*job.state.lock().unwrap() == State::Failed("no".into()));
        let job = Job::new("2".into(), Kind::Backup, "b".into());
        job.run(|_| panic!("boom"));
        assert!(matches!(*job.state.lock().unwrap(), State::Failed(_)));
        let job = Job::new("3".into(), Kind::Backup, "b".into());
        job.cancel.cancel();
        job.run(|ctx| Err(ctx.cancel.check().unwrap_err().into()));
        assert!(*job.state.lock().unwrap() == State::Cancelled);
    }
}
