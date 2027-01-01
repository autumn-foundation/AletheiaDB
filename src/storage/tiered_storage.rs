//! Tiered storage for transparent hot/cold data access.
//!
//! This module implements Issue #122 (SCALE-004): Transparent cold data access.
//! It provides a unified interface that seamlessly retrieves data from hot storage
//! (in-memory) or cold storage (disk-based) with a read-through cache.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────┐
//! │                      TieredStorage                           │
//! │   get_version() → hot → warm cache → cold → populate cache  │
//! └─────────────────────────────────────────────────────────────┘
//!                               │
//!           ┌───────────────────┼───────────────────┐
//!           │                   │                   │
//!           ▼                   ▼                   ▼
//! ┌─────────────────┐  ┌─────────────────┐  ┌─────────────────┐
//! │    HOT TIER     │  │   WARM TIER     │  │   COLD TIER     │
//! │   (In-memory)   │  │  (LRU Cache)    │  │    (Disk)       │
//! │  22ns lookup    │  │  <1µs lookup    │  │  <1ms lookup    │
//! └─────────────────┘  └─────────────────┘  └─────────────────┘
//! ```
//!
//! # Performance Targets
//!
//! - Hot path: Maintain current speed (22-32 nanoseconds)
//! - Cache hit: Under 1 microsecond
//! - Disk read: Below 1 millisecond (p50 latency)
//!
//! # Example
//!
//! ```ignore
//! use aletheiadb::storage::tiered_storage::{TieredStorage, TieredStorageConfig};
//! use aletheiadb::storage::redb_cold_storage::RedbColdStorage;
//! use std::sync::Arc;
//!
//! // Create tiered storage
//! let config = TieredStorageConfig::default();
//! let cold = RedbColdStorage::with_default_config("data/cold.redb")?;
//! let tiered = TieredStorage::new(config, Arc::new(cold));
//!
//! // Transparently access data from any tier
//! let version = tiered.get_node_version(version_id)?;
//! ```

use crate::core::changefeed::{ChangeCursor, EntityKind, RawChange};
use crate::core::error::Result;
use crate::core::id::VersionId;
use crate::core::temporal::TimeRange;
use crate::core::version::{EdgeVersion, EntityVersion, NodeVersion};
use crate::storage::cold_change_directory::ColdChangeDirectory;
use crate::storage::cold_store::ColdStore;
use crate::storage::redb_cold_storage::ColdStorageStats;
use parking_lot::Mutex;
use quick_cache::sync::Cache;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Number of latency samples to keep for percentile calculation.
const LATENCY_SAMPLE_SIZE: usize = 1000;

/// Configuration for tiered storage.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct TieredStorageConfig {
    /// Size of the warm cache (number of entries per type).
    /// This cache holds recently accessed cold data to reduce disk reads.
    pub warm_cache_size: usize,

    /// Enable prefetching of version chains when traversing cold data.
    /// When true, reading a version will also prefetch its prev_version.
    pub enable_prefetch: bool,

    /// Maximum number of versions to prefetch in a chain.
    pub prefetch_depth: usize,

    /// Maximum number of entries retained in the in-memory cold-change directory (Issue #3677).
    ///
    /// The directory maps the cold tier's changefeed membership by transaction time so a windowed
    /// `list_changes` point-reads only the versions in its window instead of decoding the whole
    /// cold store. Each entry costs a single `ChangeCursor` (≈5 machine words). When the cap is
    /// exceeded the oldest entries are evicted and any query whose window could touch the evicted
    /// region degrades to the (sound) full cold scan. `0` disables the directory entirely, so
    /// every `list_changes` cold scan degrades to the full scan.
    pub cold_change_directory_max_entries: usize,
}

impl Default for TieredStorageConfig {
    fn default() -> Self {
        Self {
            warm_cache_size: 10_000,
            enable_prefetch: true,
            prefetch_depth: 5,
            cold_change_directory_max_entries: 1_000_000,
        }
    }
}

