//! The durable record of a database's key derivation (ADR-0073 Phase 3).
//!
//! `{persistence.data_dir}/key_derivation.state` holds one line,
//! `kdf=hkdf-sha384`, next to `encryption.state`. A database with no record
//! derives its keys with HKDF-SHA256, as every database before Phase 3 did, so
//! existing databases open unchanged and earlier releases can read what the
//! `default` profile writes.
//!
//! Open resolves the KDF before it derives any key:
//! - a record: its KDF.
//! - no record, and the database is new (its index and WAL directories are
//!   missing or empty): the crypto profile's KDF. When encryption is on and
//!   the KDF is not HKDF-SHA256, open writes the record before the first key
//!   is used.
//! - no record otherwise: HKDF-SHA256.
//!
//! `enable_encryption` writes the record before its rotation ledger, so a
//! resumed enable derives the same keys.

use std::path::{Path, PathBuf};

use crate::core::error::{Result, StorageError};
use crate::crypto_profile::CryptoProfile;
use crate::encryption::KeyDerivationAlgorithm;

/// The record's file name inside `persistence.data_dir`.
pub(crate) const KEY_DERIVATION_STATE_FILENAME: &str = "key_derivation.state";

/// The record's path for a database whose index data lives in `data_dir`.
pub(crate) fn key_derivation_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(KEY_DERIVATION_STATE_FILENAME)
}

fn corrupt(detail: &str) -> crate::core::error::Error {
    StorageError::InconsistentState {
        reason: format!("key_derivation.state is corrupt: {detail}"),
    }
    .into()
}

/// Read the record. `Ok(None)` when it is absent; an error when it can't be
/// read or names an unknown KDF, because guessing would derive the wrong keys.
pub(crate) fn read_key_derivation(data_dir: &Path) -> Result<Option<KeyDerivationAlgorithm>> {
    let path = key_derivation_state_path(data_dir);
    let body = match std::fs::read_to_string(&path) {
        Ok(body) => body,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(
                StorageError::io_error(format!("failed to read {}: {e}", path.display())).into(),
            );
        }
    };
    let mut kdf = None;
    for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Some(("kdf", value)) = line.split_once('=') else {
            return Err(corrupt(&format!("unexpected line {line:?}")));
        };
        if kdf.is_some() {
            return Err(corrupt("more than one kdf line"));
        }
        kdf = Some(
            KeyDerivationAlgorithm::from_id(value)
                .ok_or_else(|| corrupt(&format!("unknown kdf {value:?}")))?,
        );
    }
    kdf.map(Some).ok_or_else(|| corrupt("no kdf line"))
}

/// Write the record durably (temp file, fsync, rename, directory fsync).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn write_key_derivation(data_dir: &Path, kdf: KeyDerivationAlgorithm) -> Result<()> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| StorageError::io_error(format!("Failed to create data dir: {e}")))?;
    crate::db::durable_write::write_durable(
        &key_derivation_state_path(data_dir),
        format!("kdf={}\n", kdf.id()).as_bytes(),
    )
}

/// True when `dir` is missing or has no entries. The lock file that open
/// creates first (Issue #4030) does not count.
fn is_missing_or_empty(dir: &Path) -> Result<bool> {
    match std::fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries {
                let name = entry
                    .map_err(|e| {
                        StorageError::io_error(format!("failed to list {}: {e}", dir.display()))
                    })?
                    .file_name();
                if name != crate::storage::dir_lock::LOCK_FILE_NAME {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => {
            Err(StorageError::io_error(format!("failed to list {}: {e}", dir.display())).into())
        }
    }
}

/// Resolve the KDF of a database at open (see the module docs).
///
/// `encrypted` is whether the database opens encrypted. Only then does a new
/// database record a KDF other than HKDF-SHA256 here; a plaintext database
/// records one when `enable_encryption` runs.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn resolve_key_derivation(
    data_dir: &Path,
    wal_dir: &Path,
    profile: CryptoProfile,
    encrypted: bool,
) -> Result<KeyDerivationAlgorithm> {
    if let Some(kdf) = read_key_derivation(data_dir)? {
        return Ok(kdf);
    }
    if !(is_missing_or_empty(data_dir)? && is_missing_or_empty(wal_dir)?) {
        return Ok(KeyDerivationAlgorithm::HkdfSha256);
    }
    let kdf = KeyDerivationAlgorithm::for_profile(profile);
    if encrypted && kdf != KeyDerivationAlgorithm::HkdfSha256 {
        write_key_derivation(data_dir, kdf)?;
    }
    Ok(kdf)
}

#[cfg(test)]
mod tests;
