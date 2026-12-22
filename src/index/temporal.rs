//! Temporal indexes for efficient time-based queries.
//!
//! This module implements a Timeline Index per entity, storing versions in sorted
//! vectors to enable efficient binary search and cache-friendly scanning.
//! It uses `DashMap` for fine-grained concurrency, allowing parallel writes to
//! different entities without global locking bottlenecks.
//!
//! # Complexity Analysis
//!
//! | Operation | Time Complexity | Space Complexity | Notes |
//! |-----------|----------------|------------------|-------|
//! | Insert (append) | O(1) amortized | O(N) per entity | Common case: chronological |
//! | Insert (retroactive) | O(N) | O(N) per entity | Binary search + shift |
//! | Batch insert | O(M log M + N) | O(N) per entity | M = batch size, N = total versions |
//! | Query (point) | O(log N + K) | O(K) | Binary search + scan K overlaps |
//! | Query (range) | O(log N + K) | O(K) | Same as point query |
//!
//! Where:
//! - **N** = number of versions per entity
//! - **M** = batch size for bulk inserts
//! - **K** = number of overlapping versions (typically 1-2 for point queries)
//!
//! # Concurrency & Performance Tradeoffs
//!
//! **Optimal Workload**: Chronological appends with writes to different entities.
//! DashMap provides excellent scalability for this common case.
//!
//! **Retroactive Insertions Under Contention**: When multiple threads insert
//! retroactively into the *same* entity, each insert requires O(N) vector shifting.
//! High contention can cause Vec reallocation thrashing. However, benchmarks show
//! this is acceptable in practice: 8 threads × 500 retroactive inserts (4000 total)
//! complete in <2 seconds with correct results.
//!
//! **Recommendation**: For extreme retroactive bulk loads (100K+ versions) to the
//! same entity, consider batching inserts per-thread and using `insert_batch()`
//! to amortize sorting cost.

use crate::core::error::{Result, StorageError};
use crate::core::hasher::IdHashBuilder;
use crate::core::id::{EdgeId, EntityId, NodeId, VersionId};
use crate::core::temporal::{BiTemporalInterval, TIMESTAMP_MAX, TimeRange, Timestamp};
use dashmap::DashMap;
use dashmap::mapref::one::RefMut;
use parking_lot::Mutex;
use smallvec::SmallVec;

/// The earliest/latest finite temporal coordinates observed across every
/// version recorded in the indexes, per temporal dimension (Issue #3238).
///
/// Produced by [`TemporalIndexes::extent`]. `*_latest` follows the extent
/// convention: the maximum of interval starts and *closed* interval ends;
/// open-ended intervals (`end == TIMESTAMP_MAX`) contribute only their
/// start, so the open-interval sentinel never appears here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexTemporalExtent {
    /// Minimum valid-time interval start observed.
    pub valid_earliest: Timestamp,
    /// Maximum finite valid-time coordinate observed.
    pub valid_latest: Timestamp,
    /// Minimum transaction-time interval start observed.
    pub tx_earliest: Timestamp,
    /// Maximum finite transaction-time coordinate observed.
    pub tx_latest: Timestamp,
}

/// Write-time maintained bi-temporal extent aggregate (Issue #3238).
///
/// Updated on every version insertion and interval close, so
/// [`TemporalIndexes::extent`] is O(1) instead of an O(total versions) fold
/// that would hold DashMap shard read-guards for whole-shard traversals
/// (and, via the commit path's `historical` write lock, could stall the
/// commit pipeline on large datasets).
///
/// # Why this is sound (monotonicity)
///
/// Every production mutation of the temporal indexes only *widens* the
/// extent:
///
/// - Insertions add intervals; entries are never removed (there is no
///   removal API besides [`TemporalIndexes::clear`], which resets this
///   aggregate). Aborted transactions may leave already-inserted index
///   entries behind, but those entries stay in the index, so the aggregate
///   still matches a from-scratch fold.
/// - Interval closes (`update_*_time_end`) only tighten *open* ends
///   (`TIMESTAMP_MAX`, which never contributes to `latest`) to a finite
///   value `>= start` — enforced by `TimeRange::close_at` and the
///   `is_currently_valid`/`is_currently_recorded` guards on every close
///   path — so a close can only extend `latest`, never shrink it.
/// - The retention policy rejects writes over the version limit; it never
///   prunes existing entries.
///
/// # Why a `Mutex` and not four atomics
///
/// [`Timestamp`] is a 96-bit [`HybridTimestamp`](crate::core::hlc::HybridTimestamp)
/// (`i64` wallclock + `u32` logical counter, ordered lexicographically), so
/// it does not fit a stable `AtomicI64`/`AtomicU64` and Rust has no stable
/// 128-bit atomics. A `parking_lot::Mutex` around this 4-field struct has a
/// critical section of a few comparisons — the same single-cache-line
/// contention profile four CAS-loop atomics would have — and is a strict
/// leaf lock: nothing else is ever acquired while it is held.
#[derive(Debug, Clone, Copy, Default)]
struct ExtentAggregate {
    valid_earliest: Option<Timestamp>,
    valid_latest: Option<Timestamp>,
    tx_earliest: Option<Timestamp>,
    tx_latest: Option<Timestamp>,
}

impl ExtentAggregate {
    /// Fold one `[start, end)` range into one dimension's bounds, per the
    /// extent convention: `earliest` = min start; `latest` = max of starts
    /// and *closed* ends (`TIMESTAMP_MAX` open ends contribute only their
    /// start, so the sentinel never leaks into bounds).
    fn observe_range(
        earliest: &mut Option<Timestamp>,
        latest: &mut Option<Timestamp>,
        start: Timestamp,
        end: Timestamp,
    ) {
        *earliest = Some(earliest.map_or(start, |e| e.min(start)));
        // TimeRange guarantees end >= start, so a closed end is itself the
        // candidate; no max(start, end) needed.
        let candidate = if end == TIMESTAMP_MAX { start } else { end };
        *latest = Some(latest.map_or(candidate, |l| l.max(candidate)));
    }

    /// Fold one bi-temporal interval (both dimensions) into the aggregate.
    fn observe_interval(&mut self, temporal: &BiTemporalInterval) {
        let valid = temporal.valid_time();
        Self::observe_range(
            &mut self.valid_earliest,
            &mut self.valid_latest,
            valid.start(),
            valid.end(),
        );
        let tx = temporal.transaction_time();
        Self::observe_range(
            &mut self.tx_earliest,
            &mut self.tx_latest,
            tx.start(),
            tx.end(),
        );
    }

    /// Fold another aggregate into this one (used to publish a batch's
    /// locally-accumulated bounds in one lock acquisition).
    fn merge(&mut self, other: ExtentAggregate) {
        Self::merge_dim(
            &mut self.valid_earliest,
            &mut self.valid_latest,
            other.valid_earliest,
            other.valid_latest,
        );
        Self::merge_dim(
            &mut self.tx_earliest,
            &mut self.tx_latest,
            other.tx_earliest,
            other.tx_latest,
        );
    }

    fn merge_dim(
        earliest: &mut Option<Timestamp>,
        latest: &mut Option<Timestamp>,
        other_earliest: Option<Timestamp>,
        other_latest: Option<Timestamp>,
    ) {
        if let Some(e) = other_earliest {
            *earliest = Some(earliest.map_or(e, |cur| cur.min(e)));
        }
        if let Some(l) = other_latest {
            *latest = Some(latest.map_or(l, |cur| cur.max(l)));
        }
    }

    /// Extend one dimension's `latest` with a newly-closed finite end.
    /// A `TIMESTAMP_MAX` end is ignored (open ends never bound `latest`).
    fn observe_closed_end(latest: &mut Option<Timestamp>, new_end: Timestamp) {
        if new_end == TIMESTAMP_MAX {
            return;
        }
        *latest = Some(latest.map_or(new_end, |l| l.max(new_end)));
    }
}

/// Policy for handling duplicate versions during batch insertion.
///
/// Duplicate versions are identified by their `VersionId`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeduplicationPolicy {
    /// Keep the first occurrence after sorting by start time (default).
    /// This corresponds to the version with the earliest start time.
    /// Correct for idempotent WAL replay.
    #[default]
    FirstOccurrence,

    /// Keep the last occurrence after sorting by start time.
    /// Use when later data should override earlier data with same version ID.
    LastOccurrence,

    /// Reject duplicates with an error.
    /// Use when duplicates indicate a bug or data corruption.
    Reject,
}