/// Metrics for tiered storage access patterns.
#[derive(Debug, Clone, Default)]
pub struct TieredStorageMetrics {
    /// Number of hits in the hot tier (in-memory).
    pub hot_hits: u64,
    /// Number of hits in the warm tier (cache).
    pub warm_hits: u64,
    /// Number of hits in the cold tier (disk).
    pub cold_hits: u64,
    /// Number of misses (version not found anywhere).
    pub misses: u64,
    /// Number of prefetch operations.
    pub prefetches: u64,
    /// Cold read latency percentiles (p50, p95, p99).
    pub cold_latency: LatencyPercentiles,
}

/// Latency percentiles for cold storage reads.
#[derive(Debug, Clone, Default)]
pub struct LatencyPercentiles {
    /// 50th percentile (median) latency in microseconds.
    pub p50_us: u64,
    /// 95th percentile latency in microseconds.
    pub p95_us: u64,
    /// 99th percentile latency in microseconds.
    pub p99_us: u64,
    /// Minimum latency observed in microseconds.
    pub min_us: u64,
    /// Maximum latency observed in microseconds.
    pub max_us: u64,
    /// Average latency in microseconds.
    pub avg_us: u64,
    /// Number of samples used for calculation.
    pub sample_count: usize,
}

impl LatencyPercentiles {
    /// Check if latency meets the target (p50 < 1ms).
    pub fn meets_target(&self) -> bool {
        self.p50_us < 1000 // Less than 1ms
    }
}

impl TieredStorageMetrics {
    /// Calculate the hot hit ratio (hot / total).
    pub fn hot_ratio(&self) -> f64 {
        let total = self.hot_hits + self.warm_hits + self.cold_hits;
        if total == 0 {
            0.0
        } else {
            self.hot_hits as f64 / total as f64
        }
    }

    /// Calculate the warm hit ratio (warm / (warm + cold)).
    pub fn warm_ratio(&self) -> f64 {
        let cache_requests = self.warm_hits + self.cold_hits;
        if cache_requests == 0 {
            0.0
        } else {
            self.warm_hits as f64 / cache_requests as f64
        }
    }

    /// Calculate the overall cache hit ratio ((hot + warm) / total).
    pub fn cache_hit_ratio(&self) -> f64 {
        let total = self.hot_hits + self.warm_hits + self.cold_hits + self.misses;
        if total == 0 {
            0.0
        } else {
            (self.hot_hits + self.warm_hits) as f64 / total as f64
        }
    }
}

/// Latency tracker for cold storage operations.
///
/// Uses a circular buffer to track recent latencies and compute percentiles.
#[derive(Debug)]
struct LatencyTracker {
    /// Circular buffer of latency samples (in microseconds).
    /// Uses VecDeque for O(1) pop_front() instead of Vec::remove(0)'s O(n).
    samples: Mutex<VecDeque<u64>>,
    /// Maximum number of samples to keep.
    max_samples: usize,
}

impl Default for LatencyTracker {
    fn default() -> Self {
        Self::new(LATENCY_SAMPLE_SIZE)
    }
}

impl LatencyTracker {
    /// Create a new latency tracker with the given sample size.
    fn new(max_samples: usize) -> Self {
        Self {
            samples: Mutex::new(VecDeque::with_capacity(max_samples)),
            max_samples,
        }
    }

    /// Record a latency sample.
    fn record(&self, duration: Duration) {
        if self.max_samples == 0 {
            return;
        }
        let us = duration.as_micros() as u64;
        let mut samples = self.samples.lock();
        if samples.len() >= self.max_samples {
            samples.pop_front();
        }
        samples.push_back(us);
    }

