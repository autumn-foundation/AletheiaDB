//! Persistence mutation tracker.
//!
//! This module provides a thread-safe tracker for index mutations and persistence timestamps.
//! It serves as the shared state synchronization point between the main application thread
//! (which records mutations) and the background persistence worker (which checks counters
//! and resets them after saving).
//!
//! # Purpose
//!
//! The `PersistenceTracker` solves the problem of "when should we save indexes?":
//! - Tracks how many changes have occurred since the last save.
//! - Tracks how much time has passed since the last save.
//! - Allows the background worker to atomically check and reset these counters.
//!
//! # Thread Safety
//!
//! All internal counters are atomic (`AtomicU64`, `AtomicBool`), allowing concurrent access
//! without locking. The main thread can increment counters while the background thread
//! reads or resets them.
//!
//! # Usage
//!
//! 1. **Main Thread**: Calls `record_mutation()` when modifying data.
//! 2. **Worker Thread**: Calls `unsaved_mutations()` and `seconds_since_save()` to check
//!    policies, and `is_saved()` to skip a save that has nothing new to write.
//! 3. **Any save**: Calls `start_save()` before it reads the state and `finish_save()` after
//!    the file is on disk.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// One of the parts that a save writes. Each part has its own save policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexPart {
    /// The vector indexes, all properties together.
    Vector,
    /// The current nodes and edges.
    Graph,
    /// The version history.
    Temporal,
    /// The string table.
    Strings,
}

impl IndexPart {
    /// Every part.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) const ALL: [Self; 4] = [Self::Vector, Self::Graph, Self::Temporal, Self::Strings];
}

/// The changes that a save of one part covers. Take it before the save reads
/// the part.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy)]
#[must_use = "pass it to finish_save"]
pub(crate) struct SaveMark {
    part: IndexPart,
    changes: u64,
}

/// The save state of one part.
#[derive(Debug, Default)]
struct PartState {
    /// Changes since the open. Only goes up.
    changes: AtomicU64,
    /// How many of `changes` a finished save covers. Only goes up, so a change
    /// that is counted during a save stays unsaved.
    saved_changes: AtomicU64,
    /// When the last save finished, or found nothing to do (unix seconds).
    #[cfg(not(target_arch = "wasm32"))]
    checked_at: AtomicU64,
    /// The LSN that the last save recorded.
    lsn: AtomicU64,
    /// The local WAL position that the file on disk covers. 0 is unknown.
    #[cfg(not(target_arch = "wasm32"))]
    saved_at: AtomicU64,
}

#[cfg(not(target_arch = "wasm32"))]
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Tracks persistence state for automatic index persistence.
///
/// It counts changes and remembers the last save for each [`IndexPart`], so
/// that the policies can trigger a save, and so that a save with nothing new
/// to write is skipped.
#[derive(Debug, Default)]
pub(crate) struct PersistenceTracker {
    vector: PartState,
    graph: PartState,
    temporal: PartState,
    strings: PartState,

    /// How many node versions the history file on disk has.
    saved_node_versions: AtomicU64,
    /// How many edge versions the history file on disk has.
    saved_edge_versions: AtomicU64,

    /// Last persisted node count (from graph index)
    last_persisted_node_count: AtomicU64,
    /// Last persisted edge count (from graph index)
    last_persisted_edge_count: AtomicU64,
    /// Last persisted string count (from string interner)
    last_persisted_string_count: AtomicU64,

    /// Shutdown signal for background persistence thread
    shutdown: AtomicBool,

    /// Whether the worker leaves the index files alone when it shuts down
    skip_final_persist: AtomicBool,
    /// Whether the persisted LSNs are positions in a primary's history.
    #[cfg(not(target_arch = "wasm32"))]
    follows_primary: AtomicBool,
}

impl PersistenceTracker {
    /// Create a new persistence tracker with all counters at zero.
    pub fn new() -> Self {
        let tracker = Self::default();
        #[cfg(not(target_arch = "wasm32"))]
        for part in IndexPart::ALL {
            tracker.touch(part);
        }
        tracker
    }

