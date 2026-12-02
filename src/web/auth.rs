//! The login: one password, set with `web --set-password` and changeable on the Settings
//! page.
//!
//! The state directory holds a random data key wrapped (AES-256-GCM) with a key derived from
//! the password by Argon2id at the same settings as new backups. A login is correct exactly
//! when the data key unwraps, and the unwrapped key then encrypts the job history, so a copy
//! of the disk reveals neither the history nor a fast way to test passwords.

use crate::{
    encryption::{derive_key, Kdf, V3_KDF},
    Result,
};
use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const WRAP_CONTEXT: &[u8] = b"youtube-storage login key v1";
/// The login key's Argon2id settings: those of new backups (stored in the settings file, so
/// they can change later). Unit tests use small ones to stay fast.
const LOGIN_KDF: Kdf = if cfg!(test) {
    Kdf {
        memory_kib: 64,
        iterations: 1,
        lanes: 1,
    }
} else {
    V3_KDF
};
/// How long a session lasts.
pub const SESSION: Duration = Duration::from_secs(12 * 3600);
/// Failed logins allowed within the window before logins are refused for the rest of it.
const FAILURES_ALLOWED: usize = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(10 * 60);

#[derive(Serialize, Deserialize)]
struct KdfFile {
    memory_kib: u32,
    iterations: u32,
    lanes: u32,
}

/// The settings file in the state directory (`config.json`, mode 0600).
#[derive(Serialize, Deserialize)]
pub struct ConfigFile {
    version: u32,
    kdf: KdfFile,
    salt: String,
    nonce: String,
    wrapped_key: String,
    /// Extra host names the page may be reached by, besides IP addresses, localhost and this
    /// machine's name.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

impl ConfigFile {
    /// Wrap `data_key` under `password`.
    fn new(password: &str, data_key: &[u8; 32], allowed_hosts: Vec<String>) -> Result<Self> {
        let mut salt = [0u8; 16];
        let mut nonce = [0u8; 12];
        OsRng.fill_bytes(&mut salt);
        OsRng.fill_bytes(&mut nonce);
        let wrapping = derive_key(password, &salt, LOGIN_KDF)?;
        let wrapped = Aes256Gcm::new_from_slice(&*wrapping)
            .map_err(|_| "Invalid key")?
            .encrypt(
                Nonce::from_slice(&nonce),
                aes_gcm::aead::Payload {
                    msg: data_key,
                    aad: WRAP_CONTEXT,
                },
            )
            .map_err(|_| "Encryption failed")?;
        Ok(Self {
            version: 1,
            kdf: KdfFile {
                memory_kib: LOGIN_KDF.memory_kib,
                iterations: LOGIN_KDF.iterations,
                lanes: LOGIN_KDF.lanes,
            },
            salt: hex(&salt),
            nonce: hex(&nonce),
            wrapped_key: hex(&wrapped),
            allowed_hosts,
        })
    }

    /// The data key, if `password` is right.
    fn unwrap_key(&self, password: &str) -> Result<Option<Zeroizing<[u8; 32]>>> {
        let kdf = Kdf {
            memory_kib: self.kdf.memory_kib,
            iterations: self.kdf.iterations,
            lanes: self.kdf.lanes,
        };
        kdf.check()?;
        let damaged = || "The settings file is damaged";
        let salt = unhex(&self.salt).ok_or_else(damaged)?;
        let nonce = unhex(&self.nonce).ok_or_else(damaged)?;
        let wrapped = unhex(&self.wrapped_key).ok_or_else(damaged)?;
        if nonce.len() != 12 {
            return Err(damaged().into());
        }
        let wrapping = derive_key(password, &salt, kdf)?;
        let opened = Aes256Gcm::new_from_slice(&*wrapping)
            .map_err(|_| "Invalid key")?
            .decrypt(
                Nonce::from_slice(&nonce),
                aes_gcm::aead::Payload {
                    msg: &wrapped,
                    aad: WRAP_CONTEXT,
                },
            );
        Ok(match opened {
            Ok(key) => {
                let key = Zeroizing::new(key);
                let mut data_key = Zeroizing::new([0u8; 32]);
                if key.len() != 32 {
                    return Err(damaged().into());
                }
                data_key.copy_from_slice(&key);
                Some(data_key)
            }
            Err(_) => None,
        })
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                "No login password is set. Run `youtube-storage web --set-password` first."
                    .to_string()
            } else {
                format!("Cannot read {path:?}: {error}")
            }
        })?;
        Ok(serde_json::from_str(&text).map_err(|error| format!("{path:?}: {error}"))?)
    }

    /// Replace the file atomically, readable only by its owner.
    fn save(&self, path: &Path) -> Result<()> {
        let temp = path.with_extension("json.new");
        let _ = fs::remove_file(&temp);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(serde_json::to_string_pretty(self)?.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        Ok(())
    }
}

