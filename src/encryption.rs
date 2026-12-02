use crate::Result;
use aes_gcm::{
    aead::{Aead, AeadInPlace, KeyInit},
    Aes256Gcm, Nonce, Tag,
};
use argon2::{Algorithm, Argon2, Block, Params, Version};
use rand::{rngs::OsRng, RngCore};
use std::io::{Read, Write};
use zeroize::{Zeroize, Zeroizing};

pub const MAGIC: &[u8; 8] = b"YTSTORE2";
pub const V1_MAGIC: &[u8; 8] = b"YTSTORE1";
pub const V3_MAGIC: &[u8; 8] = b"YTSTORE3";
const SALT_SIZE: usize = 16;
const TAG_SIZE: usize = 16;
const CHUNK_SIZE: u64 = 1 << 20;
const HEADER_SIZE: u64 = MAGIC.len() as u64 + SALT_SIZE as u64;
/// YTSTORE3 header: magic, key-derivation settings (3 × u32), salt.
const V3_HEADER_SIZE: u64 = V3_MAGIC.len() as u64 + 12 + SALT_SIZE as u64;

/// Argon2id (version 0x13) settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Kdf {
    pub memory_kib: u32,
    pub iterations: u32,
    pub lanes: u32,
}

/// YTSTORE1 and YTSTORE2 keys use exactly these settings (the argon2 0.5 defaults). They
/// are spelled out so a dependency upgrade can never change existing keys.
const LEGACY_KDF: Kdf = Kdf {
    memory_kib: 19 * 1024,
    iterations: 2,
    lanes: 1,
};

/// New backups: 512 MiB and about a second on a current desktop (memory makes guessing
/// expensive on GPUs). Stored in the header, so later versions can raise it without
/// breaking old videos.
#[cfg_attr(not(test), allow(dead_code))] // Used by the v3 encoder, added in a later commit.
pub const V3_KDF: Kdf = Kdf {
    memory_kib: 512 * 1024,
    iterations: 3,
    lanes: 1,
};

impl Kdf {
    fn to_bytes(self) -> [u8; 12] {
        let mut bytes = [0; 12];
        bytes[..4].copy_from_slice(&self.memory_kib.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.iterations.to_le_bytes());
        bytes[8..].copy_from_slice(&self.lanes.to_le_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8; 12]) -> Self {
        let word = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
        Self {
            memory_kib: word(0),
            iterations: word(4),
            lanes: word(8),
        }
    }

    /// Settings a backup may ask for. Generous for real backups, but bounded so a damaged
    /// or hostile header can't demand unbounded memory (1 GiB) or time.
    fn check(self) -> Result<()> {
        let sane = (1..=4).contains(&self.lanes)
            && (1..=64).contains(&self.iterations)
            && (8 * self.lanes..=1 << 20).contains(&self.memory_kib)
            && u64::from(self.memory_kib) * u64::from(self.iterations) <= 4 << 20;
        if sane {
            Ok(())
        } else {
            Err(format!(
                "The backup asks for key derivation settings this tool doesn't accept \
                 ({} MiB, {} passes, {} lanes). The start of the video is damaged.",
                self.memory_kib / 1024,
                self.iterations,
                self.lanes
            )
            .into())
        }
    }
}

/// Fail clearly, before a passphrase prompt, if `bytes` of memory isn't available.
fn check_memory(bytes: u64) -> Result<()> {
    let available = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|info| {
            let line = info
                .lines()
                .find(|line| line.starts_with("MemAvailable:"))?;
            line.split_whitespace().nth(1)?.parse::<u64>().ok()
        });
    match available {
        Some(kib) if kib * 1024 < bytes => Err(format!(
            "Key derivation needs {} MiB of memory, but only {} MiB is available. Close other \
             programs and try again.",
            bytes >> 20,
            kib >> 10
        )
        .into()),
        _ => Ok(()),
    }
}

fn derive_key(password: &str, salt: &[u8], kdf: Kdf) -> Result<Zeroizing<[u8; 32]>> {
    let params = Params::new(kdf.memory_kib, kdf.iterations, kdf.lanes, Some(32))
        .map_err(|error| format!("Invalid key derivation settings: {error}"))?;
    let count = params.block_count();
    check_memory((count * Block::SIZE) as u64)?;
    // Reserve the working memory ourselves: a failed allocation is an error, not an abort,
    // and the memory, which depends on the passphrase, is wiped afterwards.
    let mut blocks: Vec<Block> = Vec::new();
    blocks
        .try_reserve_exact(count)
        .map_err(|_| format!("Not enough memory for key derivation ({} MiB)", count >> 10))?;
    blocks.resize(count, Block::default());
    let mut key = Zeroizing::new([0u8; 32]);
    let result = Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into_with_memory(password.as_bytes(), salt, &mut *key, &mut blocks);
    blocks.zeroize();
    result.map_err(|error| format!("Key derivation failed: {error}"))?;
    Ok(key)
}