    /// Calculate latency percentiles from the current samples.
    fn percentiles(&self) -> LatencyPercentiles {
        let samples = self.samples.lock();
        if samples.is_empty() {
            return LatencyPercentiles::default();
        }

        let mut sorted: Vec<u64> = samples.iter().copied().collect();
        sorted.sort_unstable();

        let len = sorted.len();
        let p50_idx = (len as f64 * 0.50) as usize;
        let p95_idx = (len as f64 * 0.95) as usize;
        let p99_idx = (len as f64 * 0.99) as usize;

        let sum: u64 = sorted.iter().sum();
        let avg = sum / len as u64;

        LatencyPercentiles {
            p50_us: sorted.get(p50_idx).copied().unwrap_or(0),
            p95_us: sorted.get(p95_idx.min(len - 1)).copied().unwrap_or(0),
            p99_us: sorted.get(p99_idx.min(len - 1)).copied().unwrap_or(0),
            min_us: sorted.first().copied().unwrap_or(0),
            max_us: sorted.last().copied().unwrap_or(0),
            avg_us: avg,
            sample_count: len,
        }
    }
}

/// Atomic metrics tracker for tiered storage.
#[derive(Debug)]
struct AtomicTieredMetrics {
    hot_hits: AtomicU64,
    warm_hits: AtomicU64,
    cold_hits: AtomicU64,
    misses: AtomicU64,
    prefetches: AtomicU64,
    cold_latency: LatencyTracker,
}

impl Default for AtomicTieredMetrics {
    fn default() -> Self {
        Self {
            hot_hits: AtomicU64::new(0),
            warm_hits: AtomicU64::new(0),
            cold_hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            prefetches: AtomicU64::new(0),
            cold_latency: LatencyTracker::default(),
        }
    }
}

impl AtomicTieredMetrics {
    fn new() -> Self {
        Self::default()
    }

    fn snapshot(&self) -> TieredStorageMetrics {
        TieredStorageMetrics {
            hot_hits: self.hot_hits.load(Ordering::Relaxed),
            warm_hits: self.warm_hits.load(Ordering::Relaxed),
            cold_hits: self.cold_hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            prefetches: self.prefetches.load(Ordering::Relaxed),
            cold_latency: self.cold_latency.percentiles(),
        }
    }
}

/// Tiered storage providing transparent hot/warm/cold data access.
///
/// This structure wraps cold storage and provides:
/// - Warm cache for frequently accessed cold data
/// - Transparent fallback from hot to cold storage
/// - Prefetching for version chain traversal
/// - Metrics for monitoring access patterns
pub struct TieredStorage {
    config: TieredStorageConfig,
    cold: Arc<dyn ColdStore>,
    /// Warm cache for node versions retrieved from cold storage.
    node_warm_cache: Cache<VersionId, Arc<NodeVersion>>,
    /// Warm cache for edge versions retrieved from cold storage.
    edge_warm_cache: Cache<VersionId, Arc<EdgeVersion>>,
    metrics: AtomicTieredMetrics,
    /// Transaction-time-ordered directory of the cold tier's change-version membership, enabling
    /// the windowed `list_changes` pushdown (Issue #3677).
    cold_change_directory: ColdChangeDirectory,
    /// Build-latch for the **lazy** one-time cold-change directory seed (Issue #3677). `false`
    /// until the first changefeed use (`ensure_directory_seeded`) attempts the streaming seed, then
    /// `true` forever. Held (as a `parking_lot::Mutex`) across the streaming cold scan so the seed
    /// runs exactly once even under concurrent first-time callers; it is a **leaf** — while held it
    /// takes no other lock except the directory `RwLock` (briefly, inside `insert_many`), and never
    /// a write-path lock (`historical`/`wal`/`current_timestamp`), which `list_changes` has already
    /// released before it reaches the cold path.
    directory_seeded: Mutex<bool>,
}

impl std::fmt::Debug for TieredStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TieredStorage")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// The [`ChangeCursor`] identifying a node version in the cold-change directory (Issue #3677).
fn node_cursor(version: &NodeVersion) -> ChangeCursor {
    ChangeCursor::for_version(
        version.temporal.transaction_time().start(),
        EntityKind::Node,
        version.node_id.as_u64(),
        version.id.as_u64(),
    )
}

