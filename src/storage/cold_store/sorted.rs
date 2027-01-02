//! The cold store in sorted files.
//!
//! A version is two records: the whole version, and its link. All links are next
//! to each other, so an open reads them without the content. The totals are one
//! more record, written with each batch. One batch is one file, and one commit.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bitcode::{Decode, Encode};
use parking_lot::Mutex;
use rayon::prelude::*;

use super::{ColdStore, sealed};
use crate::core::error::{Error, Result, StorageError};
use crate::core::id::{VersionId, strip_structural_tag};
use crate::core::version::{EdgeVersion, NodeVersion};
use crate::encryption::cipher::Cipher;
use crate::storage::dir_lock::DirLock;
use crate::storage::index_persistence::IndexPersistenceError;
use crate::storage::index_persistence::common::IndexKeyring;
use crate::storage::redb_cold_storage::{
    AtomicColdStorageStats, ColdRecord, ColdStorageStats, ColdTemporalExtentBounds,
};
use crate::storage::sorted_files::disk::RealDisk;
use crate::storage::sorted_files::record::{Batch, Key, Kind};
use crate::storage::sorted_files::store::SortedStore;
use crate::storage::wal::LSN;

/// Encode a batch on several threads from this size on. The default batch of a
/// flush is larger.
const PARALLEL_ENCODE: usize = 256;

/// The index manifest has the log position. This store needs none.
const NO_LSN: u64 = 0;

/// What the store knows about all of its versions.
#[derive(Clone, Debug, Default, Encode, Decode)]
struct Totals {
    nodes: u64,
    edges: u64,
    highest_sequence: Option<u64>,
    flushed_lsn: Option<u64>,
    /// [`ColdTemporalExtentBounds`], in its own format.
    extent: Vec<u8>,
}

impl Totals {
    const KEY: Key = Key::current(Kind::ColdTotals, 0);

    fn extent(&self) -> Option<ColdTemporalExtentBounds> {
        ColdTemporalExtentBounds::from_bytes(&self.extent)
    }

    fn widen(&mut self, by: &ColdTemporalExtentBounds) {
        let mut bounds = self.extent().unwrap_or_default();
        bounds.merge(by);
        self.extent = bounds.to_bytes().to_vec();
    }

    fn reach_lsn(&mut self, lsn: Option<LSN>) {
        self.flushed_lsn = self.flushed_lsn.max(lsn.map(|lsn| lsn.0));
    }
}

/// A [`ColdStore`] in sorted files. See the [module](self).
pub(crate) struct SortedColdStorage {
    store: SortedStore,
    totals: Mutex<Totals>,
    stats: AtomicColdStorageStats,
    _lock: Arc<DirLock>,
}

fn error(what: &'static str) -> impl Fn(IndexPersistenceError) -> Error {
    move |e| match e {
        IndexPersistenceError::Corrupted { .. } => {
            StorageError::corruption(format!("{what}: {e}")).into()
        }
        e => StorageError::io_error(format!("{what}: {e}")).into(),
    }
}

impl SortedColdStorage {
    /// Open the store in `dir`, or make an empty one.
    pub(crate) fn open(dir: &Path, keyring: Option<IndexKeyring>) -> Result<Self> {
        let failed = || error("Failed to open the cold tier");
        let lock = DirLock::acquire(&[dir])?;
        let disk = RealDisk::new(dir).map_err(|e| failed()(e.into()))?;
        let store = SortedStore::open(Box::new(disk), keyring).map_err(failed())?;
        let totals = match store.view().get(Totals::KEY).map_err(failed())? {
            Some(bytes) => bitcode::decode(&bytes).map_err(|e| failed()(e.into()))?,
            None if store.view().is_empty() => Totals::default(),
            None => {
                return Err(StorageError::corruption(format!(
                    "the cold tier in {} has no totals record",
                    dir.display()
                ))
                .into());
            }
        };
        let stats = AtomicColdStorageStats::new();
        stats
            .node_versions_stored
            .store(totals.nodes, Ordering::Relaxed);
        stats
            .edge_versions_stored
            .store(totals.edges, Ordering::Relaxed);
        Ok(Self {
            store,
            totals: Mutex::new(totals),
            stats,
            _lock: lock,
        })
    }

    fn get<V: ColdRecord>(&self, id: VersionId) -> Result<Option<V>> {
        let failed = || error("Failed to read a version from the cold tier");
        let key = Key::current(V::KIND, id.as_u64());
        let read = self
            .store
            .view()
            .get(key)
            .map_err(failed())
            .and_then(|bytes| {
                let Some(bytes) = bytes else {
                    return Ok(None);
                };
                #[cfg(test)]
                crate::storage::redb_cold_storage::count_cold_decode();
                self.stats
                    .bytes_read_decompressed
                    .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                V::decode(&bytes).map(Some)
            });
        if read.is_err() {
            self.stats.read_errors.fetch_add(1, Ordering::Relaxed);
        }
        read
    }