/// Index versions allowed for each logical write that the historical cap
/// counts. One write adds the new version and up to two structural
/// carry-forward versions (ADR-0061). The historical cap does not count
/// structural versions, but this index does. The extra one is headroom.
pub const INDEX_VERSIONS_PER_LOGICAL_VERSION: usize = 4;

/// Configuration for temporal indexes.
#[derive(Debug, Clone)]
pub struct TemporalIndexConfig {
    /// Maximum versions allowed per entity, structural versions included.
    /// Prevents OOM attacks from malicious or buggy clients creating
    /// unbounded version histories.
    ///
    /// Default: [`INDEX_VERSIONS_PER_LOGICAL_VERSION`] times the default
    /// historical cap, so the historical cap always applies first.
    pub max_versions_per_entity: usize,
}

impl TemporalIndexConfig {
    /// A config whose cap fits `logical_cap` writes per entity (the
    /// historical `max_versions_per_entity`), structural versions included.
    #[must_use]
    pub fn for_logical_cap(logical_cap: usize) -> Self {
        Self {
            max_versions_per_entity: logical_cap.saturating_mul(INDEX_VERSIONS_PER_LOGICAL_VERSION),
        }
    }
}

impl Default for TemporalIndexConfig {
    fn default() -> Self {
        Self::for_logical_cap(crate::storage::historical::DEFAULT_MAX_VERSIONS_PER_ENTITY)
    }
}

/// Index into the consolidated version metadata storage.
///
/// This type represents a reference to version metadata stored centrally
/// in `EntityTimelines`, eliminating duplication between valid-time and
/// transaction-time indexes. Using `u32` saves 4 bytes per `TimelineEntry`
/// compared to storing `VersionId` (u64) directly.
///
/// # Memory Layout (Issue #196)
///
/// Previously, `VersionId` was stored in both valid and tx timelines,
/// causing 8 bytes of duplication per version. With consolidated storage:
/// - Timeline entries store a 4-byte index instead of 8-byte `VersionId`
/// - Version metadata is stored once in a central `Vec<TimelineVersionMetadata>`
///
/// # Key Benefit
///
/// While the net memory savings for VersionId alone is minimal, this architecture
/// enables storing additional metadata (BiTemporalInterval, provenance, etc.)
/// without proportional cost increase per timeline entry. Each additional field
/// in `TimelineVersionMetadata` is stored once, not twice.
pub type TimelineVersionMetadataIndex = u32;

/// Optimization: Use SmallVec for index lists to avoid heap allocations for common small queries.
/// 16 * 4 bytes = 64 bytes, fits well on stack.
pub type IndexVec = SmallVec<[TimelineVersionMetadataIndex; 16]>;

/// Consolidated version metadata storage.
///
/// Stores version information in a single authoritative location,
/// eliminating duplication between valid-time and transaction-time indexes.
/// Both timelines reference this metadata via `TimelineVersionMetadataIndex`.
///
/// # Size
///
/// Current size: 8 bytes (just `VersionId`).
/// This can grow without affecting `TimelineEntry` size.
///
/// # Future Extensions
///
/// This structure can be extended to include additional metadata without
/// increasing storage per timeline entry:
/// - Entity ID (for cross-entity queries)
/// - BiTemporalInterval (for interval queries, see Issue #194)
/// - Provenance/audit information
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineVersionMetadata {
    /// The unique identifier for this version.
    version_id: VersionId,
}

impl TimelineVersionMetadata {
    /// Create new version metadata.
    #[inline]
    pub const fn new(version_id: VersionId) -> Self {
        Self { version_id }
    }

    /// Get the version ID.
    #[inline]
    pub const fn version_id(&self) -> VersionId {
        self.version_id
    }
}

/// Entry in the timeline index.
///
/// Stores temporal bounds and a reference to version metadata.
/// The actual `VersionId` is stored in the consolidated `TimelineVersionMetadata`
/// storage, eliminating duplication between valid and tx timelines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TimelineEntry {
    start: Timestamp,
    end: Timestamp,
    /// Index into the consolidated version metadata storage.
    metadata_idx: TimelineVersionMetadataIndex,
}

impl TimelineEntry {
    /// Get the metadata index for this entry.
    ///
    /// Used by tests to verify consolidated storage behavior.
    #[inline]
    #[cfg(test)]
    pub const fn metadata_index(&self) -> TimelineVersionMetadataIndex {
        self.metadata_idx
    }
}

/// Largest version count for which [`EntityTimelines`] finds a `VersionId`'s
/// metadata index by scanning instead of keeping a reverse hash map.
const REVERSE_MAP_THRESHOLD: usize = 16;

/// Marks a metadata index with no entry in [`EntityTimeline::positions`].
const NO_POSITION: usize = usize::MAX;

/// Timeline for a specific entity.
///
/// # Performance Optimization (Issue #209)
///
/// Finding the entry of a metadata index (to update its end time or test it
/// against a point) is O(1), not an O(n) search of `versions`.
///
/// Metadata indices are dense per entity (`0..version_metadata.len()`), so
/// the position map is a `Vec` indexed by metadata index, not a hash map.
/// While the timeline is in *identity order* -- the entry at position `p`
/// has metadata index `p`, which holds whenever versions are inserted in
/// start order, as the write path and the startup rebuild do -- the map is
/// left empty and the position of index `i` is `i`. The map is built only
/// when an out-of-order insert breaks that order, so an entity whose
/// versions arrive in order pays no allocation for it.
#[derive(Debug, Clone, Default)]
struct EntityTimeline {
    /// Versions sorted by start time.
    versions: Vec<TimelineEntry>,
    /// metadata_idx -> position in `versions`, [`NO_POSITION`] for an index
    /// with no entry.
    ///
    /// Invariant: when empty, `versions[p].metadata_idx == p` for every
    /// position `p` (identity order). When not empty, it holds the position
    /// of every entry, and its length is at most the largest metadata index
    /// plus one, so it is bounded by `max_versions_per_entity`. A single
    /// insert that happens to restore identity order keeps the map (still
    /// exact); `rebuild_position_map` drops it whenever the order is identity.
    positions: Vec<usize>,
}

impl EntityTimeline {
    /// Position in `versions` of the entry for `metadata_idx`, if any.
    #[inline]
    fn position_of(&self, metadata_idx: TimelineVersionMetadataIndex) -> Option<usize> {
        let index = metadata_idx as usize;
        if self.positions.is_empty() {
            // Identity order: the entry for index `i` is at position `i`.
            return self
                .versions
                .get(index)
                .filter(|entry| entry.metadata_idx == metadata_idx)
                .map(|_| index);
        }
        self.positions
            .get(index)
            .copied()
            .filter(|&position| position != NO_POSITION)
    }

    /// Record that the entry for `metadata_idx` is at `position`.
    ///
    /// Only valid once the map is materialized (or the timeline is empty).
    fn set_position(&mut self, metadata_idx: TimelineVersionMetadataIndex, position: usize) {
        let index = metadata_idx as usize;
        if self.positions.len() <= index {
            self.positions.resize(index + 1, NO_POSITION);
        }
        self.positions[index] = position;
    }

    /// Build the explicit position map from identity order, before a change
    /// that may break it.
    fn materialize_positions(&mut self) {
        if self.positions.is_empty() {
            self.positions = (0..self.versions.len()).collect();
        }
    }

    /// Insert a new version into the timeline, maintaining sorted order.
    ///
    /// # Arguments
    ///
    /// * `start` - Start timestamp (inclusive)
    /// * `end` - End timestamp (exclusive)
    /// * `metadata_idx` - Index into the consolidated version metadata storage
    fn insert(
        &mut self,
        start: Timestamp,
        end: Timestamp,
        metadata_idx: TimelineVersionMetadataIndex,
    ) {
        let entry = TimelineEntry {
            start,
            end,
            metadata_idx,
        };

        // Optimization: if this version belongs at the end (common case), just push it.
        // We sort by (start, metadata_idx) to make ordering deterministic for equal starts.
        let new_key = (start, metadata_idx);
        if self
            .versions
            .last()
            .is_none_or(|last| (last.start, last.metadata_idx) <= new_key)
        {
            let position = self.versions.len();
            if self.positions.is_empty() && metadata_idx as usize == position {
                // Stays in identity order: no position map needed.
                self.versions.push(entry);
                return;
            }
            self.materialize_positions();
            self.versions.push(entry);
            self.set_position(metadata_idx, position);
            return;
        }

        self.materialize_positions();
        let idx = self
            .versions
            .partition_point(|e| (e.start, e.metadata_idx) < new_key);
        self.versions.insert(idx, entry);

        // Incrementally update the position map: only entries at positions >= idx were shifted.
        // This avoids a full O(N) clear+rebuild; instead we update only the displaced entries.
        for pos in (idx + 1)..self.versions.len() {
            let shifted = self.versions[pos].metadata_idx;
            self.set_position(shifted, pos);
        }
        self.set_position(metadata_idx, idx);
    }

