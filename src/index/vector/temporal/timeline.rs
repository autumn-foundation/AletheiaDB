//! The snapshot timeline of a temporal vector index.
//!
//! A snapshot is a change record: the vectors that changed since the snapshot
//! before it. No snapshot holds an HNSW. The timeline has two tiers:
//!
//! - **Recent (memory).** `base` is the full state at the oldest recent
//!   snapshot. Each recent record holds its changes.
//! - **Old (disk).** Older records are in a [`SpillStore`].
//!
//! The retained snapshots are a contiguous run of the created snapshots. A
//! removal always takes the oldest one, and the next one becomes the base.
//! Thus a removed snapshot frees its vectors when no newer snapshot needs
//! them.

use std::collections::{HashMap, VecDeque};
use std::hash::BuildHasherDefault;
use std::path::PathBuf;
use std::sync::Arc;

use crate::core::error::{Result, VectorError};
use crate::core::hasher::IdentityHasher;
use crate::core::id::NodeId;
use crate::core::temporal::Timestamp;

pub(crate) mod spill;

use spill::{DiskState, SpillStore};

/// The full vector state at one snapshot.
pub(crate) type VectorMap = HashMap<NodeId, Arc<[f32]>, BuildHasherDefault<IdentityHasher>>;

/// Changes since the snapshot before. `None` means "no vector".
pub(crate) type ChangeSet = HashMap<NodeId, Option<Arc<[f32]>>, BuildHasherDefault<IdentityHasher>>;

/// A read of a snapshot on disk replays at most this many change records
/// after a checkpoint.
pub(crate) const MAX_REPLAY_RECORDS: usize = 256;

/// Apply `changes` to `state`.
pub(crate) fn apply_changes(state: &mut VectorMap, changes: &ChangeSet) {
    for (node, vector) in changes {
        match vector {
            Some(v) => {
                state.insert(*node, Arc::clone(v));
            }
            None => {
                state.remove(node);
            }
        }
    }
}

/// The full state at one snapshot. [`load`](Self::load) reads a disk state
/// and needs no timeline lock.
pub(crate) enum StateSource {
    Memory(VectorMap),
    Disk(DiskState),
}

impl StateSource {
    pub(crate) fn load(self) -> Result<VectorMap> {
        match self {
            StateSource::Memory(state) => Ok(state),
            StateSource::Disk(disk) => disk.load(),
        }
    }
}

/// Facts about one snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnapshotMeta {
    /// Snapshot time.
    pub(crate) timestamp: Timestamp,
    /// Stable id: one more than the id of the snapshot before.
    pub(crate) id: usize,
    /// Number of vectors in the snapshot.
    pub(crate) len: usize,
}

struct RecentRecord {
    meta: SnapshotMeta,
    changes: Arc<ChangeSet>,
}

/// The snapshots of one temporal vector index, oldest first.
pub(crate) struct SnapshotTimeline {
    disk: Option<SpillStore>,
    /// State at `recent[0]`. With no recent record, the state at the newest
    /// snapshot (or empty).
    base: VectorMap,
    recent: VecDeque<RecentRecord>,
    window: usize,
    spill_dir: Option<PathBuf>,
    dims: usize,
    max_replay_records: usize,
    spill_errors: u64,
    /// No spill until `recent` has this many records (back-off after an error).
    retry_at: usize,
}

impl SnapshotTimeline {
    pub(crate) fn new(
        dims: usize,
        window: usize,
        spill_dir: Option<PathBuf>,
        max_replay_records: usize,
    ) -> Self {
        Self {
            disk: None,
            base: VectorMap::default(),
            recent: VecDeque::new(),
            window: window.max(1),
            spill_dir,
            dims,
            max_replay_records,
            spill_errors: 0,
            retry_at: 0,
        }
    }

    /// Number of snapshots.
    pub(crate) fn len(&self) -> usize {
        self.disk_len() + self.recent.len()
    }

    pub(crate) fn disk_len(&self) -> usize {
        self.disk.as_ref().map_or(0, SpillStore::len)
    }

    pub(crate) fn recent_len(&self) -> usize {
        self.recent.len()
    }

    pub(crate) fn recent_change_entries(&self) -> usize {
        self.recent.iter().map(|r| r.changes.len()).sum()
    }

