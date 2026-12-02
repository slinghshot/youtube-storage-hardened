//! Temporary files that never hold plaintext.
//!
//! Data is sealed in 1 MiB AES-256-GCM records under a random key that exists only in this
//! process's memory, so a copy of the disk (or of the file) reveals nothing, and the data is
//! unreadable once the process ends. Files are unnamed where the filesystem allows it.
//!
//! The writer only appends: the open record stays in memory and each record is sealed
//! exactly once, so a key and nonce never encrypt two different plaintexts. A finished file
//! becomes a reader that can seek, for ZIP archives.

use aes_gcm::{aead::AeadInPlace, Aes256Gcm, KeyInit, Tag};
use rand::{rngs::OsRng, RngCore};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::FileExt,
    path::Path,
};
use zeroize::Zeroizing;

const RECORD: usize = 1 << 20;
const TAG: usize = 16;

fn nonce(index: u64) -> [u8; 12] {
    let mut nonce = [0; 12];
    nonce[4..].copy_from_slice(&index.to_le_bytes());
    nonce
}

fn tampered() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "a temporary file was changed while in use",
    )
}

/// An encrypted temporary file being written.
pub struct EncryptedTemp {
    file: File,
    cipher: Aes256Gcm,
    /// The record being filled.
    open: Zeroizing<Vec<u8>>,
    sealed: u64,
}

impl EncryptedTemp {
    /// A new, empty file in `dir`, with a fresh key.
    pub fn new(dir: &Path) -> io::Result<Self> {
        let mut key = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(&mut *key);
        let cipher =
            Aes256Gcm::new_from_slice(&*key).map_err(|_| io::Error::other("invalid key"))?;
        Ok(Self {
            file: tempfile::tempfile_in(dir)?,
            cipher,
            open: Zeroizing::new(Vec::with_capacity(RECORD)),
            sealed: 0,
        })
    }

    /// Bytes written so far.
    pub fn len(&self) -> u64 {
        self.sealed * RECORD as u64 + self.open.len() as u64
    }

    fn seal(&mut self) -> io::Result<()> {
        let mut record = Zeroizing::new(std::mem::take(&mut *self.open));
        let tag = self
            .cipher
            .encrypt_in_place_detached(&nonce(self.sealed).into(), &[], &mut record)
            .map_err(|_| io::Error::other("encryption failed"))?;
        self.file.write_all(&record)?;
        self.file.write_all(&tag)?;
        self.sealed += 1;
        record.clear();
        *self.open = std::mem::take(&mut *record);
        Ok(())
    }

    /// Seal what is left and turn the file into a reader.
    pub fn finish(mut self) -> io::Result<EncryptedReader> {
        let len = self.len();
        if !self.open.is_empty() {
            self.seal()?;
        }
        Ok(EncryptedReader {
            file: self.file,
            cipher: self.cipher,
            len,
            position: 0,
            cached: None,
            record: Zeroizing::new(Vec::with_capacity(RECORD)),
        })
    }
}

impl Write for EncryptedTemp {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let count = data.len().min(RECORD - self.open.len());
        self.open.extend_from_slice(&data[..count]);
        if self.open.len() == RECORD {
            self.seal()?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        // The open record is only sealed when full or finished, never early.
        Ok(())
    }
}

/// A finished encrypted temporary file, readable from any position.
pub struct EncryptedReader {
    file: File,
    cipher: Aes256Gcm,
    len: u64,
    position: u64,
    /// The index of the record in `record`, if any.
    cached: Option<u64>,
    record: Zeroizing<Vec<u8>>,
}

impl std::fmt::Debug for EncryptedReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the key or the cached plaintext.
        f.debug_struct("EncryptedReader")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl EncryptedReader {
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Another reader of the same file, starting at the beginning. Reads use positioned I/O,
    /// so readers don't disturb each other.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            cipher: self.cipher.clone(),
            len: self.len,
            position: 0,
            cached: None,
            record: Zeroizing::new(Vec::with_capacity(RECORD)),
        })
    }

    /// Decrypt record `index` into the cache.
    fn load(&mut self, index: u64) -> io::Result<()> {
        if self.cached == Some(index) {
            return Ok(());
        }
        self.cached = None;
        let start = index * RECORD as u64;
        let size = (self.len - start).min(RECORD as u64) as usize;
        self.record.resize(size, 0);
        let mut tag = [0u8; TAG];
        let offset = index * (RECORD + TAG) as u64;
        self.file
            .read_exact_at(&mut self.record, offset)
            .map_err(|_| tampered())?;
        self.file
            .read_exact_at(&mut tag, offset + size as u64)
            .map_err(|_| tampered())?;
        self.cipher
            .decrypt_in_place_detached(
                &nonce(index).into(),
                &[],
                &mut self.record,
                Tag::from_slice(&tag),
            )
            .map_err(|_| tampered())?;
        self.cached = Some(index);
        Ok(())
    }
}

