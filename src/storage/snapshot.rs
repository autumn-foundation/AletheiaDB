//! MVCC Snapshot Isolation for Checkpointing
//!
//! This module provides snapshot isolation for checkpoint operations, preventing
//! fuzzy checkpointing (mixed state from different LSNs) that can lead to data
//! corruption.
//!
//! # Problem Statement
//!
//! Without snapshot isolation, iterating over CurrentStorage/HistoricalStorage
//! during checkpointing sees concurrent modifications, resulting in:
//! - Mixed state from different transaction times
//! - Inconsistent checkpoint data
//! - Data corruption on WAL replay
//!
//! # Solution
//!
//! Arc-based Copy-on-Write (COW) snapshots:
//! - Capture consistent point-in-time view at checkpoint LSN
//! - Use Arc references to avoid full clones (memory efficient)
//! - Isolate iteration from concurrent writes
//! - Enable streaming persistence (no Vec allocation)
//!
//! # Usage
//!
//! ```ignore
//! // Create snapshot at specific LSN
//! let snapshot = current.create_snapshot(lsn);
//!
//! // Iterate over snapshot (isolated from concurrent writes)
//! for node in snapshot.iter_nodes() {
//!     // Stream to disk without loading entire DB into memory
//!     persist_node(&node)?;
//! }
//! ```

#[cfg(not(target_arch = "wasm32"))]
use crate::core::error::Result;
use crate::core::graph::{Edge, Node};
#[cfg(not(target_arch = "wasm32"))]
use crate::core::id::VersionId;
use crate::core::version::{EdgeVersion, NodeVersion};
#[cfg(not(target_arch = "wasm32"))]
use crate::storage::tiered_storage::TieredStorage;
use crate::storage::wal::LSN;
#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::OnceLock;

/// Snapshot of CurrentStorage at a specific LSN.
///
/// Uses Arc-based COW to provide snapshot isolation without
/// full data clones. Memory overhead is significantly reduced by
/// sharing a single contiguous block of heap memory per collection.
///
/// # Isolation Guarantee
///
/// Once created, the snapshot reflects the exact state at the
/// snapshot LSN. Concurrent writes to CurrentStorage do NOT
/// affect this snapshot's iteration.
#[derive(Debug, Clone)]
pub struct CurrentStorageSnapshot {
    /// LSN at which snapshot was taken
    lsn: LSN,
    /// Contiguous block of nodes shared via Arc for cache locality.
    nodes: Arc<Vec<Node>>,
    /// Contiguous block of edges shared via Arc for cache locality.
    edges: Arc<Vec<Edge>>,
}

impl CurrentStorageSnapshot {
    /// Create a new snapshot from collected node and edge references.
    ///
    /// # Arguments
    ///
    /// * `lsn` - LSN at which snapshot was taken
    /// * `nodes` - Arc reference to a vector of nodes at snapshot time
    /// * `edges` - Arc reference to a vector of edges at snapshot time
    pub fn new(lsn: LSN, nodes: Arc<Vec<Node>>, edges: Arc<Vec<Edge>>) -> Self {
        Self { lsn, nodes, edges }
    }

    /// Get nodes as a slice (for testing/debugging)
    #[cfg(test)]
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// Get edges as a slice (for testing/debugging)
    #[cfg(test)]
    pub fn edges(&self) -> &[Edge] {
        &self.edges
    }

    /// Get the LSN at which this snapshot was taken
    pub fn lsn(&self) -> LSN {
        self.lsn
    }

    /// Get the number of nodes in this snapshot
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Get the number of edges in this snapshot
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Iterate over nodes in snapshot (streaming, isolated)
    pub fn iter_nodes(&self) -> CurrentNodeIterator {
        CurrentNodeIterator {
            nodes: self.nodes.clone(),
            index: 0,
        }
    }

    /// Iterate over edges in snapshot (streaming, isolated)
    pub fn iter_edges(&self) -> CurrentEdgeIterator {
        CurrentEdgeIterator {
            edges: self.edges.clone(),
            index: 0,
        }
    }
}

/// Iterator over nodes in CurrentStorageSnapshot.
///
/// Clones nodes from Arc references during iteration (streaming).
/// No `Vec<Node>` allocation - memory efficient for large graphs.
pub struct CurrentNodeIterator {
    nodes: Arc<Vec<Node>>,
    index: usize,
}