fn cipher(password: &str, salt: &[u8], kdf: Kdf) -> Result<Aes256Gcm> {
    let key = derive_key(password, salt, kdf)?;
    Aes256Gcm::new_from_slice(&*key).map_err(|_| "Invalid encryption key".into())
}

// Each archive uses a fresh key derived from its random salt. Within that key,
// the nonce identifies the chunk, and the AAD commits to the total payload size.
fn chunk_nonce(index: u64) -> [u8; 12] {
    let mut nonce = [0; 12];
    nonce[4..].copy_from_slice(&index.to_le_bytes());
    nonce
}

fn associated_data(size: u64) -> [u8; 16] {
    let mut aad = [0; 16];
    aad[..8].copy_from_slice(MAGIC);
    aad[8..].copy_from_slice(&size.to_le_bytes());
    aad
}

/// Bytes the 1 MiB records take for a ZIP of `zip_size` bytes.
fn records_size(zip_size: u64) -> Option<u64> {
    zip_size.checked_add(zip_size.div_ceil(CHUNK_SIZE).max(1) * TAG_SIZE as u64)
}

pub fn encrypted_size(zip_size: u64) -> Result<u64> {
    records_size(zip_size)
        .and_then(|size| size.checked_add(HEADER_SIZE))
        .ok_or_else(|| "Archive is too large for the video header".into())
}

/// Encrypt `zip` as 1 MiB records, each with its own tag.
fn seal_records(
    cipher: &Aes256Gcm,
    aad: &[u8],
    mut zip: impl Read,
    zip_size: u64,
    mut output: impl Write,
) -> Result<()> {
    let mut buffer = Zeroizing::new(vec![0; CHUNK_SIZE as usize]);
    let mut remaining = zip_size;
    for index in 0..zip_size.div_ceil(CHUNK_SIZE).max(1) {
        let chunk = &mut buffer[..remaining.min(CHUNK_SIZE) as usize];
        zip.read_exact(chunk)?;
        let tag = cipher
            .encrypt_in_place_detached(&chunk_nonce(index).into(), aad, chunk)
            .map_err(|_| "Encryption failed")?;
        output.write_all(chunk)?;
        output.write_all(&tag)?;
        remaining -= chunk.len() as u64;
    }
    Ok(())
}

/// Write a YTSTORE2 stream. Replaced by `encrypt_v3` once the v3 encoder lands.
pub fn encrypt(zip: impl Read, zip_size: u64, password: &str, output: impl Write) -> Result<()> {
    let mut salt = [0; SALT_SIZE];
    OsRng.try_fill_bytes(&mut salt)?;
    encrypt_with_salt(zip, zip_size, password, &salt, output)
}

fn encrypt_with_salt(
    zip: impl Read,
    zip_size: u64,
    password: &str,
    salt: &[u8; SALT_SIZE],
    mut output: impl Write,
) -> Result<()> {
    let aad = associated_data(encrypted_size(zip_size)?);
    let cipher = cipher(password, salt, LEGACY_KDF)?;
    output.write_all(MAGIC)?;
    output.write_all(salt)?;
    seal_records(&cipher, &aad, zip, zip_size, output)
}

const WRONG_PASSPHRASE: &str =
    "Decryption failed: incorrect passphrase, or the start of the video is damaged";

