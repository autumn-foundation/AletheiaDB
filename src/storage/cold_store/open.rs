//! Opens the cold store of a database, and copies a redb file into sorted files.
//!
//! For the configured path `cold.redb`, the store is the directory
//! `cold.redb.sorted`. That directory exists only when the store is complete: a
//! copy is made in `cold.redb.sorted.tmp` and then renamed.
//!
//! The file `cold.redb` itself becomes a short text. An AletheiaDB that needs
//! redb refuses it. With no file there it would start an empty history.

use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::ColdStore;
use super::sorted::SortedColdStorage;
use crate::core::durable_fs::fsync_parent_dir;
use crate::core::error::{Result, StorageError};
use crate::core::version::{EdgeVersion, NodeVersion};
use crate::encryption::cipher::Cipher;
use crate::storage::durable_write::write_durable;
use crate::storage::index_persistence::common::IndexKeyring;
use crate::storage::redb_cold_storage::{ColdKeyring, RedbColdStorage, RedbConfig};
use crate::storage::wal::log_wal_diagnostic;

const REDB_MAGIC: &[u8; 9] = b"redb\x1a\x0a\xa9\x0d\x0a";
const MARKER: &str = "AletheiaDB cold tier: the history is in the directory next to this file, \
                      with the same name and \".sorted\" at the end. Keep both.\n";

/// The redb default is 1 GB, which would give back the memory that a flush
/// saves.
const REDB_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// A copy commits after this many bytes of versions in memory.
const COPY_BYTES: usize = 64 * 1024 * 1024;

/// A key, and its version.
pub(crate) type VersionedKey = (Arc<dyn Cipher>, u32);

/// The keys of an encrypted cold tier.
#[derive(Clone)]
pub(crate) struct ColdKeys {
    /// The key of the stored versions.
    pub(crate) current: VersionedKey,
    /// The new key of a key rotation that did not end.
    pub(crate) next: Option<VersionedKey>,
}

impl ColdKeys {
    fn for_sorted_files(&self) -> IndexKeyring {
        let (cipher, version) = self.current.clone();
        let keyring = IndexKeyring::single_versioned(cipher, version);
        if let Some((cipher, version)) = self.next.clone() {
            keyring.add_generation(version, cipher);
        }
        keyring
    }

    fn for_redb(&self) -> ColdKeyring {
        let (cipher, version) = self.current.clone();
        let keyring = ColdKeyring::single_versioned(cipher, version);
        if let Some((cipher, version)) = self.next.clone() {
            keyring.add_generation(version, cipher);
        }
        keyring
    }
}

/// What is at the configured path.
#[derive(Debug, PartialEq, Eq)]
enum OldFile {
    Missing,
    Redb,
    Marker,
}

impl OldFile {
    fn at(path: &Path) -> Result<Self> {
        let mut head = Vec::new();
        match fs::File::open(path) {
            Ok(file) => file.take(MARKER.len() as u64).read_to_end(&mut head)?,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::Missing),
            Err(e) => return Err(e.into()),
        };
        if head.starts_with(REDB_MAGIC) {
            Ok(Self::Redb)
        } else if head == MARKER.as_bytes() {
            Ok(Self::Marker)
        } else if head.is_empty() {
            // redb makes a new database of an empty file.
            Ok(Self::Missing)
        } else {
            Err(StorageError::corruption(format!(
                "{} is not a file of the cold tier",
                path.display()
            ))
            .into())
        }
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

/// The directory of the sorted files for the configured `path`.
pub(crate) fn sorted_dir(path: &Path) -> PathBuf {
    with_suffix(path, ".sorted")
}

/// Open the cold store that is configured at `path`.
///
/// A redb file is copied to sorted files first. With `key_change` the redb file
/// is used as it is: it can have values of two keys, and only its own code can
/// end the change. The next open copies it.
///
/// # Errors
///
/// Returns an error if the store cannot be read or written, if a key is wrong,
/// or if the marker file is there without its directory.
pub(crate) fn open_cold_store(
    path: &Path,
    keys: Option<&ColdKeys>,
    key_change: bool,
) -> Result<Arc<dyn ColdStore>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let dir = sorted_dir(path);
    let old = OldFile::at(path)?;
    if !dir.is_dir() {
        match old {
            OldFile::Missing => {}
            OldFile::Redb => {
                let config = RedbConfig::new().cache_size_bytes(REDB_CACHE_BYTES);
                let mut redb = RedbColdStorage::new(path, config)?;
                if let Some(keys) = keys {
                    redb = redb.with_cold_keyring(keys.for_redb());
                }
                if key_change {
                    return Ok(Arc::new(redb));
                }
                copy(&redb, &dir, keys)?;
            }
            OldFile::Marker => {
                return Err(StorageError::corruption(format!(
                    "the history on disk is missing: {} says that it is in {}, but there is no \
                     such directory",
                    path.display(),
                    dir.display()
                ))
                .into());
            }
        }
    }
    let keyring = keys.map(ColdKeys::for_sorted_files);
    let store = SortedColdStorage::open(&dir, keyring)?;
    if old != OldFile::Marker
        && let Err(e) = write_durable(path, MARKER.as_bytes())
    {
        // The next open tries again.
        log_wal_diagnostic(&format!(
            "could not write {}: {e}. The history is complete without it.",
            path.display()
        ));
    }
    Ok(Arc::new(store))
}

/// Copy every version of `from` into sorted files in `dir`, which appears when
/// the copy is complete.
fn copy(from: &RedbColdStorage, dir: &Path, keys: Option<&ColdKeys>) -> Result<()> {
    let staged = with_suffix(dir, ".tmp");
    match fs::remove_dir_all(&staged) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let to = SortedColdStorage::open(&staged, keys.map(ColdKeys::for_sorted_files))?;
    let mut pending = Pending::default();
    from.visit_node_versions(&mut |node| {
        pending.bytes += node.estimated_size();
        pending.nodes.push(node);
        pending.store_if_large(&to)
    })?;
    from.visit_edge_versions(&mut |edge| {
        pending.bytes += edge.estimated_size();
        pending.edges.push(edge);
        pending.store_if_large(&to)
    })?;
    to.copy_in(
        &pending.nodes,
        &pending.edges,
        from.get_flushed_lsn()?,
        from.get_temporal_extent_bounds()?,
    )?;
    to.maintain(&|| true)?;

    let (read, written) = (from.stats(), to.stats());
    if (read.node_versions_stored, read.edge_versions_stored)
        != (written.node_versions_stored, written.edge_versions_stored)
    {
        return Err(StorageError::corruption(format!(
            "the copy of the cold tier is not complete: {} of {} node versions and {} of {} edge \
             versions",
            written.node_versions_stored,
            read.node_versions_stored,
            written.edge_versions_stored,
            read.edge_versions_stored
        ))
        .into());
    }
    // Windows does not rename a directory with open files.
    drop(to);
    fs::rename(&staged, dir)?;
    fsync_parent_dir(dir);
    Ok(())
}

#[derive(Default)]
struct Pending {
    nodes: Vec<NodeVersion>,
    edges: Vec<EdgeVersion>,
    bytes: usize,
}

impl Pending {
    fn store_if_large(&mut self, to: &SortedColdStorage) -> Result<()> {
        if self.bytes < COPY_BYTES {
            return Ok(());
        }
        let full = std::mem::take(self);
        to.store_batch(&full.nodes, &full.edges)
    }
}

#[cfg(test)]
mod tests;