    /// Reads the link, because it is smaller than the version.
    fn contains<V: ColdRecord>(&self, id: VersionId) -> Result<bool> {
        let key = Key::current(V::LINK_KIND, id.as_u64());
        let link = self.store.view().get(key);
        Ok(link
            .map_err(error("Failed to look up a version in the cold tier"))?
            .is_some())
    }

    fn link_matches<V: ColdRecord>(&self, version: &V) -> Result<bool> {
        let key = Key::current(V::LINK_KIND, version.version_id().as_u64());
        let link = self.store.view().get(key);
        link.map_err(error("Failed to read a link from the cold tier"))?
            .map_or(Ok(false), |link| version.link_is(&link))
    }

    /// Add `versions` to `batch`. Returns how many of them are new to the store.
    fn add<V: ColdRecord>(
        &self,
        batch: &mut Batch,
        versions: &[V],
        highest: &mut Option<u64>,
        raw_bytes: &mut u64,
    ) -> Result<u64> {
        let encode = |v: &V| (v.version_id().as_u64(), v.encode(), v.to_link().encode());
        let encoded: Vec<_> = if versions.len() < PARALLEL_ENCODE {
            versions.iter().map(encode).collect()
        } else {
            versions.par_iter().map(encode).collect()
        };
        let mut ids: Vec<u64> = encoded.iter().map(|(id, ..)| *id).collect();
        for (id, version, link) in encoded {
            *raw_bytes += version.len() as u64;
            *highest = (*highest).max(Some(strip_structural_tag(id)));
            batch.put(Key::current(V::KIND, id), version);
            batch.put(Key::current(V::LINK_KIND, id), link);
        }
        ids.sort_unstable();
        ids.dedup();
        let mut new = 0;
        for id in ids {
            new += u64::from(!self.contains::<V>(VersionId::new_unchecked(id))?);
        }
        Ok(new)
    }

    fn store(
        &self,
        nodes: &[NodeVersion],
        edges: &[EdgeVersion],
        change: impl FnOnce(&mut Totals),
    ) -> Result<()> {
        let mut totals = self.totals.lock();
        let mut next = totals.clone();
        let mut batch = Batch::default();
        let mut raw_bytes = 0;
        let highest = &mut next.highest_sequence;
        next.nodes += self.add(&mut batch, nodes, highest, &mut raw_bytes)?;
        next.edges += self.add(&mut batch, edges, highest, &mut raw_bytes)?;
        if !batch.is_empty() {
            let mut bounds = ColdTemporalExtentBounds::from_versions(nodes);
            bounds.merge(&ColdTemporalExtentBounds::from_versions(edges));
            next.widen(&bounds);
        }
        change(&mut next);
        batch.put(Totals::KEY, bitcode::encode(&next));
        let size = self.store.save(batch, NO_LSN).map_err(|e| {
            self.stats.write_errors.fetch_add(1, Ordering::Relaxed);
            error("Failed to write to the cold tier")(e)
        })?;
        let stats = &self.stats;
        stats
            .node_versions_stored
            .store(next.nodes, Ordering::Relaxed);
        stats
            .edge_versions_stored
            .store(next.edges, Ordering::Relaxed);
        stats
            .bytes_written_raw
            .fetch_add(raw_bytes, Ordering::Relaxed);
        stats
            .bytes_written_compressed
            .fetch_add(size, Ordering::Relaxed);
        *totals = next;
        Ok(())
    }

    /// [`ColdStore::store_batch`], with facts that a copy takes from the store
    /// it reads.
    pub(super) fn copy_in(
        &self,
        nodes: &[NodeVersion],
        edges: &[EdgeVersion],
        lsn: Option<LSN>,
        extent: Option<ColdTemporalExtentBounds>,
    ) -> Result<()> {
        self.store(nodes, edges, |totals| {
            totals.reach_lsn(lsn);
            if let Some(extent) = extent {
                totals.widen(&extent);
            }
        })
    }

    fn visit<V: ColdRecord>(
        &self,
        kind: Kind,
        mut visit: impl FnMut(V) -> Result<()>,
    ) -> Result<()> {
        for record in self.store.view().scan(kind) {
            let record = record.map_err(error("Failed to scan the cold tier"))?;
            if let Some(bytes) = record.value {
                let version = V::decode(&bytes)?;
                // Else it could stand in for the record of another version,
                // which a read and `link_matches` find by its key.
                let id = version.version_id().as_u64();
                if record.key != Key::current(kind, id) {
                    return Err(StorageError::corruption(format!(
                        "the cold tier has version {id} under the key {:?}",
                        record.key
                    ))
                    .into());
                }
                visit(version)?;
            }
        }
        Ok(())
    }

    fn change_keys(&self, keyring: Option<IndexKeyring>) -> Result<()> {
        self.store
            .change_keys(keyring)
            .map_err(error("Failed to change the key of the cold tier"))
    }

