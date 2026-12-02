use crate::{
    ctx::{CancelToken, Ctx, Notice, SHOWN},
    encrypted_temp::{EncryptedReader, EncryptedTemp},
    process::{Busy, CancelReader},
    space, Result,
};
use cap_std::{ambient_authority, fs::Dir};
use std::{
    fs::{self, File},
    io::{self, Read, Seek},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use walkdir::WalkDir;
use zip::{
    extra_fields::ExtraField,
    read::ZipFile,
    write::{FullFileOptions, SimpleFileOptions},
    ZipArchive, ZipWriter,
};

/// The calendar date (UTC) of a day count since 1970-01-01, by Howard Hinnant's
/// days-to-civil algorithm.
fn civil(days: i64) -> (i64, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u8;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    } as u8;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// A modification time as the old DOS date and time (UTC; 1980–2107), which most unzip
/// tools other than Info-ZIP read instead of the extended timestamp.
fn dos_time(seconds: u32) -> Option<zip::DateTime> {
    let seconds = i64::from(seconds);
    let (year, month, day) = civil(seconds.div_euclid(86_400));
    let time = seconds.rem_euclid(86_400);
    zip::DateTime::from_date_and_time(
        u16::try_from(year).ok()?,
        month,
        day,
        (time / 3600) as u8,
        (time / 60 % 60) as u8,
        (time % 60) as u8,
    )
    .ok()
}

/// Options that record a modification time (seconds since 1970) both ways: as an extended
/// timestamp, and as the DOS date and time.
pub fn with_time(
    base: SimpleFileOptions,
    modified: Option<u32>,
) -> Result<FullFileOptions<'static, 'static>> {
    let base = match modified.and_then(dos_time) {
        Some(time) => base.last_modified_time(time),
        None => base,
    };
    Ok(base.with_extended_timestamp(modified, None, None)?)
}

/// Entry options that keep the modification time and whether the owner may execute the
/// file. Times outside 1970–2106 (the ZIP extended timestamp's range) are left out.
fn entry_options(
    base: SimpleFileOptions,
    metadata: &fs::Metadata,
) -> Result<FullFileOptions<'static, 'static>> {
    let executable = metadata.is_file() && metadata.permissions().mode() & 0o100 != 0;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|age| u32::try_from(age.as_secs()).ok());
    with_time(
        base.unix_permissions(if executable { 0o700 } else { 0o600 }),
        modified,
    )
}

/// The modification time an entry recorded, if it has an extended timestamp.
pub fn recorded_time<R: Read>(entry: &ZipFile<'_, R>) -> Option<SystemTime> {
    entry.extra_data_fields().find_map(|field| match field {
        ExtraField::ExtendedTimestamp(timestamp) => timestamp
            .mod_time()
            .map(|secs| UNIX_EPOCH + Duration::from_secs(secs.into())),
        _ => None,
    })
}

/// Why one path component can't be stored, if it can't. Any other name Linux allows is fine.
fn check_component(part: &str) -> std::result::Result<(), &'static str> {
    match part {
        "" => Err("is empty"),
        "." | ".." => Err("is . or .."),
        _ if part.contains('\0') => Err("contains a NUL character"),
        // Most ZIP tools, the zip crate included, read a backslash as a folder separator.
        _ if part.contains('\\') => {
            Err("contains a backslash, which ZIP tools read as a folder separator")
        }
        _ => Ok(()),
    }
}

/// The relative path for a `/`-separated archive name. The error explains which part is
/// not allowed. Each part becomes exactly one path component, so the path stays inside the
/// restore folder.
pub fn entry_path(name: &str) -> std::result::Result<PathBuf, String> {
    let parts: Vec<_> = name.strip_suffix('/').unwrap_or(name).split('/').collect();
    if name.len() > 4096 || parts.len() > 64 {
        return Err("the path is too long or too deeply nested".into());
    }
    for part in &parts {
        check_component(part).map_err(|reason| format!("the name {part:?} {reason}"))?;
    }
    Ok(parts.iter().collect())
}

/// The source tree, resolved once.
struct Source {
    meta: fs::Metadata,
    absolute: PathBuf,
    parent: PathBuf,
}