    /// Rebuild the position map after bulk operations that reorder entries.
    ///
    /// Called by `insert_batch()` after sort + dedup, when the full position mapping
    /// must be reconstructed. For single retroactive insertions, use the incremental
    /// position update instead to avoid the O(N) clear+rebuild cost.
    fn rebuild_position_map(&mut self) {
        let identity = self
            .versions
            .iter()
            .enumerate()
            .all(|(pos, entry)| entry.metadata_idx as usize == pos);
        if identity {
            self.positions = Vec::new();
            return;
        }
        self.positions.clear();
        for pos in 0..self.versions.len() {
            let metadata_idx = self.versions[pos].metadata_idx;
            self.set_position(metadata_idx, pos);
        }
    }

    /// Update the end time of an existing timeline entry.
    ///
    /// This is used when a version's temporal interval is closed (e.g., when a new
    /// version supersedes it). Uses O(1) HashMap lookup to find the entry position.
    ///
    /// # Arguments
    ///
    /// * `metadata_idx` - Index of the version to update
    /// * `new_end` - New end timestamp (exclusive)
    ///
    /// # Returns
    ///
    /// Returns `true` if the entry was found and updated, `false` otherwise.
    ///
    /// # Performance (Issue #209)
    ///
    /// This method is O(1) thanks to the position map. Without it,
    /// we'd need O(n) linear search, partially defeating the query optimization.
    fn update_end_time(
        &mut self,
        metadata_idx: TimelineVersionMetadataIndex,
        new_end: Timestamp,
    ) -> bool {
        // O(1) lookup via the position map
        if let Some(position) = self.position_of(metadata_idx)
            && let Some(entry) = self.versions.get_mut(position)
        {
            entry.end = new_end;
            return true;
        }
        false
    }

    /// Set the end time of an entry, and return `true` if that changed it.
    fn sync_end_time(
        &mut self,
        metadata_idx: TimelineVersionMetadataIndex,
        end: Timestamp,
    ) -> bool {
        self.position_of(metadata_idx)
            .and_then(|position| self.versions.get_mut(position))
            .is_some_and(|entry| std::mem::replace(&mut entry.end, end) != end)
    }

    /// Insert multiple versions at once and sort. Efficient for large retroactive updates.
    ///
    /// # Performance
    /// - Use this for bulk inserts (retroactive history, migrations, recovery)
    /// - Single inserts via `insert()` are better for one-off updates
    /// - Timsort (Rust's default) is O(N) for already-sorted data,
    ///   O(N log N) worst case for unsorted retroactive updates
    /// - Deduplication prevents memory leaks from duplicate metadata indices
    /// - Pre-allocates capacity to avoid multiple reallocations during append
    ///
    /// # Deduplication Policy
    ///
    /// After merging and sorting by `start` time, entries with duplicate `metadata_idx`
    /// are deduplicated globally according to the provided `policy`.
    ///
    /// | Policy | Behavior | Use Case |
    /// |--------|----------|----------|
    /// | `FirstOccurrence` | Keeps the earliest `start` time | WAL replay, idempotent recovery |
    /// | `LastOccurrence` | Keeps the latest `start` time | Corrections, "latest wins" updates |
    /// | `Reject` | Returns an error if duplicates found | Data integrity validation |
    ///
    /// **Default Behavior**: `FirstOccurrence` is the default policy, which is correct
    /// for idempotent WAL replay.
    ///
    /// **Important**: This method assumes duplicate `metadata_idx` values represent
    /// the same logical version being inserted multiple times. If duplicates represent
    /// different versions (corrections), callers MUST use unique metadata indices or
    /// deduplicate before calling this method.
    fn insert_batch(
        &mut self,
        mut entries: Vec<TimelineEntry>,
        policy: DeduplicationPolicy,
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }

        if policy == DeduplicationPolicy::Reject {
            // Check for duplicates within the incoming batch (atomic check before mutation)
            let mut seen_in_batch = std::collections::HashSet::with_capacity(entries.len());
            for entry in &entries {
                if !seen_in_batch.insert(entry.metadata_idx) {
                    return Err(StorageError::DuplicateId {
                        id: format!("metadata_idx:{}", entry.metadata_idx),
                        kind: "version (duplicate in batch)".to_string(),
                    }
                    .into());
                }
            }

            // Check for duplicates against existing versions (atomic check before mutation)
            for entry in &entries {
                if self.position_of(entry.metadata_idx).is_some() {
                    return Err(StorageError::DuplicateId {
                        id: format!("metadata_idx:{}", entry.metadata_idx),
                        kind: "version (already exists in timeline)".to_string(),
                    }
                    .into());
                }
            }
        }

        // Pre-allocate capacity for single reallocation during append.
        // Critical for bulk recovery/migration (10K+ versions per entity).
        self.versions.reserve(entries.len());
        self.versions.append(&mut entries);
        // Sort by start time with metadata_idx tie-breaker for deterministic ordering.
        // Timsort exploits existing order in the timeline.
        self.versions.sort_by_key(|e| (e.start, e.metadata_idx));

        match policy {
            DeduplicationPolicy::FirstOccurrence => {
                // Keep the earliest occurrence for each metadata_idx.
                // Uses global deduplication (not just consecutive runs) to preserve idempotence
                // even when duplicates are separated by other entries after sorting.
                let mut seen = std::collections::HashSet::with_capacity(self.versions.len());
                self.versions
                    .retain(|entry| seen.insert(entry.metadata_idx));
            }
            DeduplicationPolicy::LastOccurrence => {
                // Keep the latest occurrence for each metadata_idx by scanning in reverse.
                // Reverse scan avoids O(n^2) lookups and preserves sorted order after reverse().
                let mut seen = std::collections::HashSet::with_capacity(self.versions.len());
                let mut deduped = Vec::with_capacity(self.versions.len());
                for entry in self.versions.iter().rev() {
                    if seen.insert(entry.metadata_idx) {
                        deduped.push(*entry);
                    }
                }
                deduped.reverse();
                self.versions = deduped;
            }
            DeduplicationPolicy::Reject => {
                // Already checked above, no further deduplication needed.
            }
        }

        // Rebuild position map after bulk operations (Issue #209)
        self.rebuild_position_map();