/// The [`ChangeCursor`] identifying an edge version in the cold-change directory (Issue #3677).
fn edge_cursor(version: &EdgeVersion) -> ChangeCursor {
    ChangeCursor::for_version(
        version.temporal.transaction_time().start(),
        EntityKind::Edge,
        version.edge_id.as_u64(),
        version.id.as_u64(),
    )
}

impl TieredStorage {
    /// Create a new tiered storage.
    ///
    /// # Arguments
    ///
    /// * `config` - Configuration for caching and prefetching
    /// * `cold` - Cold storage backend
    pub fn new(config: TieredStorageConfig, cold: Arc<impl ColdStore + 'static>) -> Self {
        Self::over(config, cold)
    }

    /// [`new`](Self::new) for a store whose type is not known.
    pub(crate) fn over(config: TieredStorageConfig, cold: Arc<dyn ColdStore>) -> Self {
        let warm_cache_size = config.warm_cache_size;
        let cold_change_directory =
            ColdChangeDirectory::new(config.cold_change_directory_max_entries);
        // The directory is seeded **lazily** on first changefeed use (`ensure_directory_seeded`),
        // not here: a pure key-value cold user that never calls `list_changes` pays zero seed cost,
        // and the O(N_cold) seed I/O is deferred off the `TieredStorage::new` / open hot path.
        Self {
            config,
            cold,
            node_warm_cache: Cache::new(warm_cache_size),
            edge_warm_cache: Cache::new(warm_cache_size),
            metrics: AtomicTieredMetrics::new(),
            cold_change_directory,
            directory_seeded: Mutex::new(false),
        }
    }

    /// Create with default configuration.
    pub fn with_default_config(cold: Arc<impl ColdStore + 'static>) -> Self {
        Self::new(TieredStorageConfig::default(), cold)
    }

    /// Get the cold storage backend.
    pub fn cold_storage(&self) -> &dyn ColdStore {
        &*self.cold
    }

    /// The shared handle of the cold storage backend.
    pub(crate) fn cold_storage_arc(&self) -> Arc<dyn ColdStore> {
        Arc::clone(&self.cold)
    }

    /// Record a hot tier hit.
    ///
    /// Call this when a version is found in hot (in-memory) storage.
    pub fn record_hot_hit(&self) {
        self.metrics.hot_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Generic helper to get a version through the cache.
    fn get_version_through_cache<V, F>(
        &self,
        id: VersionId,
        cache: &Cache<VersionId, Arc<V>>,
        fetch_fn: F,
    ) -> Result<Option<Arc<V>>>
    where
        V: EntityVersion + 'static,
        F: Fn(VersionId) -> Result<Option<V>>,
    {
        // Check warm cache first
        if let Some(cached) = cache.get(&id) {
            self.metrics.warm_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(cached));
        }

        // Fetch from cold storage with latency tracking
        let start = Instant::now();
        let result = fetch_fn(id)?;
        let elapsed = start.elapsed();

        match result {
            Some(version) => {
                self.metrics.cold_hits.fetch_add(1, Ordering::Relaxed);
                self.metrics.cold_latency.record(elapsed);

                let version_arc = Arc::new(version);

                // Populate warm cache
                cache.insert(id, version_arc.clone());

                // Prefetch prev_version if enabled
                if self.config.enable_prefetch {
                    self.prefetch_chain(&*version_arc, cache, &fetch_fn);
                }

                Ok(Some(version_arc))
            }
            None => {
                self.metrics.misses.fetch_add(1, Ordering::Relaxed);
                Ok(None)
            }
        }
    }

