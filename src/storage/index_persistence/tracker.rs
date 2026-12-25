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
//! 1. **Main Thread**: Calls `record_*_mutation()` when modifying data.
//! 2. **Worker Thread**: Calls `get_*_mutations()` and `seconds_since_*_persist()` to check policies.
//! 3. **Worker Thread**: Calls `reset_*_mutations()` after successful persistence.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Tracks persistence state for automatic index persistence.
///
/// This struct maintains mutation counters and last persist timestamps for each index type,
/// enabling policy-based automatic persistence triggers.
#[derive(Debug)]
pub(crate) struct PersistenceTracker {
    /// Vector index mutation counter (total across all vector properties)
    vector_mutations: AtomicU64,
    /// Graph index mutation counter
    graph_mutations: AtomicU64,
    /// Temporal index mutation counter (new versions)
    temporal_mutations: AtomicU64,
    /// String interner mutation counter (new strings)
    string_mutations: AtomicU64,
    /// Last persist timestamp for vector indexes (unix timestamp)
    #[cfg(not(target_arch = "wasm32"))]
    last_vector_persist: AtomicU64,
    /// Last persist timestamp for graph index
    #[cfg(not(target_arch = "wasm32"))]
    last_graph_persist: AtomicU64,
    /// Last persist timestamp for temporal index
    #[cfg(not(target_arch = "wasm32"))]
    last_temporal_persist: AtomicU64,
    /// Last persist timestamp for string interner
    #[cfg(not(target_arch = "wasm32"))]
    last_string_persist: AtomicU64,

    /// Last persisted LSN for vector indexes
    last_vector_lsn: AtomicU64,
    /// Last persisted LSN for graph index
    last_graph_lsn: AtomicU64,
    /// Last persisted LSN for temporal index
    last_temporal_lsn: AtomicU64,
    /// Last persisted LSN for string interner
    last_string_lsn: AtomicU64,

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
        // Only the (native-only) `last_*_persist` timestamps below consume this.
        #[cfg(not(target_arch = "wasm32"))]
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or(std::time::Duration::from_secs(0))
            .as_secs();