        Ok(())
    }

    /// Find all metadata indices in this timeline that overlap with the given time range.
    ///
    /// Returns an iterator over indices into the consolidated version metadata storage.
    /// Callers must resolve these indices to `VersionId` using `EntityTimelines::get_version_metadata`.
    ///
    /// # Performance Benefits (Issue #197)
    ///
    /// This iterator-based version provides zero-allocation access:
    /// - Count results: `find_indices_in_range_iter(range).count()` - no allocation
    /// - First result: `find_indices_in_range_iter(range).next()` - no allocation
    /// - Lazy evaluation: Caller controls allocation strategy via `collect()`, `take()`, etc.
    ///
    /// # Implementation
    ///
    /// Uses binary search (`partition_point`) to find the cutoff, then filters the slice
    /// for overlapping entries. The iterator is lazy and only computes results as needed.
    fn find_indices_in_range_iter(
        &self,
        range: TimeRange,
    ) -> impl Iterator<Item = TimelineVersionMetadataIndex> + '_ {
        // Find versions starting before the query range ends.
        let cutoff = self.versions.partition_point(|e| e.start < range.end());
        let range_start = range.start();

        // Return iterator over filtered entries.
        // The filter closure captures range.start() to check for overlap.
        self.versions[..cutoff]
            .iter()
            .filter(move |entry| entry.end > range_start)
            .map(|entry| entry.metadata_idx)
    }

    /// Find all metadata indices in this timeline that overlap with the given time range.
    ///
    /// Returns indices into the consolidated version metadata storage.
    /// Callers must resolve these indices to `VersionId` using `EntityTimelines::get_version_metadata`.
    ///
    /// # Performance
    ///
    /// This is a convenience method that collects results into a `Vec`. For better performance
    /// when you only need a count, first element, or want to process results lazily, use
    /// `find_indices_in_range_iter()` instead.
    fn find_indices_in_range(&self, range: TimeRange) -> IndexVec {
        // Use iterator version and collect.
        // SmallVec stays on stack for up to 16 items (inline capacity).
        let mut results = IndexVec::new();
        results.extend(self.find_indices_in_range_iter(range));
        results
    }

    /// Find all metadata indices that contain a specific point in time.
    ///
    /// Returns an iterator over indices into the consolidated version metadata storage.
    /// A version [start, end) contains timestamp T if: start <= T < end
    ///
    /// # Performance Benefits (Issue #197)
    ///
    /// This iterator-based version provides zero-allocation access:
    /// - Count results: `find_indices_at_point_iter(t).count()` - no allocation
    /// - First result: `find_indices_at_point_iter(t).next()` - no allocation
    /// - Lazy evaluation: Caller controls allocation strategy
    ///
    /// # Complexity
    ///
    /// - Time complexity: O(log N + K) where N = versions, K = overlapping versions
    /// - For typical bi-temporal databases with non-overlapping intervals, K = 1
    fn find_indices_at_point_iter(
        &self,
        timestamp: Timestamp,
    ) -> impl Iterator<Item = TimelineVersionMetadataIndex> + '_ {
        // Find all entries where start <= timestamp (these could potentially contain T)
        let cutoff = self.versions.partition_point(|e| e.start <= timestamp);

        // Filter to entries where end > timestamp (completing the containment check)
        self.versions[..cutoff]
            .iter()
            .filter(move |entry| entry.end > timestamp)
            .map(|entry| entry.metadata_idx)
    }

    /// Find all metadata indices that contain a specific point in time.
    ///
    /// A version [start, end) contains timestamp T if: start <= T < end
    ///
    /// Returns indices into the consolidated version metadata storage.
    /// Callers must resolve these indices to `VersionId` using `EntityTimelines::get_version_metadata`.
    ///
    /// # Performance
    ///
    /// - Time complexity: O(log N + K) where N = versions, K = overlapping versions
    /// - For typical bi-temporal databases with non-overlapping intervals, K = 1
    ///
    /// This is a convenience method that collects results into a `Vec`. For better performance
    /// when you only need a count, first element, or want to process results lazily, use
    /// `find_indices_at_point_iter()` instead.
    fn find_indices_at_point(&self, timestamp: Timestamp) -> IndexVec {
        let mut results = IndexVec::new();
        results.extend(self.find_indices_at_point_iter(timestamp));
        results
    }

    /// Whether the entry for `metadata_idx` contains `timestamp`
    /// (`start <= timestamp < end`).
    ///
    /// Returns `false` when the timeline has no entry for `metadata_idx`.
    /// Each metadata index occurs at most once in a timeline (`insert` gets
    /// a fresh index per version, `insert_batch` deduplicates), so this is
    /// the same test as membership in [`find_indices_at_point`](Self::find_indices_at_point).
    ///
    /// # Performance
    ///
    /// O(1): one indexed read of the position map (none in identity order).
    #[inline]
    fn entry_contains_point(
        &self,
        metadata_idx: TimelineVersionMetadataIndex,
        timestamp: Timestamp,
    ) -> bool {
        self.position_of(metadata_idx)
            .and_then(|position| self.versions.get(position))
            .is_some_and(|entry| entry.start <= timestamp && timestamp < entry.end)
    }
}

/// Grouped timelines for valid and transaction dimensions.
///
/// # Consolidated Version Metadata Storage (Issue #196)
///
/// This structure implements a centralized version metadata storage that
/// eliminates duplication between valid-time and transaction-time indexes.
/// Instead of storing `VersionId` directly in each `TimelineEntry`, entries
/// store a `TimelineVersionMetadataIndex` that references the consolidated storage.
///
/// ## Memory Layout
///
/// ```text
/// EntityTimelines {
///     version_metadata: [V0, V1, V2, ...]  // Consolidated storage (8 bytes each)
///     valid:  [Entry(start, end, idx=0), Entry(start, end, idx=1), ...]
///     tx:     [Entry(start, end, idx=0), Entry(start, end, idx=1), ...]
/// }
/// ```
///
/// Both `valid` and `tx` timelines reference the same metadata via index,
/// eliminating the need to store `VersionId` twice per version.
#[derive(Debug, Clone, Default)]
struct EntityTimelines {
    /// Consolidated version metadata storage.
    /// Both valid and tx timelines reference this via `TimelineVersionMetadataIndex`.
    version_metadata: Vec<TimelineVersionMetadata>,
    /// O(1) reverse lookup: VersionId → metadata index, built once the entity
    /// has more than [`REVERSE_MAP_THRESHOLD`] versions.
    ///
    /// Mirrors `version_metadata` so that `find_metadata_index` avoids O(N) linear scans,
    /// which would make batch insertion O(M × N) for M incoming versions and N existing ones.
    /// At or below the threshold `find_metadata_index` scans `version_metadata`
    /// instead, so the common one- or two-version entity allocates no map.
    version_id_to_idx: Option<std::collections::HashMap<VersionId, TimelineVersionMetadataIndex>>,
    /// Valid-time timeline index.
    valid: EntityTimeline,
    /// Transaction-time timeline index.
    tx: EntityTimeline,
}

impl EntityTimelines {
    /// Get the number of unique versions stored (not duplicated).
    #[inline]
    pub fn version_metadata_count(&self) -> usize {
        self.version_metadata.len()
    }

    /// Get version metadata by index.
    ///
    /// Returns `None` if the index is out of bounds.
    /// Used by tests to verify consolidated storage behavior.
    #[inline]
    #[cfg(test)]
    pub(crate) fn get_version_metadata(
        &self,
        index: TimelineVersionMetadataIndex,
    ) -> Option<&TimelineVersionMetadata> {
        self.version_metadata.get(index as usize)
    }

    /// Add new version metadata and return its index.
    ///
    /// Returns an error if the number of versions exceeds `u32::MAX`.
    /// This is a DoS protection measure aligned with max_versions_per_entity checks.
    #[inline]
    fn add_version_metadata(
        &mut self,
        metadata: TimelineVersionMetadata,
    ) -> Result<TimelineVersionMetadataIndex> {
        let index = self.version_metadata.len();
        if index > u32::MAX as usize {
            return Err(StorageError::CapacityExceeded {
                resource: "version metadata indices".to_string(),
                current: index,
                limit: u32::MAX as usize,
            }
            .into());
        }
        let idx = index as TimelineVersionMetadataIndex;
        self.version_metadata.push(metadata);
        if let Some(map) = self.version_id_to_idx.as_mut() {
            map.insert(metadata.version_id(), idx);
        } else if self.version_metadata.len() > REVERSE_MAP_THRESHOLD {
            self.version_id_to_idx = Some(
                self.version_metadata
                    .iter()
                    .zip(0..)
                    .map(|(m, i)| (m.version_id(), i))
                    .collect(),
            );
        }
        Ok(idx)
    }

    /// Resolve a metadata index to a `VersionId`.
    ///
    /// Uses safe indexing to prevent panics in production.
    /// An invalid index indicates internal inconsistency.
    #[inline]
    fn resolve_version_id(&self, index: TimelineVersionMetadataIndex) -> VersionId {
        // SAFETY: Indices are generated by add_version_metadata and stored in TimelineEntry.
        // An invalid index would indicate a bug in our own code (internal invariant).
        // Using expect() provides a clear error message if this ever happens.
        self.version_metadata
            .get(index as usize)
            .expect(
                "internal error: invalid metadata index - this indicates a bug in temporal index",
            )
            .version_id()
    }

