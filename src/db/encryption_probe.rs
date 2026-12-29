//! What the encrypted files of a database say about its cipher and key
//! (Issue #4272).
//!
//! An encrypted database that `encryption enable` did not make has no
//! `encryption.state`, so nothing records its cipher. The files do: a WAL frame
//! decrypts with one cipher only, and each encrypted index file names its cipher
//! in the header. Open uses this in two steps:
//!
//! 1. [`choose_algorithm`] resolves `algorithm = "auto"`.
//! 2. [`check_key`] refuses the open when the files are there and the key reads
//!    none of them. Recovery takes an unreadable index file for a damaged one
//!    and continues without it, so a wrong key gave an empty database.

use std::path::Path;
use std::sync::Arc;

use crate::core::error::{Result, StorageError};
use crate::encryption::cipher::Cipher;
use crate::encryption::factory::{Algorithm, algorithm_from_id};
use crate::encryption::wal_encryption::decrypt_wal_payload;
use crate::storage::index_persistence::common::read_index_file;
use crate::storage::index_persistence::reencrypt::encrypted_index_files;
use crate::storage::wal::segment_reader::first_encrypted_frames;

/// The algorithm to open a database with. `configured` wins unless it is
/// `Auto`.
///
/// `Auto` takes the cipher that decrypts the oldest WAL entry that one of the
/// ciphers can read. Without one, it takes the cipher that an index file header
/// names. A new database gets the choice for this CPU.
///
/// The WAL comes first because an earlier build could open the directory with
/// the other cipher and replace the index files with an empty snapshot.
pub(crate) fn choose_algorithm(
    configured: Algorithm,
    wal_dir: &Path,
    indexes_dir: Option<&Path>,
    wal_cipher: &dyn Fn(Algorithm) -> Arc<dyn Cipher>,
) -> Algorithm {
    if configured != Algorithm::Auto {
        return configured;
    }
    let native = configured.resolve();
    let candidates = [Algorithm::Aes256Gcm, Algorithm::ChaCha20Poly1305]
        .map(|algorithm| (algorithm, wal_cipher(algorithm)));
    first_encrypted_frames(wal_dir)
        .find_map(|frame| {
            candidates
                .iter()
                .find(|(_, cipher)| decrypt_wal_payload(&frame, cipher).is_ok())
                .map(|(algorithm, _)| *algorithm)
        })
        .or_else(|| {
            // An unreadable directory fails the open in the next step.
            encrypted_index_files(indexes_dir?)
                .ok()?
                .iter()
                .find_map(|file| algorithm_from_id(file.algorithm_id))
        })
        .unwrap_or(native)
}

/// Refuses a key that reads none of the index files of its generation, unless
/// it reads the WAL.
///
/// Index files with another key version do not count: an interrupted rotation
/// leaves them, and the resume reads them with the other key. The WAL reader
/// itself refuses a segment that the key cannot read.
///
/// # Errors
///
/// `StorageError::Encryption` when there is such a file and none decrypts, or an
/// I/O error from the index directory.
pub(crate) fn check_key(
    wal_dir: &Path,
    indexes_dir: &Path,
    key_version: u32,
    wal_cipher: &Arc<dyn Cipher>,
    index_cipher: &Arc<dyn Cipher>,
) -> Result<()> {
    let files: Vec<_> = encrypted_index_files(indexes_dir)
        .map_err(|e| {
            StorageError::io_error(format!(
                "failed to read the index files in {}: {e}",
                indexes_dir.display()
            ))
        })?
        .into_iter()
        .filter(|file| file.key_version == key_version)
        .collect();
    let Some(first) = files.first() else {
        return Ok(());
    };
    if files
        .iter()
        .any(|file| read_index_file(&file.path, Some(index_cipher)).is_ok())
        || first_encrypted_frames(wal_dir)
            .any(|frame| decrypt_wal_payload(&frame, wal_cipher).is_ok())
    {
        return Ok(());
    }

    let cause = if first.algorithm_id == index_cipher.algorithm_id() {
        "The encryption key is not the key that wrote them".to_string()
    } else {
        format!(
            "They were written with {}, and this open uses {}. Set `encryption.algorithm` to \
             \"auto\" or to the cipher that wrote them",
            config_name(first.algorithm_id),
            config_name(index_cipher.algorithm_id()),
        )
    };
    Err(StorageError::Encryption(format!(
        "None of the {} encrypted index files in {} can be decrypted. {cause}. No file was changed",
        files.len(),
        indexes_dir.display(),
    ))
    .into())
}

/// The name of an algorithm id in the config file.
fn config_name(algorithm_id: u8) -> String {
    match algorithm_from_id(algorithm_id) {
        Some(Algorithm::Aes256Gcm) => "aes-256-gcm".to_string(),
        Some(Algorithm::ChaCha20Poly1305) => "chacha20-poly1305".to_string(),
        Some(Algorithm::Auto) | None => format!("an unknown algorithm (id {algorithm_id})"),
    }
}

#[cfg(test)]
mod tests;