fn open_source(input: &Path) -> Result<Source> {
    let meta = input
        .symlink_metadata()
        .map_err(|error| format!("Cannot open {input:?}: {error}"))?;
    if !(meta.is_dir() || meta.is_file()) {
        return Err(format!("{input:?} must be a regular file or a folder").into());
    }
    let absolute = input.canonicalize()?;
    let parent = absolute
        .parent()
        .ok_or("Select a file or folder below the filesystem root")?
        .to_path_buf();
    Ok(Source {
        meta,
        absolute,
        parent,
    })
}

/// Only folders and regular files are backed up. Links and special files (sockets, pipes,
/// devices) are skipped, and links are never followed.
fn backed_up(entry: &walkdir::DirEntry) -> bool {
    let kind = entry.file_type();
    kind.is_dir() || kind.is_file()
}

/// The archive name for a walked entry, after the name check.
fn entry_name(entry: &walkdir::DirEntry, parent: &Path) -> Result<String> {
    let path = entry.path();
    let name = path
        .strip_prefix(parent)?
        .to_str()
        .ok_or_else(|| format!("Cannot back up {path:?}: the name is not valid UTF-8"))?
        .to_owned();
    entry_path(&name).map_err(|reason| {
        format!("Cannot back up {path:?}: {reason}. Rename it or move it out of the folder.")
    })?;
    Ok(name)
}

fn too_many(input: &Path, max_entries: usize) -> Box<dyn std::error::Error> {
    format!(
        "{input:?} has more than {max_entries} files and folders. Split it into several \
         backups."
    )
    .into()
}

/// What the pre-scan found.
#[derive(Debug)]
pub struct Scan {
    /// Folders and regular files to back up.
    pub entries: usize,
    /// Total size of the regular files.
    pub bytes: u64,
    /// Links and special files that will be left out.
    pub skipped: usize,
    /// The first few of them, to show the user.
    pub skipped_examples: Vec<PathBuf>,
}

impl Scan {
    /// The links and special files the backup leaves out, if any.
    pub fn skipped_notice(&self) -> Option<Notice> {
        (self.skipped > 0).then(|| Notice::SkippedFiles {
            count: self.skipped,
            examples: self
                .skipped_examples
                .iter()
                .map(|path| format!("{path:?}"))
                .collect(),
        })
    }
}

/// Walk the source without reading any file: count entries, add up sizes, check every name
/// and note what will be skipped, so problems are reported before the passphrase prompt.
pub fn scan(input: &Path, max_entries: usize) -> Result<Scan> {
    let source = open_source(input)?;
    let mut scan = Scan {
        entries: 0,
        bytes: 0,
        skipped: 0,
        skipped_examples: Vec::new(),
    };
    for item in WalkDir::new(&source.absolute).follow_root_links(false) {
        let entry = item?;
        if !backed_up(&entry) {
            scan.skipped += 1;
            if scan.skipped_examples.len() < SHOWN {
                scan.skipped_examples.push(entry.into_path());
            }
            continue;
        }
        scan.entries += 1;
        if scan.entries > max_entries {
            return Err(too_many(input, max_entries));
        }
        entry_name(&entry, &source.parent)?;
        if entry.file_type().is_file() {
            scan.bytes += entry.metadata()?.len();
        }
    }
    Ok(scan)
}

pub fn create_zip(
    input: &Path,
    max_entries: usize,
    temp_dir: &Path,
    cancel: &CancelToken,
) -> Result<EncryptedReader> {
    let Source {
        meta,
        absolute,
        parent,
    } = open_source(input)?;
    let root = Dir::open_ambient_dir(
        if meta.is_dir() { &absolute } else { &parent },
        ambient_authority(),
    )?;
    // Streamed (no seeking back) into a file that never holds plaintext.
    let mut writer = ZipWriter::new_stream(EncryptedTemp::new(temp_dir)?);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut entries = 0;
    for item in WalkDir::new(&absolute).follow_root_links(false) {
        let entry = item?;
        if !backed_up(&entry) {
            continue;
        }
        entries += 1;
        if entries > max_entries {
            return Err(too_many(input, max_entries));
        }
        let name = entry_name(&entry, &parent)?;
        let path = entry.path();
        if entry.file_type().is_dir() {
            writer.add_directory(name, entry_options(options, &entry.metadata()?)?)?;
            continue;
        }
        let scoped = if meta.is_dir() {
            path.strip_prefix(&absolute)?
        } else {
            path.strip_prefix(&parent)?
        };
        let file = root
            .open(scoped)
            .map_err(|error| format!("Cannot read {path:?}: {error}"))?
            .into_std();
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(format!("Cannot back up {path:?}: it is no longer a regular file").into());
        }
        writer.start_file(name, entry_options(options.large_file(true), &metadata)?)?;
        io::copy(&mut CancelReader(&file, cancel), &mut writer)
            .map_err(|error| format!("Cannot read {path:?}: {error}"))?;
    }
    Ok(writer.finish()?.into_inner().finish()?)
}