    /// Resolve multiple metadata indices to `VersionId`s.
    ///
    /// Takes a slice to avoid ownership transfer and returns an iterator
    /// to allow the caller to decide on allocation strategy for hot paths.
    #[inline]
    fn resolve_version_ids_iter<'a>(
        &'a self,
        indices: &'a [TimelineVersionMetadataIndex],
    ) -> impl Iterator<Item = VersionId> + 'a {
        indices.iter().map(|&idx| self.resolve_version_id(idx))
    }

    /// Resolve multiple metadata indices to `VersionId`s, returning a Vec.
    ///
    /// Convenience method that collects the iterator results.
    #[inline]
    fn resolve_version_ids(&self, indices: &[TimelineVersionMetadataIndex]) -> Vec<VersionId> {
        self.resolve_version_ids_iter(indices).collect()
    }

    /// Find the metadata index for a given VersionId.
    ///
    /// Returns `None` if the VersionId is not found in this entity's metadata.
    /// O(1) lookup via the reverse-index map maintained by `add_version_metadata`
    /// once there are more than [`REVERSE_MAP_THRESHOLD`] versions; a scan of
    /// at most that many entries before then.
    #[inline]
    fn find_metadata_index(&self, version_id: VersionId) -> Option<TimelineVersionMetadataIndex> {
        if let Some(map) = &self.version_id_to_idx {
            return map.get(&version_id).copied();
        }
        self.version_metadata
            .iter()
            .zip(0..)
            .find_map(|(m, i)| (m.version_id() == version_id).then_some(i))
    }

    /// Update the valid time end timestamp for a version.
    ///
    /// This is used when closing a version's valid time interval (e.g., when a new
    /// version supersedes it). Finds the version by its VersionId and updates the
    /// end time in the valid timeline.
    ///
    /// # Arguments
    ///
    /// * `version_id` - The version to update
    /// * `new_end` - New valid time end timestamp (exclusive)
    ///
    /// # Returns
    ///
    /// Returns `true` if the version was found and updated, `false` otherwise.
    ///
    /// # Invariants
    ///
    /// In correct operation, this should always succeed (version exists in temporal index
    /// if it exists in storage). Debug builds assert this invariant.
    fn update_valid_time_end(&mut self, version_id: VersionId, new_end: Timestamp) -> bool {
        if let Some(metadata_idx) = self.find_metadata_index(version_id) {
            let result = self.valid.update_end_time(metadata_idx, new_end);
            debug_assert!(
                result,
                "Temporal index inconsistency: version {:?} exists in metadata but not in valid timeline",
                version_id
            );
            result
        } else {
            debug_assert!(
                false,
                "Temporal index inconsistency: version {:?} not found in metadata",
                version_id
            );
            false
        }
    }

    /// Update the transaction time end timestamp for a version.
    ///
    /// This is used when closing a version's transaction time interval. Finds the
    /// version by its VersionId and updates the end time in the transaction timeline.
    ///
    /// # Arguments
    ///
    /// * `version_id` - The version to update
    /// * `new_end` - New transaction time end timestamp (exclusive)
    ///
    /// # Returns
    ///
    /// Returns `true` if the version was found and updated, `false` otherwise.
    ///
    /// # Invariants
    ///
    /// In correct operation, this should always succeed (version exists in temporal index
    /// if it exists in storage). Debug builds assert this invariant.
    fn update_transaction_time_end(&mut self, version_id: VersionId, new_end: Timestamp) -> bool {
        if let Some(metadata_idx) = self.find_metadata_index(version_id) {
            let result = self.tx.update_end_time(metadata_idx, new_end);
            debug_assert!(
                result,
                "Temporal index inconsistency: version {:?} exists in metadata but not in tx timeline",
                version_id
            );
            result
        } else {
            debug_assert!(
                false,
                "Temporal index inconsistency: version {:?} not found in metadata",
                version_id
            );
            false
        }
    }
}

/// Temporal indexes for efficient time-based lookups.
///
/// This implementation uses a per-entity timeline index with sorted vectors,
/// providing O(log N) lookup and cache-friendly scanning. It leverages `DashMap`
/// for fine-grained concurrency, avoiding global bottlenecks during writes.
///
/// # Concurrency Design
///
/// The current implementation uses `DashMap<EntityId, EntityTimelines>` directly.
/// An alternative considered was `DashMap<EntityId, Arc<RwLock<EntityTimelines>>>`,
/// which would allow multiple concurrent readers of the same entity.
///
/// **Decision**: We chose the current direct storage approach because:
///
/// 1. **DashMap already provides concurrent reads**: DashMap uses shard-level `RwLock`
///    internally, so multiple readers can access different entities in the same shard
///    concurrently without blocking each other.
///
/// 2. **Memory efficiency**: Direct storage avoids per-entity `Arc` and `RwLock`
///    allocations, reducing memory overhead significantly (especially for databases
///    with millions of entities).
///
/// 3. **API simplicity**: Direct access via `.get()` is simpler than nested locking
///    with `.get()?.read()`.
///
/// 4. **Rare benefit**: The scenario where per-entity RwLock helps (many threads
///    reading the exact same entity simultaneously) is uncommon. Most workloads
///    access different entities or different shards.
///
/// **When to revisit**: If profiling shows >50% of queries targeting the same entity
/// with >8 concurrent readers causing measurable contention, consider the RwLock pattern.
/// See `docs/RWLOCK_ANALYSIS.md` for detailed analysis.
#[derive(Debug)]
pub struct TemporalIndexes {
    /// Combined index for both valid and transaction timelines.
    index: DashMap<EntityId, EntityTimelines, IdHashBuilder>,
    /// Configuration for temporal indexes.
    config: TemporalIndexConfig,
    /// Write-time maintained bi-temporal extent (Issue #3238).
    ///
    /// Leaf lock: nothing else is ever acquired while it is held; held only
    /// for a few comparisons per write. See [`ExtentAggregate`] for the
    /// soundness argument (all index mutations are extent-monotone).
    extent_aggregate: Mutex<ExtentAggregate>,
}

impl Default for TemporalIndexes {
    fn default() -> Self {
        Self::new()
    }
}

impl TemporalIndexes {
    /// Create a new empty temporal index with default configuration.
    pub fn new() -> Self {
        Self::with_config(TemporalIndexConfig::default())
    }

    /// The configuration of this index.
    #[must_use]
    pub fn config(&self) -> &TemporalIndexConfig {
        &self.config
    }

    /// Create a new empty temporal index with custom configuration.
    pub fn with_config(config: TemporalIndexConfig) -> Self {
        Self {
            index: DashMap::with_hasher(IdHashBuilder::default()),
            config,
            extent_aggregate: Mutex::new(ExtentAggregate::default()),
        }
    }

    /// Insert a node version into the temporal indexes.
    ///
    /// Returns an error if the entity exceeds the configured version limit.
    ///
    /// # Performance Notes
    ///
    /// Retroactive inserts (inserting versions out of chronological order) require
    /// O(N) vector shifting to maintain sorted order. Under high contention to the
    /// same entity, consider using `insert_node_versions_batch()` to amortize
    /// sorting costs across multiple versions.
    pub fn insert_node_version(
        &self,
        node_id: NodeId,
        version_id: VersionId,
        temporal: BiTemporalInterval,
    ) -> Result<()> {
        self.insert_version(EntityId::Node(node_id), version_id, temporal)
    }

    /// Insert an edge version into the temporal indexes.
    ///
    /// Returns an error if the entity exceeds the configured version limit.
    ///
    /// # Performance Notes
    ///
    /// Retroactive inserts (inserting versions out of chronological order) require
    /// O(N) vector shifting to maintain sorted order. Under high contention to the
    /// same entity, consider using `insert_edge_versions_batch()` to amortize
    /// sorting costs across multiple versions.
    pub fn insert_edge_version(
        &self,
        edge_id: EdgeId,
        version_id: VersionId,
        temporal: BiTemporalInterval,
    ) -> Result<()> {
        self.insert_version(EntityId::Edge(edge_id), version_id, temporal)
    }

    /// Insert multiple node versions into the temporal indexes efficiently.
    ///
    /// Returns an error if the entity exceeds the configured version limit.
    /// Uses the default `DeduplicationPolicy::FirstOccurrence`.
    pub fn insert_node_versions_batch(
        &self,
        node_id: NodeId,
        versions: Vec<(VersionId, BiTemporalInterval)>,
    ) -> Result<()> {
        self.insert_node_versions_batch_with_policy(
            node_id,
            versions,
            DeduplicationPolicy::default(),
        )
    }

    /// Insert multiple node versions into the temporal indexes with a specific deduplication policy.
    pub fn insert_node_versions_batch_with_policy(
        &self,
        node_id: NodeId,
        versions: Vec<(VersionId, BiTemporalInterval)>,
        policy: DeduplicationPolicy,
    ) -> Result<()> {
        self.insert_versions_batch(EntityId::Node(node_id), versions, policy)
    }

    /// Insert multiple edge versions into the temporal indexes efficiently.
    ///
    /// Returns an error if the entity exceeds the configured version limit.
    /// Uses the default `DeduplicationPolicy::FirstOccurrence`.
    pub fn insert_edge_versions_batch(
        &self,
        edge_id: EdgeId,
        versions: Vec<(VersionId, BiTemporalInterval)>,
    ) -> Result<()> {
        self.insert_edge_versions_batch_with_policy(
            edge_id,
            versions,
            DeduplicationPolicy::default(),
        )
    }