/// Set a new login password from the command line. This makes a new data key, so the job
/// history kept under the old one is deleted.
pub fn set_password(state: &Path, password: &str) -> Result<()> {
    let config = state.join("config.json");
    let hosts = ConfigFile::load(&config)
        .map(|old| old.allowed_hosts)
        .unwrap_or_default();
    let mut data_key = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(&mut *data_key);
    ConfigFile::new(password, &data_key, hosts)?.save(&config)?;
    let _ = fs::remove_file(state.join("history.bin"));
    Ok(())
}

/// Logins, sessions and the unlocked data key, while the server runs.
pub struct Auth {
    path: PathBuf,
    config: Mutex<ConfigFile>,
    sessions: Mutex<HashMap<String, Instant>>,
    failures: Mutex<VecDeque<Instant>>,
    /// Only one password is checked at a time: each check takes 512 MiB.
    gate: tokio::sync::Semaphore,
    data_key: Mutex<Option<Zeroizing<[u8; 32]>>>,
}

/// Why a login was refused.
pub enum Refused {
    WrongPassword,
    TooManyAttempts(Duration),
    Failed(String),
}

impl Auth {
    pub fn new(path: PathBuf, config: ConfigFile) -> Self {
        Self {
            path,
            config: Mutex::new(config),
            sessions: Mutex::new(HashMap::new()),
            failures: Mutex::new(VecDeque::new()),
            gate: tokio::sync::Semaphore::new(1),
            data_key: Mutex::new(None),
        }
    }

    pub fn allowed_hosts(&self) -> Vec<String> {
        self.config.lock().unwrap().allowed_hosts.clone()
    }

    /// Wait until logins are allowed again, if they are being refused.
    fn locked_out(&self) -> Option<Duration> {
        let mut failures = self.failures.lock().unwrap();
        while failures
            .front()
            .is_some_and(|time| time.elapsed() > FAILURE_WINDOW)
        {
            failures.pop_front();
        }
        (failures.len() >= FAILURES_ALLOWED)
            .then(|| FAILURE_WINDOW.saturating_sub(failures.front().unwrap().elapsed()))
    }

