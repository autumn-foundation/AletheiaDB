//! Temporal vector index for time-aware semantic search.
//!
//! This module implements temporal vector indexing with snapshots, enabling
//! point-in-time vector queries and semantic drift tracking.
//!
//! # Architecture
//!
//! The index is a cache hierarchy:
//!
//! - **L1, current.** The live HNSW index, in memory. In a database it is the
//!   HNSW of the vector index of the same property.
//! - **L2, recent.** The newest snapshots, in memory.
//! - **L3, old.** Older snapshots in a spill file on disk. An as-of search
//!   reads them through a bounded cache.
//!
//! A snapshot is a change record: the vectors that changed since the snapshot
//! before it. A commit and an open build no HNSW. An as-of search scans the
//! snapshot. A large snapshot gets an HNSW when enough searches have asked for
//! it. See [`SnapshotTierConfig`].
//!
//! # Snapshot Strategy
//!
//! Snapshots are created based on configurable triggers (see [`SnapshotStrategy`]):
//! - **TransactionInterval**: Create snapshot every N write transactions (default: 10)
//! - **TimeInterval**: Create snapshot at fixed time intervals (e.g., hourly)
//! - **ChangeThreshold**: Create snapshot when X% of vectors have changed
//! - **Hybrid**: Use whichever trigger fires first
//!
//! # Examples
//!
//! ```rust
//! use aletheiadb::index::vector::temporal::{TemporalVectorIndex, TemporalVectorConfig, SnapshotStrategy, RetentionPolicy};
//! use aletheiadb::index::vector::{HnswConfig, DistanceMetric};
//! use aletheiadb::core::id::NodeId;
//! use aletheiadb::core::temporal::TimeRange;
//!
//! # fn example() -> aletheiadb::core::error::Result<()> {
//! // Create temporal index configuration
//! let hnsw_config = HnswConfig::new(384, DistanceMetric::Cosine);
//! let config = TemporalVectorConfig {
//!     snapshot_strategy: SnapshotStrategy::TransactionInterval(10),
//!     retention_policy: RetentionPolicy::KeepN(100),
//!     max_snapshots: 100,
//!     full_snapshot_interval: 10,
//!     hnsw_config: Some(hnsw_config),
//! };
//!
//! // Create temporal index
//! let index = TemporalVectorIndex::new(config)?;
//!
//! // Find similar vectors at specific point in time
//! let query = vec![0.1f32; 384];
//! let timestamp = 1234567890000000; // microseconds since epoch
//! let results = index.find_similar_as_of(&query, 10, timestamp.into())?;
//!
//! // Track semantic drift over time
//! let node_id = NodeId::new(42).unwrap();
//! let reference_embedding = vec![0.5f32; 384];
//! let time_range = TimeRange::new(1000000.into(), 2000000.into()).unwrap();
//! let drift = index.track_semantic_drift(node_id, &reference_embedding, time_range)?;
//! # Ok(())
//! # }
//! ```
//!
//! # Design
//!
//! - `docs/adr/0017-temporal-vector-strategy.md` - Design decisions
//! - `docs/adr/0072-temporal-vector-snapshot-tiers.md` - Snapshot tiers
//! - `docs/VECTOR_SEARCH_DESIGN.md` - Overall vector search architecture

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};

use crate::core::error::{Error, Result, TemporalError, VectorError};
use crate::core::id::NodeId;
use crate::core::temporal::{TimeRange, Timestamp};
use crate::core::vector::{cosine_similarity, euclidean_distance};
use crate::index::vector::hnsw::{HnswConfig, HnswIndex};
use crate::index::vector::{DistanceMetric, TemporalSearchResults, VectorIndex};

// Submodules
/// Build snapshots from history (Issue #3888).
pub(crate) mod backfill;
/// Configuration types for temporal vector indexing.
pub mod config;
/// Observers for reacting to storage events.
pub mod observer;
pub(crate) mod search;
pub(crate) mod snapshot;
/// Statistics and monitoring types.
pub mod stats;
pub(crate) mod timeline;

// Re-exports
pub(crate) use backfill::VectorChange;
pub use config::{
    DEFAULT_EXACT_SEARCH_LIMIT, DEFAULT_MAX_SNAPSHOTS, DEFAULT_RECENT_WINDOW,
    DEFAULT_SNAPSHOT_CACHE_CAPACITY, DriftMetric, RetentionPolicy, SnapshotStrategy,
    SnapshotTierConfig, TemporalVectorConfig,
};
pub use observer::VectorIndexObserver;
pub use stats::{MemoryStats, SnapshotInfo, SnapshotTierStats};

// Internal imports
use search::{CacheKey, CacheValue, LargeSearch, SearchCache, Searcher};
use snapshot::{SnapshotMetadata, VectorState};
use timeline::{ChangeSet, SnapshotMeta, SnapshotTimeline, StateSource, VectorMap, apply_changes};

/// Snapshots that one commit moves to disk at most. One keeps the window;
/// the others drain a backlog.
const COMMIT_SPILL_BUDGET: usize = 4;

/// Snapshots that [`TemporalVectorIndex::spill_backlog`] moves under one lock.
const BACKLOG_SPILL_BATCH: usize = 16;

/// # Thread Safety
///
/// This struct is thread-safe. Multiple threads can query concurrently.
///
/// Lock order: `snapshot_seq`, `current_state`, `timeline`, `cache`. No HNSW
/// build and no vector read from the spill file runs while a lock is held.
pub struct TemporalVectorIndex {
    /// Current (live) HNSW index - always up-to-date
    current: Arc<HnswIndex>,

    /// `false` when a vector index owns `current` and writes to it.
    owns_current: bool,

    /// Commit time of the newest anchor that asked for a snapshot. The
    /// snapshot is made when all vectors of that commit are in. A leaf lock.
    anchor_request: Mutex<Option<Timestamp>>,

