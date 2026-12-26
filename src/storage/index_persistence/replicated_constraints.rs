//! The unique constraints of a replica, recorded with its index snapshot
//! (Issue #4160, ADR-0083).
//!
//! A primary recovers its constraints from its own WAL. A replica cannot: the
//! applier does not write the local WAL, and a restarted replica resumes the
//! stream after the declarations. So the applier writes the constraint set to
//! this file **before** it records a resume point. The set on disk then holds
//! every declare and drop below the manifest LSN. It can hold later ones too:
//! the stream sends those again, and to apply them twice changes nothing.

#[cfg(not(target_arch = "wasm32"))]
use std::io::ErrorKind;

use bitcode::{Decode, Encode};

use super::common::load_encoded_maybe_encrypted_with_keyring;
#[cfg(not(target_arch = "wasm32"))]
use super::common::save_encoded_maybe_encrypted_with_keyring;
use super::error::{IndexPersistenceError, Result};
use super::loader::IndexPersistenceManager;
use crate::core::constraint::UniqueConstraintDescriptor;

/// Current format version of the file.
const FORMAT_VERSION: u16 = 1;

/// Maximum file size accepted on load (DoS guard).
const MAX_FILE_SIZE: u64 = 64 * 1024 * 1024;

/// The constraint set of a replica at one point of the replicated history.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub(crate) struct ReplicatedConstraints {
    version: u16,
    /// The next LSN of the **local** WAL when the set was captured. The set
    /// replaces what local records below it declare. A local record at or
    /// after it is DDL that the node ran later as a writable database, and
    /// applies on top.
    pub local_lsn: u64,
    /// Every declared constraint. Strings, because interned ids change across
    /// restarts.
    pub declared: Vec<UniqueConstraintDescriptor>,
}

impl ReplicatedConstraints {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn new(local_lsn: u64, declared: Vec<UniqueConstraintDescriptor>) -> Self {
        Self {
            version: FORMAT_VERSION,
            local_lsn,
            declared,
        }
    }
}

impl IndexPersistenceManager {
    /// Write the constraint set atomically, encrypted as the other index files.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn save_replicated_constraints(&self, set: &ReplicatedConstraints) -> Result<()> {
        self.ensure_directories()?;
        save_encoded_maybe_encrypted_with_keyring(
            set,
            &self.replicated_constraints_path(),
            self.keyring().as_ref(),
        )
    }

    /// Read the constraint set. `None` if this directory has none.
    ///
    /// # Errors
    ///
    /// Returns an error if the file is there but not readable. The caller must
    /// not go on as if there were no constraints: the node would accept
    /// duplicates once it is promoted.
    pub(crate) fn load_replicated_constraints(&self) -> Result<Option<ReplicatedConstraints>> {
        let path = self.replicated_constraints_path();
        if !path.try_exists()? {
            return Ok(None);
        }
        let set: ReplicatedConstraints = load_encoded_maybe_encrypted_with_keyring(
            &path,
            MAX_FILE_SIZE,
            "Replicated constraints",
            self.keyring().as_ref(),
        )?;
        if set.version != FORMAT_VERSION {
            return Err(IndexPersistenceError::UnsupportedVersion {
                found: set.version,
                supported: FORMAT_VERSION,
            });
        }
        Ok(Some(set))
    }

    /// Delete the constraint set, if there is one.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn remove_replicated_constraints(&self) -> std::io::Result<()> {
        match std::fs::remove_file(self.replicated_constraints_path()) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