/// Decrypt the records that make up the rest of the stream (`remaining` bytes).
///
/// Each cipher is tried on the first record. The first one that authenticates decrypts the
/// rest, so a later failure means damaged data, not a wrong passphrase. `on_authenticated`
/// runs once the first record (and with it the total size, which is in the associated
/// data) has been authenticated. Ciphers are derived lazily, one passphrase at a time.
fn open_records(
    mut input: impl Read,
    mut remaining: u64,
    aad: &[u8],
    ciphers: impl Iterator<Item = Result<Aes256Gcm>>,
    on_authenticated: impl FnOnce(),
    mut zip: impl Write,
) -> Result<()> {
    if remaining < TAG_SIZE as u64 {
        return Err("Missing authentication tag".into());
    }
    let mut ciphers = Some(ciphers);
    let mut on_authenticated = Some(on_authenticated);
    let records = remaining.div_ceil(CHUNK_SIZE + TAG_SIZE as u64);
    let mut buffer = Zeroizing::new(vec![0; CHUNK_SIZE as usize]);
    let mut active: Option<Aes256Gcm> = None;
    let mut index = 0;
    loop {
        let record_size = remaining.min(CHUNK_SIZE + TAG_SIZE as u64);
        let chunk_size = record_size
            .checked_sub(TAG_SIZE as u64)
            .ok_or("Incomplete encrypted record")?;
        let chunk = &mut buffer[..chunk_size as usize];
        let mut tag = Tag::default();
        input.read_exact(chunk)?;
        input.read_exact(&mut tag)?;
        let nonce = chunk_nonce(index).into();
        match &active {
            Some(cipher) => cipher
                .decrypt_in_place_detached(&nonce, aad, chunk, &tag)
                .map_err(|_| damaged(index, records))?,
            None => {
                let sealed = chunk.to_vec();
                for candidate in ciphers.take().into_iter().flatten() {
                    let candidate = candidate?;
                    chunk.copy_from_slice(&sealed);
                    if candidate
                        .decrypt_in_place_detached(&nonce, aad, chunk, &tag)
                        .is_ok()
                    {
                        active = Some(candidate);
                        break;
                    }
                }
                if active.is_none() {
                    return Err(WRONG_PASSPHRASE.into());
                }
                if let Some(hook) = on_authenticated.take() {
                    hook();
                }
            }
        }
        zip.write_all(chunk)?;
        remaining -= record_size;
        if remaining == 0 {
            return Ok(());
        }
        index += 1;
    }
}

#[cfg(test)]
fn decrypt(input: impl Read, size: u64, candidates: &[&str], zip: impl Write) -> Result<()> {
    decrypt_with(input, size, candidates, || {}, zip)
}

/// Decrypt a YTSTORE2 stream. The caller has consumed the magic; size includes the magic
/// and salt. Each candidate passphrase is tried in turn (see `open_records`).
pub fn decrypt_with(
    mut input: impl Read,
    size: u64,
    candidates: &[&str],
    on_authenticated: impl FnOnce(),
    zip: impl Write,
) -> Result<()> {
    let remaining = size
        .checked_sub(HEADER_SIZE)
        .ok_or("Invalid encrypted length")?;
    let mut salt = [0; SALT_SIZE];
    input.read_exact(&mut salt)?;
    let ciphers = candidates
        .iter()
        .map(|password| cipher(password, &salt, LEGACY_KDF));
    open_records(
        input,
        remaining,
        &associated_data(size),
        ciphers,
        on_authenticated,
        zip,
    )
}

/// The YTSTORE3 header that follows the magic: key-derivation settings and salt.
pub struct V3Header {
    kdf: Kdf,
    salt: [u8; SALT_SIZE],
}

/// Size of a YTSTORE3 stream for a ZIP of `zip_size` bytes.
#[cfg_attr(not(test), allow(dead_code))] // Used by the v3 encoder, added in a later commit.
pub fn v3_size(zip_size: u64) -> Result<u64> {
    records_size(zip_size)
        .and_then(|size| size.checked_add(V3_HEADER_SIZE))
        .ok_or_else(|| "Archive is too large".into())
}

impl V3Header {
    /// Read the header after the magic. Its settings are checked, and the memory they need
    /// confirmed, before anyone is asked for a passphrase.
    pub fn read(mut input: impl Read) -> Result<Self> {
        let mut kdf = [0; 12];
        let mut salt = [0; SALT_SIZE];
        input.read_exact(&mut kdf)?;
        input.read_exact(&mut salt)?;
        let kdf = Kdf::from_bytes(&kdf);
        kdf.check()?;
        check_memory(u64::from(kdf.memory_kib) * 1024)?;
        Ok(Self { kdf, salt })
    }

    /// The associated data: the whole header and the total stream size.
    fn aad(&self, size: u64) -> [u8; V3_HEADER_SIZE as usize + 8] {
        let mut aad = [0; V3_HEADER_SIZE as usize + 8];
        aad[..8].copy_from_slice(V3_MAGIC);
        aad[8..20].copy_from_slice(&self.kdf.to_bytes());
        aad[20..36].copy_from_slice(&self.salt);
        aad[36..].copy_from_slice(&size.to_le_bytes());
        aad
    }