    /// Insert multiple edge versions into the temporal indexes with a specific deduplication policy.
    pub fn insert_edge_versions_batch_with_policy(
        &self,
        edge_id: EdgeId,
        versions: Vec<(VersionId, BiTemporalInterval)>,
        policy: DeduplicationPolicy,
    ) -> Result<()> {
        self.insert_versions_batch(EntityId::Edge(edge_id), versions, policy)
    }

    /// Insert a version into both temporal indexes.
    ///
    /// Version metadata is stored once in the consolidated storage, and both
    /// valid-time and transaction-time indexes reference it via index.
    fn insert_version(
        &self,
        entity_id: EntityId,
        version_id: VersionId,
        temporal: BiTemporalInterval,
    ) -> Result<()> {
        let timelines = self.index.entry(entity_id).or_default();
        self.insert_version_into(timelines, entity_id, version_id, temporal)
    }

    /// Make the index agree with storage about one version: insert it if it is
    /// absent, else copy the ends of `temporal` to its entries.
    ///
    /// A replay that ran with the index detached can close a version that the
    /// index already held (Issue #4024). [`insert_version`](Self::insert_version)
    /// rejects such a version as a duplicate and leaves the old, open end.
    /// The starts of a version never change.
    pub(crate) fn sync_version(
        &self,
        entity_id: EntityId,
        version_id: VersionId,
        temporal: BiTemporalInterval,
    ) -> Result<()> {
        let mut timelines = self.index.entry(entity_id).or_default();
        let Some(metadata_idx) = timelines.find_metadata_index(version_id) else {
            return self.insert_version_into(timelines, entity_id, version_id, temporal);
        };
        let valid_changed = timelines
            .valid
            .sync_end_time(metadata_idx, temporal.valid_time().end());
        let tx_changed = timelines
            .tx
            .sync_end_time(metadata_idx, temporal.transaction_time().end());

        // Release the shard entry guard before taking the extent leaf lock.
        drop(timelines);
        if valid_changed || tx_changed {
            self.extent_aggregate.lock().observe_interval(&temporal);
        }
        Ok(())
    }

    /// Insert a version into the locked timelines of its entity.
    fn insert_version_into(
        &self,
        mut timelines: RefMut<'_, EntityId, EntityTimelines>,
        entity_id: EntityId,
        version_id: VersionId,
        temporal: BiTemporalInterval,
    ) -> Result<()> {
        // Check version limit before inserting (DoS protection)
        // Use version_metadata count as the authoritative source
        let current_count = timelines.version_metadata_count();
        if current_count >= self.config.max_versions_per_entity {
            return Err(StorageError::CapacityExceeded {
                resource: format!("versions for entity {:?}", entity_id),
                current: current_count,
                limit: self.config.max_versions_per_entity,
            }
            .into());
        }

        // Check for duplicates before inserting (Issue #196)
        if timelines.find_metadata_index(version_id).is_some() {
            return Err(StorageError::DuplicateId {
                id: format!("{}", version_id),
                kind: "version".to_string(),
            }
            .into());
        }

        // Store version metadata once in consolidated storage
        let metadata = TimelineVersionMetadata::new(version_id);
        let metadata_idx = timelines.add_version_metadata(metadata)?;

        // Both timelines reference the same metadata via index
        let valid = temporal.valid_time();
        timelines
            .valid
            .insert(valid.start(), valid.end(), metadata_idx);

        let tx = temporal.transaction_time();
        timelines.tx.insert(tx.start(), tx.end(), metadata_idx);

        // Release the shard entry guard before taking the extent leaf lock.
        drop(timelines);

        // Maintain the O(1) extent aggregate (Issue #3238). Inserted
        // intervals may already carry closed ends (startup rebuild from
        // historical versions), so both start and end are observed.
        self.extent_aggregate.lock().observe_interval(&temporal);

        Ok(())
    }

    /// Helper for batch insertion of versions.
    ///
    /// Version metadata is stored once in the consolidated storage, and both
    /// valid-time and transaction-time indexes reference it via index.
    ///
    /// This method ensures that if multiple entries in the batch (or existing entries
    /// in the index) have the same `VersionId`, they share the same metadata index
    /// and are deduplicated according to the specified `policy`.
    fn insert_versions_batch(
        &self,
        entity_id: EntityId,
        versions: Vec<(VersionId, BiTemporalInterval)>,
        policy: DeduplicationPolicy,
    ) -> Result<()> {
        if versions.is_empty() {
            return Ok(());
        }

        let mut timelines = self.index.entry(entity_id).or_default();

        // Check version limit before batch insert (DoS protection)
        // Use version_metadata count as the authoritative source
        let current_count = timelines.version_metadata_count();
        let new_count = current_count + versions.len();
        if new_count > self.config.max_versions_per_entity {
            return Err(StorageError::CapacityExceeded {
                resource: format!("versions for entity {:?}", entity_id),
                current: new_count,
                limit: self.config.max_versions_per_entity,
            }
            .into());
        }

        // Pre-allocate capacity for metadata storage
        timelines.version_metadata.reserve(versions.len());
        if let Some(map) = timelines.version_id_to_idx.as_mut() {
            map.reserve(versions.len());
        }

        let mut valid_entries = Vec::with_capacity(versions.len());
        let mut tx_entries = Vec::with_capacity(versions.len());

        // Temporary map to reuse metadata indices within the same batch.
        // This ensures that deduplication in EntityTimeline works for the same VersionId.
        let mut v_id_to_idx = std::collections::HashMap::with_capacity(versions.len());

        // Accumulate the batch's extent locally; published under one lock
        // acquisition after both timeline inserts succeed. Duplicate
        // VersionIds carrying *conflicting* intervals (a data anomaly —
        // idempotent WAL replay always re-sends identical intervals) may
        // widen the aggregate beyond the deduplicated timeline contents.
        let mut batch_extent = ExtentAggregate::default();

        for (v_id, temporal) in versions {
            // Store version metadata once in consolidated storage or reuse existing one
            let metadata_idx = if let Some(&idx) = v_id_to_idx.get(&v_id) {
                idx
            } else if let Some(idx) = timelines.find_metadata_index(v_id) {
                v_id_to_idx.insert(v_id, idx);
                idx
            } else {
                let metadata = TimelineVersionMetadata::new(v_id);
                let idx = timelines.add_version_metadata(metadata)?;
                v_id_to_idx.insert(v_id, idx);
                idx
            };

            let valid = temporal.valid_time();
            let tx = temporal.transaction_time();
            batch_extent.observe_interval(&temporal);

            // Both timeline entries reference the same metadata via index
            valid_entries.push(TimelineEntry {
                start: valid.start(),
                end: valid.end(),
                metadata_idx,
            });
            tx_entries.push(TimelineEntry {
                start: tx.start(),
                end: tx.end(),
                metadata_idx,
            });
        }

        timelines.valid.insert_batch(valid_entries, policy)?;
        timelines.tx.insert_batch(tx_entries, policy)?;

        // Release the shard entry guard before taking the extent leaf lock,
        // then publish the batch's bounds (only after full success).
        drop(timelines);
        self.extent_aggregate.lock().merge(batch_extent);

        Ok(())
    }

    /// Update the valid time end for a node version (Issue #209).
    ///
    /// This is called when a new version is created and the previous version's
    /// valid time interval needs to be closed. Updates the temporal index to
    /// reflect the new end time.
    ///
    /// # Arguments
    ///
    /// * `node_id` - The node whose version is being updated
    /// * `version_id` - The version to update
    /// * `new_end` - New valid time end timestamp (exclusive)
    pub fn update_node_valid_time_end(
        &self,
        node_id: NodeId,
        version_id: VersionId,
        new_end: Timestamp,
    ) {
        if let Some(mut timelines) = self.index.get_mut(&EntityId::Node(node_id)) {
            let updated = timelines.update_valid_time_end(version_id, new_end);
            drop(timelines);
            if updated {
                let mut agg = self.extent_aggregate.lock();
                ExtentAggregate::observe_closed_end(&mut agg.valid_latest, new_end);
            }
        }
    }