    fn part(&self, part: IndexPart) -> &PartState {
        match part {
            IndexPart::Vector => &self.vector,
            IndexPart::Graph => &self.graph,
            IndexPart::Temporal => &self.temporal,
            IndexPart::Strings => &self.strings,
        }
    }

    /// Set the starting LSN for all components (used during initialization/recovery).
    pub fn set_start_lsn(&self, lsn: u64) {
        for part in [&self.vector, &self.graph, &self.temporal, &self.strings] {
            part.lsn.store(lsn, Ordering::Relaxed);
        }
    }

    /// Record that the files on disk hold the state in memory at `lsn`: the
    /// open loaded every file in full.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn loaded_all_at(&self, lsn: u64) {
        for part in IndexPart::ALL {
            self.part(part).saved_at.store(lsn, Ordering::Release);
        }
    }

    /// Count persisted LSNs in a primary's history, from `resume_lsn` on
    /// (Issue #4160).
    ///
    /// The replica applier alone knows how far that history is applied, so
    /// only it moves the LSNs forward, until
    /// [`Self::stop_following_primary`].
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn follow_primary(&self, resume_lsn: u64) {
        self.follows_primary.store(true, Ordering::SeqCst);
        self.set_start_lsn(resume_lsn);
        // The applier changes the state with no local WAL record.
        self.loaded_all_at(0);
    }

    /// Count persisted LSNs in the local WAL again. Promotion calls this.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn stop_following_primary(&self) {
        self.follows_primary.store(false, Ordering::SeqCst);
    }

    /// The LSN to record for a persist that covers the local WAL up to
    /// `local_lsn`.
    ///
    /// On a replica the local WAL position says nothing about the replicated
    /// history. A bootstrap can put it ahead of the applied LSN, and a restart
    /// would then skip the primary's writes between the two. So the recorded
    /// LSN stays where the applier put it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn lsn_to_record(&self, local_lsn: u64) -> u64 {
        if self.follows_primary.load(Ordering::SeqCst) {
            self.get_safe_manifest_lsn()
        } else {
            local_lsn
        }
    }

    /// Update the last persisted node and edge counts.
    pub fn update_last_persisted_counts(&self, node_count: u64, edge_count: u64) {
        self.last_persisted_node_count
            .store(node_count, Ordering::Release);
        self.last_persisted_edge_count
            .store(edge_count, Ordering::Release);
    }

    /// Get the last persisted node count.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn get_last_persisted_node_count(&self) -> u64 {
        self.last_persisted_node_count.load(Ordering::Acquire)
    }

    /// Get the last persisted edge count.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn get_last_persisted_edge_count(&self) -> u64 {
        self.last_persisted_edge_count.load(Ordering::Acquire)
    }

    /// Update the last persisted string count.
    pub fn update_last_persisted_string_count(&self, count: u64) {
        self.last_persisted_string_count
            .store(count, Ordering::Release);
    }

    /// Get the last persisted string count.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn get_last_persisted_string_count(&self) -> u64 {
        self.last_persisted_string_count.load(Ordering::Acquire)
    }

    /// Record how many versions the history file has.
    ///
    /// Moving history to the cold tier writes no WAL record, but the file is
    /// then out of date. The counts show it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn set_saved_versions(&self, nodes: usize, edges: usize) {
        self.saved_node_versions
            .store(nodes as u64, Ordering::Release);
        self.saved_edge_versions
            .store(edges as u64, Ordering::Release);
    }

    /// Whether the history file has this many versions.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn saved_versions_are(&self, nodes: usize, edges: usize) -> bool {
        self.saved_node_versions.load(Ordering::Acquire) == nodes as u64
            && self.saved_edge_versions.load(Ordering::Acquire) == edges as u64
    }

    /// Get the safe manifest LSN (minimum of all component LSNs).
    ///
    /// This LSN represents the point in time up to which ALL persisted components are consistent.
    /// WAL replay should start from this LSN to ensure no operations are missed for components
    /// that might be lagging behind.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn get_safe_manifest_lsn(&self) -> u64 {
        IndexPart::ALL
            .into_iter()
            .map(|part| self.part(part).lsn.load(Ordering::Acquire))
            .fold(u64::MAX, u64::min)
    }

    /// Count one change of `part`.
    pub fn record_mutation(&self, part: IndexPart) {
        self.part(part).changes.fetch_add(1, Ordering::Relaxed);
    }

    /// How many changes of `part` no save covers yet.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn unsaved_mutations(&self, part: IndexPart) -> u64 {
        let state = self.part(part);
        let saved = state.saved_changes.load(Ordering::Acquire);
        state.changes.load(Ordering::Acquire).saturating_sub(saved)
    }

    /// Start a save of `part`. Call it before the save reads the part.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn start_save(&self, part: IndexPart) -> SaveMark {
        SaveMark {
            part,
            changes: self.part(part).changes.load(Ordering::Acquire),
        }
    }

    /// Record a finished save that covers `mark` and the WAL below `lsn`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn finish_save(&self, mark: SaveMark, lsn: u64) {
        let state = self.part(mark.part);
        state
            .saved_changes
            .fetch_max(mark.changes, Ordering::AcqRel);
        state.lsn.fetch_max(lsn, Ordering::Release);
        let local = !self.follows_primary.load(Ordering::SeqCst);
        state
            .saved_at
            .store(if local { lsn } else { 0 }, Ordering::Release);
        self.touch(mark.part);
    }

    /// Whether a save of `part` at the local WAL position `watermark` has
    /// nothing new to write.
    ///
    /// The position covers each commit. The count covers a change that has no
    /// WAL record, such as a new vector index. On a replica the answer is
    /// always `false`: the replicated history is not in the local WAL.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn is_saved(&self, part: IndexPart, watermark: u64) -> bool {
        watermark != 0
            && !self.follows_primary.load(Ordering::SeqCst)
            && self.part(part).saved_at.load(Ordering::Acquire) == watermark
            && self.unsaved_mutations(part) == 0
    }

    /// Start the time interval of `part` again.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn touch(&self, part: IndexPart) {
        self.part(part)
            .checked_at
            .store(unix_now(), Ordering::Relaxed);
    }

    /// Seconds since the last save of `part`, or since a check found nothing
    /// to save.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn seconds_since_save(&self, part: IndexPart) -> u64 {
        unix_now().saturating_sub(self.part(part).checked_at.load(Ordering::Relaxed))
    }

    /// Signal shutdown to background thread.
    pub fn signal_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    /// Signal shutdown, and tell the worker not to persist on its way out.
    ///
    /// Only closing the database may use this. The encryption migrations stop
    /// the worker with [`Self::signal_shutdown`] because they build on the
    /// snapshot its final persist writes.
    pub fn signal_shutdown_without_persist(&self) {
        // Stored before the release store in `signal_shutdown`, so a worker
        // that sees the shutdown also sees this.
        self.skip_final_persist.store(true, Ordering::Relaxed);
        self.signal_shutdown();
    }

    /// Whether the final persist at shutdown is skipped.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn skips_final_persist(&self) -> bool {
        self.skip_final_persist.load(Ordering::Relaxed)
    }

    /// Re-arm a previously-shutdown tracker so a freshly-spawned worker loops
    /// again (Issue #3708 hot-live enable). The hot-live enable driver quiesces
    /// the worker (`signal_shutdown` + join) while still plaintext, then — after
    /// installing every live keyring — respawns the worker on this SAME shared
    /// tracker (so the write path's mutation counters and persisted-LSN watermarks
    /// carry over). Clears only the in-memory shutdown flag; counters/timestamps
    /// are untouched.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn clear_shutdown(&self) {
        self.shutdown.store(false, Ordering::Release);
    }

    /// Check if shutdown has been signaled.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests;