    /// Lets one snapshot creation run at a time, without a hold on
    /// `current_state` while it waits for `timeline`.
    snapshot_seq: Mutex<()>,

    /// Current vectors and snapshot trigger state.
    current_state: RwLock<VectorState>,

    /// Snapshot records (memory and disk tiers).
    timeline: RwLock<SnapshotTimeline>,

    /// Searchers built for as-of searches.
    cache: Mutex<SearchCache>,

    /// Snapshot HNSW builds since creation.
    hnsw_builds: AtomicU64,

    /// HNSW config of the snapshots (resolved from `config`).
    hnsw_config: HnswConfig,

    /// Tier configuration.
    tiers: SnapshotTierConfig,

    /// Configuration
    config: TemporalVectorConfig,
}

impl TemporalVectorIndex {
    /// Creates a new temporal vector index with the given configuration and
    /// the default [`SnapshotTierConfig`].
    pub fn new(config: TemporalVectorConfig) -> Result<Self> {
        Self::new_at(config, Self::current_timestamp()?)
    }

    /// Creates a new temporal vector index with an explicit initial timestamp (for testing).
    pub fn new_at(config: TemporalVectorConfig, initial_time: Timestamp) -> Result<Self> {
        Self::with_tiers_at(config, SnapshotTierConfig::default(), initial_time)
    }

    /// Creates a new temporal vector index with the given snapshot tiers.
    pub fn with_tiers(config: TemporalVectorConfig, tiers: SnapshotTierConfig) -> Result<Self> {
        Self::with_tiers_at(config, tiers, Self::current_timestamp()?)
    }

    /// Creates a new temporal vector index with the given snapshot tiers and
    /// an explicit initial timestamp.
    pub fn with_tiers_at(
        config: TemporalVectorConfig,
        tiers: SnapshotTierConfig,
        initial_time: Timestamp,
    ) -> Result<Self> {
        let hnsw_config = Self::required_hnsw_config(&config)?;
        let current = Arc::new(HnswIndex::new(hnsw_config)?);
        Self::build(config, tiers, initial_time, current, true)
    }

    /// Creates an index that uses `live` as its current HNSW. The owner of
    /// `live` writes to it; this index does not.
    ///
    /// # Errors
    ///
    /// Returns an error if the config is not valid, or if the config of `live`
    /// is not the HNSW config of `config`.
    pub(crate) fn with_live_index(
        config: TemporalVectorConfig,
        tiers: SnapshotTierConfig,
        live: Arc<HnswIndex>,
    ) -> Result<Self> {
        let hnsw_config = Self::required_hnsw_config(&config)?;
        if live.config() != hnsw_config {
            return Err(VectorError::IndexError(
                "the live HNSW config is not the temporal HNSW config".to_string(),
            )
            .into());
        }
        Self::build(config, tiers, Self::current_timestamp()?, live, false)
    }

    fn required_hnsw_config(config: &TemporalVectorConfig) -> Result<HnswConfig> {
        config.validate()?;
        config.hnsw_config.clone().ok_or_else(|| {
            VectorError::IndexError(
                "HNSW configuration is required for TemporalVectorIndex. \
                 Use TemporalVectorConfig::default_with_hnsw() or ensure hnsw_config is set."
                    .to_string(),
            )
            .into()
        })
    }

    fn build(
        config: TemporalVectorConfig,
        tiers: SnapshotTierConfig,
        initial_time: Timestamp,
        current: Arc<HnswIndex>,
        owns_current: bool,
    ) -> Result<Self> {
        tiers.validate()?;
        let hnsw_config = Self::required_hnsw_config(&config)?;
        let timeline = SnapshotTimeline::new(
            hnsw_config.dimensions,
            tiers.recent_window,
            tiers.spill_dir.clone(),
            timeline::MAX_REPLAY_RECORDS,
        );
        Ok(TemporalVectorIndex {
            current,
            owns_current,
            anchor_request: Mutex::new(None),
            snapshot_seq: Mutex::new(()),
            current_state: RwLock::new(VectorState::new(initial_time)),
            timeline: RwLock::new(timeline),
            cache: Mutex::new(SearchCache::new(tiers.cache_capacity)),
            hnsw_builds: AtomicU64::new(0),
            hnsw_config,
            tiers,
            config,
        })
    }

    /// Returns the current timestamp in microseconds since epoch.
    fn current_timestamp() -> Result<Timestamp> {
        use crate::core::temporal::time;
        Ok(time::now())
    }

    /// Validates a vector and timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The vector contains NaN values
    /// - The vector contains infinite values
    /// - The timestamp is negative or exceeds MAX_VALID_TIMESTAMP
    fn validate_vector_and_timestamp(vector: &[f32], timestamp: Timestamp) -> Result<()> {
        use crate::core::hlc::HybridTimestamp;

        let nan_count = vector.iter().filter(|&&v| v.is_nan()).count();
        if nan_count > 0 {
            return Err(VectorError::ContainsNaN { count: nan_count }.into());
        }

        let inf_count = vector.iter().filter(|&&v| v.is_infinite()).count();
        if inf_count > 0 {
            return Err(VectorError::ContainsInfinity { count: inf_count }.into());
        }

        if timestamp.wallclock() < 0 {
            return Err(Error::Temporal(TemporalError::InvalidTimeRange {
                start: timestamp,
                end: HybridTimestamp::new_unchecked(0, 0),
            }));
        }

        if timestamp.wallclock() > crate::core::temporal::MAX_VALID_TIMESTAMP {
            return Err(Error::Temporal(TemporalError::InvalidTimestamp {
                timestamp,
                reason: format!(
                    "Timestamp wallclock {} exceeds MAX_VALID_TIMESTAMP {} (reserved range for internal use)",
                    timestamp.wallclock(),
                    crate::core::temporal::MAX_VALID_TIMESTAMP
                ),
            }));
        }

        Ok(())
    }