        Self {
            vector_mutations: AtomicU64::new(0),
            graph_mutations: AtomicU64::new(0),
            temporal_mutations: AtomicU64::new(0),
            string_mutations: AtomicU64::new(0),
            #[cfg(not(target_arch = "wasm32"))]
            last_vector_persist: AtomicU64::new(now),
            #[cfg(not(target_arch = "wasm32"))]
            last_graph_persist: AtomicU64::new(now),
            #[cfg(not(target_arch = "wasm32"))]
            last_temporal_persist: AtomicU64::new(now),
            #[cfg(not(target_arch = "wasm32"))]
            last_string_persist: AtomicU64::new(now),
            last_vector_lsn: AtomicU64::new(0),
            last_graph_lsn: AtomicU64::new(0),
            last_temporal_lsn: AtomicU64::new(0),
            last_string_lsn: AtomicU64::new(0),
            last_persisted_node_count: AtomicU64::new(0),
            last_persisted_edge_count: AtomicU64::new(0),
            last_persisted_string_count: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
            skip_final_persist: AtomicBool::new(false),
            #[cfg(not(target_arch = "wasm32"))]
            follows_primary: AtomicBool::new(false),
        }
    }

    /// Set the starting LSN for all components (used during initialization/recovery).
    pub fn set_start_lsn(&self, lsn: u64) {
        self.last_vector_lsn.store(lsn, Ordering::Relaxed);
        self.last_graph_lsn.store(lsn, Ordering::Relaxed);
        self.last_temporal_lsn.store(lsn, Ordering::Relaxed);
        self.last_string_lsn.store(lsn, Ordering::Relaxed);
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

    /// Update the last persisted LSN for vector indexes.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn update_vector_lsn(&self, lsn: u64) {
        self.last_vector_lsn.fetch_max(lsn, Ordering::Release);
    }

    /// Update the last persisted LSN for graph index.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn update_graph_lsn(&self, lsn: u64) {
        self.last_graph_lsn.fetch_max(lsn, Ordering::Release);
    }

    /// Update the last persisted LSN for temporal index.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn update_temporal_lsn(&self, lsn: u64) {
        self.last_temporal_lsn.fetch_max(lsn, Ordering::Release);
    }

    /// Update the last persisted LSN for string interner.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn update_string_lsn(&self, lsn: u64) {
        self.last_string_lsn.fetch_max(lsn, Ordering::Release);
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

    /// Get the safe manifest LSN (minimum of all component LSNs).
    ///
    /// This LSN represents the point in time up to which ALL persisted components are consistent.
    /// WAL replay should start from this LSN to ensure no operations are missed for components
    /// that might be lagging behind.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn get_safe_manifest_lsn(&self) -> u64 {
        let vector = self.last_vector_lsn.load(Ordering::Acquire);
        let graph = self.last_graph_lsn.load(Ordering::Acquire);
        let temporal = self.last_temporal_lsn.load(Ordering::Acquire);
        let string = self.last_string_lsn.load(Ordering::Acquire);

        // Calculate minimum of all components
        vector.min(graph).min(temporal).min(string)
    }

    /// Increment vector mutation counter.
    pub fn record_vector_mutation(&self) {
        self.vector_mutations.fetch_add(1, Ordering::Relaxed);
    }

    /// Increment graph mutation counter.
    pub fn record_graph_mutation(&self) {
        self.graph_mutations.fetch_add(1, Ordering::Relaxed);
    }

    /// Increment temporal mutation counter.
    pub fn record_temporal_mutation(&self) {
        self.temporal_mutations.fetch_add(1, Ordering::Relaxed);
    }

    /// Increment string mutation counter.
    pub fn record_string_mutation(&self) {
        self.string_mutations.fetch_add(1, Ordering::Relaxed);
    }

    /// Get and reset vector mutation counter, updating last persist time.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn reset_vector_mutations(&self) -> u64 {
        let count = self.vector_mutations.swap(0, Ordering::Relaxed);
        self.last_vector_persist.store(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or(std::time::Duration::from_secs(0))
                .as_secs(),
            Ordering::Relaxed,
        );
        count
    }

    /// Get and reset graph mutation counter, updating last persist time.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn reset_graph_mutations(&self) -> u64 {
        let count = self.graph_mutations.swap(0, Ordering::Relaxed);
        self.last_graph_persist.store(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or(std::time::Duration::from_secs(0))
                .as_secs(),
            Ordering::Relaxed,
        );
        count
    }

    /// Get and reset temporal mutation counter, updating last persist time.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn reset_temporal_mutations(&self) -> u64 {
        let count = self.temporal_mutations.swap(0, Ordering::Relaxed);
        self.last_temporal_persist.store(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or(std::time::Duration::from_secs(0))
                .as_secs(),
            Ordering::Relaxed,
        );
        count
    }

    /// Get and reset string mutation counter, updating last persist time.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn reset_string_mutations(&self) -> u64 {
        let count = self.string_mutations.swap(0, Ordering::Relaxed);
        self.last_string_persist.store(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or(std::time::Duration::from_secs(0))
                .as_secs(),
            Ordering::Relaxed,
        );
        count
    }

    /// Get current vector mutation count without resetting.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn get_vector_mutations(&self) -> u64 {
        self.vector_mutations.load(Ordering::Relaxed)
    }

    /// Get current graph mutation count without resetting.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn get_graph_mutations(&self) -> u64 {
        self.graph_mutations.load(Ordering::Relaxed)
    }

    /// Get current temporal mutation count without resetting.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn get_temporal_mutations(&self) -> u64 {
        self.temporal_mutations.load(Ordering::Relaxed)
    }

    /// Get current string mutation count without resetting.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn get_string_mutations(&self) -> u64 {
        self.string_mutations.load(Ordering::Relaxed)
    }

    /// Get seconds since last vector persist.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn seconds_since_vector_persist(&self) -> u64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or(std::time::Duration::from_secs(0))
            .as_secs();
        let last = self.last_vector_persist.load(Ordering::Relaxed);
        now.saturating_sub(last)
    }

    /// Get seconds since last graph persist.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn seconds_since_graph_persist(&self) -> u64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or(std::time::Duration::from_secs(0))
            .as_secs();
        let last = self.last_graph_persist.load(Ordering::Relaxed);
        now.saturating_sub(last)
    }

    /// Get seconds since last temporal persist.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn seconds_since_temporal_persist(&self) -> u64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or(std::time::Duration::from_secs(0))
            .as_secs();
        let last = self.last_temporal_persist.load(Ordering::Relaxed);
        now.saturating_sub(last)
    }

    /// Get seconds since last string persist.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn seconds_since_string_persist(&self) -> u64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or(std::time::Duration::from_secs(0))
            .as_secs();
        let last = self.last_string_persist.load(Ordering::Relaxed);
        now.saturating_sub(last)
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