    pub(crate) fn disk_bytes(&self) -> u64 {
        self.disk.as_ref().map_or(0, SpillStore::bytes)
    }

    pub(crate) fn spill_errors(&self) -> u64 {
        self.spill_errors
    }

    /// The snapshot at `pos` (0 is the oldest).
    pub(crate) fn meta(&self, pos: usize) -> Option<SnapshotMeta> {
        let disk = self.disk_len();
        if pos < disk {
            self.disk.as_ref().and_then(|d| d.meta(pos))
        } else {
            self.recent.get(pos - disk).map(|r| r.meta)
        }
    }

    /// All snapshots, oldest first.
    pub(crate) fn metas(&self) -> Vec<SnapshotMeta> {
        let mut metas: Vec<SnapshotMeta> = self
            .disk
            .as_ref()
            .map(|d| d.metas().collect())
            .unwrap_or_default();
        metas.extend(self.recent.iter().map(|r| r.meta));
        metas
    }

    pub(crate) fn newest(&self) -> Option<SnapshotMeta> {
        self.len().checked_sub(1).and_then(|pos| self.meta(pos))
    }

    pub(crate) fn oldest(&self) -> Option<SnapshotMeta> {
        self.meta(0)
    }

    /// Position of the newest snapshot at or before `t`.
    pub(crate) fn locate(&self, t: Timestamp) -> Option<usize> {
        let n = self.partition_point(|m| m.timestamp <= t);
        n.checked_sub(1)
    }

    /// Position of the snapshot at exactly `t`.
    pub(crate) fn position_of(&self, t: Timestamp) -> Option<usize> {
        self.locate(t)
            .filter(|pos| self.meta(*pos).is_some_and(|m| m.timestamp == t))
    }