impl Read for EncryptedReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.len || buffer.is_empty() {
            return Ok(0);
        }
        let index = self.position / RECORD as u64;
        self.load(index)?;
        let offset = (self.position % RECORD as u64) as usize;
        let count = buffer.len().min(self.record.len() - offset);
        buffer[..count].copy_from_slice(&self.record[offset..offset + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for EncryptedReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let position = match to {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.position = position;
        Ok(position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, Rng, SeedableRng};

    fn written(data: &[u8]) -> io::Result<EncryptedReader> {
        let mut temp = EncryptedTemp::new(&std::env::temp_dir())?;
        // Odd-sized writes, so records are filled across write calls.
        for chunk in data.chunks(77_777) {
            temp.write_all(chunk)?;
        }
        assert_eq!(temp.len(), data.len() as u64);
        temp.finish()
    }

    fn random(length: usize, seed: u64) -> Vec<u8> {
        let mut rng = StdRng::seed_from_u64(seed);
        (0..length).map(|_| rng.gen()).collect()
    }

    #[test]
    fn reads_back_every_size_across_record_boundaries() -> io::Result<()> {
        for length in [0, 1, RECORD - 1, RECORD, RECORD + 1, 3 * RECORD + 17] {
            let data = random(length, length as u64);
            let mut reader = written(&data)?;
            let mut back = Vec::new();
            reader.read_to_end(&mut back)?;
            assert!(back == data, "length {length}");
        }
        Ok(())
    }

    #[test]
    fn seeks_anywhere() -> io::Result<()> {
        let data = random(3 * RECORD + 500, 1);
        let mut reader = written(&data)?;
        assert_eq!(reader.len(), data.len() as u64);
        let mut rng = StdRng::seed_from_u64(2);
        let mut reads: Vec<(usize, usize)> = (0..100)
            .map(|_| {
                let start = rng.gen_range(0..data.len());
                (start, rng.gen_range(0..(data.len() - start).min(70_000)))
            })
            .collect();
        // Reads that span record boundaries, and the whole file.
        reads.extend([
            (RECORD - 10, 20),
            (2 * RECORD - 1, RECORD + 2),
            (0, data.len()),
        ]);
        for (start, length) in reads {
            reader.seek(SeekFrom::Start(start as u64))?;
            let mut slice = vec![0; length];
            reader.read_exact(&mut slice)?;
            assert!(slice == data[start..start + length]);
        }
        let mut twin = reader.try_clone()?;
        let mut head = vec![0; 1000];
        twin.read_exact(&mut head)?;
        assert_eq!(head, data[..1000]);
        assert_eq!(reader.seek(SeekFrom::End(-10))?, data.len() as u64 - 10);
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail)?;
        assert_eq!(tail, data[data.len() - 10..]);
        assert!(reader
            .seek(SeekFrom::Current(-(data.len() as i64) - 1))
            .is_err());
        Ok(())
    }

    #[test]
    fn the_file_holds_no_plaintext() -> io::Result<()> {
        let data = random(2 * RECORD, 3);
        let mut reader = written(&data)?;
        let mut raw = Vec::new();
        reader.file.seek(SeekFrom::Start(0))?;
        reader.file.read_to_end(&mut raw)?;
        assert_eq!(raw.len(), data.len() + 2 * TAG);
        for start in (0..data.len() - 64).step_by(64 * 1024) {
            let slice = &data[start..start + 64];
            assert!(!raw.windows(64).any(|window| window == slice));
        }
        Ok(())
    }

    #[test]
    fn changes_to_the_file_are_detected() -> io::Result<()> {
        let data = random(2 * RECORD + 100, 4);
        let read_all = |reader: &mut EncryptedReader| {
            let mut sink = Vec::new();
            reader.read_to_end(&mut sink)
        };
        // A flipped bit (whatever the random key made that byte).
        let mut reader = written(&data)?;
        let mut byte = [0u8; 1];
        reader.file.read_exact_at(&mut byte, RECORD as u64 + 7)?;
        reader
            .file
            .write_all_at(&[byte[0] ^ 1], RECORD as u64 + 7)?;
        assert!(read_all(&mut reader).is_err());
        // Records swapped.
        let mut reader = written(&data)?;
        let mut first = vec![0; RECORD + TAG];
        let mut second = vec![0; RECORD + TAG];
        reader.file.read_exact_at(&mut first, 0)?;
        reader
            .file
            .read_exact_at(&mut second, (RECORD + TAG) as u64)?;
        reader.file.write_all_at(&second, 0)?;
        reader.file.write_all_at(&first, (RECORD + TAG) as u64)?;
        assert!(read_all(&mut reader).is_err());
        // Cut short.
        let mut reader = written(&data)?;
        reader.file.set_len((2 * (RECORD + TAG) + 50) as u64)?;
        assert!(read_all(&mut reader).is_err());
        Ok(())
    }
}
