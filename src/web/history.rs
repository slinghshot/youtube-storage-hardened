//! The job history, kept across restarts but encrypted (AES-256-GCM) under the data key that
//! only the login password unwraps. Backup names and results are never on disk in the clear.

use crate::Result;
use aes_gcm::{
    aead::{Aead, Payload},
    Aes256Gcm, KeyInit, Nonce,
};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, path::PathBuf, sync::Mutex};
use zeroize::Zeroizing;

const CONTEXT: &[u8] = b"youtube-storage history v1";
/// Entries kept; older ones are dropped.
const KEPT: usize = 200;

/// A finished job, as remembered.
#[derive(Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub created: u64,
    pub state: String,
    pub error: Option<String>,
    pub log: Vec<String>,
    /// A backup's video in the videos folder, while it is kept.
    pub video: Option<String>,
    pub size: Option<u64>,
    /// The name the file downloads as (newer entries).
    #[serde(default)]
    pub file: Option<String>,
}

pub struct History {
    path: PathBuf,
    /// None until first read with the key.
    entries: Mutex<Option<Vec<Entry>>>,
}

impl History {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            entries: Mutex::new(None),
        }
    }

    fn cipher(key: &[u8; 32]) -> Result<Aes256Gcm> {
        Aes256Gcm::new_from_slice(key).map_err(|_| "Invalid key".into())
    }

    fn read(&self, key: &[u8; 32]) -> Result<Vec<Entry>> {
        let sealed = match fs::read(&self.path) {
            Ok(sealed) => sealed,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        if sealed.len() < 12 {
            return Err("The history file is damaged".into());
        }
        let plain = Zeroizing::new(
            Self::cipher(key)?
                .decrypt(
                    Nonce::from_slice(&sealed[..12]),
                    Payload {
                        msg: &sealed[12..],
                        aad: CONTEXT,
                    },
                )
                .map_err(|_| "The history file is damaged or from another password")?,
        );
        Ok(serde_json::from_slice(&plain)?)
    }

    fn write(&self, key: &[u8; 32], entries: &[Entry]) -> Result<()> {
        let plain = Zeroizing::new(serde_json::to_vec(entries)?);
        let mut nonce = [0u8; 12];
        OsRng.fill_bytes(&mut nonce);
        let sealed = Self::cipher(key)?
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &plain,
                    aad: CONTEXT,
                },
            )
            .map_err(|_| "Encryption failed")?;
        let temp = self.path.with_extension("bin.new");
        let _ = fs::remove_file(&temp);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(&nonce)?;
        file.write_all(&sealed)?;
        file.sync_all()?;
        fs::rename(&temp, &self.path)?;
        Ok(())
    }

    /// Run `change` on the entries (read first if needed) and save them.
    fn update(&self, key: &[u8; 32], change: impl FnOnce(&mut Vec<Entry>)) -> Result<()> {
        let mut guard = self.entries.lock().unwrap();
        if guard.is_none() {
            *guard = Some(self.read(key)?);
        }
        let entries = guard.as_mut().unwrap();
        change(entries);
        self.write(key, entries)
    }

    /// Remember a finished job (replacing an older record of it), newest first.
    pub fn record(&self, key: &[u8; 32], entry: Entry) -> Result<()> {
        self.update(key, |entries| {
            entries.retain(|old| old.id != entry.id);
            entries.insert(0, entry);
            entries.truncate(KEPT);
        })
    }

    pub fn forget(&self, key: &[u8; 32], id: &str) -> Result<()> {
        self.update(key, |entries| entries.retain(|entry| entry.id != id))
    }

    pub fn entries(&self, key: &[u8; 32]) -> Result<Vec<Entry>> {
        let mut guard = self.entries.lock().unwrap();
        if guard.is_none() {
            *guard = Some(self.read(key)?);
        }
        Ok(guard.clone().unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, name: &str) -> Entry {
        Entry {
            id: id.into(),
            kind: "backup".into(),
            name: name.into(),
            created: 1,
            state: "done".into(),
            error: None,
            log: vec!["Read 32 frames (720p): no damage found.".into()],
            video: Some("abc.mp4".into()),
            size: Some(10),
            file: None,
        }
    }

    #[test]
    fn history_is_encrypted_and_survives_a_restart() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("history.bin");
        let key = [9u8; 32];
        let history = History::new(path.clone());
        history.record(&key, entry("1", "tax-returns-2025"))?;
        history.record(&key, entry("2", "photos"))?;
        history.record(&key, entry("1", "tax-returns-2025"))?;
        let raw = fs::read(&path)?;
        assert!(!raw.windows(11).any(|w| w == b"tax-returns"));
        let reopened = History::new(path.clone());
        let names: Vec<_> = reopened
            .entries(&key)?
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["tax-returns-2025", "photos"]);
        reopened.forget(&key, "2")?;
        assert_eq!(History::new(path.clone()).entries(&key)?.len(), 1);
        assert!(History::new(path).entries(&[8u8; 32]).is_err());
        Ok(())
    }
}