impl Iterator for CurrentNodeIterator {
    type Item = Node;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index < self.nodes.len() {
            let node = self.nodes[self.index].clone();
            self.index += 1;
            Some(node)
        } else {
            None
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.nodes.len() - self.index;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for CurrentNodeIterator {
    fn len(&self) -> usize {
        self.nodes.len() - self.index
    }
}

/// Iterator over edges in CurrentStorageSnapshot.
///
/// Clones edges from Arc references during iteration (streaming).
/// No `Vec<Edge>` allocation - memory efficient for large graphs.
pub struct CurrentEdgeIterator {
    edges: Arc<Vec<Edge>>,
    index: usize,
}

impl Iterator for CurrentEdgeIterator {
    type Item = Edge;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index < self.edges.len() {
            let edge = self.edges[self.index].clone();
            self.index += 1;
            Some(edge)
        } else {
            None
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.edges.len() - self.index;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for CurrentEdgeIterator {
    fn len(&self) -> usize {
        self.edges.len() - self.index
    }
}

/// Snapshot of HistoricalStorage at a specific LSN.
///
/// Captures all node and edge versions visible at the snapshot LSN.
/// Uses Arc-based COW for memory efficiency.
#[derive(Debug, Clone)]
pub struct HistoricalStorageSnapshot {
    /// LSN at which snapshot was taken
    lsn: LSN,
    /// Arc references to node versions
    node_versions: Vec<Arc<NodeVersion>>,
    /// Arc references to edge versions
    edge_versions: Vec<Arc<EdgeVersion>>,
    /// The versions by id, made at the first lookup.
    #[cfg(not(target_arch = "wasm32"))]
    by_id: VersionsById,
    /// The disk tier, which has the versions that left memory before the
    /// snapshot (ADR-0089).
    #[cfg(not(target_arch = "wasm32"))]
    cold: Option<Arc<TieredStorage>>,
}

/// See [`HistoricalStorageSnapshot::find_node_version`].
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Default)]
struct VersionsById {
    nodes: OnceLock<HashMap<VersionId, Arc<NodeVersion>>>,
    edges: OnceLock<HashMap<VersionId, Arc<EdgeVersion>>>,
}

impl HistoricalStorageSnapshot {
    /// Create a new historical snapshot.
    pub fn new(
        lsn: LSN,
        node_versions: Vec<Arc<NodeVersion>>,
        edge_versions: Vec<Arc<EdgeVersion>>,
    ) -> Self {
        Self {
            lsn,
            node_versions,
            edge_versions,
            #[cfg(not(target_arch = "wasm32"))]
            by_id: VersionsById::default(),
            #[cfg(not(target_arch = "wasm32"))]
            cold: None,
        }
    }

    /// The snapshot, with `cold` as the place of the versions that were not in
    /// memory.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn with_cold_tier(mut self, cold: Option<Arc<TieredStorage>>) -> Self {
        self.cold = cold;
        self
    }

    /// The node version `id`, from the snapshot or else from disk.
    ///
    /// # Errors
    ///
    /// Returns an error if the cold tier cannot be read.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn find_node_version(&self, id: VersionId) -> Result<Option<Arc<NodeVersion>>> {
        let versions = self.node_versions.iter();
        let by_id = self
            .by_id
            .nodes
            .get_or_init(|| versions.map(|v| (v.id, Arc::clone(v))).collect());
        if let Some(version) = by_id.get(&id) {
            return Ok(Some(Arc::clone(version)));
        }
        self.cold
            .as_ref()
            .map_or(Ok(None), |cold| cold.get_node_version_cold(id))
    }

    /// Edge form of [`find_node_version`](Self::find_node_version).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn find_edge_version(&self, id: VersionId) -> Result<Option<Arc<EdgeVersion>>> {
        let versions = self.edge_versions.iter();
        let by_id = self
            .by_id
            .edges
            .get_or_init(|| versions.map(|v| (v.id, Arc::clone(v))).collect());
        if let Some(version) = by_id.get(&id) {
            return Ok(Some(Arc::clone(version)));
        }
        self.cold
            .as_ref()
            .map_or(Ok(None), |cold| cold.get_edge_version_cold(id))
    }

    /// Get LSN at which snapshot was taken
    pub fn lsn(&self) -> LSN {
        self.lsn
    }

    /// The node versions of the snapshot.
    pub(crate) fn shared_node_versions(&self) -> &[Arc<NodeVersion>] {
        &self.node_versions
    }

    /// The edge versions of the snapshot.
    pub(crate) fn shared_edge_versions(&self) -> &[Arc<EdgeVersion>] {
        &self.edge_versions
    }

    /// Get number of node versions in snapshot
    pub fn node_version_count(&self) -> usize {
        self.node_versions.len()
    }

    /// Get number of edge versions in snapshot
    pub fn edge_version_count(&self) -> usize {
        self.edge_versions.len()
    }

    /// Iterate over node versions in snapshot (streaming)
    pub fn iter_node_versions(&self) -> HistoricalNodeVersionIterator {
        HistoricalNodeVersionIterator {
            versions: self.node_versions.clone(),
            index: 0,
        }
    }

    /// Iterate over edge versions in snapshot (streaming)
    pub fn iter_edge_versions(&self) -> HistoricalEdgeVersionIterator {
        HistoricalEdgeVersionIterator {
            versions: self.edge_versions.clone(),
            index: 0,
        }
    }
}

/// Iterator over node versions in HistoricalStorageSnapshot.
pub struct HistoricalNodeVersionIterator {
    versions: Vec<Arc<NodeVersion>>,
    index: usize,
}

impl Iterator for HistoricalNodeVersionIterator {
    type Item = Arc<NodeVersion>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index < self.versions.len() {
            let version = self.versions[self.index].clone();
            self.index += 1;
            Some(version)
        } else {
            None
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.versions.len() - self.index;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for HistoricalNodeVersionIterator {
    fn len(&self) -> usize {
        self.versions.len() - self.index
    }
}

/// Iterator over edge versions in HistoricalStorageSnapshot.
pub struct HistoricalEdgeVersionIterator {
    versions: Vec<Arc<EdgeVersion>>,
    index: usize,
}

impl Iterator for HistoricalEdgeVersionIterator {
    type Item = Arc<EdgeVersion>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index < self.versions.len() {
            let version = self.versions[self.index].clone();
            self.index += 1;
            Some(version)
        } else {
            None
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.versions.len() - self.index;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for HistoricalEdgeVersionIterator {
    fn len(&self) -> usize {
        self.versions.len() - self.index
    }
}

#[cfg(test)]
pub(crate) mod test_sparse_chains;
#[cfg(test)]
mod tests;
