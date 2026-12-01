use crate::Result;
use aes_gcm::{
    aead::{Aead, AeadInPlace, KeyInit},
    Aes256Gcm, Nonce, Tag,
};
use argon2::{Algorithm, Argon2, Params, Version};
use rand::{rngs::OsRng, RngCore};
use std::io::{Read, Write};
use zeroize::Zeroizing;

pub const MAGIC: &[u8; 8] = b"YTSTORE2";
pub const V1_MAGIC: &[u8; 8] = b"YTSTORE1";
const SALT_SIZE: usize = 16;
const TAG_SIZE: usize = 16;
const CHUNK_SIZE: u64 = 1 << 20;
const HEADER_SIZE: u64 = MAGIC.len() as u64 + SALT_SIZE as u64;

// YTSTORE1 and YTSTORE2 keys use exactly these settings (the argon2 0.5 defaults).
// They are spelled out so a dependency upgrade can never change existing keys.
const KDF_MEMORY_KIB: u32 = 19 * 1024;
const KDF_ITERATIONS: u32 = 2;
const KDF_LANES: u32 = 1;

fn derive_key(password: &str, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    let params = Params::new(KDF_MEMORY_KIB, KDF_ITERATIONS, KDF_LANES, Some(32))
        .map_err(|error| format!("Invalid key derivation settings: {error}"))?;
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut *key)
        .map_err(|error| format!("Key derivation failed: {error}"))?;
    Ok(key)
}

fn cipher(password: &str, salt: &[u8]) -> Result<Aes256Gcm> {
    let key = derive_key(password, salt)?;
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

pub fn encrypted_size(zip_size: u64) -> Result<u64> {
    zip_size
        .checked_add(zip_size.div_ceil(CHUNK_SIZE).max(1) * TAG_SIZE as u64)
        .and_then(|size| size.checked_add(HEADER_SIZE))
        .ok_or_else(|| "Archive is too large for the video header".into())
}

pub fn encrypt(zip: impl Read, zip_size: u64, password: &str, output: impl Write) -> Result<()> {
    let mut salt = [0; SALT_SIZE];
    OsRng.try_fill_bytes(&mut salt)?;
    encrypt_with_salt(zip, zip_size, password, &salt, output)
}

fn encrypt_with_salt(
    mut zip: impl Read,
    zip_size: u64,
    password: &str,
    salt: &[u8; SALT_SIZE],
    mut output: impl Write,
) -> Result<()> {
    let aad = associated_data(encrypted_size(zip_size)?);
    let cipher = cipher(password, salt)?;
    output.write_all(MAGIC)?;
    output.write_all(salt)?;
    let mut buffer = Zeroizing::new(vec![0; CHUNK_SIZE as usize]);
    let mut remaining = zip_size;
    for index in 0..zip_size.div_ceil(CHUNK_SIZE).max(1) {
        let chunk = &mut buffer[..remaining.min(CHUNK_SIZE) as usize];
        zip.read_exact(chunk)?;
        let tag = cipher
            .encrypt_in_place_detached(&chunk_nonce(index).into(), &aad, chunk)
            .map_err(|_| "Encryption failed")?;
        output.write_all(chunk)?;
        output.write_all(&tag)?;
        remaining -= chunk.len() as u64;
    }
    Ok(())
}

const WRONG_PASSPHRASE: &str =
    "Decryption failed: incorrect passphrase, or the start of the video is damaged";

#[cfg(test)]
fn decrypt(input: impl Read, size: u64, candidates: &[&str], zip: impl Write) -> Result<()> {
    decrypt_with(input, size, candidates, || {}, zip)
}

/// The caller has consumed the magic. Size includes the magic and salt.
///
/// Each candidate passphrase is tried on the first record. The first one that
/// authenticates decrypts the rest, so a later failure means damaged data, not a
/// wrong passphrase. `on_authenticated` runs once the first record (and with it the
/// total size, which is in the associated data) has been authenticated.
pub fn decrypt_with(
    mut input: impl Read,
    size: u64,
    candidates: &[&str],
    on_authenticated: impl FnOnce(),
    mut zip: impl Write,
) -> Result<()> {
    let mut on_authenticated = Some(on_authenticated);
    let aad = associated_data(size);
    let mut remaining = size
        .checked_sub(HEADER_SIZE)
        .ok_or("Invalid encrypted length")?;
    if remaining < TAG_SIZE as u64 {
        return Err("Missing authentication tag".into());
    }
    let records = remaining.div_ceil(CHUNK_SIZE + TAG_SIZE as u64);
    let mut salt = [0; SALT_SIZE];
    input.read_exact(&mut salt)?;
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
                .decrypt_in_place_detached(&nonce, &aad, chunk, &tag)
                .map_err(|_| damaged(index, records))?,
            None => {
                let sealed = chunk.to_vec();
                for password in candidates {
                    chunk.copy_from_slice(&sealed);
                    let candidate = cipher(password, &salt)?;
                    if candidate
                        .decrypt_in_place_detached(&nonce, &aad, chunk, &tag)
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
    let cipher = cipher(password, &data[..SALT_SIZE])?;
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
        assert_eq!(hex(&*derive_key("correct horse", &KAT_SALT)?), KAT_KEY);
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
        let ciphertext = cipher("correct horse", &KAT_SALT)?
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