    /// Number of snapshots for which `pred` is true. `pred` must be true for
    /// a prefix of the timeline.
    fn partition_point(&self, pred: impl Fn(&SnapshotMeta) -> bool) -> usize {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.meta(mid).is_some_and(|m| pred(&m)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Add the newest snapshot. Its timestamp must be after the newest one.
    pub(crate) fn push(&mut self, meta: SnapshotMeta, changes: ChangeSet) -> Result<()> {
        if self.newest().is_some_and(|n| n.timestamp >= meta.timestamp) {
            return Err(VectorError::IndexError(format!(
                "snapshot at {} is not after the newest snapshot",
                meta.timestamp
            ))
            .into());
        }
        if self.recent.is_empty() {
            apply_changes(&mut self.base, &changes);
        }
        self.recent.push_back(RecentRecord {
            meta,
            changes: Arc::new(changes),
        });
        Ok(())
    }

    /// Remove the oldest snapshot.
    pub(crate) fn pop_oldest(&mut self) -> Result<Option<SnapshotMeta>> {
        if let Some(disk) = self.disk.as_mut()
            && disk.len() > 0
        {
            return disk.drop_oldest();
        }
        if let Some(disk) = self.disk.as_mut() {
            // The disk tail is not the state before the next spill now.
            disk.forget_tail();
        }
        Ok(self.pop_recent())
    }

    /// Count a disk error and log the first one.
    pub(crate) fn record_error(&mut self, e: &crate::core::error::Error) {
        self.spill_errors += 1;
        if self.spill_errors == 1 {
            log_warning(&format!("temporal vector spill tier error: {e}"));
        }
    }

    /// Compact the spill file if it holds too much garbage. A failure
    /// increments `spill_errors` and keeps the file as it is.
    pub(crate) fn compact(&mut self) {
        if let Some(disk) = self.disk.as_mut()
            && let Err(e) = disk.compact_if_needed()
        {
            self.record_error(&e);
        }
    }

    /// Compact the spill file, whatever its size.
    #[cfg(test)]
    pub(crate) fn compact_now(&mut self) -> Result<()> {
        self.disk.as_mut().map_or(Ok(()), SpillStore::compact)
    }

    fn pop_recent(&mut self) -> Option<SnapshotMeta> {
        let head = self.recent.pop_front()?;
        if let Some(next) = self.recent.front() {
            apply_changes(&mut self.base, &next.changes);
        }
        Some(head.meta)
    }

    /// Move the oldest recent snapshots to disk until the window holds.
    ///
    /// A failure leaves the snapshots in memory. The next try comes after
    /// `window` more snapshots.
    ///
    /// It moves at most `budget` snapshots. Returns `true` if more snapshots
    /// are over the window and no back-off stops the next try.
    pub(crate) fn spill_excess(&mut self, budget: usize) -> bool {
        let mut moved = 0;
        while self.recent.len() > self.window && self.recent.len() >= self.retry_at {
            if moved == budget {
                return true;
            }
            moved += 1;
            if let Err(e) = self.spill_one() {
                self.spill_errors += 1;
                self.retry_at = self.recent.len() + self.window;
                if self.spill_errors == 1 {
                    log_warning(&format!(
                        "temporal vector snapshots stay in memory: spill failed: {e}"
                    ));
                }
                return false;
            }
            self.retry_at = 0;
        }
        false
    }

    fn spill_one(&mut self) -> Result<()> {
        let Some(head) = self.recent.front() else {
            return Ok(());
        };
        let disk = match self.disk.as_mut() {
            Some(disk) => disk,
            None => self.disk.insert(SpillStore::create(
                self.spill_dir.as_deref(),
                self.dims,
                self.max_replay_records,
            )?),
        };
        disk.append(head.meta, &head.changes, &self.base)?;
        self.pop_recent();
        Ok(())
    }

    /// The full state at `pos`. Call [`StateSource::load`] after you release
    /// the timeline lock.
    pub(crate) fn state_at(&self, pos: usize) -> Result<StateSource> {
        let disk = self.disk_len();
        if pos < disk {
            return self.disk_store()?.state_at(pos).map(StateSource::Disk);
        }
        let i = pos - disk;
        if i >= self.recent.len() {
            return Err(missing(pos));
        }
        let mut state = self.base.clone();
        for record in self.recent.range(1..=i) {
            apply_changes(&mut state, &record.changes);
        }
        Ok(StateSource::Memory(state))
    }

    /// The changes of the snapshot at `pos`, relative to the one before it.
    pub(crate) fn changes_at(&self, pos: usize) -> Result<Arc<ChangeSet>> {
        let disk = self.disk_len();
        if pos < disk {
            return self.disk_store()?.changes_at(pos).map(Arc::new);
        }
        self.recent
            .get(pos - disk)
            .map(|r| Arc::clone(&r.changes))
            .ok_or_else(|| missing(pos))
    }

    /// The vector of `node` in the snapshot at `pos`, if it has one. Unlike
    /// [`state_at`](Self::state_at), it reads no vector of another node.
    pub(crate) fn node_vector_at(&self, pos: usize, node: NodeId) -> Result<Option<Arc<[f32]>>> {
        let disk = self.disk_len();
        if pos < disk {
            return self.disk_store()?.node_vector_at(pos, node);
        }
        let i = pos - disk;
        if i >= self.recent.len() {
            return Err(missing(pos));
        }
        // `base` already holds the changes of the first recent record.
        let mut newest_first = self.recent.range(1..=i).rev();
        let vector = newest_first
            .find_map(|record| record.changes.get(&node))
            .map_or_else(|| self.base.get(&node).cloned(), Clone::clone);
        Ok(vector)
    }

    /// What the snapshot at `pos` did to `node`, relative to the one before
    /// it. `None` means "nothing"; `Some(None)` means "no vector now".
    pub(crate) fn node_change_at(
        &self,
        pos: usize,
        node: NodeId,
    ) -> Result<Option<Option<Arc<[f32]>>>> {
        let disk = self.disk_len();
        if pos < disk {
            return self.disk_store()?.node_change_at(pos, node);
        }
        self.recent
            .get(pos - disk)
            .map(|r| r.changes.get(&node).cloned())
            .ok_or_else(|| missing(pos))
    }

    fn disk_store(&self) -> Result<&SpillStore> {
        self.disk
            .as_ref()
            .ok_or_else(|| VectorError::IndexError("no disk tier".to_string()).into())
    }
}

fn log_warning(message: &str) {
    #[cfg(feature = "observability")]
    tracing::warn!("{}", message);
    #[cfg(not(feature = "observability"))]
    eprintln!("WARNING: {message}");
}

fn missing(pos: usize) -> crate::core::error::Error {
    VectorError::IndexError(format!("no snapshot at position {pos}")).into()
}

#[cfg(test)]
mod tests;