pub fn restore(
    mut data: impl Read + Seek,
    output: &Path,
    password: Option<&str>,
    max_bytes: u64,
    legacy: bool,
    max_entries: usize,
    ctx: &Ctx,
) -> Result<()> {
    // Read the count before ZipArchive builds its in-memory directory index.
    let count = zip::unstable::read::ZipIterable::try_new(&mut data, Default::default())?.len();
    let too_many = |count: usize| -> Box<dyn std::error::Error> {
        format!(
            "The backup has {count} files and folders, more than the limit of {max_entries}. \
             Use --max-entries to allow more."
        )
        .into()
    };
    if count > max_entries {
        return Err(too_many(count));
    }
    data.rewind()?;
    let archive = ZipArchive::new(data)?;
    if archive.len() > max_entries {
        return Err(too_many(archive.len()));
    }
    let expanded = archive
        .decompressed_size()
        .map_or(0, |size| u64::try_from(size).unwrap_or(u64::MAX))
        .min(max_bytes);
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    space::require(parent, expanded, "the restored files")?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(output)
        .map_err(|error| format!("Cannot create the restore folder {output:?}: {error}"))?;
    // Own only the newly created directory. Roll it back on any extraction error.
    if let Err(error) = extract_entries(archive, output, password, max_bytes, legacy, ctx) {
        if let Err(cleanup) = fs::remove_dir_all(output) {
            return Err(format!(
                "{error}. The partial restore in {output:?} could not be removed ({cleanup}); \
                 delete it manually."
            )
            .into());
        }
        return Err(error);
    }
    Ok(())
}

/// Map a version 0.2 entry name to a relative path, as leniently as is safe.
///
/// Version 0.2 stored OS paths: backslashes from Windows, `./` from `--file .`, and
/// `../` from `--file ..`. Leading root, drive, `.` and `..` parts are dropped, as its
/// extractor did. A `..` after a real name is refused.
pub fn legacy_path(name: &str) -> std::result::Result<PathBuf, &'static str> {
    if name.contains('\0') {
        return Err("contains a NUL character");
    }
    let mut parts = Vec::new();
    for part in name.split(['/', '\\']) {
        let leading = parts.is_empty();
        let drive = part.len() == 2
            && part.as_bytes()[0].is_ascii_alphabetic()
            && part.as_bytes()[1] == b':';
        match part {
            "" | "." => {}
            ".." if leading => {}
            ".." => return Err("leaves its folder with .."),
            _ if leading && drive => {}
            _ => {
                let mut components = Path::new(part).components();
                if !matches!(
                    (components.next(), components.next()),
                    (Some(std::path::Component::Normal(normal)), None) if normal == part
                ) {
                    return Err("is not a plain file name");
                }
                parts.push(part);
            }
        }
    }
    if name.len() > 4096 || parts.len() > 64 {
        return Err("is too long or too deeply nested");
    }
    Ok(parts.iter().collect())
}

/// True if `relative` already exists under `output`, or one of its folders is a file.
fn conflicts(output: &Path, relative: &Path) -> bool {
    let mut path = output.to_path_buf();
    for part in relative {
        path.push(part);
        match path.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() && path != output.join(relative) => {}
            Ok(_) => return true,
            Err(_) => return false,
        }
    }
    false
}

