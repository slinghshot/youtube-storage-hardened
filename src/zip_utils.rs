use crate::{constants::*, Result};
use cap_std::{ambient_authority, fs::Dir};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};
use walkdir::WalkDir;
use zip::{write::SimpleFileOptions, ZipArchive, ZipWriter};

/// Why one path component can't be stored portably, if it can't.
fn check_component(part: &str) -> std::result::Result<(), &'static str> {
    let stem = part
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if part.is_empty() {
        Err("is empty")
    } else if part.ends_with(['.', ' ']) {
        Err("ends with a dot or a space")
    } else if part.contains(['\\', ':', '<', '>', '"', '|', '?', '*']) {
        Err("contains one of \\ : < > \" | ? *")
    } else if part.chars().any(char::is_control) {
        Err("contains a control character")
    } else if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|s| {
            s.len() == 1 && s.as_bytes()[0].is_ascii_digit() || matches!(s, "¹" | "²" | "³")
        })
    }) {
        Err("is a reserved device name on Windows")
    } else {
        Ok(())
    }
}

/// Check a `/`-separated archive name. The error explains which part is unsupported.
fn portable_name(name: &str) -> std::result::Result<(), String> {
    let parts: Vec<_> = name.strip_suffix('/').unwrap_or(name).split('/').collect();
    if name.len() > 4096 || parts.len() > 64 {
        return Err("the path is too long or too deeply nested".into());
    }
    for part in parts {
        check_component(part).map_err(|reason| format!("the name {part:?} {reason}"))?;
    }
    Ok(())
}

pub fn create_zip(input: &Path) -> Result<File> {
    let meta = input.symlink_metadata()?;
    if !(meta.is_dir() || meta.is_file()) {
        return Err("Expected a regular file or directory".into());
    }
    let absolute = input.canonicalize()?;
    let parent = absolute
        .parent()
        .ok_or("Select a file or folder below the filesystem root")?;
    let root = Dir::open_ambient_dir(
        if meta.is_dir() { &absolute } else { parent },
        ambient_authority(),
    )?;
    let mut writer = ZipWriter::new(tempfile::tempfile()?);
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o600);
    for (i, item) in WalkDir::new(&absolute)
        .follow_root_links(false)
        .into_iter()
        .enumerate()
    {
        if i >= MAX_ENTRIES {
            return Err("Too many archive entries".into());
        }
        let entry = item?;
        let path = entry.path();
        let relative = path.strip_prefix(parent)?;
        let name = relative
            .to_str()
            .ok_or_else(|| format!("Cannot back up {path:?}: the name is not valid UTF-8"))?
            .replace(std::path::MAIN_SEPARATOR, "/");
        portable_name(&name).map_err(|reason| {
            format!(
                "Cannot back up {path:?}: {reason}. Backups must restore on Windows, macOS \
                 and Linux, so rename it or move it out of the folder."
            )
        })?;
        if entry.file_type().is_dir() {
            writer.add_directory(name, options)?;
            continue;
        }
        if !entry.file_type().is_file() {
            return Err(format!(
                "Cannot back up {path:?}: links and special files are not supported. \
                 Remove it or move it out of the folder."
            )
            .into());
        }
        let scoped = if meta.is_dir() {
            path.strip_prefix(&absolute)?
        } else {
            relative
        };
        let file = root
            .open(scoped)
            .map_err(|error| format!("Cannot read {path:?}: {error}"))?;
        if !file.metadata()?.is_file() {
            return Err(format!("Cannot back up {path:?}: it is no longer a regular file").into());
        }
        writer.start_file(name, options.large_file(true))?;
        io::copy(&mut &file, &mut writer)
            .map_err(|error| format!("Cannot read {path:?}: {error}"))?;
    }
    let mut file = writer.finish()?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

pub fn restore(
    mut data: impl Read + Seek,
    output: &Path,
    password: Option<&str>,
    max_bytes: u64,
) -> Result<()> {
    // Read the count before ZipArchive builds its in-memory directory index.
    if zip::unstable::read::ZipIterable::try_new(&mut data, Default::default())?.len() > MAX_ENTRIES
    {
        return Err("Too many archive entries".into());
    }
    data.rewind()?;
    let archive = ZipArchive::new(data)?;
    if archive.len() > MAX_ENTRIES {
        return Err("Too many archive entries".into());
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(output)
        .map_err(|error| format!("Cannot create the restore folder {output:?}: {error}"))?;
    // Own only the newly created directory. Roll it back on any extraction error.
    if let Err(error) = extract_entries(archive, output, password, max_bytes) {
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

fn extract_entries(
    mut archive: ZipArchive<impl Read + Seek>,
    output: &Path,
    password: Option<&str>,
    mut remaining: u64,
) -> Result<()> {
    for i in 0..archive.len() {
        let mut entry = match password {
            Some(s) => archive.by_index_decrypt(i, s.as_bytes())?,
            None => archive.by_index(i)?,
        };
        let name = entry.name()?.to_string();
        portable_name(&name)
            .map_err(|reason| format!("Unsafe path in backup {name:?}: {reason}"))?;
        let path: PathBuf = output.join(
            entry
                .enclosed_name()
                .ok_or_else(|| format!("Unsafe path in backup {name:?}"))?,
        );
        if entry.is_symlink() {
            return Err(format!("Links are unsupported ({name:?})").into());
        }
        if entry.is_dir() {
            fs::create_dir_all(&path)
                .map_err(|error| format!("Cannot create {path:?}: {error}"))?;
            continue;
        }
        let parent = path.parent().ok_or("Invalid ZIP entry")?;
        fs::create_dir_all(parent).map_err(|error| format!("Cannot create {parent:?}: {error}"))?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if entry.size() > remaining {
            return Err("Expanded backup exceeds limit".into());
        }
        let mut target = options
            .open(&path)
            .map_err(|error| format!("Cannot create {path:?}: {error}"))?;
        let copied = io::copy(
            &mut entry.by_ref().take(remaining.saturating_add(1)),
            &mut target,
        )?;
        if copied != entry.size() {
            return Err(format!("Size mismatch in backup entry {name:?}").into());
        }
        remaining = remaining
            .checked_sub(copied)
            .ok_or("Expanded backup exceeds limit")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restores_in_a_new_directory_only() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir(&source)?;
        fs::write(source.join("notes"), b"test")?;
        let archive = create_zip(&source)?;
        let limited = temp.path().join("limited");
        assert!(restore(archive.try_clone()?, &limited, None, 3).is_err());
        assert!(!limited.exists());
        let out = temp.path().join("restore");
        restore(archive.try_clone()?, &out, None, u64::MAX)?;
        assert_eq!(fs::read(out.join("source/notes"))?, b"test");
        assert!(restore(archive, &out, None, u64::MAX).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_links_in_backup() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::write(temp.path().join("real"), b"test")?;
        std::os::unix::fs::symlink("real", temp.path().join("alias"))?;
        assert!(create_zip(temp.path()).is_err());
        Ok(())
    }

    #[test]
    fn errors_name_the_offending_path() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("deep"))?;
        fs::write(source.join("deep").join("aux.c"), b"x")?;
        let error = create_zip(&source).unwrap_err().to_string();
        assert!(
            error.contains("aux.c") && error.contains("reserved device name"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn validates_portable_archive_names() {
        for name in ["../notes", "CON.txt", "/notes", "dir/file:stream", "file."] {
            assert!(portable_name(name).is_err());
        }
        assert!(portable_name("folder/notes.txt").is_ok());
    }
}
