//! Immutable sorted files, and the manifest that lists them.
//!
//! A save writes the records that changed to one new file, then replaces the
//! manifest. The manifest is the only commit point: a file that it does not
//! list does not exist, and the next open deletes it. A merge writes several
//! files as one and commits the same way.
//!
//! Files are listed oldest first. A record in a later file replaces the record
//! with the same key in an earlier one.
//!
//! - [`record`]: keys and their order.
//! - [`file`](mod@file): the format of one file.
//! - [`cache`]: blocks that reads opened a short time ago.
//! - [`merge`]: which files to merge, and what a merge may drop.
//! - [`store`]: the manifest, commits and reads.
//! - [`disk`]: the file operations, so tests can cut the power at each one.

pub(crate) mod bloom;
pub(crate) mod cache;
pub(crate) mod disk;
pub(crate) mod file;
pub(crate) mod frame;
pub(crate) mod merge;
pub(crate) mod record;
pub(crate) mod store;

use std::path::Path;

use crate::storage::index_persistence::common::IndexKeyring;
use crate::storage::index_persistence::{IndexPersistenceError, Result};

/// The key version of the file at `path`, for the reports of a key change.
///
/// The outer `None` means that it is no file of a [`store`]. The inner one means
/// that it is not encrypted.
pub(crate) fn key_version_of(path: &Path) -> std::io::Result<Option<Option<u32>>> {
    const MAGIC_LEN: usize = 6;
    let mut head = [0; MAGIC_LEN + frame::HEAD_LEN];
    match std::io::Read::read_exact(&mut std::fs::File::open(path)?, &mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let (magic, block) = head.split_at(MAGIC_LEN);
    let ours = magic.starts_with(&file::MAGIC) || magic.starts_with(&store::MAGIC);
    Ok(block.first_chunk().filter(|_| ours).map(frame::key_version))
}

/// Decrypt some of the file at `path`, to show that `keyring` has its key.
pub(crate) fn check_key_of(path: &Path, keyring: &IndexKeyring) -> Result<()> {
    let missing = || IndexPersistenceError::MissingIndex {
        name: path.display().to_string(),
    };
    let disk = disk::RealDisk::new(path.parent().ok_or_else(missing)?.to_path_buf())?;
    let name = path.file_name().and_then(|name| name.to_str());
    match name.ok_or_else(missing)? {
        store::MANIFEST => store::read_manifest(&disk, Some(keyring)).map(|_| ()),
        name => {
            let number = file::file_number(name).ok_or_else(missing)?;
            file::FileReader::open(&disk, number, Some(keyring.clone())).map(|_| ())
        }
    }
}

#[cfg(test)]
mod sim_disk;