    /// Update the transaction time end for a node version (Issue #209).
    ///
    /// This is called when a version's transaction time interval needs to be closed.
    /// Updates the temporal index to reflect the new end time.
    ///
    /// # Arguments
    ///
    /// * `node_id` - The node whose version is being updated
    /// * `version_id` - The version to update
    /// * `new_end` - New transaction time end timestamp (exclusive)
    pub fn update_node_transaction_time_end(
        &self,
        node_id: NodeId,
        version_id: VersionId,
        new_end: Timestamp,
    ) {
        if let Some(mut timelines) = self.index.get_mut(&EntityId::Node(node_id)) {
            let updated = timelines.update_transaction_time_end(version_id, new_end);
            drop(timelines);
            if updated {
                let mut agg = self.extent_aggregate.lock();
                ExtentAggregate::observe_closed_end(&mut agg.tx_latest, new_end);
            }
        }
    }

    /// Update the valid time end for an edge version (Issue #209).
    ///
    /// This is called when a new version is created and the previous version's
    /// valid time interval needs to be closed. Updates the temporal index to
    /// reflect the new end time.
    ///
    /// # Arguments
    ///
    /// * `edge_id` - The edge whose version is being updated
    /// * `version_id` - The version to update
    /// * `new_end` - New valid time end timestamp (exclusive)
    pub fn update_edge_valid_time_end(
        &self,
        edge_id: EdgeId,
        version_id: VersionId,
        new_end: Timestamp,
    ) {
        if let Some(mut timelines) = self.index.get_mut(&EntityId::Edge(edge_id)) {
            let updated = timelines.update_valid_time_end(version_id, new_end);
            drop(timelines);
            if updated {
                let mut agg = self.extent_aggregate.lock();
                ExtentAggregate::observe_closed_end(&mut agg.valid_latest, new_end);
            }
        }
    }

    /// Update the transaction time end for an edge version (Issue #209).
    ///
    /// This is called when a version's transaction time interval needs to be closed.
    /// Updates the temporal index to reflect the new end time.
    ///
    /// # Arguments
    ///
    /// * `edge_id` - The edge whose version is being updated
    /// * `version_id` - The version to update
    /// * `new_end` - New transaction time end timestamp (exclusive)
    pub fn update_edge_transaction_time_end(
        &self,
        edge_id: EdgeId,
        version_id: VersionId,
        new_end: Timestamp,
    ) {
        if let Some(mut timelines) = self.index.get_mut(&EntityId::Edge(edge_id)) {
            let updated = timelines.update_transaction_time_end(version_id, new_end);
            drop(timelines);
            if updated {
                let mut agg = self.extent_aggregate.lock();
                ExtentAggregate::observe_closed_end(&mut agg.tx_latest, new_end);
            }
        }
    }

    /// Find all node versions that overlap with the given valid time range.
    pub fn find_node_versions_in_valid_time_range(
        &self,
        node_id: NodeId,
        time_range: TimeRange,
    ) -> Vec<VersionId> {
        self.index
            .get(&EntityId::Node(node_id))
            .map(|t| {
                let indices = t.valid.find_indices_in_range(time_range);
                t.resolve_version_ids(&indices)
            })
            .unwrap_or_default()
    }

    /// Find all edge versions that overlap with the given valid time range.
    pub fn find_edge_versions_in_valid_time_range(
        &self,
        edge_id: EdgeId,
        time_range: TimeRange,
    ) -> Vec<VersionId> {
        self.index
            .get(&EntityId::Edge(edge_id))
            .map(|t| {
                let indices = t.valid.find_indices_in_range(time_range);
                t.resolve_version_ids(&indices)
            })
            .unwrap_or_default()
    }

    /// Find all node versions recorded in the given transaction time range.
    pub fn find_node_versions_in_transaction_time_range(
        &self,
        node_id: NodeId,
        time_range: TimeRange,
    ) -> Vec<VersionId> {
        self.index
            .get(&EntityId::Node(node_id))
            .map(|t| {
                let indices = t.tx.find_indices_in_range(time_range);
                t.resolve_version_ids(&indices)
            })
            .unwrap_or_default()
    }

    /// Find all edge versions recorded in the given transaction time range.
    pub fn find_edge_versions_in_transaction_time_range(
        &self,
        edge_id: EdgeId,
        time_range: TimeRange,
    ) -> Vec<VersionId> {
        self.index
            .get(&EntityId::Edge(edge_id))
            .map(|t| {
                let indices = t.tx.find_indices_in_range(time_range);
                t.resolve_version_ids(&indices)
            })
            .unwrap_or_default()
    }