    /// Check the vector dimension. A shared HNSW does not check it here.
    fn check_dimensions(&self, vector: &[f32]) -> Result<()> {
        if vector.len() == self.dimensions() {
            Ok(())
        } else {
            Err(VectorError::DimensionMismatch {
                expected: self.dimensions(),
                actual: vector.len(),
            }
            .into())
        }
    }

    /// Records a vector for the next snapshot.
    ///
    /// If this index owns its HNSW, it inserts the vector there first. A
    /// failed insert changes nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The vector contains NaN or infinite values
    /// - The timestamp is negative
    /// - The underlying HNSW index fails to add the vector
    pub fn add(&self, id: NodeId, vector: &[f32], timestamp: Timestamp) -> Result<()> {
        Self::validate_vector_and_timestamp(vector, timestamp)?;
        if self.owns_current {
            self.current.add(id, vector)?;
        } else {
            self.check_dimensions(vector)?;
        }

        let mut state = self.current_state.write();
        state.vectors.insert(id, Arc::from(vector));
        state.metadata.record_change(id);
        Ok(())
    }

    /// Adds multiple vectors in a single batch operation.
    ///
    /// The batch is atomic: if one vector fails, the batch adds no vector.
    ///
    /// # Arguments
    ///
    /// * `batch` - Slice of tuples containing (NodeId, vector, timestamp)
    ///
    /// # Errors
    ///
    /// Returns an error if any vector:
    /// - Contains NaN or infinite values
    /// - Has an invalid timestamp
    /// - Fails to be added to the HNSW index
    ///
    /// # Example
    ///
    /// ```ignore
    /// let batch = vec![
    ///     (node1, vec![1.0, 0.0, 0.0, 0.0], timestamp1),
    ///     (node2, vec![0.0, 1.0, 0.0, 0.0], timestamp2),
    /// ];
    /// index.add_batch(&batch)?;
    /// ```
    pub fn add_batch(&self, batch: &[(NodeId, Vec<f32>, Timestamp)]) -> Result<()> {
        for (_id, vector, timestamp) in batch {
            Self::validate_vector_and_timestamp(vector, *timestamp)?;
            if !self.owns_current {
                self.check_dimensions(vector)?;
            }
        }

        if self.owns_current {
            let mut added_to_hnsw = Vec::with_capacity(batch.len());
            for (id, vector, _timestamp) in batch {
                match self.current.add(*id, vector) {
                    Ok(()) => added_to_hnsw.push(*id),
                    Err(e) => {
                        for &rollback_id in &added_to_hnsw {
                            let _ = self.current.remove(rollback_id);
                        }
                        return Err(e);
                    }
                }
            }
        }

        let mut state = self.current_state.write();
        for (id, vector, _timestamp) in batch {
            state.vectors.insert(*id, Arc::from(vector.as_slice()));
            state.metadata.record_change(*id);
        }
        Ok(())
    }

    /// Records the removal of a vector. If this index owns its HNSW, it
    /// removes the vector there too.
    pub fn remove(&self, id: NodeId, _timestamp: Timestamp) -> Result<()> {
        if self.owns_current {
            self.current.remove(id)?;
        }
        let mut state = self.current_state.write();
        state.vectors.remove(&id);
        state.metadata.record_change(id);
        Ok(())
    }

    /// Records a transaction for snapshot tracking.
    ///
    /// A snapshot this call creates is stamped after the newest snapshot, even
    /// when the clock has not moved since (see
    /// [`next_snapshot_time`](Self::next_snapshot_time)).
    pub fn on_transaction(&self) -> Result<()> {
        self.on_transaction_at(self.next_snapshot_time()?)
    }

    /// The current time, or the next logical tick after the newest snapshot
    /// when the clock has not moved past it (two snapshots in the same
    /// microsecond). `create_snapshot` skips a timestamp that is not newer than
    /// the newest snapshot, so a snapshot stamped with the raw clock could be
    /// dropped.
    fn next_snapshot_time(&self) -> Result<Timestamp> {
        use crate::core::hlc::HybridTimestamp;
        let now = Self::current_timestamp()?;
        Ok(match self.timeline.read().newest() {
            Some(newest) if newest.timestamp >= now => {
                let last = newest.timestamp;
                last.logical().checked_add(1).map_or_else(
                    || HybridTimestamp::new_unchecked(last.wallclock() + 1, 0),
                    |logical| HybridTimestamp::new_unchecked(last.wallclock(), logical),
                )
            }
            _ => now,
        })
    }

    /// Records a transaction at a specific timestamp (for testing).
    pub fn on_transaction_at(&self, timestamp: Timestamp) -> Result<()> {
        let should_create = {
            let mut state = self.current_state.write();
            state.metadata.record_transaction();
            self.should_create_snapshot(&state.metadata, timestamp)
        };
        if should_create {
            self.create_snapshot_internal(timestamp)?;
        }
        Ok(())
    }

    /// Move the snapshots over the recent window to disk, a few at a time.
    ///
    /// A rebuild from history keeps all its snapshots in memory, so the open
    /// writes no file. Call this after the rebuild, off the open path. A
    /// commit also moves a few snapshots of the backlog.
    pub fn spill_backlog(&self) {
        loop {
            let mut timeline = self.timeline.write();
            let more = timeline.spill_excess(BACKLOG_SPILL_BATCH);
            timeline.compact();
            if !more {
                return;
            }
        }
    }

    /// Record a snapshot at `current_time`. It holds the changes since the
    /// snapshot before. It builds no HNSW.
    ///
    /// A time at or before the newest snapshot gives no snapshot. Its changes
    /// go into the next snapshot.
    fn create_snapshot_internal(&self, current_time: Timestamp) -> Result<()> {
        self.create_snapshot(current_time, COMMIT_SPILL_BUDGET)
    }