    /// Decrypt the records that follow the header. `size` is the whole stream's size.
    pub fn decrypt(
        &self,
        input: impl Read,
        size: u64,
        password: &str,
        on_authenticated: impl FnOnce(),
        zip: impl Write,
    ) -> Result<()> {
        let remaining = size
            .checked_sub(V3_HEADER_SIZE)
            .ok_or("Invalid encrypted length")?;
        let cipher = std::iter::once_with(|| cipher(password, &self.salt, self.kdf));
        open_records(
            input,
            remaining,
            &self.aad(size),
            cipher,
            on_authenticated,
            zip,
        )
    }
}

/// Write a YTSTORE3 stream: magic, settings, a fresh salt, then the records.
#[allow(dead_code)] // Used by the v3 encoder, added in a later commit.
pub fn encrypt_v3(zip: impl Read, zip_size: u64, password: &str, output: impl Write) -> Result<()> {
    let mut salt = [0; SALT_SIZE];
    OsRng.try_fill_bytes(&mut salt)?;
    encrypt_v3_with(zip, zip_size, password, V3_KDF, salt, output)
}

fn encrypt_v3_with(
    zip: impl Read,
    zip_size: u64,
    password: &str,
    kdf: Kdf,
    salt: [u8; SALT_SIZE],
    mut output: impl Write,
) -> Result<()> {
    let header = V3Header { kdf, salt };
    let aad = header.aad(v3_size(zip_size)?);
    let cipher = cipher(password, &salt, kdf)?;
    output.write_all(&aad[..V3_HEADER_SIZE as usize])?;
    seal_records(&cipher, &aad, zip, zip_size, output)
}

fn damaged(index: u64, records: u64) -> Box<dyn std::error::Error> {
    format!(
        "The backup data is damaged at chunk {} of {records}. The passphrase is correct, \
         but the video changed after it was created, for example by re-encoding at a lower \
         quality. Try a higher-quality download.",
        index + 1
    )
    .into()
}