fn extract_entries(
    mut archive: ZipArchive<impl Read + Seek>,
    output: &Path,
    password: Option<&str>,
    mut remaining: u64,
    legacy: bool,
    ctx: &Ctx,
) -> Result<()> {
    let _busy = Busy::new();
    let mut skipped = Vec::new();
    // Folder times are set after extraction, since adding files to a folder changes its time.
    let mut folder_times = Vec::new();
    for i in 0..archive.len() {
        ctx.cancel.check()?;
        let mut entry = match password {
            Some(s) => archive.by_index_decrypt(i, s.as_bytes())?,
            None => archive.by_index(i)?,
        };
        let name = entry.name()?.to_string();
        let relative = if legacy {
            match legacy_path(&name) {
                Ok(relative) if relative.as_os_str().is_empty() => continue,
                Ok(relative) if conflicts(output, &relative) => {
                    if !(entry.is_dir() && output.join(&relative).is_dir()) {
                        skipped.push(format!("{name:?} (conflicts with an earlier entry)"));
                    }
                    continue;
                }
                Ok(relative) => relative,
                Err(reason) => {
                    skipped.push(format!("{name:?} ({reason})"));
                    continue;
                }
            }
        } else {
            entry_path(&name)
                .map_err(|reason| format!("Unsafe path in backup {name:?}: {reason}"))?
        };
        let path: PathBuf = output.join(relative);
        if entry.is_symlink() {
            return Err(format!("Links are unsupported ({name:?})").into());
        }
        if entry.is_dir() {
            fs::create_dir_all(&path)
                .map_err(|error| format!("Cannot create {path:?}: {error}"))?;
            if let Some(time) = recorded_time(&entry) {
                folder_times.push((path, time));
            }
            continue;
        }
        let parent = path.parent().ok_or("Invalid ZIP entry")?;
        fs::create_dir_all(parent).map_err(|error| format!("Cannot create {parent:?}: {error}"))?;
        // Only an authenticated backup may mark files executable.
        let executable = !legacy && entry.unix_mode().is_some_and(|mode| mode & 0o100 != 0);
        let mut options = fs::OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .mode(if executable { 0o700 } else { 0o600 });
        if entry.size() > remaining {
            return Err("Expanded backup exceeds limit".into());
        }
        let mut target = options
            .open(&path)
            .map_err(|error| format!("Cannot create {path:?}: {error}"))?;
        let copied = io::copy(
            &mut CancelReader(
                entry.by_ref().take(remaining.saturating_add(1)),
                &ctx.cancel,
            ),
            &mut target,
        )?;
        if copied != entry.size() {
            return Err(format!("Size mismatch in backup entry {name:?}").into());
        }
        if let Some(time) = recorded_time(&entry) {
            target
                .set_modified(time)
                .map_err(|error| format!("Cannot set the time of {path:?}: {error}"))?;
        }
        remaining = remaining
            .checked_sub(copied)
            .ok_or("Expanded backup exceeds limit")?;
    }
    for (path, time) in folder_times {
        File::open(&path)
            .and_then(|folder| folder.set_modified(time))
            .map_err(|error| format!("Cannot set the time of {path:?}: {error}"))?;
    }
    if !skipped.is_empty() {
        ctx.notify(Notice::SkippedLegacyEntries {
            count: skipped.len(),
            examples: skipped.into_iter().take(SHOWN).collect(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::MAX_ENTRIES;
    #[test]
    fn restores_in_a_new_directory_only() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir(&source)?;
        fs::write(source.join("notes"), b"test")?;
        let mut archive = create_zip(
            &source,
            MAX_ENTRIES,
            &std::env::temp_dir(),
            &CancelToken::default(),
        )?;
        let limited = temp.path().join("limited");
        assert!(restore(
            &mut archive,
            &limited,
            None,
            3,
            false,
            MAX_ENTRIES,
            &crate::ctx::quiet()
        )
        .is_err());
        assert!(!limited.exists());
        let out = temp.path().join("restore");
        restore(
            &mut archive,
            &out,
            None,
            u64::MAX,
            false,
            MAX_ENTRIES,
            &crate::ctx::quiet(),
        )?;
        assert_eq!(fs::read(out.join("source/notes"))?, b"test");
        assert!(restore(
            archive,
            &out,
            None,
            u64::MAX,
            false,
            MAX_ENTRIES,
            &crate::ctx::quiet()
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn writes_dos_times_for_other_unzip_tools() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(19_782), (2024, 2, 29));
        // 1700000000 is 2023-11-14 22:13:20 UTC.
        let time = dos_time(1_700_000_000).unwrap();
        assert_eq!(
            (
                time.year(),
                time.month(),
                time.day(),
                time.hour(),
                time.minute(),
                time.second()
            ),
            (2023, 11, 14, 22, 13, 20)
        );
        assert!(dos_time(0).is_none(), "before 1980");
    }

    #[test]
    fn keeps_modification_times_and_the_executable_bit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("sub"))?;
        fs::write(source.join("script.sh"), b"#!/bin/sh\n")?;
        fs::set_permissions(source.join("script.sh"), fs::Permissions::from_mode(0o755))?;
        fs::write(source.join("sub/notes.txt"), b"notes")?;
        let times = [
            ("script.sh", 1_600_000_000),
            ("sub/notes.txt", 1_500_000_000),
            ("sub", 1_400_000_000),
        ];
        for (path, secs) in times {
            File::open(source.join(path))?.set_modified(UNIX_EPOCH + Duration::from_secs(secs))?;
        }
        let archive = create_zip(
            &source,
            MAX_ENTRIES,
            &std::env::temp_dir(),
            &CancelToken::default(),
        )?;
        let out = temp.path().join("out");
        restore(
            archive,
            &out,
            None,
            u64::MAX,
            false,
            MAX_ENTRIES,
            &crate::ctx::quiet(),
        )?;
        let restored = out.join("source");
        for (path, secs) in times {
            let modified = fs::metadata(restored.join(path))?.modified()?;
            assert_eq!(modified, UNIX_EPOCH + Duration::from_secs(secs), "{path}");
        }
        let mode = |path: &str| -> Result<u32> {
            Ok(fs::metadata(restored.join(path))?.permissions().mode() & 0o777)
        };
        assert_eq!(mode("script.sh")?, 0o700);
        assert_eq!(mode("sub/notes.txt")?, 0o600);
        Ok(())
    }

    #[test]
    fn legacy_restores_ignore_the_executable_bit() -> Result<()> {
        let mut writer = ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer.start_file("tool", SimpleFileOptions::default().unix_permissions(0o755))?;
        let temp = tempfile::tempdir()?;
        let out = temp.path().join("out");
        restore(
            writer.finish()?,
            &out,
            None,
            u64::MAX,
            true,
            MAX_ENTRIES,
            &crate::ctx::quiet(),
        )?;
        assert_eq!(
            fs::metadata(out.join("tool"))?.permissions().mode() & 0o777,
            0o600
        );
        Ok(())
    }

    #[test]
    fn skips_links_and_special_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside)?;
        fs::write(outside.join("private.txt"), b"not in the backup")?;
        fs::create_dir(&source)?;
        fs::write(source.join("real"), b"test")?;
        std::os::unix::fs::symlink("real", source.join("alias"))?;
        std::os::unix::fs::symlink(&outside, source.join("linked-folder"))?;
        let _socket = std::os::unix::net::UnixListener::bind(source.join("socket"))?;
        let found = scan(&source, MAX_ENTRIES)?;
        assert_eq!((found.entries, found.skipped), (2, 3));
        assert!(found.skipped_examples.contains(&source.join("alias")));
        let archive = create_zip(
            &source,
            MAX_ENTRIES,
            &std::env::temp_dir(),
            &CancelToken::default(),
        )?;
        let out = temp.path().join("out");
        restore(
            archive,
            &out,
            None,
            u64::MAX,
            false,
            MAX_ENTRIES,
            &crate::ctx::quiet(),
        )?;
        let restored: Vec<_> = walkdir::WalkDir::new(&out)
            .min_depth(1)
            .into_iter()
            .map(|entry| Ok(entry?.path().strip_prefix(&out)?.to_owned()))
            .collect::<Result<_>>()?;
        assert_eq!(
            restored,
            [Path::new("source"), Path::new("source/real")],
            "only the folder and the regular file are backed up"
        );
        Ok(())
    }

    fn archive(names: &[&str]) -> Result<std::io::Cursor<Vec<u8>>> {
        let mut writer = ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for name in names {
            writer.start_file(*name, SimpleFileOptions::default())?;
            io::Write::write_all(&mut writer, name.as_bytes())?;
        }
        Ok(writer.finish()?)
    }

    #[test]
    fn legacy_restore_accepts_version_0_2_names() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let out = temp.path().join("out");
        let names = [
            "docs\\file1.txt",
            "./notes.txt",
            "../up.txt",
            "/abs/root.txt",
            "C:\\win\\drive.txt",
            "a/../../escape.txt",
            "clash",
            "clash/inner.txt",
        ];
        restore(
            archive(&names)?,
            &out,
            None,
            u64::MAX,
            true,
            MAX_ENTRIES,
            &crate::ctx::quiet(),
        )?;
        for (path, content) in [
            ("docs/file1.txt", "docs\\file1.txt"),
            ("notes.txt", "./notes.txt"),
            ("up.txt", "../up.txt"),
            ("abs/root.txt", "/abs/root.txt"),
            ("win/drive.txt", "C:\\win\\drive.txt"),
            ("clash", "clash"),
        ] {
            assert_eq!(fs::read_to_string(out.join(path))?, content);
        }
        assert!(!temp.path().join("escape.txt").exists());
        assert!(!out.join("escape.txt").exists());
        let count = walkdir::WalkDir::new(&out).into_iter().count();
        assert_eq!(count, 10, "unexpected extra entries");
        Ok(())
    }

    #[test]
    fn legacy_rules_do_not_apply_to_new_backups() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let out = temp.path().join("out");
        let error = restore(
            archive(&["docs\\file1.txt"])?,
            &out,
            None,
            u64::MAX,
            false,
            MAX_ENTRIES,
            &crate::ctx::quiet(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("Unsafe path"), "{error}");
        assert!(!out.exists());
        Ok(())
    }

    #[test]
    fn new_backups_keep_names_that_linux_allows() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let names = [
            "aux.c",
            "CON",
            "notes: draft.txt",
            "what?.txt",
            "trailing.",
            "trailing ",
            "tab\tname",
        ];
        fs::create_dir_all(source.join("C:"))?;
        fs::write(source.join("C:/inner.txt"), b"drive-like folder")?;
        for name in names {
            fs::write(source.join(name), name)?;
        }
        let archive = create_zip(
            &source,
            MAX_ENTRIES,
            &std::env::temp_dir(),
            &CancelToken::default(),
        )?;
        let out = temp.path().join("out");
        restore(
            archive,
            &out,
            None,
            u64::MAX,
            false,
            MAX_ENTRIES,
            &crate::ctx::quiet(),
        )?;
        for name in names {
            assert_eq!(fs::read_to_string(out.join("source").join(name))?, name);
        }
        assert_eq!(
            fs::read(out.join("source/C:/inner.txt"))?,
            b"drive-like folder"
        );
        Ok(())
    }

    #[test]
    fn new_restores_refuse_unsafe_names() -> Result<()> {
        for name in [
            "a/../../escape.txt",
            "../up.txt",
            "/abs.txt",
            "a/./b",
            "a//b",
        ] {
            let temp = tempfile::tempdir()?;
            let out = temp.path().join("out");
            let error = restore(
                archive(&[name])?,
                &out,
                None,
                u64::MAX,
                false,
                MAX_ENTRIES,
                &crate::ctx::quiet(),
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("Unsafe path"), "{name}: {error}");
            assert!(!out.exists());
        }
        Ok(())
    }

    #[test]
    fn legacy_restore_keeps_names_that_linux_allows() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let out = temp.path().join("out");
        restore(
            archive(&["kernel/aux.c", "notes: draft.txt"])?,
            &out,
            None,
            u64::MAX,
            true,
            MAX_ENTRIES,
            &crate::ctx::quiet(),
        )?;
        assert!(out.join("kernel/aux.c").is_file());
        assert!(out.join("notes: draft.txt").is_file());
        Ok(())
    }

    fn numbered(count: usize) -> Result<std::io::Cursor<Vec<u8>>> {
        let mut writer = ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for i in 0..count {
            writer.start_file(format!("f{i}"), SimpleFileOptions::default())?;
        }
        Ok(writer.finish()?)
    }

    #[test]
    #[ignore = "creates 131,071 files; run with --release -- --ignored"]
    fn restores_across_the_zip64_entry_count_boundary() -> Result<()> {
        // Above 65,535 entries the count is only in the ZIP64 end record.
        for count in [65_535, 65_536] {
            let temp = tempfile::tempdir()?;
            let out = temp.path().join("out");
            restore(
                numbered(count)?,
                &out,
                None,
                u64::MAX,
                false,
                MAX_ENTRIES,
                &crate::ctx::quiet(),
            )?;
            assert_eq!(fs::read_dir(&out)?.count(), count);
        }
        Ok(())
    }

    #[test]
    #[ignore = "creates 65,537 files; run with --release -- --ignored"]
    fn streamed_archives_hold_more_than_65535_entries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("many");
        fs::create_dir(&source)?;
        for i in 0..65_536 {
            File::create(source.join(format!("f{i}")))?;
        }
        let archive = create_zip(&source, MAX_ENTRIES, temp.path(), &CancelToken::default())?;
        let out = temp.path().join("out");
        restore(
            archive,
            &out,
            None,
            u64::MAX,
            false,
            MAX_ENTRIES,
            &crate::ctx::quiet(),
        )?;
        assert_eq!(fs::read_dir(out.join("many"))?.count(), 65_536);
        Ok(())
    }

    #[test]
    #[ignore = "streams a 4 GiB file; run with --release -- --ignored"]
    fn streamed_archives_hold_files_over_4_gib() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let size = (4u64 << 30) + 10;
        // Sparse, so it takes no space; it reads as zeros.
        File::create(temp.path().join("big"))?.set_len(size)?;
        let archive = create_zip(
            &temp.path().join("big"),
            MAX_ENTRIES,
            temp.path(),
            &CancelToken::default(),
        )?;
        let mut archive = ZipArchive::new(archive)?;
        let mut entry = archive.by_index(0)?;
        assert_eq!(entry.size(), size);
        assert_eq!(io::copy(&mut entry, &mut io::sink())?, size);
        Ok(())
    }

    #[test]
    fn restore_enforces_the_entry_limit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let out = temp.path().join("out");
        let error = restore(
            numbered(11)?,
            &out,
            None,
            u64::MAX,
            false,
            10,
            &crate::ctx::quiet(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("--max-entries"), "{error}");
        assert!(!out.exists());
        Ok(())
    }

    #[test]
    fn scan_counts_and_checks_before_any_work() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("sub"))?;
        fs::write(source.join("a"), b"12345")?;
        fs::write(source.join("sub/b"), b"678")?;
        let found = scan(&source, MAX_ENTRIES)?;
        assert_eq!((found.entries, found.bytes), (4, 8));
        let error = scan(&source, 3).unwrap_err().to_string();
        assert!(error.contains("more than 3 files and folders"), "{error}");
        assert!(create_zip(&source, 3, &std::env::temp_dir(), &CancelToken::default()).is_err());
        Ok(())
    }

    #[test]
    fn errors_name_the_offending_path() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("deep"))?;
        fs::write(source.join("deep").join("back\\slash"), b"x")?;
        let error = create_zip(
            &source,
            MAX_ENTRIES,
            &std::env::temp_dir(),
            &CancelToken::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("deep/back\\\\slash") && error.contains("backslash"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn validates_archive_names() -> std::result::Result<(), String> {
        for name in [
            "../notes",
            "/notes",
            "a//b",
            "a/./b",
            "dir\\file",
            "nul\0byte",
        ] {
            assert!(entry_path(name).is_err(), "{name:?}");
        }
        for name in [
            "folder/notes.txt",
            "folder/",
            "CON.txt",
            "dir/file:stream",
            "file.",
        ] {
            assert!(entry_path(name).is_ok(), "{name:?}");
        }
        assert_eq!(entry_path("a/b/")?, Path::new("a/b"));
        Ok(())
    }
}
