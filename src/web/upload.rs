//! Backup uploads: the page sends every file in one request, and the files go straight into a
//! ZIP inside an encrypted temporary file, so nothing uploaded is ever on disk in the clear.
//!
//! The request body is a sequence of entries, each a little-endian u32 header length, a JSON
//! header `{"path": "folder/file.txt", "size": 123, "mtime": 1700000000}` (mtime in seconds,
//! optional) and then `size` bytes of the file. A header length of 0 ends the upload.

use crate::{
    ctx::CancelToken,
    encrypted_temp::{EncryptedReader, EncryptedTemp},
    process::CancelReader,
    zip_utils::{entry_path, with_time},
    Result,
};
use serde::Deserialize;
use std::{
    collections::HashSet,
    io::{self, Read},
    path::Path,
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

/// Longest entry header accepted.
const MAX_HEADER: u32 = 64 * 1024;

#[derive(Deserialize)]
struct Header {
    path: String,
    size: u64,
    #[serde(default)]
    mtime: Option<i64>,
}

/// What an upload may hold.
pub struct Limits {
    pub entries: usize,
    pub bytes: u64,
}

/// An uploaded backup, ready to be encoded.
pub struct Staged {
    #[allow(dead_code)] // Encoded by backup jobs, next commit.
    pub archive: EncryptedReader,
    pub entries: usize,
    pub bytes: u64,
    /// A name for the backup: the uploaded folder's, or the single file's.
    pub name: String,
}

/// Read the framed upload from `input` into a new encrypted ZIP in `temp_dir`.
pub fn stage(
    input: impl Read,
    temp_dir: &Path,
    limits: &Limits,
    cancel: &CancelToken,
) -> Result<Staged> {
    let mut input = CancelReader(input, cancel);
    let mut writer = ZipWriter::new_stream(EncryptedTemp::new(temp_dir)?);
    let mut files = HashSet::new();
    let mut folders = HashSet::new();
    let (mut entries, mut bytes) = (0usize, 0u64);
    let mut tops = HashSet::new();
    loop {
        let mut length = [0u8; 4];
        input.read_exact(&mut length).map_err(ended)?;
        let length = u32::from_le_bytes(length);
        if length == 0 {
            break;
        }
        if length > MAX_HEADER {
            return Err("The upload is malformed".into());
        }
        let mut header = vec![0; length as usize];
        input.read_exact(&mut header).map_err(ended)?;
        let header: Header =
            serde_json::from_slice(&header).map_err(|_| "The upload is malformed")?;
        let path = &header.path;
        entry_path(path).map_err(|reason| format!("Cannot back up {path:?}: {reason}"))?;
        if path.ends_with('/') {
            return Err(format!("Cannot back up {path:?}: it is not a file").into());
        }
        // A name used twice, or both as a file and as a folder, wouldn't restore.
        let parents: Vec<&str> = path
            .match_indices('/')
            .map(|(index, _)| &path[..index])
            .collect();
        if files.contains(path.as_str())
            || folders.contains(path.as_str())
            || parents.iter().any(|parent| files.contains(*parent))
        {
            return Err(format!("{path:?} appears twice, or as both a file and a folder").into());
        }
        entries += 1 + parents
            .iter()
            .filter(|parent| !folders.contains(**parent))
            .count();
        bytes = bytes.saturating_add(header.size);
        if entries > limits.entries {
            return Err(format!(
                "The upload has more than {} files and folders. Split it into several backups.",
                limits.entries
            )
            .into());
        }
        if bytes > limits.bytes {
            return Err("The upload is larger than it said it would be".into());
        }
        folders.extend(parents.iter().map(|parent| parent.to_string()));
        files.insert(path.clone());
        tops.insert(path.split('/').next().unwrap_or_default().to_owned());
        let modified = header.mtime.and_then(|seconds| u32::try_from(seconds).ok());
        let options = with_time(
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o600)
                .large_file(true),
            modified,
        )?;
        writer.start_file(path.as_str(), options)?;
        let copied = io::copy(&mut (&mut input).take(header.size), &mut writer)?;
        if copied != header.size {
            return Err(ended(io::ErrorKind::UnexpectedEof.into()));
        }
    }
    if files.is_empty() {
        return Err("The upload holds no files".into());
    }
    let name = match (files.len(), tops.len()) {
        (_, 1) => tops.into_iter().next().unwrap_or_default(),
        _ => "files".to_owned(),
    };
    Ok(Staged {
        archive: writer.finish()?.into_inner().finish()?,
        entries,
        bytes,
        name,
    })
}