/// The caller has consumed the v1 magic and bounded the ciphertext length.
pub fn decrypt_v1(data: &[u8], password: &str) -> Result<Zeroizing<Vec<u8>>> {
    if data.len() < SALT_SIZE + 12 + TAG_SIZE {
        return Err("Encrypted data too short".into());
    }
    let cipher = cipher(password, &data[..SALT_SIZE], LEGACY_KDF)?;
    cipher
        .decrypt(
            Nonce::from_slice(&data[SALT_SIZE..SALT_SIZE + 12]),
            &data[SALT_SIZE + 12..],
        )
        .map(Zeroizing::new)
        .map_err(|_| "Decryption failed: incorrect passphrase or damaged data".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small settings so the v3 tests run fast.
    const FAST: Kdf = Kdf {
        memory_kib: 64,
        iterations: 1,
        lanes: 1,
    };
    const V3_SALT: [u8; SALT_SIZE] = *b"ytstore3-kat-slt";
    // Locks the YTSTORE3 header, associated data and record layout.
    const V3_VECTOR: &str = "595453544f524533400000000100000001000000797473746f7265332d6b61742d736c743b167c7daea886f31ddb087e6c1d6452740eb432811a40444827a29467c25d57cb227cbdb57187";

    fn v3_stream(data: &[u8], kdf: Kdf) -> Result<Vec<u8>> {
        let mut stream = Vec::new();
        encrypt_v3_with(
            data,
            data.len() as u64,
            "correct horse",
            kdf,
            V3_SALT,
            &mut stream,
        )?;
        assert_eq!(stream.len() as u64, v3_size(data.len() as u64)?);
        Ok(stream)
    }

    fn v3_open(stream: &[u8], size: u64, password: &str) -> Result<Vec<u8>> {
        assert_eq!(&stream[..8], V3_MAGIC);
        let mut input = &stream[8..];
        let header = V3Header::read(&mut input)?;
        let mut zip = Vec::new();
        header.decrypt(input, size, password, || {}, &mut zip)?;
        Ok(zip)
    }

    #[test]
    fn version_3_golden_vector() -> Result<()> {
        let stream = v3_stream(b"golden YTSTORE3 payload", FAST)?;
        assert_eq!(hex(&stream), V3_VECTOR);
        let opened = v3_open(&stream, stream.len() as u64, "correct horse")?;
        assert_eq!(opened, b"golden YTSTORE3 payload");
        Ok(())
    }

    #[test]
    fn version_3_authenticates_its_settings_size_and_data() -> Result<()> {
        let data = vec![5; CHUNK_SIZE as usize + 9];
        let stream = v3_stream(&data, FAST)?;
        let size = stream.len() as u64;
        assert_eq!(v3_open(&stream, size, "correct horse")?, data);
        let error = v3_open(&stream, size, "wrong").unwrap_err().to_string();
        assert!(error.contains("incorrect passphrase"), "{error}");
        assert!(v3_open(&stream, size - 1, "correct horse").is_err());
        // Different (still acceptable) settings in the header derive a different key.
        let mut changed = stream.clone();
        changed[12] = 2;
        assert!(v3_open(&changed, size, "correct horse").is_err());
        let mut damaged = stream.clone();
        *damaged.last_mut().unwrap() ^= 1;
        let error = v3_open(&damaged, size, "correct horse")
            .unwrap_err()
            .to_string();
        assert!(error.contains("damaged at chunk 2 of 2"), "{error}");
        Ok(())
    }

    #[test]
    fn key_derivation_settings_are_bounded() {
        assert!(V3_KDF.check().is_ok() && LEGACY_KDF.check().is_ok() && FAST.check().is_ok());
        for kdf in [
            Kdf {
                memory_kib: (1 << 20) + 1,
                ..V3_KDF
            },
            Kdf {
                memory_kib: 4,
                ..V3_KDF
            },
            Kdf {
                iterations: 0,
                ..V3_KDF
            },
            Kdf {
                iterations: 65,
                ..V3_KDF
            },
            Kdf { lanes: 0, ..V3_KDF },
            Kdf { lanes: 5, ..V3_KDF },
            Kdf {
                memory_kib: 1 << 20,
                iterations: 5,
                lanes: 1,
            },
        ] {
            let error = kdf.check().unwrap_err().to_string();
            assert!(error.contains("damaged"), "{kdf:?}: {error}");
        }
        assert_eq!(Kdf::from_bytes(&V3_KDF.to_bytes()), V3_KDF);
    }

    #[test]
    #[ignore = "times the v3 key derivation; run with --release -- --ignored --nocapture"]
    fn time_v3_key_derivation() -> Result<()> {
        let start = std::time::Instant::now();
        derive_key("timing", &V3_SALT, V3_KDF)?;
        println!("V3_KDF {V3_KDF:?}: {:?}", start.elapsed());
        Ok(())
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    // These vectors were generated with the argon2 0.5.3 defaults (Argon2id v0x13,
    // m=19456, t=2, p=1). Any change to key derivation or the record layout makes
    // existing backups unreadable, so these must never be regenerated.
    const KAT_SALT: [u8; SALT_SIZE] = *b"ytstore-kat-salt";
    const KAT_KEY: &str = "6782caedde932b6a38dbaea8084f0279e7bfd756533affadbdc3392e8229c6f0";
    const V2_VECTOR: &str =
        "595453544f524532797473746f72652d6b61742d73616c74cd8506866e633ec9f389b2903ae6c8e486e993da29ca15b54e978537c9c8b088d4c2e6740d52aa";
    const V1_VECTOR: &str =
        "797473746f72652d6b61742d73616c74797473746f7265312d6e6365128edffa99e09c55736fa03a89062d40b64a4fd54c97fd0fb3a5069853ac61bc786c5d73d6d67e";

    #[test]
    fn key_derivation_matches_known_answer() -> Result<()> {
        assert_eq!(
            hex(&*derive_key("correct horse", &KAT_SALT, LEGACY_KDF)?),
            KAT_KEY
        );
        Ok(())
    }

    #[test]
    fn version_2_golden_vector() -> Result<()> {
        let plaintext = b"golden YTSTORE2 payload";
        let mut ciphertext = Vec::new();
        encrypt_with_salt(
            &plaintext[..],
            plaintext.len() as u64,
            "correct horse",
            &KAT_SALT,
            &mut ciphertext,
        )?;
        assert_eq!(hex(&ciphertext), V2_VECTOR);
        let mut recovered = Vec::new();
        decrypt(
            &ciphertext[MAGIC.len()..],
            ciphertext.len() as u64,
            &["correct horse"],
            &mut recovered,
        )?;
        assert_eq!(recovered, plaintext);
        Ok(())
    }

    #[test]
    fn version_1_golden_vector() -> Result<()> {
        // YTSTORE1 body: salt || 12-byte nonce || AES-256-GCM ciphertext and tag, no AAD.
        let nonce = *b"ytstore1-nce";
        let ciphertext = cipher("correct horse", &KAT_SALT, LEGACY_KDF)?
            .encrypt(Nonce::from_slice(&nonce), &b"golden YTSTORE1 payload"[..])
            .map_err(|_| "Encryption failed")?;
        let body = [&KAT_SALT[..], &nonce, &ciphertext].concat();
        assert_eq!(hex(&body), V1_VECTOR);
        assert_eq!(
            &*decrypt_v1(&body, "correct horse")?,
            b"golden YTSTORE1 payload"
        );
        Ok(())
    }

    #[test]
    #[ignore = "65 MiB streaming regression, run with --release -- --ignored"]
    fn streams_larger_than_the_previous_payload_limit() -> Result<()> {
        use std::io::{Seek, SeekFrom};

        let size = 65 << 20;
        let mut encrypted = tempfile::tempfile()?;
        encrypt(
            std::io::repeat(42).take(size),
            size,
            "test-only",
            &mut encrypted,
        )?;
        let payload_size = encrypted_size(size)?;
        assert_eq!(encrypted.metadata()?.len(), payload_size);
        encrypted.seek(SeekFrom::Start(MAGIC.len() as u64))?;
        decrypt(encrypted, payload_size, &["test-only"], std::io::sink())
    }

    #[test]
    fn authenticates_multi_chunk_stream_and_total_size() -> Result<()> {
        let data = vec![42; CHUNK_SIZE as usize + 17];
        let mut ciphertext = Vec::new();
        let size = encrypted_size(data.len() as u64)?;
        encrypt(&data[..], data.len() as u64, "test-only", &mut ciphertext)?;
        assert_eq!(size, ciphertext.len() as u64);
        let mut recovered = Vec::new();
        let body = &ciphertext[MAGIC.len()..];
        decrypt(body, size, &["test-only"], &mut recovered)?;
        assert_eq!(recovered, data);
        assert!(decrypt(body, size, &["wrong"], std::io::sink()).is_err());
        assert!(decrypt(
            &body[..body.len() - 1],
            size,
            &["test-only"],
            std::io::sink()
        )
        .is_err());
        assert!(decrypt(body, size - 1, &["test-only"], std::io::sink()).is_err());
        *ciphertext.last_mut().unwrap() ^= 1;
        assert!(decrypt(
            &ciphertext[MAGIC.len()..],
            size,
            &["test-only"],
            std::io::sink()
        )
        .is_err());
        Ok(())
    }

    fn sealed(len: usize) -> Result<(Vec<u8>, u64)> {
        let data = vec![7; len];
        let mut ciphertext = Vec::new();
        encrypt(&data[..], len as u64, "right", &mut ciphertext)?;
        Ok((
            ciphertext[MAGIC.len()..].to_vec(),
            encrypted_size(len as u64)?,
        ))
    }

    #[test]
    fn damage_after_the_first_chunk_is_not_blamed_on_the_passphrase() -> Result<()> {
        let (mut body, size) = sealed(CHUNK_SIZE as usize + 100)?;
        let last = body.len() - 1;
        body[last] ^= 1;
        let error = decrypt(&body[..], size, &["right"], std::io::sink()).unwrap_err();
        assert!(
            error.to_string().contains("damaged at chunk 2 of 2"),
            "{error}"
        );
        assert!(
            error.to_string().contains("passphrase is correct"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn first_chunk_failure_mentions_the_passphrase() -> Result<()> {
        let (body, size) = sealed(100)?;
        let error = decrypt(&body[..], size, &["wrong"], std::io::sink()).unwrap_err();
        assert!(
            error.to_string().contains("incorrect passphrase"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn later_candidates_are_tried_on_the_original_ciphertext() -> Result<()> {
        let (body, size) = sealed(CHUNK_SIZE as usize + 100)?;
        let mut recovered = Vec::new();
        decrypt(
            &body[..],
            size,
            &["wrong", "also wrong", "right"],
            &mut recovered,
        )?;
        assert_eq!(recovered, vec![7; CHUNK_SIZE as usize + 100]);
        Ok(())
    }
}