    /// [`create_snapshot_internal`](Self::create_snapshot_internal) that moves
    /// at most `spill_budget` snapshots to disk.
    fn create_snapshot(&self, current_time: Timestamp, spill_budget: usize) -> Result<()> {
        let _seq = self.snapshot_seq.lock();
        let newest = self.timeline.read().newest();
        if newest.is_some_and(|newest| newest.timestamp >= current_time) {
            return Ok(());
        }
        let (meta, changes) = {
            let mut state = self.current_state.write();
            let changes: ChangeSet = state
                .metadata
                .vectors_changed_since_snapshot
                .iter()
                .map(|id| (*id, state.vectors.get(id).cloned()))
                .collect();
            let meta = SnapshotMeta {
                timestamp: current_time,
                id: state.metadata.total_snapshots,
                len: state.vectors.len(),
            };
            state.metadata.reset(current_time);
            (meta, changes)
        };

        let mut timeline = self.timeline.write();
        timeline.push(meta, changes)?;
        self.enforce_limits(&mut timeline, self.config.max_snapshots, spill_budget);
        Ok(())
    }

    /// Remove snapshots over `max`, then move the oldest recent snapshots to
    /// disk. A disk error keeps the snapshots in place and increments
    /// `spill_errors`.
    fn enforce_limits(&self, timeline: &mut SnapshotTimeline, max: usize, spill_budget: usize) {
        let mut dropped = false;
        while timeline.len() > max {
            match timeline.pop_oldest() {
                Ok(_) => dropped = true,
                Err(e) => {
                    timeline.record_error(&e);
                    break;
                }
            }
        }
        timeline.spill_excess(spill_budget);
        timeline.compact();
        if dropped {
            self.cache
                .lock()
                .retain_from(timeline.oldest().map(|m| m.id));
        }
    }

    /// Determines if a snapshot should be created based on the strategy.
    fn should_create_snapshot(&self, metadata: &SnapshotMetadata, current_time: Timestamp) -> bool {
        match &self.config.snapshot_strategy {
            SnapshotStrategy::TransactionInterval(interval) => {
                metadata.transactions_since_snapshot >= *interval
            }

            SnapshotStrategy::TimeInterval(interval_secs) => {
                let elapsed_micros =
                    current_time.wallclock() - metadata.last_snapshot_time.wallclock();
                elapsed_micros / 1_000_000 >= *interval_secs as i64
            }

            SnapshotStrategy::ChangeThreshold(threshold) => {
                let total_vectors = self.current.len();
                if total_vectors == 0 {
                    return false;
                }
                let changed = metadata.vectors_changed_since_snapshot.len();
                (changed as f64 / total_vectors as f64) >= *threshold
            }

            SnapshotStrategy::Hybrid {
                transaction_interval,
                time_interval_secs,
                change_threshold,
            } => {
                let by_txn = metadata.transactions_since_snapshot >= *transaction_interval;

                let elapsed_micros =
                    current_time.wallclock() - metadata.last_snapshot_time.wallclock();
                let by_time = elapsed_micros / 1_000_000 >= *time_interval_secs as i64;

                let total = self.current.len();
                let by_change = total > 0
                    && (metadata.vectors_changed_since_snapshot.len() as f64 / total as f64)
                        >= *change_threshold;

                by_txn || by_time || by_change
            }
        }
    }

    /// Manually creates a snapshot at the current time.
    ///
    /// Every call records a snapshot, even two calls in the same microsecond
    /// (see [`next_snapshot_time`](Self::next_snapshot_time)).
    pub fn create_manual_snapshot(&self) -> Result<()> {
        self.create_snapshot_internal(self.next_snapshot_time()?)
    }