    /// Try to get a node version from warm cache or cold storage.
    ///
    /// This method is called when the version is not found in hot storage.
    /// It first checks the warm cache, then falls back to cold storage.
    ///
    /// # Arguments
    ///
    /// * `id` - The version ID to retrieve
    ///
    /// # Returns
    ///
    /// Returns `Some(version)` if found, `None` if not found anywhere.
    pub fn get_node_version_cold(&self, id: VersionId) -> Result<Option<Arc<NodeVersion>>> {
        self.get_version_through_cache(id, &self.node_warm_cache, |id| {
            self.cold.get_node_version(id)
        })
    }

    /// Try to get an edge version from warm cache or cold storage.
    ///
    /// This method is called when the version is not found in hot storage.
    /// It first checks the warm cache, then falls back to cold storage.
    pub fn get_edge_version_cold(&self, id: VersionId) -> Result<Option<Arc<EdgeVersion>>> {
        self.get_version_through_cache(id, &self.edge_warm_cache, |id| {
            self.cold.get_edge_version(id)
        })
    }

    /// Decode every node version held in the cold tier (full scan).
    ///
    /// Used by the temporal changefeed to include versions that have been migrated out of hot
    /// storage.
    pub fn scan_node_versions_cold(&self) -> Result<Vec<NodeVersion>> {
        let mut versions = Vec::new();
        self.cold.visit_node_versions(&mut |version| {
            versions.push(version);
            Ok(())
        })?;
        Ok(versions)
    }

    /// Decode every edge version held in the cold tier (full scan).
    ///
    /// Used by the temporal changefeed to include versions that have been migrated out of hot
    /// storage.
    pub fn scan_edge_versions_cold(&self) -> Result<Vec<EdgeVersion>> {
        let mut versions = Vec::new();
        self.cold.visit_edge_versions(&mut |version| {
            versions.push(version);
            Ok(())
        })?;
        Ok(versions)
    }

