//! One block on disk: compressed, encrypted if the database is, and checked.
//!
//! Layout: `[flags: u8][algorithm: u8][key version: u32][length: u32][payload]
//! [crc32: u32]`. `length` is the length before compression. The checksum and
//! the cipher both cover the place of the block, so a block that was moved to
//! another file or offset fails to open.

use std::cell::RefCell;
use std::path::Path;

use crate::storage::index_persistence::common::IndexKeyring;
use crate::storage::index_persistence::{IndexPersistenceError, Result};

pub(crate) const HEAD_LEN: usize = 10;
const CRC_LEN: usize = 4;
const COMPRESSED: u8 = 1;
const ENCRYPTED: u8 = 2;

/// The key version of a block that starts with `head`, or `None` if the block is
/// not encrypted.
pub(crate) fn key_version(head: &[u8; HEAD_LEN]) -> Option<u32> {
    let [flags, _, v0, v1, v2, v3, ..] = *head;
    (flags & ENCRYPTED != 0).then(|| u32::from_le_bytes([v0, v1, v2, v3]))
}

/// Where a block is.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Place {
    pub(crate) section: Section,
    /// The number of the file.
    pub(crate) file: u64,
    pub(crate) offset: u64,
}

/// What a block is for. The number is on disk.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub(crate) enum Section {
    Records = 1,
    Index = 2,
    Bloom = 3,
    Manifest = 4,
}

impl Place {
    fn to_bytes(self) -> [u8; 17] {
        let mut out = [0; 17];
        out[0] = self.section as u8;
        out[1..9].copy_from_slice(&self.file.to_le_bytes());
        out[9..].copy_from_slice(&self.offset.to_le_bytes());
        out
    }
}

fn checksum(place: Place, bytes: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&place.to_bytes());
    hasher.update(bytes);
    hasher.finalize()
}

/// What the cipher authenticates and does not hide.
fn associated(head: &[u8], place: Place) -> Vec<u8> {
    let mut data = head.to_vec();
    data.extend_from_slice(&place.to_bytes());
    data
}

/// Makes blocks. It keeps the compressor, which is slow to set up.
pub(crate) struct Sealer<'a> {
    compressor: zstd::bulk::Compressor<'static>,
    keyring: Option<&'a IndexKeyring>,
}

impl<'a> Sealer<'a> {
    pub(crate) fn new(keyring: Option<&'a IndexKeyring>) -> Result<Self> {
        Ok(Self {
            compressor: zstd::bulk::Compressor::new(1)?,
            keyring,
        })
    }

    pub(crate) fn seal(&mut self, plain: &[u8], place: Place) -> Result<Vec<u8>> {
        let length =
            u32::try_from(plain.len()).map_err(|_| IndexPersistenceError::SizeLimitExceeded {
                message: format!("a block of {} bytes is over 4 GB", plain.len()),
            })?;
        let compressed = self.compressor.compress(plain)?;
        let smaller = compressed.len() < plain.len();
        let body = if smaller { &compressed[..] } else { plain };
        let mut flags = if smaller { COMPRESSED } else { 0 };

        let key = match self.keyring {
            None => None,
            // Never fall back to plaintext in an encrypted database.
            Some(ring) => Some(ring.current().ok_or_else(|| {
                IndexPersistenceError::Serialization("the keyring has no current key".into())
            })?),
        };
        let (algorithm, version) = key.as_ref().map_or((0, 0), |(cipher, version)| {
            flags |= ENCRYPTED;
            (cipher.algorithm_id(), *version)
        });

        let mut out = Vec::with_capacity(HEAD_LEN + body.len() + CRC_LEN + 32);
        out.extend_from_slice(&[flags, algorithm]);
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        match key {
            Some((cipher, _)) => {
                let sealed = cipher
                    .encrypt(body, &associated(&out, place))
                    .map_err(|e| {
                        IndexPersistenceError::Serialization(format!("Encryption failed: {e}"))
                    })?;
                out.extend_from_slice(&sealed);
            }
            None => out.extend_from_slice(body),
        }
        let crc = checksum(place, &out);
        out.extend_from_slice(&crc.to_le_bytes());
        Ok(out)
    }
}

/// Check, decrypt and decompress one block. `path` is for error messages.
pub(crate) fn unseal(
    bytes: &[u8],
    place: Place,
    keyring: Option<&IndexKeyring>,
    path: &Path,
) -> Result<Vec<u8>> {
    let corrupted = |what: String| IndexPersistenceError::Corrupted {
        path: path.to_path_buf(),
        source: format!("{what} ({place:?})").into(),
    };
    let short = || corrupted("the block is too short".into());
    let (content, crc) = bytes.split_last_chunk::<CRC_LEN>().ok_or_else(short)?;
    let (head, body) = content.split_first_chunk::<HEAD_LEN>().ok_or_else(short)?;
    if checksum(place, content) != u32::from_le_bytes(*crc) {
        return Err(corrupted("the checksum does not match".into()));
    }
    let [flags, algorithm, v0, v1, v2, v3, l0, l1, l2, l3] = *head;
    let length = u32::from_le_bytes([l0, l1, l2, l3]) as usize;

    let decrypted;
    let body = if flags & ENCRYPTED == 0 {
        body
    } else {
        let version = u32::from_le_bytes([v0, v1, v2, v3]);
        let cipher = keyring
            .ok_or_else(|| corrupted("the file is encrypted but no key is configured".into()))?
            .cipher_for_version(version)
            .ok_or_else(|| corrupted(format!("no key of version {version} is configured")))?;
        if cipher.algorithm_id() != algorithm {
            return Err(corrupted(format!(
                "algorithm mismatch (file={algorithm}, configured={})",
                cipher.algorithm_id()
            )));
        }
        decrypted = cipher
            .decrypt(body, &associated(head, place))
            .map_err(|e| corrupted(format!("Decryption failed: {e}")))?;
        &decrypted
    };

    let plain = if flags & COMPRESSED == 0 {
        body.to_vec()
    } else {
        decompress(body, length).map_err(|e| corrupted(format!("Decompression failed: {e}")))?
    };
    if plain.len() != length {
        return Err(corrupted("the block has the wrong length".into()));
    }
    Ok(plain)
}

fn decompress(body: &[u8], length: usize) -> std::io::Result<Vec<u8>> {
    thread_local! {
        // A decompressor is slow to set up, and a read opens one small block.
        static DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> =
            const { RefCell::new(None) };
    }
    DECOMPRESSOR.with_borrow_mut(|slot| {
        let decompressor = match slot {
            Some(ready) => ready,
            None => slot.insert(zstd::bulk::Decompressor::new()?),
        };
        decompressor.decompress(body, length)
    })
}

#[cfg(test)]
mod tests;