    /// Find node versions visible at a specific bi-temporal point.
    ///
    /// This is the efficient O(log n) replacement for the linear scan in
    /// `HistoricalStorage::find_node_version_at_time`. It queries both
    /// the valid time and transaction time indexes, returning only versions
    /// that are visible at BOTH temporal coordinates.
    ///
    /// # Performance
    ///
    /// - Time complexity: O(log N + K) where N = versions per entity, K = overlapping versions
    /// - For point queries, K is typically 1-2 versions
    /// - This replaces O(N) linear scan through version chains
    ///
    /// # Arguments
    ///
    /// * `node_id` - The node to query
    /// * `valid_time` - The valid time coordinate (when the fact was true in reality)
    /// * `transaction_time` - The transaction time coordinate (when the fact was recorded)
    ///
    /// # Returns
    ///
    /// Version IDs visible at the given bi-temporal point. For typical bi-temporal
    /// databases with non-overlapping intervals, this returns 0-1 versions.
    pub fn find_node_version_at_point(
        &self,
        node_id: NodeId,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Vec<VersionId> {
        self.find_version_at_point_impl(EntityId::Node(node_id), valid_time, transaction_time)
    }

    /// Find edge versions visible at a specific bi-temporal point.
    ///
    /// This is the efficient O(log n) replacement for the linear scan in
    /// `HistoricalStorage::find_edge_version_at_time`. It queries both
    /// the valid time and transaction time indexes, returning only versions
    /// that are visible at BOTH temporal coordinates.
    ///
    /// # Performance
    ///
    /// - Time complexity: O(log N + K) where N = versions per entity, K = overlapping versions
    /// - For point queries, K is typically 1-2 versions
    /// - This replaces O(N) linear scan through version chains
    ///
    /// # Arguments
    ///
    /// * `edge_id` - The edge to query
    /// * `valid_time` - The valid time coordinate (when the fact was true in reality)
    /// * `transaction_time` - The transaction time coordinate (when the fact was recorded)
    ///
    /// # Returns
    ///
    /// Version IDs visible at the given bi-temporal point. For typical bi-temporal
    /// databases with non-overlapping intervals, this returns 0-1 versions.
    pub fn find_edge_version_at_point(
        &self,
        edge_id: EdgeId,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Vec<VersionId> {
        self.find_version_at_point_impl(EntityId::Edge(edge_id), valid_time, transaction_time)
    }

    /// Find node versions visible at a specific bi-temporal point (iterator version).
    ///
    /// Returns an iterator over matching `VersionId`s. The iterator is backed by an
    /// eagerly-allocated `Vec` (required by DashMap's guard-based access patterns),
    /// but exposes an iterator API so callers can use `.next()`, `.take()`, or `.find()`
    /// without paying the cost of cloning into a second collection.
    ///
    /// # Performance Notes (Issue #197)
    ///
    /// For typical bi-temporal databases where K=1-2, only a small Vec is allocated.
    /// Prefer this API over the Vec-returning variant when only the first result is needed,
    /// as no additional collection is required by the caller.
    ///
    /// # Arguments
    ///
    /// * `node_id` - The node to query
    /// * `valid_time` - The valid time coordinate (when the fact was true in reality)
    /// * `transaction_time` - The transaction time coordinate (when the fact was recorded)
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Get the first matching version
    /// let version = temporal_indexes
    ///     .find_node_version_at_point_iter(node_id, valid_time, tx_time)
    ///     .next();
    /// ```
    pub fn find_node_version_at_point_iter(
        &self,
        node_id: NodeId,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> impl Iterator<Item = VersionId> + '_ {
        self.find_version_at_point_iter_impl(EntityId::Node(node_id), valid_time, transaction_time)
    }

    /// Find edge versions visible at a specific bi-temporal point (iterator version).
    ///
    /// Returns an iterator over matching `VersionId`s. The iterator is backed by an
    /// eagerly-allocated `Vec` (required by DashMap's guard-based access patterns),
    /// but exposes an iterator API so callers can use `.next()`, `.take()`, or `.find()`
    /// without paying the cost of cloning into a second collection.
    ///
    /// # Performance Notes (Issue #197)
    ///
    /// For typical bi-temporal databases where K=1-2, only a small Vec is allocated.
    /// Prefer this API over the Vec-returning variant when only the first result is needed,
    /// as no additional collection is required by the caller.
    ///
    /// # Arguments
    ///
    /// * `edge_id` - The edge to query
    /// * `valid_time` - The valid time coordinate (when the fact was true in reality)
    /// * `transaction_time` - The transaction time coordinate (when the fact was recorded)
    pub fn find_edge_version_at_point_iter(
        &self,
        edge_id: EdgeId,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> impl Iterator<Item = VersionId> + '_ {
        self.find_version_at_point_iter_impl(EntityId::Edge(edge_id), valid_time, transaction_time)
    }

    /// Internal iterator implementation for bi-temporal point queries.
    ///
    /// Shared logic for both node and edge lookups to avoid code duplication.
    ///
    /// # Implementation Strategy
    ///
    /// Due to Rust's borrowing rules with DashMap guards, this method collects
    /// results eagerly and returns an owned iterator. While not zero-allocation,
    /// it provides a consistent iterator-based API and allows future optimizations.
    ///
    /// The Vec-based `find_version_at_point` can be implemented in terms of this
    /// method as `.collect()`, maintaining DRY principles.
    ///
    /// # Current Limitations
    ///
    /// This implementation still allocates a `Vec<VersionId>` internally due to
    /// DashMap's guard-based access patterns. Future optimizations might use
    /// different concurrent data structures to enable true lazy iteration.
    fn find_version_at_point_iter_impl(
        &self,
        entity_id: EntityId,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> impl Iterator<Item = VersionId> {
        // Delegate to Vec-based implementation and return owned iterator
        // This is semantically equivalent but provides iterator-based API
        self.find_version_at_point_impl(entity_id, valid_time, transaction_time)
            .into_iter()
    }

    /// Internal implementation for bi-temporal point queries.
    ///
    /// Shared logic for both node and edge lookups to avoid code duplication.
    fn find_version_at_point_impl(
        &self,
        entity_id: EntityId,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Vec<VersionId> {
        let Some(timelines) = self.index.get(&entity_id) else {
            return Vec::new();
        };

        // Fast path: walk the valid-time hits and test each one's
        // transaction-time entry directly. Under valid-time supersession
        // (ADR-0061) every superseded version keeps an open transaction-time
        // interval, so the transaction-time point query returns O(versions)
        // hits; this path never collects them.
        let mut hits = IndexVec::new();
        for idx in timelines.valid.find_indices_at_point_iter(valid_time) {
            if timelines.tx.entry_contains_point(idx, transaction_time) {
                hits.push(idx);
                if hits.len() > 1 {
                    break;
                }
            }
        }
        if hits.len() <= 1 {
            return timelines.resolve_version_ids(&hits);
        }

        // More than one version visible at the point: fall back to the full
        // intersection so the result order stays exactly as before.
        // Query both temporal dimensions with point-in-time queries
        // Using find_indices_at_point for correct boundary handling (start <= T < end)
        let valid_indices = timelines.valid.find_indices_at_point(valid_time);
        let tx_indices = timelines.tx.find_indices_at_point(transaction_time);

        // Intersect metadata indices: version must be visible in BOTH dimensions
        let intersected_indices = Self::intersect_metadata_indices(&valid_indices, &tx_indices);

        // Resolve intersected indices to VersionIds
        timelines.resolve_version_ids(&intersected_indices)
    }

    /// Efficiently intersect two sets of metadata indices.
    ///
    /// Uses linear intersection for small sets (K < threshold) and HashSet
    /// for larger sets to avoid O(K²) complexity when K is large.
    ///
    /// # Performance
    ///
    /// - Small K (< 16): O(K²) but with low constant factor
    /// - Large K (>= 16): O(K) using HashSet
    fn intersect_metadata_indices(
        a: &[TimelineVersionMetadataIndex],
        b: &[TimelineVersionMetadataIndex],
    ) -> IndexVec {
        // Threshold for switching to HashSet-based intersection.
        // Below this, linear scan is faster due to cache locality and no allocation.
        const HASH_THRESHOLD: usize = 16;

        let max_len = a.len().max(b.len());

        if max_len < HASH_THRESHOLD {
            // Small sets: linear intersection is efficient due to cache locality
            if a.len() <= b.len() {
                a.iter().copied().filter(|v| b.contains(v)).collect()
            } else {
                b.iter().copied().filter(|v| a.contains(v)).collect()
            }
        } else {
            // Large sets: use HashSet for O(K) intersection instead of O(K²)
            use std::collections::HashSet;
            let b_set: HashSet<_> = b.iter().copied().collect();
            a.iter().copied().filter(|v| b_set.contains(v)).collect()
        }
    }

    /// Report the bi-temporal extent across every version recorded in these
    /// indexes during the current process lifetime (Issue #3238).
    ///
    /// Index entries are inserted for every committed write (including
    /// delete tombstones) and, once inserted, are never removed — a
    /// version's payload migrating to cold storage does not shrink the
    /// bounds while the process runs. Note that at **startup** the indexes
    /// (and therefore these bounds) are rebuilt from hot-tier historical
    /// versions only: versions migrated to cold storage before the last
    /// restart are not reflected.
    ///
    /// Returns `None` when no versions have ever been recorded (empty
    /// database), so callers can report explicit "no data" instead of a
    /// misleading epoch-0 bound. See [`IndexTemporalExtent`] for the
    /// `latest` convention (closed ends count; open ends contribute only
    /// their start).
    ///
    /// # Performance
    ///
    /// O(1): reads a write-time maintained aggregate under a leaf mutex —
    /// no index traversal, no DashMap shard guards, no storage I/O. Bounds
    /// only ever widen while the process runs, so callers may cache the
    /// result for the duration of a session.
    pub fn extent(&self) -> Option<IndexTemporalExtent> {
        let agg = *self.extent_aggregate.lock();
        match (
            agg.valid_earliest,
            agg.valid_latest,
            agg.tx_earliest,
            agg.tx_latest,
        ) {
            (Some(valid_earliest), Some(valid_latest), Some(tx_earliest), Some(tx_latest)) => {
                Some(IndexTemporalExtent {
                    valid_earliest,
                    valid_latest,
                    tx_earliest,
                    tx_latest,
                })
            }
            _ => None,
        }
    }

    /// Merge externally-sourced extent bounds into the write-time aggregate
    /// (Issue #3389).
    ///
    /// Each dimension is folded in with the aggregate's normal
    /// `earliest = min`, `latest = max` union, so this can only **widen** the
    /// reported extent, never narrow it — matching every in-process mutation.
    /// A `None` bound leaves that field untouched.
    ///
    /// The intended caller is startup restore: versions migrated to the cold
    /// tier before the current process began are absent from the hot-tier
    /// rebuild, so their persisted bounds (see
    /// [`RedbColdStorage::get_temporal_extent_bounds`](crate::storage::redb_cold_storage::RedbColdStorage::get_temporal_extent_bounds))
    /// are merged here to keep [`extent`](Self::extent) — and thus
    /// `temporal_extent` — spanning cold history. Because only real observed
    /// coordinates are merged (the open-interval sentinel is never persisted),
    /// this preserves the `latest` convention and cannot leak `TIMESTAMP_MAX`.
    pub fn merge_extent_bounds(
        &self,
        valid_earliest: Option<Timestamp>,
        valid_latest: Option<Timestamp>,
        tx_earliest: Option<Timestamp>,
        tx_latest: Option<Timestamp>,
    ) {
        let delta = ExtentAggregate {
            valid_earliest,
            valid_latest,
            tx_earliest,
            tx_latest,
        };
        self.extent_aggregate.lock().merge(delta);
    }

    /// Get the total number of indexed version entries.
    ///
    /// Returns the count of unique versions across all entities.
    /// With consolidated storage, this equals the total metadata entries,
    /// not the sum of timeline entries (which would double-count).
    pub fn version_count(&self) -> usize {
        self.index
            .iter()
            .map(|entry| entry.value().version_metadata_count())
            .sum()
    }

    /// Iterate over all entity IDs currently indexed.
    ///
    /// This allows processing entities without collecting all IDs into memory,
    /// avoiding O(N) memory allocation.
    pub fn entity_ids(&self) -> impl Iterator<Item = EntityId> + '_ {
        self.index.iter().map(|entry| *entry.key())
    }

    /// Clear all indexes (and reset the extent aggregate).
    pub fn clear(&self) {
        self.index.clear();
        *self.extent_aggregate.lock() = ExtentAggregate::default();
    }
}

#[cfg(test)]
mod tests;