    /// Creates a snapshot aligned with a graph anchor.
    ///
    /// The snapshot holds the vectors that are in the index now. Call this
    /// after the index has every vector of the commit: a vector of the same
    /// commit that comes later goes into the next snapshot. A database does
    /// not call this. Its anchors are made in the middle of a commit, so they
    /// only ask for a snapshot, and the commit makes it at its end.
    ///
    /// # Arguments
    ///
    /// * `timestamp` - Transaction time of the anchor (for snapshot alignment)
    ///
    /// # Returns
    ///
    /// - `Ok(Some(id))` - The stable id of the snapshot
    /// - `Ok(None)` - No snapshot (the index is empty)
    /// - `Err(...)` - Snapshot creation failed
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use aletheiadb::index::vector::temporal::TemporalVectorIndex;
    /// # use aletheiadb::index::vector::{HnswConfig, DistanceMetric};
    /// # fn example() -> aletheiadb::core::error::Result<()> {
    /// # let config = aletheiadb::index::vector::temporal::TemporalVectorConfig::default_with_hnsw(
    /// #     HnswConfig::new(384, DistanceMetric::Cosine)
    /// # );
    /// # let index = TemporalVectorIndex::new(config)?;
    /// let timestamp = 1234567890;
    /// if let Some(snapshot_id) = index.create_snapshot_for_anchor(timestamp.into())? {
    ///     println!("Created snapshot {} for anchor at {}", snapshot_id, timestamp);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn create_snapshot_for_anchor(&self, timestamp: Timestamp) -> Result<Option<usize>> {
        if self.current_state.read().vectors.is_empty() {
            return Ok(None);
        }
        let snapshot_id = self.current_state.read().metadata.total_snapshots;
        self.create_snapshot_internal(timestamp)?;
        Ok(Some(snapshot_id))
    }

    /// Ask for a snapshot of the commit at `timestamp`, which makes a graph
    /// anchor (Issue #4227).
    ///
    /// The anchor is stored before all vectors of its commit are in the index.
    /// Thus this makes no snapshot. The commit calls
    /// [`create_requested_snapshot`](Self::create_requested_snapshot) when it
    /// has applied all its writes.
    ///
    /// Returns the id that the snapshot will have, or `None` with no request
    /// if the index is empty. All anchors of one commit get the same id.
    pub(crate) fn request_snapshot_for_anchor(&self, timestamp: Timestamp) -> Option<usize> {
        let snapshot_id = {
            let state = self.current_state.read();
            if state.vectors.is_empty() {
                return None;
            }
            state.metadata.total_snapshots
        };
        let mut request = self.anchor_request.lock();
        // A hook that timed out can run after its commit. It must not replace
        // the request of a newer commit.
        *request = (*request).max(Some(timestamp));
        Some(snapshot_id)
    }

    /// Make the snapshot that an anchor of the commit at `commit_time` asked
    /// for, if any. Call it when all writes of the commit are applied, before
    /// the next commit writes to the index.
    pub(crate) fn create_requested_snapshot(&self, commit_time: Timestamp) -> Result<()> {
        // A request from another commit is left over: that commit failed, or
        // its hook ran too late.
        if self.anchor_request.lock().take() == Some(commit_time) {
            self.create_snapshot_internal(commit_time)?;
        }
        Ok(())
    }

    /// Prunes snapshots according to the configured retention policy.
    ///
    /// Returns the number of removed snapshots.
    pub fn prune_snapshots(&self) -> Result<usize> {
        let mut timeline = self.timeline.write();
        let initial = timeline.len();
        match &self.config.retention_policy {
            RetentionPolicy::KeepAll => return Ok(0),
            RetentionPolicy::KeepN(n) => {
                while timeline.len() > *n {
                    timeline.pop_oldest()?;
                }
            }
            RetentionPolicy::KeepDuration(duration) => {
                use crate::core::hlc::HybridTimestamp;
                let now = Self::current_timestamp()?;
                let duration_micros = i64::try_from(duration.as_micros()).unwrap_or(i64::MAX);
                let cutoff = HybridTimestamp::new_unchecked(
                    now.wallclock().saturating_sub(duration_micros),
                    0,
                );
                while timeline.oldest().is_some_and(|m| m.timestamp < cutoff) {
                    timeline.pop_oldest()?;
                }
            }
        }
        timeline.compact();
        self.cache
            .lock()
            .retain_from(timeline.oldest().map(|m| m.id));
        Ok(initial - timeline.len())
    }

    /// True if an exact scan serves a snapshot of `len` vectors.
    fn exact_for(&self, len: usize) -> bool {
        len <= self.tiers.exact_search_limit && search::exact_supported(&self.hnsw_config)
    }

    /// True if a snapshot over the exact limit can still be scanned. A limit
    /// of 0 asks for an HNSW at the first search.
    fn scans_large(&self) -> bool {
        self.tiers.exact_search_limit > 0 && search::exact_supported(&self.hnsw_config)
    }

    /// Position of the first snapshot of the group of `meta`, which is at
    /// `pos`. The group can have lost its first snapshots to the retention.
    fn anchor_pos(&self, pos: usize, meta: SnapshotMeta) -> usize {
        pos - (meta.id % self.config.full_snapshot_interval.max(1)).min(pos)
    }

    /// True if a range search must scan the state that it holds of a snapshot
    /// over the exact limit. Counts the scan.
    fn take_large_scan(&self, timestamp: Timestamp) -> bool {
        if !self.scans_large() {
            return false;
        }
        let timeline = self.timeline.read();
        let anchor = timeline
            .position_of(timestamp)
            .and_then(|pos| timeline.meta(self.anchor_pos(pos, timeline.meta(pos)?)));
        anchor.is_some_and(|anchor| self.cache.lock().take_scan(anchor.id))
    }

    /// Build an HNSW of `vectors` and count the build.
    fn build_hnsw<'a>(
        &self,
        vectors: impl IntoIterator<Item = (&'a NodeId, &'a Arc<[f32]>)>,
    ) -> Result<HnswIndex> {
        self.hnsw_builds.fetch_add(1, Ordering::Relaxed);
        search::build_hnsw(&self.hnsw_config, vectors)
    }

    /// The searcher of the newest snapshot at or before `timestamp`.
    ///
    /// Read the plan under the timeline lock. Read vectors from the spill
    /// file and build HNSWs after the lock is released.
    fn searcher_at(&self, timestamp: Timestamp) -> Result<Option<Arc<Searcher>>> {
        enum Anchor {
            Cached(Arc<HnswIndex>),
            Build(usize, StateSource),
        }
        enum Plan {
            Exact(StateSource),
            Hnsw { anchor: Anchor, delta: ChangeSet },
        }

        let (meta, plan) = {
            let timeline = self.timeline.read();
            let Some(pos) = timeline.locate(timestamp) else {
                return Ok(None);
            };
            let meta = timeline.meta(pos).ok_or_else(|| missing_snapshot(pos))?;
            let small = self.exact_for(meta.len);
            let cached = match self.cache.lock().get(CacheKey::Snapshot(meta.id)) {
                Some(CacheValue::Searcher(s)) => Some(s),
                _ => None,
            };
            if let Some(s) = &cached
                && (small || matches!(**s, Searcher::Hnsw { .. }))
            {
                return Ok(cached);
            }
            let anchor_pos = self.anchor_pos(pos, meta);
            let anchor_meta = timeline
                .meta(anchor_pos)
                .ok_or_else(|| missing_snapshot(anchor_pos))?;
            let next = if small {
                LargeSearch::Scan
            } else {
                let mut cache = self.cache.lock();
                if self.scans_large() {
                    cache.next_large_search(anchor_meta.id)
                } else {
                    cache.anchor_or_build(anchor_meta.id)
                }
            };
            let anchor = match next {
                LargeSearch::Scan => None,
                LargeSearch::Anchor(hnsw) => Some(Anchor::Cached(hnsw)),
                LargeSearch::Build => Some(Anchor::Build(
                    anchor_meta.id,
                    timeline.state_at(anchor_pos)?,
                )),
            };
            if let Some(anchor) = anchor {
                let mut delta = ChangeSet::default();
                for p in anchor_pos + 1..=pos {
                    for (node, vector) in timeline.changes_at(p)?.iter() {
                        delta.insert(*node, vector.clone());
                    }
                }
                (meta, Plan::Hnsw { anchor, delta })
            } else if cached.is_some() {
                return Ok(cached);
            } else {
                (meta, Plan::Exact(timeline.state_at(pos)?))
            }
        };

        let searcher = match plan {
            Plan::Exact(source) => Searcher::Exact(Arc::new(source.load()?)),
            Plan::Hnsw { anchor, delta } => {
                let anchor = match anchor {
                    Anchor::Cached(hnsw) => hnsw,
                    Anchor::Build(id, source) => {
                        let hnsw = Arc::new(self.build_hnsw(&source.load()?)?);
                        self.cache
                            .lock()
                            .insert(CacheKey::Anchor(id), CacheValue::Anchor(Arc::clone(&hnsw)));
                        hnsw
                    }
                };
                let added: Vec<(&NodeId, &Arc<[f32]>)> = delta
                    .iter()
                    .filter_map(|(node, v)| v.as_ref().map(|v| (node, v)))
                    .collect();
                let added = if added.is_empty() {
                    None
                } else {
                    Some(Arc::new(self.build_hnsw(added)?))
                };
                Searcher::Hnsw {
                    anchor,
                    added,
                    shadowed: Arc::new(delta.into_keys().collect()),
                }
            }
        };
        let searcher = Arc::new(searcher);
        self.cache.lock().insert(
            CacheKey::Snapshot(meta.id),
            CacheValue::Searcher(Arc::clone(&searcher)),
        );
        Ok(Some(searcher))
    }

    /// The snapshots in `range` (both ends included), oldest first.
    fn metas_in_range(&self, range: TimeRange) -> Vec<SnapshotMeta> {
        let mut metas = self.timeline.read().metas();
        metas.retain(|m| m.timestamp >= range.start() && m.timestamp <= range.end());
        metas
    }

    /// Call `f` for each snapshot in `range`, oldest first, with the full
    /// state and the changes since the snapshot before.
    ///
    /// The first call gets the changes of its own snapshot. This function
    /// holds the timeline lock only while it reads a change record or the
    /// location of a state.
    fn for_each_in_range(
        &self,
        range: TimeRange,
        mut f: impl FnMut(SnapshotMeta, &VectorMap, &ChangeSet, bool) -> Result<()>,
    ) -> Result<()> {
        let mut state: Option<VectorMap> = None;
        for meta in self.metas_in_range(range) {
            let (changes, first) = {
                let timeline = self.timeline.read();
                let Some(pos) = timeline.position_of(meta.timestamp) else {
                    // Another call removed it after the list was read.
                    state = None;
                    continue;
                };
                let changes = timeline.changes_at(pos)?;
                match state.as_mut() {
                    Some(s) => {
                        apply_changes(s, &changes);
                        (changes, false)
                    }
                    None => {
                        let source = timeline.state_at(pos)?;
                        drop(timeline);
                        state = Some(source.load()?);
                        (changes, true)
                    }
                }
            };
            if let Some(s) = state.as_ref() {
                f(meta, s, &changes, first)?;
            }
        }
        Ok(())
    }

    /// Finds k-nearest neighbors at a specific point in time.
    ///
    /// The search uses the newest snapshot at or before `timestamp`.
    ///
    /// # Arguments
    ///
    /// * `query_embedding` - The query vector to search for
    /// * `k` - Number of nearest neighbors to return
    /// * `timestamp` - The point in time to query at
    ///
    /// # Returns
    ///
    /// `(node_id, similarity_score)` pairs, most similar first. The score
    /// depends on the distance metric (for Cosine: 1.0 = identical).
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::index::vector::temporal::TemporalVectorIndex;
    ///
    /// # fn example(index: &TemporalVectorIndex) -> aletheiadb::core::error::Result<()> {
    /// let query = vec![0.1f32; 384];
    /// let timestamp_2023 = 1672531200000000; // 2023-01-01 in microseconds
    ///
    /// let results = index.find_similar_as_of(&query, 10, timestamp_2023.into())?;
    ///
    /// for (node_id, score) in results {
    ///     println!("Node {}: similarity = {:.3}", node_id, score);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Performance
    ///
    /// - The search scans a snapshot with at most `exact_search_limit` vectors.
    /// - It scans a larger snapshot too, until its group has had enough
    ///   searches to pay for an HNSW. The search then builds one, and the cache
    ///   keeps it.
    /// - The search reads a snapshot on disk from the spill file.
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - Query embedding dimensions don't match index dimensions
    /// - The spill file cannot be read
    pub fn find_similar_as_of(
        &self,
        query_embedding: &[f32],
        k: usize,
        timestamp: Timestamp,
    ) -> Result<Vec<(NodeId, f32)>> {
        let Some(searcher) = self.searcher_at(timestamp)? else {
            return Ok(Vec::new());
        };
        searcher
            .search(&self.hnsw_config, query_embedding, k)
            .map_err(|e| {
                Error::other(format!(
                    "Failed to search snapshot at timestamp {timestamp}: {e}"
                ))
            })
    }

    /// Finds k-nearest neighbors for a node at a specific point in time.
    pub fn find_similar_node_as_of(
        &self,
        _query_node_id: NodeId,
        _k: usize,
        timestamp: Timestamp,
    ) -> Result<Vec<(NodeId, f32)>> {
        if self.timeline.read().locate(timestamp).is_some() {
            return Err(Error::not_implemented(
                "Historical node vector retrieval",
                "Phase 4 feature - requires historical storage integration",
            ));
        }
        Ok(Vec::new())
    }

    /// Finds k-nearest neighbors across a time range.
    ///
    /// Searches each snapshot in the range, so a caller can see how
    /// similarity changed over time.
    ///
    /// # Arguments
    ///
    /// * `query_embedding` - The query vector to search for
    /// * `k` - Number of nearest neighbors to return per snapshot
    /// * `time_range` - The time period to search across
    ///
    /// # Returns
    ///
    /// A [`TemporalSearchResults`] with the hits of each snapshot in the range,
    /// oldest first.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::index::vector::temporal::TemporalVectorIndex;
    /// use aletheiadb::core::temporal::TimeRange;
    ///
    /// # fn example(index: &TemporalVectorIndex) -> aletheiadb::core::error::Result<()> {
    /// let query = vec![0.1f32; 384];
    /// let time_range = TimeRange::new(1672531200000000.into(), 1704067200000000.into()).unwrap(); // 2023-2024
    ///
    /// let results = index.find_similar_in_range(&query, 10, time_range)?;
    ///
    /// for (timestamp, snapshot_results) in results {
    ///     println!("At {}: found {} results", timestamp, snapshot_results.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Performance
    ///
    /// The state moves forward one change record at a time. The search scans
    /// it, or uses the HNSW of a large snapshot that has one.
    pub fn find_similar_in_range(
        &self,
        query_embedding: &[f32],
        k: usize,
        time_range: TimeRange,
    ) -> Result<TemporalSearchResults> {
        let mut results: TemporalSearchResults = Vec::new();
        self.for_each_in_range(time_range, |meta, state, _, _| {
            let hits = if self.exact_for(meta.len) || self.take_large_scan(meta.timestamp) {
                search::exact_search(&self.hnsw_config, state, query_embedding, k)?
            } else {
                match self.searcher_at(meta.timestamp)? {
                    Some(s) => s.search(&self.hnsw_config, query_embedding, k)?,
                    None => Vec::new(),
                }
            };
            results.push((meta.timestamp, hits));
            Ok(())
        })?;
        Ok(results)
    }

    /// Retrieves the semantic evolution of a node over time.
    ///
    /// Returns the vector of `node_id` at each snapshot in `time_range` that
    /// holds it, oldest first. It reads the vectors of this node only, so the
    /// cost does not grow with the number of nodes in the index.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::index::vector::temporal::TemporalVectorIndex;
    /// use aletheiadb::core::temporal::TimeRange;
    /// use aletheiadb::core::id::NodeId;
    ///
    /// # fn example(index: &TemporalVectorIndex) -> aletheiadb::core::error::Result<()> {
    /// let node_id = NodeId::new(42).unwrap();
    /// let time_range = TimeRange::new(1000000.into(), 2000000.into()).unwrap();
    ///
    /// let evolution = index.semantic_evolution(node_id, time_range)?;
    /// for (timestamp, vector) in evolution {
    ///     println!("At {}: vector length is {}", timestamp, vector.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn semantic_evolution(
        &self,
        node_id: NodeId,
        time_range: TimeRange,
    ) -> Result<Vec<(Timestamp, Arc<[f32]>)>> {
        let mut evolution = Vec::new();
        // The node's vector at the snapshot before, or `None` if that is not
        // known: at the first snapshot, and after a gap.
        let mut before: Option<Option<Arc<[f32]>>> = None;
        for meta in self.metas_in_range(time_range) {
            let timeline = self.timeline.read();
            let Some(pos) = timeline.position_of(meta.timestamp) else {
                // Another call removed it after the list was read.
                before = None;
                continue;
            };
            let vector = match before.take() {
                Some(vector) => timeline.node_change_at(pos, node_id)?.unwrap_or(vector),
                None => timeline.node_vector_at(pos, node_id)?,
            };
            drop(timeline);
            if let Some(vector) = &vector {
                evolution.push((meta.timestamp, Arc::clone(vector)));
            }
            before = Some(vector);
        }
        Ok(evolution)
    }

    /// Tracks semantic drift: how a node's similarity to a reference changed over time.
    ///
    /// # Arguments
    ///
    /// * `node_id` - The node whose drift to track
    /// * `reference_embedding` - The reference embedding to compare against
    /// * `time_range` - The time period to analyze
    ///
    /// # Returns
    ///
    /// `(timestamp, cosine_similarity)` for each snapshot that holds the node.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::index::vector::temporal::TemporalVectorIndex;
    /// use aletheiadb::core::temporal::TimeRange;
    /// use aletheiadb::core::id::NodeId;
    ///
    /// # fn example(index: &TemporalVectorIndex) -> aletheiadb::core::error::Result<()> {
    /// let node_id = NodeId::new(42).unwrap();
    /// let reference = vec![0.5f32; 384];
    /// let time_range = TimeRange::new(1000000.into(), 2000000.into()).unwrap();
    ///
    /// let drift_timeline = index.track_semantic_drift(node_id, &reference, time_range)?;
    /// for (timestamp, similarity) in drift_timeline {
    ///     println!("At {}: {:.3}", timestamp, similarity);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn track_semantic_drift(
        &self,
        node_id: NodeId,
        reference_embedding: &[f32],
        time_range: TimeRange,
    ) -> Result<Vec<(Timestamp, f32)>> {
        if reference_embedding.len() != self.dimensions() {
            return Err(VectorError::DimensionMismatch {
                expected: self.dimensions(),
                actual: reference_embedding.len(),
            }
            .into());
        }

        self.semantic_evolution(node_id, time_range)?
            .into_iter()
            .map(|(timestamp, vector)| {
                cosine_similarity(reference_embedding, &vector).map(|s| (timestamp, s))
            })
            .collect()
    }

    /// Calculates semantic drift between consecutive embeddings.
    pub fn calculate_consecutive_drift(
        &self,
        node_id: NodeId,
        time_range: TimeRange,
    ) -> Result<Vec<(Timestamp, f32)>> {
        let evolution = self.semantic_evolution(node_id, time_range)?;
        evolution
            .windows(2)
            .map(|w| cosine_similarity(&w[0].1, &w[1].1).map(|s| (w[1].0, 1.0 - s)))
            .collect()
    }

    /// Finds all nodes whose semantic drift exceeds a threshold within a time range.
    ///
    /// For each node, the drift is the largest distance between its vectors at
    /// two consecutive snapshots in the range that hold it.
    ///
    /// # Arguments
    ///
    /// * `threshold` - Minimum drift value to include in results
    /// * `time_range` - The time period to analyze
    /// * `metric` - Distance metric for measuring drift (Cosine, Euclidean, or Angular)
    ///
    /// # Returns
    ///
    /// `(node_id, drift_value)` pairs above the threshold, highest drift first.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::index::vector::temporal::{TemporalVectorIndex, DriftMetric};
    /// use aletheiadb::core::temporal::TimeRange;
    ///
    /// # fn example(index: &TemporalVectorIndex) -> aletheiadb::core::error::Result<()> {
    /// let time_range = TimeRange::new(1000000.into(), 2000000.into()).unwrap();
    /// let drifted = index.find_semantic_drift(0.3, time_range, DriftMetric::Cosine)?;
    /// for (node_id, drift) in drifted {
    ///     println!("Node {} drifted by {:.3}", node_id, drift);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Notes
    ///
    /// - Nodes with only one version in the time range are excluded
    /// - For a per-node timeline, use [`track_semantic_drift`](Self::track_semantic_drift)
    pub fn find_semantic_drift(
        &self,
        threshold: f32,
        time_range: TimeRange,
        metric: DriftMetric,
    ) -> Result<Vec<(NodeId, f32)>> {
        use std::collections::HashMap;

        if !threshold.is_finite() {
            return Err(VectorError::InvalidVector {
                reason: "Threshold must be a finite number".to_string(),
            }
            .into());
        }

        let mut last_vectors: HashMap<NodeId, Arc<[f32]>> = HashMap::new();
        let mut max_drifts: HashMap<NodeId, f32> = HashMap::new();
        self.for_each_in_range(time_range, |_, state, changes, first| {
            if first {
                last_vectors = state.iter().map(|(n, v)| (*n, Arc::clone(v))).collect();
                return Ok(());
            }
            for (node_id, vector) in changes {
                let Some(curr) = vector else { continue };
                if let Some(prev) = last_vectors.get(node_id) {
                    let drift = Self::compute_drift_distance(prev, curr, metric)?;
                    let entry = max_drifts.entry(*node_id).or_insert(0.0);
                    *entry = entry.max(drift);
                }
                last_vectors.insert(*node_id, Arc::clone(curr));
            }
            Ok(())
        })?;

        let mut results: Vec<(NodeId, f32)> = max_drifts
            .into_iter()
            .filter(|(_, drift)| *drift >= threshold && *drift > 0.0)
            .collect();
        results.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
        Ok(results)
    }

    /// Computes the drift distance between two vectors.
    fn compute_drift_distance(a: &[f32], b: &[f32], metric: DriftMetric) -> Result<f32> {
        match metric {
            DriftMetric::Cosine => Ok(1.0 - cosine_similarity(a, b)?),
            DriftMetric::Euclidean => euclidean_distance(a, b),
            DriftMetric::Angular => Ok(cosine_similarity(a, b)?.clamp(-1.0, 1.0).acos()),
        }
    }

    /// Returns information about all snapshots.
    pub fn get_snapshot_info(&self) -> Result<Vec<SnapshotInfo>> {
        let now = Self::current_timestamp()?;
        let dims = self.dimensions();
        Ok(self
            .timeline
            .read()
            .metas()
            .into_iter()
            .map(|meta| SnapshotInfo {
                snapshot_id: meta.id,
                timestamp: meta.timestamp,
                vector_count: meta.len,
                size_bytes: meta.len * dims * 4 + 1024,
                age: Duration::from_micros(
                    u64::try_from(now.wallclock() - meta.timestamp.wallclock()).unwrap_or(0),
                ),
            })
            .collect())
    }

    /// Returns the number of snapshots currently stored.
    pub fn snapshot_count(&self) -> usize {
        self.timeline.read().len()
    }

    /// Returns memory usage statistics for monitoring.
    pub fn memory_stats(&self) -> MemoryStats {
        let state = self.current_state.read();
        let timeline = self.timeline.read();
        MemoryStats {
            changes_accumulated_size: state.metadata.vectors_changed_since_snapshot.len(),
            vectors_changed_since_snapshot: state.metadata.vectors_changed_since_snapshot.len(),
            snapshots_since_full: timeline.recent_len(),
            total_snapshots: timeline.len(),
            current_vectors: state.vectors.len(),
        }
    }

    /// Returns the statistics of the snapshot tiers.
    pub fn tier_stats(&self) -> SnapshotTierStats {
        let timeline = self.timeline.read();
        SnapshotTierStats {
            recent_snapshots: timeline.recent_len(),
            recent_change_entries: timeline.recent_change_entries(),
            disk_snapshots: timeline.disk_len(),
            disk_bytes: timeline.disk_bytes(),
            cache_entries: self.cache.lock().len(),
            hnsw_builds: self.hnsw_builds.load(Ordering::Relaxed),
            spill_errors: timeline.spill_errors(),
        }
    }

    /// Returns the snapshot tier configuration.
    pub fn tier_config(&self) -> &SnapshotTierConfig {
        &self.tiers
    }

    /// Returns the current index (for current-state queries).
    pub fn current_index(&self) -> &HnswIndex {
        &self.current
    }

    /// Returns the vector dimensionality.
    pub fn dimensions(&self) -> usize {
        self.current.dimensions()
    }

    /// Returns the distance metric used.
    pub fn distance_metric(&self) -> DistanceMetric {
        self.current.distance_metric()
    }
}

fn missing_snapshot(pos: usize) -> Error {
    VectorError::IndexError(format!("no snapshot at position {pos}")).into()
}
#[cfg(test)]
mod coverage_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tiered_tests;