    fn not_encrypted() -> Error {
        StorageError::InconsistentState {
            reason: "the cold tier is not encrypted".to_string(),
        }
        .into()
    }
}

impl sealed::Sealed for SortedColdStorage {}

impl ColdStore for SortedColdStorage {
    fn get_node_version(&self, id: VersionId) -> Result<Option<NodeVersion>> {
        self.stats
            .node_version_reads
            .fetch_add(1, Ordering::Relaxed);
        self.get(id)
    }

    fn get_edge_version(&self, id: VersionId) -> Result<Option<EdgeVersion>> {
        self.stats
            .edge_version_reads
            .fetch_add(1, Ordering::Relaxed);
        self.get(id)
    }

    fn contains_node_version(&self, id: VersionId) -> Result<bool> {
        self.contains::<NodeVersion>(id)
    }

    fn contains_edge_version(&self, id: VersionId) -> Result<bool> {
        self.contains::<EdgeVersion>(id)
    }

    fn store_batch(&self, nodes: &[NodeVersion], edges: &[EdgeVersion]) -> Result<()> {
        if nodes.is_empty() && edges.is_empty() {
            return Ok(());
        }
        self.store(nodes, edges, |_| {})
    }

    fn store_batch_with_lsn(
        &self,
        nodes: &[NodeVersion],
        edges: &[EdgeVersion],
        lsn: LSN,
    ) -> Result<()> {
        self.store(nodes, edges, |totals| totals.reach_lsn(Some(lsn)))
    }

    fn get_flushed_lsn(&self) -> Result<Option<LSN>> {
        Ok(self.totals.lock().flushed_lsn.map(LSN))
    }

    fn get_temporal_extent_bounds(&self) -> Result<Option<ColdTemporalExtentBounds>> {
        Ok(self.totals.lock().extent())
    }

    fn highest_version_sequence(&self) -> Result<Option<u64>> {
        Ok(self.totals.lock().highest_sequence)
    }

    fn visit_node_versions(&self, visit: &mut dyn FnMut(NodeVersion) -> Result<()>) -> Result<()> {
        self.visit(NodeVersion::KIND, visit)
    }

    fn visit_edge_versions(&self, visit: &mut dyn FnMut(EdgeVersion) -> Result<()>) -> Result<()> {
        self.visit(EdgeVersion::KIND, visit)
    }

    fn node_link_matches(&self, version: &NodeVersion) -> Result<bool> {
        self.link_matches(version)
    }

    fn edge_link_matches(&self, version: &EdgeVersion) -> Result<bool> {
        self.link_matches(version)
    }

    fn visit_links(
        &self,
        on_node: &mut dyn FnMut(NodeVersion),
        on_edge: &mut dyn FnMut(EdgeVersion),
    ) -> Result<()> {
        self.visit(NodeVersion::LINK_KIND, |link| {
            on_node(link);
            Ok(())
        })?;
        self.visit(EdgeVersion::LINK_KIND, |link| {
            on_edge(link);
            Ok(())
        })
    }

    fn stats(&self) -> ColdStorageStats {
        self.stats.snapshot()
    }

    fn maintain(&self, go_on: &dyn Fn() -> bool) -> Result<()> {
        while self
            .store
            .merge_append_only(go_on)
            .map_err(error("Failed to merge the files of the cold tier"))?
        {}
        Ok(())
    }

    fn is_encrypted(&self) -> bool {
        self.store.keyring().is_some()
    }

    fn key_version(&self) -> Option<u32> {
        self.store
            .keyring()
            .map(|keyring| keyring.current_version())
    }

    fn encrypt(&self, cipher: Arc<dyn Cipher>, key_version: u32) -> Result<()> {
        if let Some(present) = self.key_version().filter(|present| *present != key_version) {
            return Err(StorageError::InconsistentState {
                reason: format!(
                    "the cold tier has a key of version {present}, so it cannot be encrypted \
                     with a key of version {key_version}"
                ),
            }
            .into());
        }
        self.change_keys(Some(IndexKeyring::single_versioned(cipher, key_version)))
    }

    fn change_key(&self, cipher: Arc<dyn Cipher>, key_version: u32) -> Result<()> {
        if !self.is_encrypted() {
            return Err(Self::not_encrypted());
        }
        // Not a second key in the old keyring: a scan that runs now keeps its
        // files open, and needs the old key until it ends.
        self.change_keys(Some(IndexKeyring::single_versioned(cipher, key_version)))
    }

    fn decrypt(&self) -> Result<()> {
        if !self.is_encrypted() {
            return Err(Self::not_encrypted());
        }
        self.change_keys(None)
    }

    #[cfg(test)]
    fn stored_key_versions(&self) -> std::collections::BTreeSet<Option<u32>> {
        self.store.view().key_versions()
    }
}

#[cfg(test)]
mod tests;
