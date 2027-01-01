//! The store behind the cold tier: old versions on disk (ADR-0094).
//!
//! [`ColdStore`] is what the tier needs from a store. A database uses
//! `SortedColdStorage`, which keeps versions in sorted files.
//! [`RedbColdStorage`](crate::storage::redb_cold_storage::RedbColdStorage) is the
//! store before it. The `open` module copies a redb file to sorted files.

mod changes;
pub(crate) mod open;
pub(crate) mod sorted;
#[cfg(test)]
mod testing;

use std::sync::Arc;

use crate::core::error::Result;
use crate::core::id::VersionId;
use crate::core::version::{EdgeVersion, NodeVersion};
use crate::encryption::cipher::Cipher;
use crate::storage::redb_cold_storage::{ColdStorageStats, ColdTemporalExtentBounds};
use crate::storage::wal::LSN;

/// Only the stores of this crate implement [`ColdStore`], so that it can get new
/// methods.
pub(crate) mod sealed {
    pub trait Sealed {}
}

/// A store for the versions that left memory.
///
/// A version is found by its version ID. A version that is stored again replaces
/// the one before. Each `store_*` method is atomic and durable when it returns.
pub trait ColdStore: sealed::Sealed + Send + Sync {
    /// The node version `id`, or `None` if it is not in the store.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    fn get_node_version(&self, id: VersionId) -> Result<Option<NodeVersion>>;

    /// The edge version `id`, or `None` if it is not in the store.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    fn get_edge_version(&self, id: VersionId) -> Result<Option<EdgeVersion>>;

    /// Whether the store has the node version `id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    fn contains_node_version(&self, id: VersionId) -> Result<bool>;

    /// Whether the store has the edge version `id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    fn contains_edge_version(&self, id: VersionId) -> Result<bool>;

    /// Store versions in one commit.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails. Nothing is stored then.
    fn store_batch(&self, nodes: &[NodeVersion], edges: &[EdgeVersion]) -> Result<()>;

    /// [`store_batch`](Self::store_batch), and record in the same commit that
    /// the log up to `lsn` is in the store. The recorded LSN never goes back.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails. Nothing is stored then.
    fn store_batch_with_lsn(
        &self,
        nodes: &[NodeVersion],
        edges: &[EdgeVersion],
        lsn: LSN,
    ) -> Result<()>;

    /// Store one node version.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails.
    fn store_node_version(&self, version: &NodeVersion) -> Result<()> {
        self.store_batch(std::slice::from_ref(version), &[])
    }

    /// Store one edge version.
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails.
    fn store_edge_version(&self, version: &EdgeVersion) -> Result<()> {
        self.store_batch(&[], std::slice::from_ref(version))
    }

    /// The highest LSN that [`store_batch_with_lsn`](Self::store_batch_with_lsn)
    /// recorded.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    fn get_flushed_lsn(&self) -> Result<Option<LSN>>;

    /// Bounds on the times of all versions ever stored, or `None` if there are
    /// none.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    fn get_temporal_extent_bounds(&self) -> Result<Option<ColdTemporalExtentBounds>>;

    /// The highest generator sequence of the stored version IDs. A structural
    /// version counts without its tag.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    fn highest_version_sequence(&self) -> Result<Option<u64>>;

    /// Visit every node version, in the order of the version IDs. Ends at the
    /// first error of the callback.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read, or the error of the callback.
    fn visit_node_versions(&self, visit: &mut dyn FnMut(NodeVersion) -> Result<()>) -> Result<()>;

    /// Edge form of [`visit_node_versions`](Self::visit_node_versions).
    ///
    /// # Errors
    ///
    /// The same as [`visit_node_versions`](Self::visit_node_versions).
    fn visit_edge_versions(&self, visit: &mut dyn FnMut(EdgeVersion) -> Result<()>) -> Result<()>;

    /// `true` if the stored link of `version` is the one that its record gives.
    ///
    /// An open fills the temporal indexes from the links and does not read the
    /// records, so a link that differs changes what a read finds. A missing link
    /// does not match.
    ///
    /// # Errors
    ///
    /// Returns an error if the link cannot be read or decoded.
    fn node_link_matches(&self, version: &NodeVersion) -> Result<bool>;

    /// Edge form of [`node_link_matches`](Self::node_link_matches).
    ///
    /// # Errors
    ///
    /// Returns an error if the link cannot be read or decoded.
    fn edge_link_matches(&self, version: &EdgeVersion) -> Result<bool>;

    /// Visit the link of every node version, then of every edge version. A link
    /// is a version with no properties and no provenance, so this is much faster
    /// than a visit of the versions.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read, or if a link is stored under
    /// the key of another version. The callbacks have then seen the links before
    /// it.
    fn visit_links(
        &self,
        on_node: &mut dyn FnMut(NodeVersion),
        on_edge: &mut dyn FnMut(EdgeVersion),
    ) -> Result<()>;

    /// Counters of this store.
    fn stats(&self) -> ColdStorageStats;

    /// Do the background work that the stores since the last call left behind.
    /// It asks `go_on` often, and ends early when that says no.
    ///
    /// # Errors
    ///
    /// Returns an error if the work fails. No version is lost then.
    fn maintain(&self, go_on: &dyn Fn() -> bool) -> Result<()> {
        let _ = go_on;
        Ok(())
    }

    /// Whether new versions are encrypted.
    fn is_encrypted(&self) -> bool;

    /// The version of the key for new versions, or `None` if they are plaintext.
    fn key_version(&self) -> Option<u32>;

    /// Encrypt a plaintext store, and each version stored later. After a crash,
    /// open the store with the same key and call it again.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be written, or if it has a key of
    /// another version.
    fn encrypt(&self, cipher: Arc<dyn Cipher>, key_version: u32) -> Result<()>;

    /// Move an encrypted store to a new key, and forget the old one. After a
    /// crash, open the store with both keys and call it again.
    ///
    /// # Errors
    ///
    /// Returns an error if the store is not encrypted or cannot be written.
    fn change_key(&self, cipher: Arc<dyn Cipher>, key_version: u32) -> Result<()>;

    /// Decrypt the store, and store each later version as plaintext. After a
    /// crash, open the store with the same key and call it again.
    ///
    /// # Errors
    ///
    /// Returns an error if the store is not encrypted or cannot be written.
    fn decrypt(&self) -> Result<()>;

    /// The redb store itself, for its fault injection.
    #[cfg(test)]
    fn as_redb(&self) -> &crate::storage::redb_cold_storage::RedbColdStorage {
        unimplemented!("only for redb")
    }

    /// The key version of each part of the store, `None` for plaintext.
    #[cfg(test)]
    fn stored_key_versions(&self) -> std::collections::BTreeSet<Option<u32>> {
        unimplemented!("only for sorted files")
    }
}