fn ended(error: io::Error) -> Box<dyn std::error::Error> {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        "The upload ended early".into()
    } else {
        error.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::ZipArchive;

    fn frame(path: &str, data: &[u8], mtime: Option<i64>) -> Vec<u8> {
        let header = serde_json::json!({ "path": path, "size": data.len(), "mtime": mtime });
        let header = serde_json::to_vec(&header).unwrap();
        let mut out = (header.len() as u32).to_le_bytes().to_vec();
        out.extend(header);
        out.extend(data);
        out
    }

    fn upload(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut body: Vec<u8> = entries
            .iter()
            .flat_map(|(path, data)| frame(path, data, Some(1_600_000_000)))
            .collect();
        body.extend([0, 0, 0, 0]);
        body
    }

    fn staged(body: &[u8]) -> Result<Staged> {
        let limits = Limits {
            entries: 100,
            bytes: 1 << 20,
        };
        stage(
            body,
            &std::env::temp_dir(),
            &limits,
            &CancelToken::default(),
        )
    }

    #[test]
    fn stages_files_into_an_archive() -> Result<()> {
        let body = upload(&[("docs/a.txt", b"alpha"), ("docs/sub/b.txt", b"beta")]);
        let staged = staged(&body)?;
        assert_eq!((staged.entries, staged.bytes), (4, 9));
        assert_eq!(staged.name, "docs");
        let mut archive = ZipArchive::new(staged.archive)?;
        let mut text = String::new();
        archive
            .by_name("docs/sub/b.txt")?
            .read_to_string(&mut text)?;
        assert_eq!(text, "beta");
        let entry = archive.by_name("docs/a.txt")?;
        assert_eq!(entry.unix_mode().map(|mode| mode & 0o777), Some(0o600));
        Ok(())
    }

    #[test]
    fn names_the_backup_after_a_single_file() -> Result<()> {
        assert_eq!(staged(&upload(&[("photo.jpg", b"x")]))?.name, "photo.jpg");
        assert_eq!(staged(&upload(&[("a", b"x"), ("b", b"y")]))?.name, "files");
        Ok(())
    }

    #[test]
    fn refuses_bad_names_and_conflicts() {
        for (entries, expected) in [
            (vec![("../escape", &b"x"[..])], "Cannot back up"),
            (vec![("/abs", &b"x"[..])], "Cannot back up"),
            (vec![("a\\b", &b"x"[..])], "backslash"),
            (vec![("dir/", &b""[..])], "not a file"),
            (vec![("a", &b"x"[..]), ("a", &b"y"[..])], "appears twice"),
            (
                vec![("a", &b"x"[..]), ("a/b", &b"y"[..])],
                "both a file and a folder",
            ),
            (
                vec![("a/b", &b"x"[..]), ("a", &b"y"[..])],
                "both a file and a folder",
            ),
        ] {
            let error = staged(&upload(&entries)).err().unwrap().to_string();
            assert!(error.contains(expected), "{entries:?}: {error}");
        }
    }

    #[test]
    fn refuses_truncated_malformed_and_oversized_uploads() {
        let body = upload(&[("a", b"hello")]);
        for cut in [3, 10, body.len() - 6, body.len() - 1] {
            let error = staged(&body[..cut]).err().unwrap().to_string();
            assert!(
                error.contains("ended early") || error.contains("malformed"),
                "{cut}: {error}"
            );
        }
        let mut huge = (MAX_HEADER + 1).to_le_bytes().to_vec();
        huge.extend([0; 16]);
        assert!(staged(&huge)
            .err()
            .unwrap()
            .to_string()
            .contains("malformed"));
        assert!(staged(&[4, 0, 0, 0, b'n', b'u', b'l', b'l']).is_err());
        assert!(staged(&[0, 0, 0, 0])
            .err()
            .unwrap()
            .to_string()
            .contains("no files"));
        let big = vec![0u8; 2 << 20];
        let error = staged(&upload(&[("big", &big)])).err().unwrap().to_string();
        assert!(error.contains("larger than"), "{error}");
        let many: Vec<String> = (0..101).map(|i| format!("f{i}")).collect();
        let entries: Vec<(&str, &[u8])> = many.iter().map(|n| (n.as_str(), &b""[..])).collect();
        let error = staged(&upload(&entries)).err().unwrap().to_string();
        assert!(error.contains("more than 100"), "{error}");
    }

    #[test]
    fn cancellation_stops_an_upload() {
        let cancel = CancelToken::default();
        cancel.cancel();
        let limits = Limits {
            entries: 10,
            bytes: 100,
        };
        let body = upload(&[("a", b"x")]);
        assert!(stage(&body[..], &std::env::temp_dir(), &limits, &cancel).is_err());
    }
}