    /// Check `password` (one at a time, rate-limited). Returns the data key if right.
    async fn check(&self, password: String) -> std::result::Result<Zeroizing<[u8; 32]>, Refused> {
        let password = Zeroizing::new(password);
        if let Some(wait) = self.locked_out() {
            return Err(Refused::TooManyAttempts(wait));
        }
        let _permit = self
            .gate
            .acquire()
            .await
            .map_err(|e| Refused::Failed(e.to_string()))?;
        let attempt = {
            let config = self.config.lock().unwrap();
            ConfigFile {
                version: config.version,
                kdf: KdfFile {
                    memory_kib: config.kdf.memory_kib,
                    iterations: config.kdf.iterations,
                    lanes: config.kdf.lanes,
                },
                salt: config.salt.clone(),
                nonce: config.nonce.clone(),
                wrapped_key: config.wrapped_key.clone(),
                allowed_hosts: Vec::new(),
            }
        };
        let result = tokio::task::spawn_blocking(move || {
            attempt.unwrap_key(&password).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| Refused::Failed(e.to_string()))?
        .map_err(Refused::Failed)?;
        match result {
            Some(key) => {
                self.failures.lock().unwrap().clear();
                Ok(key)
            }
            None => {
                self.failures.lock().unwrap().push_back(Instant::now());
                Err(Refused::WrongPassword)
            }
        }
    }

    /// Log in: returns a new session token.
    pub async fn login(&self, password: String) -> std::result::Result<String, Refused> {
        let key = self.check(password).await?;
        self.data_key.lock().unwrap().get_or_insert(key);
        let mut token = [0u8; 32];
        OsRng.fill_bytes(&mut token);
        let token = hex(&token);
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, expires| *expires > Instant::now());
        sessions.insert(token.clone(), Instant::now() + SESSION);
        Ok(token)
    }

    pub fn valid(&self, token: &str) -> bool {
        let sessions = self.sessions.lock().unwrap();
        sessions
            .get(token)
            .is_some_and(|expires| *expires > Instant::now())
    }

    pub fn logout(&self, token: &str) {
        self.sessions.lock().unwrap().remove(token);
    }

    /// Change the password, keeping the data key (and so the history). Every other session
    /// ends.
    pub async fn change_password(
        &self,
        token: &str,
        current: String,
        new: String,
    ) -> std::result::Result<(), Refused> {
        let key = self.check(current).await?;
        let new = Zeroizing::new(new);
        let hosts = self.allowed_hosts();
        let path = self.path.clone();
        let config = tokio::task::spawn_blocking(move || {
            let config = ConfigFile::new(&new, &key, hosts).map_err(|e| e.to_string())?;
            config.save(&path).map_err(|e| e.to_string())?;
            Ok::<_, String>(config)
        })
        .await
        .map_err(|e| Refused::Failed(e.to_string()))?
        .map_err(Refused::Failed)?;
        *self.config.lock().unwrap() = config;
        self.sessions
            .lock()
            .unwrap()
            .retain(|other, _| other == token);
        Ok(())
    }

    /// The data key, once someone has logged in since the server started.
    #[allow(dead_code)] // Used by the job history.
    pub fn data_key(&self) -> Option<Zeroizing<[u8; 32]>> {
        self.data_key.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_data_key_unwraps_only_with_the_right_password() -> Result<()> {
        let key = [7u8; 32];
        let config = ConfigFile::new("right password", &key, vec![])?;
        assert_eq!(*config.unwrap_key("right password")?.unwrap(), key);
        assert!(config.unwrap_key("wrong password")?.is_none());
        let text = serde_json::to_string(&config)?;
        assert!(!text.contains(&hex(&key)));
        Ok(())
    }

    #[test]
    fn hex_round_trips_and_rejects_garbage() {
        assert_eq!(unhex(&hex(&[0, 1, 254, 255])), Some(vec![0, 1, 254, 255]));
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
    }

    #[tokio::test]
    async fn logins_are_rate_limited_and_sessions_checked() -> Result<()> {
        let temp = tempfile::tempdir()?;
        set_password(temp.path(), "right password")?;
        let config = ConfigFile::load(&temp.path().join("config.json"))?;
        let auth = Auth::new(temp.path().join("config.json"), config);
        // Lower the window artificially by filling it with failures.
        for _ in 0..FAILURES_ALLOWED {
            auth.failures.lock().unwrap().push_back(Instant::now());
        }
        assert!(matches!(
            auth.login("right password".into()).await,
            Err(Refused::TooManyAttempts(_))
        ));
        auth.failures.lock().unwrap().clear();
        let token = auth.login("right password".into()).await.ok().unwrap();
        assert!(auth.valid(&token) && !auth.valid("nope"));
        assert!(auth.data_key().is_some());
        auth.logout(&token);
        assert!(!auth.valid(&token));
        Ok(())
    }
}
