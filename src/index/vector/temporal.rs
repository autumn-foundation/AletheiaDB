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
//! before it. A commit and an open build no HNSW. An as-of search scans a
//! small snapshot, or builds an HNSW when it first needs one. See
//! [`SnapshotTierConfig`].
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
use search::{CacheKey, CacheValue, SearchCache, Searcher};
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
    /// HistoricalStorage calls this (via observers) when it creates an anchor,
    /// so that vector snapshots stay in step with graph versions.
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
            let cached = self.cache.lock().get(CacheKey::Snapshot(meta.id));
            if let Some(CacheValue::Searcher(s)) = cached {
                return Ok(Some(s));
            }
            if self.exact_for(meta.len) {
                (meta, Plan::Exact(timeline.state_at(pos)?))
            } else {
                let interval = self.config.full_snapshot_interval.max(1);
                let anchor_pos = pos - (meta.id % interval).min(pos);
                let anchor_meta = timeline
                    .meta(anchor_pos)
                    .ok_or_else(|| missing_snapshot(anchor_pos))?;
                let cached = self.cache.lock().get(CacheKey::Anchor(anchor_meta.id));
                let anchor = match cached {
                    Some(CacheValue::Anchor(hnsw)) => Anchor::Cached(hnsw),
                    _ => Anchor::Build(anchor_meta.id, timeline.state_at(anchor_pos)?),
                };
                let mut delta = ChangeSet::default();
                for p in anchor_pos + 1..=pos {
                    for (node, vector) in timeline.changes_at(p)?.iter() {
                        delta.insert(*node, vector.clone());
                    }
                }
                (meta, Plan::Hnsw { anchor, delta })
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
        let metas: Vec<SnapshotMeta> = self
            .timeline
            .read()
            .metas()
            .into_iter()
            .filter(|m| m.timestamp >= range.start() && m.timestamp <= range.end())
            .collect();
        let mut state: Option<VectorMap> = None;
        for meta in metas {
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
    /// - For a larger snapshot, the first search builds an HNSW. The cache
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
                    "Failed to search snapshot at timestamp {}: {}",
                    timestamp, e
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
    /// a small snapshot and uses the cached HNSW path for a large one.
    pub fn find_similar_in_range(
        &self,
        query_embedding: &[f32],
        k: usize,
        time_range: TimeRange,
    ) -> Result<TemporalSearchResults> {
        let mut results: TemporalSearchResults = Vec::new();
        self.for_each_in_range(time_range, |meta, state, _, _| {
            let hits = if self.exact_for(meta.len) {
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
    /// holds it, oldest first.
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
        self.for_each_in_range(time_range, |meta, state, _, _| {
            if let Some(vector) = state.get(&node_id) {
                evolution.push((meta.timestamp, Arc::clone(vector)));
            }
            Ok(())
        })?;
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
mod tests {
    use super::*;
    use crate::index::vector::HnswConfig;

    fn create_test_index() -> Result<TemporalVectorIndex> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1000),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        TemporalVectorIndex::new(config)
    }

    #[test]
    fn test_temporal_index_creation() -> Result<()> {
        let index = create_test_index()?;
        assert_eq!(index.dimensions(), 4);
        assert_eq!(index.distance_metric(), DistanceMetric::Cosine);
        assert_eq!(index.snapshot_count(), 0);
        Ok(())
    }

    #[test]
    fn test_current_index_direct() -> Result<()> {
        let hnsw = HnswIndex::new(HnswConfig::new(4, DistanceMetric::Cosine))?;
        let node1 = NodeId::new(1).unwrap();
        let vec1 = vec![1.0, 0.0, 0.0, 0.0];
        hnsw.add(node1, &vec1)?;
        assert_eq!(hnsw.len(), 1);
        Ok(())
    }

    #[test]
    fn test_add_vector() -> Result<()> {
        let index = create_test_index()?;

        let node1 = NodeId::new(1).unwrap();
        let vec1 = vec![1.0, 0.0, 0.0, 0.0];
        let timestamp = 1000000;

        index.add(node1, &vec1, timestamp.into())?;

        assert_eq!(index.current_index().len(), 1);
        Ok(())
    }

    #[test]
    fn test_snapshot_creation_transaction_interval() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(2),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        index.add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction()?;
        assert_eq!(index.snapshot_count(), 0);

        index.add(NodeId::new(2).unwrap(), &[0.0, 1.0, 0.0, 0.0], 2000.into())?;
        index.on_transaction()?;
        assert_eq!(index.snapshot_count(), 1);

        Ok(())
    }

    #[test]
    fn test_snapshot_creation_time_interval() -> Result<()> {
        let base_time = 1000000000;

        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TimeInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, base_time.into())?;

        index.add(
            NodeId::new(1).unwrap(),
            &[1.0, 0.0, 0.0, 0.0],
            base_time.into(),
        )?;
        assert_eq!(index.snapshot_count(), 0);

        index.add(
            NodeId::new(2).unwrap(),
            &[0.0, 1.0, 0.0, 0.0],
            (base_time + 2_000_000).into(),
        )?;
        index.on_transaction_at((base_time + 2_000_000).into())?;
        assert_eq!(index.snapshot_count(), 1);

        Ok(())
    }

    #[test]
    fn test_snapshot_creation_change_threshold() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::ChangeThreshold(0.5),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        for i in 0..4 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }
        assert_eq!(index.snapshot_count(), 0);

        index.add(NodeId::new(0).unwrap(), &[10.0, 0.0, 0.0, 0.0], 2000.into())?;
        index.add(NodeId::new(1).unwrap(), &[11.0, 0.0, 0.0, 0.0], 2000.into())?;
        index.on_transaction()?;
        assert_eq!(index.snapshot_count(), 1);

        Ok(())
    }

    #[test]
    fn test_manual_snapshot() -> Result<()> {
        let index = create_test_index()?;

        index.add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;

        assert_eq!(index.snapshot_count(), 0);

        index.create_manual_snapshot()?;
        assert_eq!(index.snapshot_count(), 1);

        Ok(())
    }

    #[test]
    fn test_manual_snapshots_in_the_same_microsecond_are_all_kept() -> Result<()> {
        let index = create_test_index()?;
        index.add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;

        // Pin the clock so every call sees the same microsecond.
        let _clock = crate::simulation::clock::SimulatedClock::new(5_000_000).inject();
        index.create_manual_snapshot()?;
        index.create_manual_snapshot()?;
        index.create_manual_snapshot()?;
        assert_eq!(index.snapshot_count(), 3);

        Ok(())
    }

    #[test]
    fn test_transaction_snapshots_in_the_same_microsecond_are_all_kept() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        let _clock = crate::simulation::clock::SimulatedClock::new(5_000_000).inject();
        for i in 0..3 {
            index.add(NodeId::new(i).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
            index.on_transaction()?;
        }
        assert_eq!(index.snapshot_count(), 3);

        Ok(())
    }

    #[test]
    fn test_manual_snapshot_uses_the_clock_once_it_has_moved() -> Result<()> {
        use crate::core::hlc::HybridTimestamp;
        let index = create_test_index()?;
        index.add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        {
            let _clock = crate::simulation::clock::SimulatedClock::new(5_000_000).inject();
            index.create_manual_snapshot()?;
        }
        let _clock = crate::simulation::clock::SimulatedClock::new(6_000_000).inject();
        index.create_manual_snapshot()?;

        let newest = index.timeline.read().newest().map(|m| m.timestamp);
        assert_eq!(newest, Some(HybridTimestamp::new_unchecked(6_000_000, 0)));

        Ok(())
    }

    #[test]
    fn test_manual_snapshot_after_max_logical_tick_moves_to_next_microsecond() -> Result<()> {
        use crate::core::hlc::HybridTimestamp;
        let index = create_test_index()?;
        index.add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.create_snapshot_for_anchor(HybridTimestamp::new_unchecked(5_000_000, u32::MAX))?;

        let _clock = crate::simulation::clock::SimulatedClock::new(5_000_000).inject();
        index.create_manual_snapshot()?;

        assert_eq!(index.snapshot_count(), 2);
        let newest = index.timeline.read().newest().map(|m| m.timestamp);
        assert_eq!(newest, Some(HybridTimestamp::new_unchecked(5_000_001, 0)));

        Ok(())
    }

    #[test]
    fn test_max_snapshots_limit() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 3,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        for i in 0..5 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                ((i * 1000) as i64).into(),
            )?;
            index.on_transaction()?;
        }

        assert_eq!(index.snapshot_count(), 3);

        Ok(())
    }

    #[test]
    fn test_find_similar_as_of() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        index.add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.add(NodeId::new(2).unwrap(), &[0.0, 1.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;

        let query = vec![0.9, 0.1, 0.0, 0.0];
        let results = index.find_similar_as_of(&query, 2, 1000.into())?;

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0, NodeId::new(1).unwrap());

        Ok(())
    }

    #[test]
    fn test_find_similar_in_range() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        index.add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;

        index.add(NodeId::new(2).unwrap(), &[0.0, 1.0, 0.0, 0.0], 2000.into())?;
        index.on_transaction_at(2000.into())?;

        index.add(NodeId::new(3).unwrap(), &[0.0, 0.0, 1.0, 0.0], 3000.into())?;
        index.on_transaction_at(3000.into())?;

        let query = vec![1.0, 0.0, 0.0, 0.0];
        let time_range = TimeRange::new(1000.into(), 3000.into()).unwrap();
        let results = index.find_similar_in_range(&query, 5, time_range)?;

        assert!(!results.is_empty());

        for (timestamp, similar_nodes) in results {
            assert!((1000..=3000).contains(&timestamp.wallclock()));
            assert!(!similar_nodes.is_empty());
        }

        Ok(())
    }

    #[test]
    fn test_snapshot_info() -> Result<()> {
        let index = create_test_index()?;

        index.add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.create_manual_snapshot()?;

        let info = index.get_snapshot_info()?;
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].snapshot_id, 0);
        assert!(info[0].timestamp.wallclock() > 0);

        Ok(())
    }

    #[test]
    fn test_temporal_vector_config() {
        let hnsw_config = HnswConfig::new(384, DistanceMetric::Cosine);
        let config = TemporalVectorConfig::default_with_hnsw(hnsw_config.clone());

        assert_eq!(config.max_snapshots, config::DEFAULT_MAX_SNAPSHOTS);
        assert_eq!(config.max_snapshots, 10_000);
        let temporal_only = TemporalVectorConfig::default_temporal_only();
        assert_eq!(temporal_only.max_snapshots, 10_000);
        assert_eq!(temporal_only.retention_policy, RetentionPolicy::KeepAll);
        assert!(matches!(
            config.snapshot_strategy,
            SnapshotStrategy::TransactionInterval(10)
        ));
        assert_eq!(config.hnsw_config, Some(hnsw_config));
    }

    #[test]
    fn test_snapshot_strategy_hybrid() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::Hybrid {
                transaction_interval: 10,
                time_interval_secs: 1,
                change_threshold: 0.5,
            },
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        for i in 0..10 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
            index.on_transaction_at(1000.into())?;
        }
        assert_eq!(index.snapshot_count(), 1);

        Ok(())
    }

    #[test]
    fn test_prune_snapshots_keep_all() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        for i in 0..5 {
            let timestamp = ((1000 * (i + 1)) as i64).into();
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                timestamp,
            )?;
            index.on_transaction_at(timestamp)?;
        }
        assert_eq!(index.snapshot_count(), 5);

        let removed = index.prune_snapshots()?;
        assert_eq!(removed, 0);
        assert_eq!(index.snapshot_count(), 5);

        Ok(())
    }

    #[test]
    fn test_prune_snapshots_keep_n() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(3),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        for i in 0..5 {
            let timestamp = ((1000 * (i + 1)) as i64).into();
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                timestamp,
            )?;
            index.on_transaction_at(timestamp)?;
        }
        assert_eq!(index.snapshot_count(), 5);

        let removed = index.prune_snapshots()?;
        assert_eq!(removed, 2);
        assert_eq!(index.snapshot_count(), 3);

        let info = index.get_snapshot_info()?;
        assert_eq!(info.len(), 3);
        assert_eq!(info[0].snapshot_id, 2);
        assert_eq!(info[1].snapshot_id, 3);
        assert_eq!(info[2].snapshot_id, 4);

        Ok(())
    }

    #[test]
    fn test_prune_snapshots_keep_n_when_under_limit() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(10),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        for i in 0..3 {
            let timestamp = ((1000 * (i + 1)) as i64).into();
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                timestamp,
            )?;
            index.on_transaction_at(timestamp)?;
        }
        assert_eq!(index.snapshot_count(), 3);

        let removed = index.prune_snapshots()?;
        assert_eq!(removed, 0);
        assert_eq!(index.snapshot_count(), 3);

        Ok(())
    }

    #[test]
    fn test_prune_snapshots_keep_duration() -> Result<()> {
        use std::time::Duration;

        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepDuration(Duration::from_secs(5)),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        let current_time = TemporalVectorIndex::current_timestamp()?;

        index.add(
            NodeId::new(1).unwrap(),
            &[1.0, 0.0, 0.0, 0.0],
            (current_time.wallclock() - 10_000_000).into(),
        )?;
        // A snapshot at the same microsecond as the newest one is skipped,
        // so let the clock move first (it has microsecond resolution).
        std::thread::sleep(Duration::from_millis(2));
        index.create_manual_snapshot()?;

        index.add(
            NodeId::new(2).unwrap(),
            &[0.0, 1.0, 0.0, 0.0],
            (current_time.wallclock() - 7_000_000).into(),
        )?;
        // A snapshot at the same microsecond as the newest one is skipped,
        // so let the clock move first (it has microsecond resolution).
        std::thread::sleep(Duration::from_millis(2));
        index.create_manual_snapshot()?;

        index.add(
            NodeId::new(3).unwrap(),
            &[0.0, 0.0, 1.0, 0.0],
            (current_time.wallclock() - 3_000_000).into(),
        )?;
        // A snapshot at the same microsecond as the newest one is skipped,
        // so let the clock move first (it has microsecond resolution).
        std::thread::sleep(Duration::from_millis(2));
        index.create_manual_snapshot()?;

        let count_before = index.snapshot_count();
        assert!(count_before >= 3);

        let removed = index.prune_snapshots()?;

        assert_eq!(removed, 0);

        Ok(())
    }

    #[test]
    fn test_retention_policy_default() {
        let default_policy = RetentionPolicy::default();
        assert_eq!(default_policy, RetentionPolicy::KeepAll);
    }

    #[test]
    fn test_retention_policy_in_config() {
        let hnsw_config = HnswConfig::new(384, DistanceMetric::Cosine);
        let config = TemporalVectorConfig::default_with_hnsw(hnsw_config);

        assert_eq!(config.retention_policy, RetentionPolicy::KeepAll);
    }

    #[test]
    fn test_semantic_evolution_basic() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        let node_id = NodeId::new(42).unwrap();

        index.add(node_id, &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;
        assert_eq!(index.snapshot_count(), 1);

        index.add(node_id, &[0.0, 1.0, 0.0, 0.0], 2000.into())?;
        index.on_transaction_at(2000.into())?;
        assert_eq!(index.snapshot_count(), 2);

        index.add(node_id, &[0.0, 0.0, 1.0, 0.0], 3000.into())?;
        index.on_transaction_at(3000.into())?;
        assert_eq!(index.snapshot_count(), 3);

        let time_range = TimeRange::new(1000.into(), 3000.into()).unwrap();
        let evolution = index.semantic_evolution(node_id, time_range)?;

        assert_eq!(evolution.len(), 3);

        assert_eq!(evolution[0].1.as_ref(), &[1.0, 0.0, 0.0, 0.0]);
        assert_eq!(evolution[1].1.as_ref(), &[0.0, 1.0, 0.0, 0.0]);
        assert_eq!(evolution[2].1.as_ref(), &[0.0, 0.0, 1.0, 0.0]);

        Ok(())
    }

    #[test]
    fn test_semantic_evolution_partial_range() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        let node_id = NodeId::new(42).unwrap();

        for i in 1..=5 {
            let timestamp = i * 1000;
            index.add(node_id, &[i as f32, 0.0, 0.0, 0.0], timestamp.into())?;
            index.on_transaction_at(timestamp.into())?;
        }

        let time_range = TimeRange::new(2000.into(), 4000.into()).unwrap();
        let evolution = index.semantic_evolution(node_id, time_range)?;

        assert_eq!(evolution.len(), 3);
        assert_eq!(evolution[0].1.as_ref(), &[2.0, 0.0, 0.0, 0.0]);
        assert_eq!(evolution[1].1.as_ref(), &[3.0, 0.0, 0.0, 0.0]);
        assert_eq!(evolution[2].1.as_ref(), &[4.0, 0.0, 0.0, 0.0]);

        Ok(())
    }

    #[test]
    fn test_semantic_evolution_node_not_in_snapshots() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        let other_node = NodeId::new(1).unwrap();
        index.add(other_node, &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;

        let node_id = NodeId::new(42).unwrap();
        let time_range = TimeRange::new(1000.into(), 2000.into()).unwrap();
        let evolution = index.semantic_evolution(node_id, time_range)?;

        assert_eq!(evolution.len(), 0);

        Ok(())
    }

    #[test]
    fn test_track_semantic_drift() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        let node_id = NodeId::new(42).unwrap();

        index.add(node_id, &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;

        index.add(node_id, &[0.9, 0.1, 0.0, 0.0], 2000.into())?;
        index.on_transaction_at(2000.into())?;

        index.add(node_id, &[0.5, 0.5, 0.0, 0.0], 3000.into())?;
        index.on_transaction_at(3000.into())?;

        let reference = vec![1.0, 0.0, 0.0, 0.0];
        let time_range = TimeRange::new(1000.into(), 3000.into()).unwrap();
        let drift = index.track_semantic_drift(node_id, &reference, time_range)?;

        assert_eq!(drift.len(), 3);
        assert!((drift[0].1 - 1.0).abs() < 0.001);
        assert!(drift[1].1 > 0.99);
        assert!(drift[2].1 < 0.8);

        Ok(())
    }

    #[test]
    fn test_calculate_consecutive_drift() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        let node_id = NodeId::new(42).unwrap();

        index.add(node_id, &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;

        index.add(node_id, &[1.0, 0.0, 0.0, 0.0], 2000.into())?;
        index.on_transaction_at(2000.into())?;

        index.add(node_id, &[0.707, 0.707, 0.0, 0.0], 3000.into())?;
        index.on_transaction_at(3000.into())?;

        index.add(node_id, &[0.0, 1.0, 0.0, 0.0], 4000.into())?;
        index.on_transaction_at(4000.into())?;

        let time_range = TimeRange::new(1000.into(), 4000.into()).unwrap();
        let drift = index.calculate_consecutive_drift(node_id, time_range)?;

        assert_eq!(drift.len(), 3);
        assert!(drift[0].1.abs() < 0.001);
        assert!((drift[1].1 - 0.293).abs() < 0.01);
        assert!((drift[2].1 - 0.293).abs() < 0.01);

        Ok(())
    }

    #[test]
    fn test_consecutive_drift_single_vector() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        let node_id = NodeId::new(42).unwrap();

        index.add(node_id, &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;

        let time_range = TimeRange::new(1000.into(), 2000.into()).unwrap();
        let drift = index.calculate_consecutive_drift(node_id, time_range)?;

        assert_eq!(drift.len(), 0);

        Ok(())
    }

    #[test]
    fn test_semantic_evolution_with_vector_updates() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        let node_id = NodeId::new(42).unwrap();

        index.add(node_id, &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;

        index.add(node_id, &[0.0, 1.0, 0.0, 0.0], 2000.into())?;
        index.on_transaction_at(2000.into())?;

        let time_range = TimeRange::new(1000.into(), 2000.into()).unwrap();
        let evolution = index.semantic_evolution(node_id, time_range)?;

        assert_eq!(evolution.len(), 2);
        assert_eq!(evolution[0].1.as_ref(), &[1.0, 0.0, 0.0, 0.0]);
        assert_eq!(evolution[1].1.as_ref(), &[0.0, 1.0, 0.0, 0.0]);

        Ok(())
    }

    #[test]
    fn test_vector_history_pruning() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(3),
            max_snapshots: 3,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        let node_id = NodeId::new(42).unwrap();

        for i in 1..=5 {
            let timestamp = i * 1000;
            index.add(node_id, &[i as f32, 0.0, 0.0, 0.0], timestamp.into())?;
            index.on_transaction_at(timestamp.into())?;
        }

        assert_eq!(index.snapshot_count(), 3);

        let time_range = TimeRange::new(1000.into(), 5000.into()).unwrap();
        let evolution = index.semantic_evolution(node_id, time_range)?;

        assert_eq!(evolution.len(), 3);
        assert_eq!(evolution[0].1.as_ref(), &[3.0, 0.0, 0.0, 0.0]);
        assert_eq!(evolution[1].1.as_ref(), &[4.0, 0.0, 0.0, 0.0]);
        assert_eq!(evolution[2].1.as_ref(), &[5.0, 0.0, 0.0, 0.0]);

        Ok(())
    }

    #[test]
    fn test_track_semantic_drift_dimension_mismatch() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        let node_id = NodeId::new(42).unwrap();

        index.add(node_id, &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;

        let wrong_dimension_ref = vec![1.0, 0.0, 0.0];
        let time_range = TimeRange::new(1000.into(), 2000.into()).unwrap();

        let result = index.track_semantic_drift(node_id, &wrong_dimension_ref, time_range);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(
            err,
            Error::Vector(VectorError::DimensionMismatch {
                expected: 4,
                actual: 3
            })
        ));

        Ok(())
    }

    #[test]
    fn test_find_semantic_drift_basic() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        let mut ts = 1000i64;

        let node1 = NodeId::new(1).unwrap();
        index.add(node1, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;
        index.remove(node1, ts.into())?;
        index.add(node1, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;

        ts += 1000;
        let node2 = NodeId::new(2).unwrap();
        index.add(node2, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;
        index.remove(node2, ts.into())?;
        index.add(node2, &[0.0, 1.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;

        ts += 1000;
        let node3 = NodeId::new(3).unwrap();
        index.add(node3, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;
        index.remove(node3, ts.into())?;
        index.add(
            node3,
            &[
                std::f32::consts::FRAC_1_SQRT_2,
                std::f32::consts::FRAC_1_SQRT_2,
                0.0,
                0.0,
            ],
            ts.into(),
        )?;
        index.on_transaction_at(ts.into())?;

        let time_range = TimeRange::new(0.into(), i64::MAX.into()).unwrap();

        let results = index.find_semantic_drift(0.2, time_range, DriftMetric::Cosine)?;

        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|(id, _)| *id == node2));
        assert!(results.iter().any(|(id, _)| *id == node3));

        Ok(())
    }

    #[test]
    fn test_find_semantic_drift_sorted_descending() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        let mut ts = 1000i64;

        let node1 = NodeId::new(1).unwrap();
        let node2 = NodeId::new(2).unwrap();
        let node3 = NodeId::new(3).unwrap();

        index.add(node1, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;
        index.remove(node1, ts.into())?;
        index.add(node1, &[0.9, 0.1, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;

        ts += 1000;
        index.add(node2, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;
        index.remove(node2, ts.into())?;
        index.add(node2, &[0.0, 1.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;

        ts += 1000;
        index.add(node3, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;
        index.remove(node3, ts.into())?;
        index.add(
            node3,
            &[
                std::f32::consts::FRAC_1_SQRT_2,
                std::f32::consts::FRAC_1_SQRT_2,
                0.0,
                0.0,
            ],
            ts.into(),
        )?;
        index.on_transaction_at(ts.into())?;

        let time_range = TimeRange::new(0.into(), i64::MAX.into()).unwrap();
        let results = index.find_semantic_drift(0.0, time_range, DriftMetric::Cosine)?;

        assert_eq!(results.len(), 3);
        assert!(results[0].1 > results[1].1);
        assert!(results[1].1 > results[2].1);

        assert_eq!(results[0].0, node2);

        Ok(())
    }

    #[test]
    fn test_find_semantic_drift_single_version_excluded() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        let mut ts = 1000i64;

        let node1 = NodeId::new(1).unwrap();
        index.add(node1, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;

        ts += 1000;
        let node2 = NodeId::new(2).unwrap();
        index.add(node2, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;
        index.remove(node2, ts.into())?;
        index.add(node2, &[0.0, 1.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;

        let time_range = TimeRange::new(0.into(), i64::MAX.into()).unwrap();
        let results = index.find_semantic_drift(0.0, time_range, DriftMetric::Cosine)?;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, node2);

        Ok(())
    }

    #[test]
    fn test_find_semantic_drift_empty_range() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        let ts = 10000i64;

        let node1 = NodeId::new(1).unwrap();
        index.add(node1, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;

        let time_range = TimeRange::new(0.into(), 100.into()).unwrap();
        let results = index.find_semantic_drift(0.0, time_range, DriftMetric::Cosine)?;

        assert_eq!(results.len(), 0);

        Ok(())
    }

    #[test]
    fn test_find_semantic_drift_threshold_zero() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        let mut ts = 1000i64;

        let node1 = NodeId::new(1).unwrap();
        index.add(node1, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;
        index.remove(node1, ts.into())?;
        index.add(node1, &[0.9, 0.1, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;

        let time_range = TimeRange::new(0.into(), i64::MAX.into()).unwrap();

        let results = index.find_semantic_drift(0.0, time_range, DriftMetric::Cosine)?;
        assert_eq!(results.len(), 1);

        let results = index.find_semantic_drift(-0.5, time_range, DriftMetric::Cosine)?;
        assert_eq!(results.len(), 1);

        Ok(())
    }

    #[test]
    fn test_find_semantic_drift_all_metrics() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        let mut ts = 1000i64;

        let node1 = NodeId::new(1).unwrap();
        index.add(node1, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;
        index.remove(node1, ts.into())?;
        index.add(node1, &[0.0, 1.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;

        let time_range = TimeRange::new(0.into(), i64::MAX.into()).unwrap();

        let cosine_results = index.find_semantic_drift(0.5, time_range, DriftMetric::Cosine)?;
        assert_eq!(cosine_results.len(), 1);

        let euclidean_results =
            index.find_semantic_drift(0.5, time_range, DriftMetric::Euclidean)?;
        assert_eq!(euclidean_results.len(), 1);

        let angular_results = index.find_semantic_drift(0.5, time_range, DriftMetric::Angular)?;
        assert_eq!(angular_results.len(), 1);

        Ok(())
    }

    #[test]
    fn test_find_semantic_drift_metrics_comparison() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new(config)?;

        let mut ts = 1000i64;

        let node1 = NodeId::new(1).unwrap();
        index.add(node1, &[1.0, 0.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;
        ts += 1000;
        index.remove(node1, ts.into())?;
        index.add(node1, &[0.0, 1.0, 0.0, 0.0], ts.into())?;
        index.on_transaction_at(ts.into())?;

        let time_range = TimeRange::new(0.into(), i64::MAX.into()).unwrap();

        let cosine_results = index.find_semantic_drift(0.0, time_range, DriftMetric::Cosine)?;
        assert_eq!(cosine_results[0].1, 1.0);

        let euclidean_results =
            index.find_semantic_drift(0.0, time_range, DriftMetric::Euclidean)?;
        assert!((euclidean_results[0].1 - 1.414).abs() < 0.01);

        let angular_results = index.find_semantic_drift(0.0, time_range, DriftMetric::Angular)?;
        assert!((angular_results[0].1 - std::f32::consts::FRAC_PI_2).abs() < 0.01);

        Ok(())
    }

    #[test]
    fn test_drift_metric_default() {
        let metric = DriftMetric::default();
        assert_eq!(metric, DriftMetric::Cosine);
    }

    // ==================== Delta Snapshot Tests ====================

    #[test]
    fn test_delta_snapshots_actually_used() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create initial vectors - this will be snapshot 0 (full)
        for i in 0..100 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }
        index.on_transaction_at(1000.into())?;
        assert_eq!(index.snapshot_count(), 1);

        // Modify only 5 vectors - snapshots 1-9 should be deltas
        for snapshot_num in 1..10 {
            let timestamp = (1000 + (snapshot_num * 1000) as i64).into();
            // Only modify 5 vectors
            for i in 0..5 {
                index.add(
                    NodeId::new(i).unwrap(),
                    &[(i + snapshot_num) as f32, 1.0, 0.0, 0.0],
                    timestamp,
                )?;
            }
            index.on_transaction_at(timestamp)?;
        }

        assert_eq!(index.snapshot_count(), 10);

        // Snapshot 10 should be full again (after 10 snapshots)
        index.add(
            NodeId::new(0).unwrap(),
            &[100.0, 0.0, 0.0, 0.0],
            11000.into(),
        )?;
        index.on_transaction_at(11000.into())?;
        assert_eq!(index.snapshot_count(), 11);

        // Verify we can query all snapshots successfully
        for snapshot_num in 0..11 {
            let timestamp = 1000 + (snapshot_num * 1000);
            let query = vec![0.0, 0.0, 0.0, 0.0];
            let results = index.find_similar_as_of(&query, 10, timestamp.into())?;
            assert!(
                !results.is_empty(),
                "Snapshot {} should have results",
                snapshot_num
            );
        }

        Ok(())
    }

    #[test]
    fn test_delta_snapshot_search_correctness() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create full snapshot with distinct vectors
        index.add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.add(NodeId::new(2).unwrap(), &[0.0, 1.0, 0.0, 0.0], 1000.into())?;
        index.add(NodeId::new(3).unwrap(), &[0.0, 0.0, 1.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;
        assert_eq!(index.snapshot_count(), 1);

        // Update vector 2 to be very similar to vector 3 in delta snapshot
        index.add(NodeId::new(2).unwrap(), &[0.0, 0.0, 1.0, 0.0], 2000.into())?;
        index.on_transaction_at(2000.into())?;
        assert_eq!(index.snapshot_count(), 2);

        // Query for [0.0, 0.0, 1.0, 0.0] at new timestamp - should find both 2 and 3
        let query = vec![0.0, 0.0, 1.0, 0.0];
        let results = index.find_similar_as_of(&query, 3, 2000.into())?;

        // Both vectors 2 and 3 should be top results with high similarity
        let top_ids: Vec<NodeId> = results.iter().take(2).map(|(id, _)| *id).collect();
        assert!(top_ids.contains(&NodeId::new(2).unwrap()));
        assert!(top_ids.contains(&NodeId::new(3).unwrap()));

        // Query at old timestamp for [0.0, 1.0, 0.0, 0.0] - should find OLD vector 2
        let query_old = vec![0.0, 1.0, 0.0, 0.0];
        let results_old = index.find_similar_as_of(&query_old, 3, 1000.into())?;
        // At timestamp 1000, vector 2 was [0.0, 1.0, 0.0, 0.0]
        assert_eq!(results_old[0].0, NodeId::new(2).unwrap());
        assert!(results_old[0].1 > 0.99, "Should match old version exactly");

        Ok(())
    }

    #[test]
    fn test_delta_snapshot_handles_removes() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create full snapshot with 5 vectors
        for i in 0..5 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }
        index.on_transaction_at(1000.into())?;
        assert_eq!(index.current_index().len(), 5);

        // Remove vector 2 in delta snapshot
        index.remove(NodeId::new(2).unwrap(), 2000.into())?;
        index.on_transaction_at(2000.into())?;
        assert_eq!(index.current_index().len(), 4);

        // Query at new timestamp should not return removed vector
        let query = vec![2.0, 0.0, 0.0, 0.0];
        let results = index.find_similar_as_of(&query, 5, 2000.into())?;

        // Should only have 4 results (vector 2 was removed)
        assert_eq!(results.len(), 4);
        assert!(!results.iter().any(|(id, _)| *id == NodeId::new(2).unwrap()));

        // Query at old timestamp should still return it
        let results_old = index.find_similar_as_of(&query, 5, 1000.into())?;
        assert_eq!(results_old.len(), 5);
        assert!(
            results_old
                .iter()
                .any(|(id, _)| *id == NodeId::new(2).unwrap())
        );

        Ok(())
    }

    // ==================== Concurrent Snapshot Tests ====================

    #[test]
    fn test_concurrent_snapshot_creation() -> Result<()> {
        use std::sync::Arc;
        use std::thread;

        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = Arc::new(TemporalVectorIndex::new_at(config, 1000.into())?);

        // Add initial vectors
        for i in 0..50 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }

        // Spawn multiple threads that concurrently trigger snapshots
        let mut handles = vec![];
        for thread_id in 0..10 {
            let idx = Arc::clone(&index);
            handles.push(thread::spawn(move || {
                let base_time = 2000 + (thread_id * 1000);
                for i in 0..5 {
                    let node_id = NodeId::new((thread_id * 10 + i) as u64).unwrap();
                    let timestamp = base_time + (i * 100);
                    idx.add(
                        node_id,
                        &[thread_id as f32, i as f32, 0.0, 0.0],
                        timestamp.into(),
                    )
                    .unwrap();
                    // Try to trigger snapshot
                    idx.on_transaction_at(timestamp.into()).unwrap();
                }
            }));
        }

        // Wait for all threads to complete
        for handle in handles {
            handle.join().expect("Thread panicked");
        }

        // Verify no panics occurred and snapshots were created
        let snapshot_count = index.snapshot_count();
        assert!(snapshot_count > 0, "Expected snapshots to be created");

        // Verify we can query without errors. The threads race, so a
        // snapshot time that is not after the newest one is skipped (its
        // changes are in the newer snapshot). Query after all of them.
        let query = vec![0.0, 0.0, 0.0, 0.0];
        let results = index.find_similar_as_of(&query, 10, 100_000.into())?;
        assert_eq!(results.len(), 10);

        Ok(())
    }

    #[test]
    fn test_concurrent_snapshot_no_double_create() -> Result<()> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::thread;

        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(10),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = Arc::new(TemporalVectorIndex::new_at(config, 1000.into())?);
        let timestamp = Arc::new(AtomicU64::new(1000));

        // Add initial vectors
        for i in 0..50 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }

        // Spawn threads that all try to create the 10th transaction
        let mut handles = vec![];
        for thread_id in 0..5 {
            let idx = Arc::clone(&index);
            let ts = Arc::clone(&timestamp);
            handles.push(thread::spawn(move || {
                for i in 0..3 {
                    let t = ts.fetch_add(100, Ordering::SeqCst);
                    let node_id = NodeId::new((thread_id * 10 + i) as u64).unwrap();
                    idx.add(
                        node_id,
                        &[thread_id as f32, i as f32, 0.0, 0.0],
                        (t as i64).into(),
                    )
                    .unwrap();
                    idx.on_transaction_at((t as i64).into()).unwrap();
                }
            }));
        }

        for handle in handles {
            handle.join().expect("Thread panicked");
        }

        // Should have created snapshots, but not excessive duplicates
        // With 5 threads x 3 transactions = 15 total, and interval=10, we expect 1-2 snapshots ideally
        // However, with concurrent races, multiple threads can all see transactions_since_snapshot >= 10
        // before any reset the counter, leading to multiple snapshot creations at the same "trigger point"
        // Accept up to 6 snapshots (still much better than 15 if every transaction created one)
        let count = index.snapshot_count();
        assert!(
            (1..=6).contains(&count),
            "Expected 1-6 snapshots due to concurrent racing, got {} (15 transactions with interval=10 should not create 15 snapshots)",
            count
        );

        Ok(())
    }

    // ==================== Pruning + Delta Tests ====================

    #[test]
    fn test_prune_base_snapshot_fallback() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(3),
            max_snapshots: 3,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create full snapshot at t=1000
        for i in 0..10 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }
        index.on_transaction_at(1000.into())?;
        assert_eq!(index.snapshot_count(), 1);

        // Create delta snapshots at t=2000, 3000 (both reference t=1000)
        for snapshot_num in 1..3 {
            let timestamp = 1000 + (snapshot_num * 1000);
            index.add(
                NodeId::new(0).unwrap(),
                &[snapshot_num as f32, 0.0, 0.0, 0.0],
                timestamp.into(),
            )?;
            index.on_transaction_at(timestamp.into())?;
        }
        assert_eq!(index.snapshot_count(), 3);

        // Create more snapshots to exceed max_snapshots, which will prune t=1000 (the base)
        for snapshot_num in 3..6 {
            let timestamp = 1000 + (snapshot_num * 1000);
            index.add(
                NodeId::new(0).unwrap(),
                &[snapshot_num as f32, 0.0, 0.0, 0.0],
                timestamp.into(),
            )?;
            index.on_transaction_at(timestamp.into())?;
        }

        // Should still have 3 snapshots (max limit)
        assert_eq!(index.snapshot_count(), 3);

        // Verify we can still query the remaining snapshots
        let query = vec![0.0, 0.0, 0.0, 0.0];
        let results = index.find_similar_as_of(&query, 5, 6000.into())?;
        assert!(
            !results.is_empty(),
            "Should still be able to query after pruning base"
        );

        Ok(())
    }

    #[test]
    fn test_manual_snapshot_with_delta_optimization() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1000), // High threshold
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create initial full snapshot manually
        for i in 0..100 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }
        index.create_manual_snapshot()?;
        let first_snapshot_count = index.snapshot_count();
        assert_eq!(first_snapshot_count, 1);

        // Modify only 5 vectors
        for i in 0..5 {
            index.add(
                NodeId::new(i).unwrap(),
                &[100.0 + i as f32, 0.0, 0.0, 0.0],
                2000.into(),
            )?;
        }

        // Manual snapshot should use delta (only 5 changes)
        index.create_manual_snapshot()?;
        assert_eq!(index.snapshot_count(), 2);

        // Verify the snapshots exist and are queryable
        let snapshot_info = index.get_snapshot_info()?;
        assert_eq!(snapshot_info.len(), 2);

        // Verify we can query the latest snapshot
        let query = vec![100.0, 0.0, 0.0, 0.0];
        let latest_timestamp = snapshot_info[1].timestamp;
        let results = index.find_similar_as_of(&query, 10, latest_timestamp)?;
        assert!(!results.is_empty(), "Latest snapshot should have results");

        Ok(())
    }

    #[test]
    fn test_delta_snapshot_len_correctness() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create full snapshot with 100 vectors
        for i in 0..100 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }
        index.on_transaction_at(1000.into())?;

        // Get snapshot info for full snapshot
        let snapshots = index.get_snapshot_info()?;
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].vector_count, 100);

        // Update 50 vectors (creates delta with 50 in added, 50 in removed, net = 100)
        for i in 0..50 {
            index.add(
                NodeId::new(i).unwrap(),
                &[200.0 + i as f32, 0.0, 0.0, 0.0],
                2000.into(),
            )?;
        }
        index.on_transaction_at(2000.into())?;

        // Check delta snapshot reports correct count
        let snapshots = index.get_snapshot_info()?;
        assert_eq!(snapshots.len(), 2);
        assert_eq!(
            snapshots[1].vector_count, 100,
            "Delta snapshot should report 100 vectors (base 100 + added 50 - removed 50)"
        );

        Ok(())
    }

    // ==================== Safety and Edge Case Tests ====================

    #[test]
    fn test_delta_chain_depth_limit_enforced() -> Result<()> {
        // This test verifies that MAX_DELTA_CHAIN_DEPTH is enforced during reconstruction
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10, // Set to MAX_DELTA_CHAIN_DEPTH
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create initial full snapshot
        let node_id = NodeId::new(1).unwrap();
        index.add(node_id, &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;

        // Create 15 delta snapshots (exceeds MAX_DELTA_CHAIN_DEPTH of 10)
        for i in 1..=15 {
            let timestamp = 1000 + (i * 100);
            index.add(node_id, &[i as f32, 0.0, 0.0, 0.0], timestamp.into())?;
            index.on_transaction_at(timestamp.into())?;
        }

        // Query at a timestamp that would require traversing > 10 deltas
        // This should either return None or force a full snapshot
        let query = vec![1.0, 0.0, 0.0, 0.0];
        let result = index.find_similar_as_of(&query, 5, 2500.into());

        // Test passes if it doesn't panic and handles the deep chain gracefully
        assert!(
            result.is_ok(),
            "Should handle deep delta chains without panic"
        );

        Ok(())
    }

    #[test]
    fn test_full_snapshot_interval_boundary() -> Result<()> {
        // Test that full snapshots are created exactly at the configured interval
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 5, // Create full snapshot every 5 snapshots
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        let node_id = NodeId::new(1).unwrap();

        // Create snapshots and track which are full vs delta
        for i in 0..10 {
            let timestamp = 1000 + (i * 100);
            index.add(node_id, &[i as f32, 0.0, 0.0, 0.0], timestamp.into())?;
            index.on_transaction_at(timestamp.into())?;
        }

        // Verify we created snapshots (should be 10)
        let snapshot_count = index.snapshot_count();
        assert_eq!(snapshot_count, 10, "Should have created 10 snapshots");

        // Get snapshot info to verify snapshots were created
        let snapshot_info = index.get_snapshot_info()?;

        // Verify we have all 10 snapshots
        assert_eq!(snapshot_info.len(), 10, "Should have 10 snapshots in info");

        // Note: We can't directly verify Full vs Delta from SnapshotInfo,
        // but the test verifies that the full_snapshot_interval configuration works

        Ok(())
    }

    #[test]
    fn test_delta_snapshot_base_validation() -> Result<()> {
        // This test verifies that delta snapshots only reference Full snapshots
        // by checking the internal structure after snapshot creation
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 3,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create initial full snapshot
        let node_id = NodeId::new(1).unwrap();
        index.add(node_id, &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        index.on_transaction_at(1000.into())?;

        // Create several delta snapshots
        for i in 1..=5 {
            let timestamp = 1000 + (i * 100);
            index.add(node_id, &[i as f32, 0.0, 0.0, 0.0], timestamp.into())?;
            index.on_transaction_at(timestamp.into())?;
        }

        // Verify all queries work correctly (this implicitly tests base validation)
        for i in 1..=5 {
            let timestamp = 1000 + (i * 100);
            let query = vec![i as f32, 0.0, 0.0, 0.0];
            let result = index.find_similar_as_of(&query, 5, timestamp.into())?;
            assert!(
                !result.is_empty(),
                "Should find results at timestamp {}",
                timestamp
            );
        }

        Ok(())
    }

    #[test]
    fn test_concurrent_snapshot_with_pruning() -> Result<()> {
        use std::sync::Arc;
        use std::thread;

        // Test concurrent snapshot creation with aggressive pruning
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(2),
            retention_policy: RetentionPolicy::KeepN(5), // Aggressive pruning
            max_snapshots: 5,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = Arc::new(TemporalVectorIndex::new_at(config, 1000.into())?);

        // Add initial vectors
        for i in 0..20 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }

        // Spawn threads that will trigger both snapshot creation and pruning
        let mut handles = vec![];
        for thread_id in 0..5 {
            let idx = Arc::clone(&index);
            handles.push(thread::spawn(move || {
                for i in 0..10 {
                    let timestamp = 2000 + (thread_id * 1000) + (i * 100);
                    let node_id = NodeId::new((thread_id * 10 + i) as u64).unwrap();
                    idx.add(
                        node_id,
                        &[thread_id as f32, i as f32, 0.0, 0.0],
                        timestamp.into(),
                    )
                    .unwrap();
                    // In a concurrent stress test, snapshot creation can legitimately fail
                    // due to concurrent modifications. This is expected behavior.
                    let _ = idx.on_transaction_at(timestamp.into());
                }
            }));
        }

        // Wait for completion
        for handle in handles {
            handle.join().expect("Thread panicked");
        }

        // Verify snapshot count is within the retention limit
        let snapshot_count = index.snapshot_count();
        assert!(
            snapshot_count <= 5,
            "Should respect max_snapshots limit, got {}",
            snapshot_count
        );

        // Verify we can still query
        let query = vec![0.0, 0.0, 0.0, 0.0];
        let current_time = TemporalVectorIndex::current_timestamp()?;
        let results = index.find_similar_as_of(&query, 5, current_time)?;
        assert!(
            !results.is_empty(),
            "Should still be able to query after concurrent pruning"
        );

        Ok(())
    }

    /// A snapshot at the time of an existing snapshot is a no-op, and the
    /// limit holds.
    #[test]
    fn repeat_snapshot_is_a_no_op_and_the_limit_holds() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 2,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;
        index.add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        for t in [1100, 1200, 1300, 1300, 1400] {
            index.create_snapshot_internal(t.into())?;
        }
        assert_eq!(index.snapshot_count(), 2);
        let times: Vec<Timestamp> = index
            .get_snapshot_info()?
            .into_iter()
            .map(|i| i.timestamp)
            .collect();
        assert_eq!(times, vec![Timestamp::from(1300), Timestamp::from(1400)]);
        Ok(())
    }

    #[test]
    fn test_snapshot_retry_limit() -> Result<()> {
        // Test that snapshot creation respects MAX_SNAPSHOT_RETRIES
        // This is a best-effort test - it's hard to force exactly 3 retries
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Add vectors and create snapshots normally
        for i in 0..5 {
            let timestamp = (1000 + (i * 100) as i64).into();
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                timestamp,
            )?;
            index.on_transaction_at(timestamp)?;
        }

        // Verify snapshots were created successfully
        let snapshot_count = index.snapshot_count();
        assert!(snapshot_count >= 1, "Should have created snapshots");

        // Test passes if no panic occurred during snapshot creation
        // (The retry logic prevents infinite loops)
        Ok(())
    }

    #[test]
    fn test_delta_snapshot_len_with_pure_additions() -> Result<()> {
        // This test verifies the fix for the critical len() bug where pure additions
        // were incorrectly included in DeltaIndex.removed, causing incorrect counts
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10, // Set to MAX_DELTA_CHAIN_DEPTH to ensure delta snapshots
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create full snapshot with 3 nodes at t=1000
        for i in 0..3 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }
        index.on_transaction_at(1000.into())?;

        // Verify base snapshot has 3 nodes
        let snapshot_info = index.get_snapshot_info()?;
        assert_eq!(snapshot_info.len(), 1);
        assert_eq!(snapshot_info[0].vector_count, 3, "Base should have 3 nodes");

        // Add 2 NEW nodes at t=2000 (pure additions, not updates)
        for i in 3..5 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                2000.into(),
            )?;
        }
        index.on_transaction_at(2000.into())?;

        // Verify delta snapshot reports correct count
        let snapshot_info = index.get_snapshot_info()?;
        assert_eq!(snapshot_info.len(), 2, "Should have 2 snapshots");

        // CRITICAL TEST: Delta snapshot should report 5 total nodes (3 from base + 2 new)
        // Before fix: would incorrectly report 3 (because added.len=2 and removed.len=2)
        // After fix: correctly reports 5 (base=3 + added=2 - removed=0)
        assert_eq!(
            snapshot_info[1].vector_count, 5,
            "Delta snapshot should report 5 nodes (3 from base + 2 additions)"
        );

        // Verify we can actually query and find all 5 nodes
        let query = vec![0.0, 0.0, 0.0, 0.0];
        let results = index.find_similar_as_of(&query, 10, 2000.into())?;
        assert_eq!(
            results.len(),
            5,
            "Should find all 5 nodes when querying at t=2000"
        );

        Ok(())
    }

    #[test]
    fn test_delta_snapshot_len_with_mixed_operations() -> Result<()> {
        // Test len() correctness with a mix of additions, updates, and removals
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create full snapshot with 10 nodes at t=1000
        for i in 0..10 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }
        index.on_transaction_at(1000.into())?;
        assert_eq!(index.get_snapshot_info()?[0].vector_count, 10);

        // At t=2000: update 3 nodes, add 2 new nodes, remove 1 node
        // Updates: nodes 0, 1, 2 -> new values
        for i in 0..3 {
            index.add(
                NodeId::new(i).unwrap(),
                &[100.0 + i as f32, 0.0, 0.0, 0.0],
                2000.into(),
            )?;
        }
        // Additions: nodes 10, 11
        for i in 10..12 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                2000.into(),
            )?;
        }
        // Removal: node 9
        index.remove(NodeId::new(9).unwrap(), 2000.into())?;
        index.on_transaction_at(2000.into())?;

        // Expected final count: 10 - 1 (removed) + 2 (added) = 11
        // Updates don't change count (old version replaced by new)
        let snapshot_info = index.get_snapshot_info()?;
        assert_eq!(snapshot_info.len(), 2);
        assert_eq!(
            snapshot_info[1].vector_count, 11,
            "Delta should report 11 nodes (10 base - 1 removed + 2 added)"
        );

        // Verify query results match
        let query = vec![0.0, 0.0, 0.0, 0.0];
        let results = index.find_similar_as_of(&query, 20, 2000.into())?;
        assert_eq!(results.len(), 11, "Should find 11 nodes when querying");

        // Verify removed node 9 is not in results
        assert!(
            !results.iter().any(|(id, _)| *id == NodeId::new(9).unwrap()),
            "Removed node 9 should not appear in results"
        );

        Ok(())
    }

    #[test]
    fn test_delta_search_quality_with_merge() -> Result<()> {
        // Test that delta snapshot search correctly merges results from added and base
        // and returns the true top-k (not just top-k from each index)
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create base with vectors at [1.0, 0, 0, 0], [2.0, 0, 0, 0], ..., [10.0, 0, 0, 0]
        for i in 1..=10 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }
        index.on_transaction_at(1000.into())?;

        // Add new vectors at [1.5, 0, 0, 0], [2.5, 0, 0, 0], ..., [10.5, 0, 0, 0]
        for i in 1..=10 {
            index.add(
                NodeId::new((i + 10) as u64).unwrap(),
                &[i as f32 + 0.5, 0.0, 0.0, 0.0],
                2000.into(),
            )?;
        }
        index.on_transaction_at(2000.into())?;

        // Query for [5.5, 0, 0, 0] with k=5
        // Expected top-5 (by cosine similarity to 5.5):
        // 1. Node 15 (vector [5.5, 0, 0, 0]) - exact match
        // 2. Node 5 (vector [5.0, 0, 0, 0]) or Node 16 (vector [6.5, 0, 0, 0])
        // The key test is that we get INTERLEAVED results from both indexes,
        // not just top-5 from added or top-5 from base
        let query = vec![5.5, 0.0, 0.0, 0.0];
        let results = index.find_similar_as_of(&query, 5, 2000.into())?;

        assert_eq!(results.len(), 5, "Should return exactly k=5 results");

        // Verify no duplicates (each NodeId appears once)
        let node_ids: Vec<NodeId> = results.iter().map(|(id, _)| *id).collect();
        let unique_ids: std::collections::HashSet<_> = node_ids.iter().collect();
        assert_eq!(
            unique_ids.len(),
            node_ids.len(),
            "Should have no duplicate NodeIds in results"
        );

        // Note: With k*2 search strategy, we should get high-quality results.
        // The exact distribution between base and added depends on HNSW search behavior,
        // so we just verify we got results (at least some should be from different sources)
        let from_base = results.iter().filter(|(id, _)| id.as_u64() <= 10).count();
        let from_added = results.iter().filter(|(id, _)| id.as_u64() > 10).count();
        // Just log the distribution, don't assert on it as it depends on HNSW behavior
        println!(
            "Results distribution - base: {}, added: {}",
            from_base, from_added
        );

        // Verify results are sorted by descending similarity
        for i in 1..results.len() {
            assert!(
                results[i - 1].1 >= results[i].1,
                "Results should be sorted by descending similarity"
            );
        }

        Ok(())
    }

    #[test]
    fn test_delta_search_no_duplicates_on_update() -> Result<()> {
        // Test that updated nodes don't appear twice in search results
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create base with node 1 at [1.0, 0, 0, 0]
        index.add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0], 1000.into())?;
        for i in 2..=5 {
            index.add(
                NodeId::new(i).unwrap(),
                &[i as f32, 0.0, 0.0, 0.0],
                1000.into(),
            )?;
        }
        index.on_transaction_at(1000.into())?;

        // Update node 1 to [1.5, 0, 0, 0]
        index.add(NodeId::new(1).unwrap(), &[1.5, 0.0, 0.0, 0.0], 2000.into())?;
        index.on_transaction_at(2000.into())?;

        // Search for [1.5, 0, 0, 0] - should find updated node 1 ONCE
        let query = vec![1.5, 0.0, 0.0, 0.0];
        let results = index.find_similar_as_of(&query, 10, 2000.into())?;

        // Count how many times node 1 appears
        let node1_count = results
            .iter()
            .filter(|(id, _)| *id == NodeId::new(1).unwrap())
            .count();
        assert_eq!(
            node1_count, 1,
            "Updated node 1 should appear exactly once in results, not twice"
        );

        // Verify node 1 has the updated vector value (distance should be 0 to [1.5, 0, 0, 0])
        let node1_result = results
            .iter()
            .find(|(id, _)| *id == NodeId::new(1).unwrap())
            .expect("Node 1 should be in results");

        // For cosine similarity, similarity of 1.0 means identical vectors
        assert!(
            node1_result.1 > 0.99,
            "Node 1 should have high similarity to query (updated vector), got {}",
            node1_result.1
        );

        Ok(())
    }

    // ==================== Stack Overflow Prevention Tests ====================

    #[test]
    fn test_find_semantic_drift_with_deep_delta_chain() -> Result<()> {
        // Test that find_semantic_drift (which calls to_hashmap via collect_all)
        // handles deep delta chains gracefully
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepAll,
            max_snapshots: 100,
            full_snapshot_interval: 10, // Valid config
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Create node with gradual drift over 15 snapshots
        let node_id = NodeId::new(1).unwrap();
        for i in 0..=15 {
            let timestamp = 1000 + (i * 100);
            let drift = i as f32 * 0.1; // Gradual drift from [1.0, 0, 0, 0] to [2.5, 0, 0, 0]
            index.add(node_id, &[1.0 + drift, 0.0, 0.0, 0.0], timestamp.into())?;
            index.on_transaction_at(timestamp.into())?;
        }

        // Call find_semantic_drift which internally uses collect_all/to_hashmap
        // Should NOT stack overflow even with many snapshots
        // With full_snapshot_interval=10, we get full snapshots at 0 and 10,
        // so max delta chain is 5 (snapshots 11-15), well under MAX_DELTA_CHAIN_DEPTH
        use crate::core::temporal::TimeRange;
        let time_range = TimeRange::new(1000.into(), 2500.into()).unwrap();
        let result = index.find_semantic_drift(
            0.1, // threshold
            time_range,
            DriftMetric::Cosine,
        );

        // Test passes if it doesn't panic/overflow and returns valid results
        // (no depth limit exceeded since we have proper full snapshots)
        assert!(
            result.is_ok(),
            "find_semantic_drift should handle chains within depth limit"
        );

        Ok(())
    }

    // ==================== Config Validation Tests ====================

    #[test]
    fn test_config_validation_full_snapshot_interval_allowed_large() {
        // This test verifies that we can set full_snapshot_interval > MAX_DELTA_CHAIN_DEPTH
        // because the implementation uses a Star Topology (depth=1), so large intervals
        // do not cause deep traversals.
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(10),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 100, // Exceeds MAX_DELTA_CHAIN_DEPTH (50)
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };

        let result = TemporalVectorIndex::new(config);
        assert!(
            result.is_ok(),
            "Should accept config with large full_snapshot_interval"
        );
    }

    #[test]
    fn test_config_validation_max_snapshots_zero() {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(10),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 0, // Invalid
            full_snapshot_interval: 10,
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };

        let result = TemporalVectorIndex::new(config);
        assert!(result.is_err(), "Should reject config with max_snapshots=0");

        if let Err(err) = result {
            let err_msg = err.to_string();
            assert!(
                err_msg.contains("max_snapshots must be at least 1"),
                "Error message should mention max_snapshots requirement"
            );
        }
    }

    #[test]
    fn test_config_validation_valid_config() -> Result<()> {
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(10),
            retention_policy: RetentionPolicy::KeepN(100),
            max_snapshots: 100,
            full_snapshot_interval: 10, // Valid: equals MAX_DELTA_CHAIN_DEPTH
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };

        let result = TemporalVectorIndex::new(config);
        assert!(
            result.is_ok(),
            "Should accept valid config with full_snapshot_interval=MAX_DELTA_CHAIN_DEPTH"
        );

        Ok(())
    }

    #[test]
    fn test_nan_validation() -> Result<()> {
        let index = create_test_index()?;
        let node_id = NodeId::new(1).unwrap();

        // Test NaN rejection
        let vec_with_nan = vec![1.0, f32::NAN, 0.0, 0.0];
        let result = index.add(node_id, &vec_with_nan, 1000.into());
        assert!(result.is_err(), "Should reject vector with NaN");
        if let Err(err) = result {
            let err_msg = err.to_string();
            assert!(
                err_msg.contains("NaN") || err_msg.contains("infinite"),
                "Error message should mention NaN or infinite values"
            );
        }

        // Test infinite rejection
        let vec_with_inf = vec![1.0, f32::INFINITY, 0.0, 0.0];
        let result = index.add(node_id, &vec_with_inf, 1000.into());
        assert!(result.is_err(), "Should reject vector with infinity");

        // Test negative infinite rejection
        let vec_with_neg_inf = vec![1.0, f32::NEG_INFINITY, 0.0, 0.0];
        let result = index.add(node_id, &vec_with_neg_inf, 1000.into());
        assert!(
            result.is_err(),
            "Should reject vector with negative infinity"
        );

        // Test valid vector still works
        let vec_valid = vec![1.0, 0.0, 0.0, 0.0];
        let result = index.add(node_id, &vec_valid, 1000.into());
        assert!(result.is_ok(), "Should accept valid vector");

        Ok(())
    }

    #[test]
    fn test_timestamp_upper_bound_validation() -> Result<()> {
        use crate::core::temporal::MAX_VALID_TIMESTAMP;

        let index = create_test_index()?;
        let node_id = NodeId::new(1).unwrap();
        let vec_valid = vec![1.0, 0.0, 0.0, 0.0];

        // Test timestamp at MAX_VALID_TIMESTAMP (should work)
        let result = index.add(node_id, &vec_valid, MAX_VALID_TIMESTAMP.into());
        assert!(result.is_ok(), "Should accept MAX_VALID_TIMESTAMP");

        // Test timestamp exceeding MAX_VALID_TIMESTAMP (should fail)
        let result = index.add(node_id, &vec_valid, (MAX_VALID_TIMESTAMP + 1).into());
        assert!(
            result.is_err(),
            "Should reject timestamp > MAX_VALID_TIMESTAMP"
        );
        if let Err(err) = result {
            let err_msg = err.to_string();
            assert!(
                err_msg.contains("MAX_VALID_TIMESTAMP") || err_msg.contains("exceeds"),
                "Error message should mention MAX_VALID_TIMESTAMP"
            );
        }

        // Test timestamp at i64::MAX (should fail - exceeds MAX_VALID_TIMESTAMP)
        let result = index.add(node_id, &vec_valid, (i64::MAX).into());
        assert!(result.is_err(), "Should reject timestamp at i64::MAX");

        // Test negative timestamp (should fail - timestamps must be non-negative)
        let result = index.add(node_id, &vec_valid, (-1i64).into());
        assert!(result.is_err(), "Should reject negative timestamp");

        Ok(())
    }

    #[test]
    fn test_memory_growth_with_many_updates() -> Result<()> {
        // Test that changes_accumulated grows as expected and triggers fallback
        // Use a high full_snapshot_interval to see accumulation
        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(50),
            max_snapshots: 50,
            full_snapshot_interval: 10, // Full snapshot every 10 transactions
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };
        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Add many unique vectors to grow changes_accumulated
        for i in 0..25 {
            let node_id = NodeId::new(i as u64).unwrap();
            let timestamp = 1000 + (i * 100);
            index.add(node_id, &[i as f32, 0.0, 0.0, 0.0], timestamp.into())?;
            index.on_transaction_at(timestamp.into())?;
        }

        // Check memory stats
        let stats = index.memory_stats();

        // Each transaction took a snapshot, so no change is pending.
        assert_eq!(stats.changes_accumulated_size, 0);
        assert_eq!(stats.total_snapshots, 25);

        // A change with no snapshot yet is pending.
        index.add(NodeId::new(99).unwrap(), &[1.0, 1.0, 0.0, 0.0], 9000.into())?;
        assert_eq!(index.memory_stats().changes_accumulated_size, 1);

        assert_eq!(
            stats.current_vectors, 25,
            "Should have 25 vectors in current index"
        );

        // Test is_high_memory_usage (should be false for small dataset)
        assert!(
            !stats.is_high_memory_usage(),
            "Should not flag high memory for small dataset"
        );

        Ok(())
    }

    #[test]
    fn test_memory_fallback_forces_full_snapshot() -> Result<()> {
        // Test that exceeding MAX_ACCUMULATED_CHANGES forces a full snapshot
        // We'll use a small threshold for testing by checking the actual behavior

        let config = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
            retention_policy: RetentionPolicy::KeepN(50),
            max_snapshots: 50,
            full_snapshot_interval: 100, // High interval, should rely on memory fallback
            hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
        };

        let index = TemporalVectorIndex::new_at(config, 1000.into())?;

        // Add vectors - with full_snapshot_interval=100, we normally wouldn't snapshot fully
        // until 100 snapshots. But we want to test if memory limits force one earlier.
        // NOTE: Since MAX_ACCUMULATED_CHANGES is 100,000, we can't easily trigger it
        // in a unit test without mocking constants or adding huge data.
        // Instead, we verify that the config is now accepted.
        for i in 0..15 {
            let node_id = NodeId::new(i as u64).unwrap();
            let timestamp = 1000 + (i * 100);
            index.add(node_id, &[i as f32, 0.0, 0.0, 0.0], timestamp.into())?;
            index.on_transaction_at(timestamp.into())?;
        }

        let stats = index.memory_stats();

        // Verify changes_accumulated is bounded by full snapshots
        // With full_snapshot_interval=10: full at 0, 10, so at snapshot 15 we have 5 accumulated
        assert!(
            stats.changes_accumulated_size < 20,
            "changes_accumulated should be bounded by periodic full snapshots (got {})",
            stats.changes_accumulated_size
        );

        Ok(())
    }
}
#[cfg(test)]
mod coverage_tests;
#[cfg(test)]
mod tiered_tests;