    /// Windowed changefeed scan of the cold tier, bounded to the `bound`-smallest survivors by
    /// cursor (Issue #3216 PR 2 + Issue #3677 pushdown).
    ///
    /// When the in-memory cold-change directory covers the query window (the common recent-window
    /// case) this ranges the directory and point-reads only the `O(window)` versions it names —
    /// decoding a handful of cold rows instead of the whole store. When the directory cannot
    /// vouch for the window (disabled, or the window reaches into an evicted region) it degrades to
    /// the sound full scan
    /// [`collect_changes_filtered`](<dyn ColdStore>::collect_changes_filtered).
    /// Both paths funnel every candidate through the same `consider_version`, so the retained page
    /// is byte-identical either way.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn collect_cold_changes(
        &self,
        tx_window: &TimeRange,
        valid_window: Option<&TimeRange>,
        label_filter: Option<&str>,
        resume_after: Option<ChangeCursor>,
        bound: usize,
    ) -> Result<Vec<RawChange>> {
        // Lazily seed the directory on first changefeed use (once per process). A failed seed
        // latches `Degraded`, so `eligible_candidates` below returns `None` and we take the sound
        // full scan — never serving a silently-empty directory as authoritative.
        self.ensure_directory_seeded();

        // With no valid-window/label filter every in-window candidate survives, so the directory
        // may cap its candidate allocation at `bound`; with a filter it collects the full range.
        let has_filter = valid_window.is_some() || label_filter.is_some();

        match self.cold_change_directory.eligible_candidates(
            tx_window,
            resume_after,
            bound,
            has_filter,
        ) {
            Some(candidates) => self.cold.collect_changes_from_cursors(
                &candidates,
                tx_window,
                valid_window,
                label_filter,
                resume_after,
                bound,
            ),
            None => self.cold.collect_changes_filtered(
                tx_window,
                valid_window,
                label_filter,
                resume_after,
                bound,
            ),
        }
    }

    /// Drop the cached copies of versions that were stored again.
    pub(crate) fn forget_cached(
        &self,
        nodes: impl IntoIterator<Item = VersionId>,
        edges: impl IntoIterator<Item = VersionId>,
    ) {
        for id in nodes {
            self.node_warm_cache.remove(&id);
        }
        for id in edges {
            self.edge_warm_cache.remove(&id);
        }
    }

    /// Record the cursors of versions just migrated into the cold tier (Issue #3677).
    ///
    /// Called from the hot→cold migration path **after** the versions are durably stored in cold
    /// and **before** they are removed from the hot maps, so a version is always present in
    /// `hot ∪ directory` — never absent from both — during the migration window (the existing
    /// cross-tier dedup by `(kind_ord, version_id)` covers the transient overlap).
    pub(crate) fn record_cold_cursors(&self, cursors: impl IntoIterator<Item = ChangeCursor>) {
        self.cold_change_directory.insert_many(cursors);
    }

    /// Ensure the cold-change directory has been seeded exactly once from the cold tier (Issue
    /// #3677 — lazy streaming seed). Called before every `collect_cold_changes` consults the
    /// directory.
    ///
    /// The first caller streams the cold tier's change cursors into the directory and marks it
    /// authoritatively [`Seeded`](crate::storage::cold_change_directory) on success, or permanently
    /// `Degraded` on any cold I/O / decode failure; the latch is set either way so a broken store
    /// is never re-scanned on every query. Subsequent callers are a cheap latched no-op. A pure
    /// key-value cold user that never calls `list_changes` never seeds at all.
    ///
    /// Lock discipline: the build-latch `Mutex` is held across the streaming cold scan, but it is a
    /// **leaf** — the only other lock taken while it is held is the directory `RwLock` (briefly,
    /// inside `insert_many`); no write-path lock (`historical`/`wal`/`current_timestamp`) is
    /// acquired, and `list_changes` has already dropped its `historical` read lock before reaching
    /// the cold path, so there is no lock-order inversion.
    pub(crate) fn ensure_directory_seeded(&self) {
        let mut seeded = self.directory_seeded.lock();
        if *seeded {
            return;
        }
        match self.rebuild_directory() {
            Ok(()) => self.cold_change_directory.mark_seeded(),
            Err(_) => self.cold_change_directory.mark_degraded(),
        }
        *seeded = true;
    }

    /// Stream-seed the cold-change directory from the cold tier's current membership (Issue #3677).
    ///
    /// Streams the cold tier's change cursors one at a time and flushes them into the directory in
    /// bounded chunks (each chunk enforces the cap), so peak memory is `O(max_entries + chunk)` —
    /// it never materializes a full `Vec<NodeVersion>` / `Vec<EdgeVersion>` or an uncapped cursor
    /// `Vec`. This is the honest one-time `O(N_cold)` seed I/O.
    ///
    /// Returns the scan result unchanged: `Ok(())` on a complete seed (the caller marks the
    /// directory authoritative) or `Err` on any cold failure. **A failed seed forces full-scan
    /// degradation for the process lifetime** (the caller latches `Degraded` and never re-scans) —
    /// any partial cursors inserted before the failure are inert, because a degraded directory is
    /// never consulted.
    fn rebuild_directory(&self) -> Result<()> {
        /// Flush granularity: bounds the transient cursor buffer so peak memory stays
        /// `O(max_entries + SEED_CHUNK)` rather than `O(N_cold)`.
        const SEED_CHUNK: usize = 4096;

        let mut buf: Vec<ChangeCursor> = Vec::with_capacity(SEED_CHUNK);
        self.cold.stream_change_cursors(|cursor| {
            buf.push(cursor);
            if buf.len() >= SEED_CHUNK {
                self.cold_change_directory
                    .insert_many(std::mem::replace(&mut buf, Vec::with_capacity(SEED_CHUNK)));
            }
        })?;
        if !buf.is_empty() {
            self.cold_change_directory.insert_many(buf);
        }
        Ok(())
    }

    /// Test-only: access the cold-change directory for white-box assertions (Issue #3677).
    #[cfg(test)]
    pub(crate) fn cold_change_directory(&self) -> &ColdChangeDirectory {
        &self.cold_change_directory
    }

    /// Prefetch versions in a chain (up to prefetch_depth).
    fn prefetch_chain<V, F>(&self, start: &V, cache: &Cache<VersionId, Arc<V>>, fetch_fn: &F)
    where
        V: EntityVersion + 'static,
        F: Fn(VersionId) -> Result<Option<V>>,
    {
        let mut current_prev = start.prev_version();
        let mut depth = 0;

        while let Some(prev_id) = current_prev {
            if depth >= self.config.prefetch_depth {
                break;
            }

            // Skip if already in warm cache
            if cache.get(&prev_id).is_some() {
                break;
            }

            // Fetch and cache
            match fetch_fn(prev_id) {
                Ok(Some(version)) => {
                    self.metrics.prefetches.fetch_add(1, Ordering::Relaxed);
                    current_prev = version.prev_version();
                    cache.insert(prev_id, Arc::new(version));
                    depth += 1;
                }
                _ => break,
            }
        }
    }

    /// Store a node version to cold storage.
    ///
    /// This writes straight to the cold tier (the production hot→cold migration path records
    /// cursors separately in `historical::migrate_to_cold`, so this method is used mainly for
    /// direct/test cold writes). To keep the cold-change directory from silently desyncing on a
    /// direct write (Issue #3677, robustness fix), it also records the stored version's cursor —
    /// meaningful once the directory is seeded, a harmless no-op-ish insert before then.
    pub fn store_node_version(&self, version: &NodeVersion) -> Result<()> {
        self.cold.store_node_version(version)?;
        self.record_cold_cursors(std::iter::once(node_cursor(version)));
        Ok(())
    }

    /// Store an edge version to cold storage. Records the stored version's cursor in the
    /// cold-change directory to prevent silent desync on a direct write (see
    /// [`store_node_version`](Self::store_node_version)).
    pub fn store_edge_version(&self, version: &EdgeVersion) -> Result<()> {
        self.cold.store_edge_version(version)?;
        self.record_cold_cursors(std::iter::once(edge_cursor(version)));
        Ok(())
    }

    /// Store multiple node versions in a batch. Records the stored versions' cursors in the
    /// cold-change directory to prevent silent desync on a direct write (see
    /// [`store_node_version`](Self::store_node_version)).
    pub fn store_node_versions_batch(&self, versions: &[NodeVersion]) -> Result<()> {
        self.cold.store_batch(versions, &[])?;
        self.record_cold_cursors(versions.iter().map(node_cursor));
        Ok(())
    }

    /// Store multiple edge versions in a batch. Records the stored versions' cursors in the
    /// cold-change directory to prevent silent desync on a direct write (see
    /// [`store_node_version`](Self::store_node_version)).
    pub fn store_edge_versions_batch(&self, versions: &[EdgeVersion]) -> Result<()> {
        self.cold.store_batch(&[], versions)?;
        self.record_cold_cursors(versions.iter().map(edge_cursor));
        Ok(())
    }

    /// Check if a node version exists in cold storage.
    pub fn contains_node_version(&self, id: VersionId) -> Result<bool> {
        // Check warm cache first (fast path)
        if self.node_warm_cache.get(&id).is_some() {
            return Ok(true);
        }
        self.cold.contains_node_version(id)
    }

    /// Check if an edge version exists in cold storage.
    pub fn contains_edge_version(&self, id: VersionId) -> Result<bool> {
        // Check warm cache first (fast path)
        if self.edge_warm_cache.get(&id).is_some() {
            return Ok(true);
        }
        self.cold.contains_edge_version(id)
    }

    /// Get metrics for monitoring access patterns.
    pub fn metrics(&self) -> TieredStorageMetrics {
        self.metrics.snapshot()
    }

    /// Get cold storage statistics.
    pub fn cold_stats(&self) -> ColdStorageStats {
        self.cold.stats()
    }

    /// Does nothing: a cold store is durable when a write to it returns.
    pub fn flush(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
