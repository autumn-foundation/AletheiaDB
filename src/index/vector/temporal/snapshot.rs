//! Live vector state and snapshot trigger state.

use crate::core::hasher::IdentityHasher;
use crate::core::id::NodeId;
use crate::core::temporal::Timestamp;
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasherDefault;
use std::sync::Arc;

type IdentityBuildHasher = BuildHasherDefault<IdentityHasher>;

/// Snapshot trigger state.
pub(crate) struct SnapshotMetadata {
    /// Total number of snapshots created (ever). The next snapshot id.
    pub(crate) total_snapshots: usize,

    /// Number of transactions since last snapshot
    pub(crate) transactions_since_snapshot: usize,

    /// Last snapshot creation time
    pub(crate) last_snapshot_time: Timestamp,

    /// Nodes changed since the last snapshot. The next snapshot records them.
    pub(crate) vectors_changed_since_snapshot: HashSet<NodeId, IdentityBuildHasher>,
}

impl SnapshotMetadata {
    pub(crate) fn new(initial_time: Timestamp) -> Self {
        Self {
            total_snapshots: 0,
            transactions_since_snapshot: 0,
            last_snapshot_time: initial_time,
            vectors_changed_since_snapshot: HashSet::with_hasher(BuildHasherDefault::default()),
        }
    }

    pub(crate) fn record_change(&mut self, id: NodeId) {
        self.vectors_changed_since_snapshot.insert(id);
    }

    pub(crate) fn record_transaction(&mut self) {
        self.transactions_since_snapshot += 1;
    }

    /// Start a new interval after a snapshot at `current_time`.
    pub(crate) fn reset(&mut self, current_time: Timestamp) {
        self.transactions_since_snapshot = 0;
        self.last_snapshot_time = current_time;
        self.vectors_changed_since_snapshot.clear();
        self.total_snapshots += 1;
    }
}

/// Current vectors and trigger state, behind one lock.
pub(crate) struct VectorState {
    /// Current vectors. Snapshot records share these `Arc`s.
    pub(crate) vectors: HashMap<NodeId, Arc<[f32]>, IdentityBuildHasher>,

    /// Snapshot trigger state
    pub(crate) metadata: SnapshotMetadata,
}

impl VectorState {
    pub(crate) fn new(initial_time: Timestamp) -> Self {
        Self {
            vectors: HashMap::with_hasher(BuildHasherDefault::default()),
            metadata: SnapshotMetadata::new(initial_time),
        }
    }
}
