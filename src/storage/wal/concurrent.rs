//! Concurrent Write-Ahead Log implementation.
//!
//! This module provides [`ConcurrentWal`], a high-performance WAL that supports
//! concurrent appends from multiple threads with minimal contention.
//!
//! # Architecture
//!
//! ```text
//!                    ┌─────────────────────┐
//!                    │    LSN Allocator    │
//!                    │  AtomicU64::fetch_add
//!                    └──────────┬──────────┘
//!                               │
//!       ┌───────────────────────┼───────────────────────┐
//!       ▼                       ▼                       ▼
//! ┌─────────────┐         ┌─────────────┐         ┌─────────────┐
//! │   Stripe 0  │         │   Stripe 1  │         │  Stripe N   │
//! │ Ring Buffer │         │ Ring Buffer │         │ Ring Buffer │
//! └─────────────┘         └─────────────┘         └─────────────┘
//!       └───────────────────────┼───────────────────────┘
//!                               ▼
//!                    ┌─────────────────────┐
//!                    │  Flush Coordinator  │
//!                    │  - Collects stripes │
//!                    │  - Sorts by LSN     │
//!                    │  - Writes segment   │
//!                    └─────────────────────┘
//! ```
//!
//! # Thread Safety
//!
//! - Multiple threads can call `append*` methods concurrently
//! - Writers are assigned to stripes via thread-local affinity
//! - The flush coordinator drains all stripes and writes to disk
//!
//! # Performance
//!
//! - **Append latency**: ~50-100ns (lock-free)
//! - **Throughput**: 500K+ entries/sec with 16+ stripes
//! - **Scalability**: Linear up to 64 concurrent writers
//!
//! # Buffer Exhaustion / Backpressure
//!
//! When all stripes fill up faster than the flush coordinator can drain them:
//!
//! 1. **Non-blocking append (`try_append`)**: Returns `Err(entry)` immediately
//!    after exponential spin backoff. The caller can retry, drop, or queue the
//!    entry externally.
//!
//! 2. **Blocking append (`append_blocking`)**: Spins briefly, then sleeps with
//!    exponential backoff (1µs → 2µs → 4µs → ... → 1ms) until space is available.
//!    This provides automatic backpressure but may block the calling thread.
//!
//! 3. **Async append (`append_async`)**: Uses `append_blocking` internally, so
//!    it will block until space is available. This is intentional - async here
//!    means "no durability wait", not "non-blocking".
//!
//! **Sizing guidance**: With default settings (16 stripes × 1024 capacity), the
//! WAL can buffer 16,384 entries. At 500K entries/sec with 10ms flush interval,
//! ~5,000 entries accumulate per interval. The default sizing provides ~3x
//! headroom for burst traffic.
//!
//! **Monitoring**: Use `stripe_metrics()` to detect high buffer utilization.
//! If `entries_pending` consistently exceeds 50% of capacity, consider:
//! - Increasing `stripe_capacity`
//! - Increasing `num_stripes`
//! - Reducing flush interval

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::lsn_allocator::LsnAllocator;
use super::lsn_holes::{LsnHoleLedger, LsnReservation};
use super::ring_buffer::{
    AppendBlocked, AppendBlockedKind, AppendDeadline, CompletionHandle, PendingEntry,
};
use super::stripe::{StripeMetrics, WalStripe};
use super::{LSN, WalOperation};

use crate::core::error::{Error, Result, StorageError, WalBackpressureTimeout, WalDrainer};

/// Default number of stripes (should be power of 2).
pub const DEFAULT_NUM_STRIPES: usize = 16;

/// Default ring buffer capacity per stripe.
pub const DEFAULT_STRIPE_CAPACITY: usize = 1024;

/// Default bound on how long a writer blocks on a full ring buffer
/// (Issue #3798): 30 seconds. Generous enough that healthy backpressure is
/// never mistaken for a stall, short enough that a dead flush thread surfaces
/// as a diagnosable error instead of an indefinite hang.
pub const DEFAULT_MAX_APPEND_BLOCK_MS: u64 = 30_000;

/// Configuration for the concurrent WAL.
#[derive(Debug, Clone)]
pub struct ConcurrentWalConfig {
    /// WAL directory path.
    pub wal_dir: PathBuf,
    /// Number of stripes (should be power of 2 for efficient modulo).
    pub num_stripes: usize,
    /// Ring buffer capacity per stripe.
    pub stripe_capacity: usize,
    /// Maximum segment size in bytes before rotation.
    pub segment_size: usize,
    /// Number of segments to retain.
    pub segments_to_retain: usize,
    /// Maximum time (milliseconds) a writer blocks on a full ring buffer
    /// before failing with a diagnosable error (Issue #3798).
    ///
    /// `0` means unbounded (legacy behavior: block forever). The default is
    /// [`DEFAULT_MAX_APPEND_BLOCK_MS`].
    ///
    /// It bounds time WITHOUT PROGRESS, not total call time: a batch append
    /// that keeps getting room completes however long it takes, and only an
    /// interval of this length with nothing draining the ring is a stall
    /// (Issue #3798 review round 2).
    pub max_append_block_ms: u64,
}

impl Default for ConcurrentWalConfig {
    fn default() -> Self {
        Self {
            wal_dir: PathBuf::from("data/wal"),
            num_stripes: DEFAULT_NUM_STRIPES,
            stripe_capacity: DEFAULT_STRIPE_CAPACITY,
            segment_size: 64 * 1024 * 1024, // 64 MB
            segments_to_retain: 10,
            max_append_block_ms: DEFAULT_MAX_APPEND_BLOCK_MS,
        }
    }
}

impl ConcurrentWalConfig {
    /// Create a new config with specified WAL directory.
    pub fn new(wal_dir: impl Into<PathBuf>) -> Self {
        Self {
            wal_dir: wal_dir.into(),
            ..Default::default()
        }
    }

    /// Set the number of stripes.
    pub fn with_num_stripes(mut self, num_stripes: usize) -> Self {
        self.num_stripes = num_stripes.next_power_of_two();
        self
    }

    /// Set the stripe capacity.
    pub fn with_stripe_capacity(mut self, capacity: usize) -> Self {
        self.stripe_capacity = capacity;
        self
    }

    /// Set the segment size.
    pub fn with_segment_size(mut self, size: usize) -> Self {
        self.segment_size = size;
        self
    }

    /// Set the bound on blocking appends (`0` = unbounded, Issue #3798).
    pub fn with_max_append_block_ms(mut self, ms: u64) -> Self {
        self.max_append_block_ms = ms;
        self
    }
}

// Thread-local stripe ID for affinity-based stripe selection.
thread_local! {
    static THREAD_ID_HASH: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Outcome of a graceful shutdown attempt (Issue #3801).
///
/// `shutdown_graceful` no longer spins indefinitely: it lets in-flight
/// appenders finish while they make progress, closes the ring buffers once
/// they stop (so a writer parked in a blocking append exits via the `Closed`
/// path instead of deadlocking the shutdown), then waits for the rest with a
/// bounded deadline derived from `max_append_block_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownOutcome {
    /// All in-flight appenders drained within the deadline; buffers closed.
    Completed,
    /// The deadline expired with `active_batches` appenders still in
    /// flight. Buffers are closed (blocked appenders will exit via the
    /// `Closed` path), but the caller must not assume every append
    /// completed — some may have been refused by the close.
    TimedOut {
        /// Number of appenders still in flight when the deadline expired.
        active_batches: usize,
    },
}

/// Concurrent Write-Ahead Log with striped architecture.
///
/// Provides high-throughput, low-latency WAL operations by distributing
/// writes across multiple stripes with lock-free ring buffers.
pub struct ConcurrentWal {
    /// Configuration.
    config: ConcurrentWalConfig,
    /// Global LSN allocator.
    lsn_allocator: LsnAllocator,
    /// LSNs that no write will fill (Issue #3897).
    lsn_holes: LsnHoleLedger,
    /// Striped append buffers.
    stripes: Vec<WalStripe>,
    /// Number of stripes (cached for fast modulo).
    num_stripes: usize,
    /// Stripe mask for fast modulo (num_stripes - 1).
    stripe_mask: usize,
    /// Total entries appended across all stripes.
    total_appends: AtomicU64,
    /// Flag indicating if shutdown has been requested.
    shutdown_requested: AtomicBool,
    /// Counter for active batch operations.
    active_batches: AtomicUsize,
    /// Who drains this WAL's stripes for the handle-less (async) append paths
    /// (Issue #3798 review round 2).
    ///
    /// This follows the durability mode, not the append family: the
    /// write-transaction path uses the async `append_batch` in every mode, and
    /// `Synchronous` mode runs no flush thread. The handle-returning paths are
    /// always [`WalDrainer::CallingThread`].
    ///
    /// Set from the configured `DurabilityMode` by `ConcurrentWalSystem::new`,
    /// which is the only place that knows it. It defaults to
    /// [`WalDrainer::BackgroundFlusher`] so a directly constructed
    /// `ConcurrentWal` is unchanged.
    async_drainer: WalDrainer,
    /// Test-only: how many stall windows the deadline of the most recent
    /// `append_batch` call opened, so the "one window per uninterrupted
    /// stall" property is assertable without a flaky wall-clock ceiling.
    #[cfg(test)]
    last_batch_deadline_arms: AtomicU64,
    /// Test-only: how many slow-but-progressing batch diagnostics have been
    /// emitted, so the periodic narration is assertable without capturing
    /// stderr (Issue #3798 review round 3).
    #[cfg(test)]
    slow_batch_diagnostics: AtomicU64,
}

/// Guard for tracking active batch operations.
struct ActiveBatchGuard<'a>(&'a AtomicUsize);

impl<'a> ActiveBatchGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl<'a> Drop for ActiveBatchGuard<'a> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ConcurrentWal {
    /// Create a new concurrent WAL with the given configuration.
    pub fn new(config: ConcurrentWalConfig) -> Result<Self> {
        let num_stripes = config.num_stripes.next_power_of_two();
        let stripe_mask = num_stripes - 1;

        // Create stripes
        let stripes: Vec<WalStripe> = (0..num_stripes)
            .map(|id| WalStripe::with_capacity(id, config.stripe_capacity))
            .collect();
        let lsn_holes = LsnHoleLedger::open(&config.wal_dir);

        Ok(Self {
            config,
            lsn_allocator: LsnAllocator::new(),
            lsn_holes,
            stripes,
            num_stripes,
            stripe_mask,
            total_appends: AtomicU64::new(0),
            shutdown_requested: AtomicBool::new(false),
            active_batches: AtomicUsize::new(0),
            async_drainer: WalDrainer::BackgroundFlusher,
            #[cfg(test)]
            last_batch_deadline_arms: AtomicU64::new(0),
            #[cfg(test)]
            slow_batch_diagnostics: AtomicU64::new(0),
        })
    }

    /// Declare who drains the stripes for the handle-less append paths
    /// (Issue #3798 review round 2).
    ///
    /// Called once, at construction, by `ConcurrentWalSystem::new` -- the only
    /// place that knows the `DurabilityMode`. Deliberately not a public config
    /// field: it is derived state, and a caller who could set it out of step
    /// with the mode would only make the diagnostic lie differently.
    pub(crate) fn set_async_drainer(&mut self, drainer: WalDrainer) {
        self.async_drainer = drainer;
    }

    /// Who drains the stripes for the handle-less append paths.
    pub(crate) fn async_drainer(&self) -> WalDrainer {
        self.async_drainer
    }

    /// Test-only: stall windows opened by the most recent `append_batch`.
    #[cfg(test)]
    pub(crate) fn last_batch_deadline_arms(&self) -> u32 {
        self.last_batch_deadline_arms.load(Ordering::Relaxed) as u32
    }

    /// Test-only: publish the arm count of a finished batch's deadline.
    #[cfg(test)]
    fn record_batch_deadline_arms(&self, deadline: &AppendDeadline) {
        self.last_batch_deadline_arms
            .store(deadline.arm_count() as u64, Ordering::Relaxed);
    }

    /// Test-only: slow-batch diagnostics emitted since construction.
    #[cfg(test)]
    pub(crate) fn slow_batch_diagnostics(&self) -> u64 {
        self.slow_batch_diagnostics.load(Ordering::Relaxed)
    }

    /// Narrate a batch that is progressing but slow, once per elapsed stall
    /// bound (Issue #3798 review round 3).
    ///
    /// The bound deliberately measures time WITHOUT progress, so a drainer
    /// that frees one slot just inside every window keeps a batch alive
    /// indefinitely: an N-entry batch can hold the commit path for N times the
    /// bound -- serializing every other writer behind it -- while
    /// `is_healthy()` answers `true`, because the flush thread genuinely is
    /// alive. Failing such a batch is the regression this design exists to
    /// avoid, so the remaining duty is to say so out loud rather than to
    /// intervene.
    ///
    /// `origin` is when the call first had to wait, `placed`/`total` its
    /// progress, and `reports` the number of windows already narrated (carried
    /// by the caller across entries so each multiple of the bound produces
    /// exactly one line). An unbounded configuration (`max_append_block_ms ==
    /// 0`) has no window to count multiples of and stays silent, exactly as
    /// before #3798.
    ///
    /// Deliberately not wired into `append_batch_with_handles`: that path's
    /// only drainer is the calling thread, which cannot free a slot until the
    /// batch returns, so "alive but slow" is not a state it can be in.
    fn report_slow_batch_progress(
        &self,
        origin: std::time::Instant,
        placed: usize,
        total: usize,
        reports: &mut u32,
    ) {
        let bound_ms = self.config.max_append_block_ms;
        if bound_ms == 0 {
            return;
        }

        let elapsed_ms = u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        let due = u32::try_from(elapsed_ms / bound_ms).unwrap_or(u32::MAX);
        if due <= *reports {
            return;
        }
        *reports = due;

        #[cfg(test)]
        self.slow_batch_diagnostics.fetch_add(1, Ordering::Relaxed);

        super::log_wal_diagnostic(&format!(
            "WAL append_batch is progressing but slow: {}/{} entries placed after {}ms, \
             which is past {} stall window(s) of {}ms. The drainer is alive (each window \
             saw progress, so the batch is NOT being failed), but it is freeing slots \
             barely fast enough, and this call holds the commit path for its whole \
             duration. Consider is_healthy(), the flush thread's stats, and disk \
             throughput.",
            placed, total, elapsed_ms, due, bound_ms
        ));
    }

    /// Create a new concurrent WAL with default configuration.
    pub fn with_defaults(wal_dir: impl Into<PathBuf>) -> Result<Self> {
        Self::new(ConcurrentWalConfig::new(wal_dir))
    }

    /// Get the current (next to be allocated) LSN.
    #[inline]
    pub fn current_lsn(&self) -> LSN {
        self.lsn_allocator.current()
    }

    /// Get the number of stripes.
    #[inline]
    pub fn num_stripes(&self) -> usize {
        self.num_stripes
    }

    /// Get total entries appended.
    #[inline]
    pub fn total_appends(&self) -> u64 {
        self.total_appends.load(Ordering::Relaxed)
    }

    /// Get the stripe for the current thread.
    ///
    /// Uses thread-local affinity - each thread is assigned to a stripe
    /// on first access and sticks with it for cache efficiency.
    #[inline]
    fn get_stripe(&self) -> &WalStripe {
        let hash = THREAD_ID_HASH.with(|id| {
            if let Some(existing) = id.get() {
                existing
            } else {
                // Assign based on thread ID hash
                let thread_id = std::thread::current().id();
                let h = {
                    use std::hash::{Hash, Hasher};
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    thread_id.hash(&mut hasher);
                    hasher.finish()
                };
                id.set(Some(h));
                h
            }
        });

        // Use hash to determine stripe
        let stripe_id = (hash as usize) & self.stripe_mask;
        &self.stripes[stripe_id]
    }

    /// Get a specific stripe by ID.
    #[inline]
    pub fn stripe(&self, id: usize) -> Option<&WalStripe> {
        self.stripes.get(id)
    }

    /// Check if the WAL is shutting down and return an error if so.
    #[inline]
    fn check_not_shutting_down(&self) -> Result<()> {
        if self.shutdown_requested.load(Ordering::SeqCst) {
            return Err(Error::Storage(StorageError::WalError {
                reason: "WAL is shutting down".to_string(),
            }));
        }
        Ok(())
    }

    /// The stall bound for ONE top-level append call (Issue #3798).
    ///
    /// Created once per call -- including once per *batch*, not once per entry
    /// -- and threaded down by `&mut`, so consecutive blocked entries share
    /// one stall window and the clock is only read if an entry actually has to
    /// wait. A batch reports each placed entry with
    /// [`AppendDeadline::note_progress`], so the bound detects a STALL rather
    /// than capping total call time. A configured `max_append_block_ms` of `0`
    /// yields the unbounded (legacy) deadline.
    #[inline]
    pub(crate) fn append_deadline(&self) -> AppendDeadline {
        AppendDeadline::from_millis(self.config.max_append_block_ms)
    }

    /// Returns `true` if the stripe ring of the calling thread has
    /// `batch_len` free slots (Issue #3898).
    ///
    /// The count is exact only while no drain runs. The group-commit commit
    /// path reads it under the membership lock, which every flusher drain
    /// holds. A wrong count does not cause wrong data: the append then waits.
    pub(crate) fn has_room_for(&self, batch_len: usize) -> bool {
        let stripe = self.get_stripe();
        stripe.capacity().saturating_sub(stripe.pending_count()) >= batch_len
    }

    /// Wait until [`Self::has_room_for`] is `true` (Issue #3898).
    ///
    /// The caller must not block the drainer during this wait. `wake` runs
    /// before each nap, to wake the drainer. `deadline` comes from
    /// [`Self::append_deadline`], and the caller can share it across retries.
    /// The bound measures time without progress: more free slots restart it.
    /// A timeout places nothing, so a retry is safe.
    ///
    /// # Errors
    ///
    /// - [`StorageError::CapacityExceeded`] if the batch is larger than the
    ///   ring.
    /// - [`StorageError::WalBackpressureTimeout`] with drainer
    ///   [`WalDrainer::BackgroundFlusher`] and no entries placed, if the
    ///   bound elapses.
    /// - A `WalError` if the ring is closed.
    pub(crate) fn wait_for_room(
        &self,
        batch_len: usize,
        deadline: &mut AppendDeadline,
        wake: &dyn Fn(),
    ) -> Result<()> {
        self.check_batch_fits(batch_len, WalDrainer::BlockedFlusher)?;
        let stripe = self.get_stripe();
        let free = || stripe.capacity().saturating_sub(stripe.pending_count());
        let mut last_free = free();
        let mut nap = std::time::Duration::from_micros(10);
        while !self.has_room_for(batch_len) {
            let now_free = free();
            if now_free > last_free {
                deadline.note_progress();
            }
            last_free = now_free;
            if stripe.is_closed() {
                return Err(Error::Storage(StorageError::WalError {
                    reason: "WAL buffer closed".to_string(),
                }));
            }
            if let Some(limit) = deadline.limit()
                && std::time::Instant::now() >= limit
            {
                return Err(self.backpressure_timeout(
                    stripe,
                    deadline.waited(),
                    WalDrainer::BackgroundFlusher,
                    batch_len,
                    0,
                ));
            }
            wake();
            std::thread::sleep(nap);
            nap = (nap * 2).min(std::time::Duration::from_millis(1));
        }
        Ok(())
    }

    /// Refuse a batch that can never fit its stripe ring (Issue #3800).
    ///
    /// A drainer that cannot drain during the append frees no slot until the
    /// call returns. A batch larger than the ring then waits the full bound
    /// and fails anyway. Fail at once instead: no wait, no prefix, no LSN.
    fn check_batch_fits(&self, batch_len: usize, drainer: WalDrainer) -> Result<()> {
        let capacity = self.get_stripe().capacity();
        if drainer.drains_during_append() || batch_len <= capacity {
            return Ok(());
        }
        Err(Error::Storage(StorageError::CapacityExceeded {
            resource: format!(
                "WAL batch entries per stripe ring buffer (drainer {}: nothing drains the ring \
                 during this append, so the batch can never fit; split the batch or raise \
                 stripe_capacity)",
                drainer.as_str()
            ),
            current: batch_len,
            limit: capacity,
        }))
    }

    /// Turn a refused blocking append into a caller-facing error (Issue #3798).
    ///
    /// `Closed` keeps the historical `WalError` text. `TimedOut` becomes the
    /// typed [`StorageError::WalBackpressureTimeout`] (Issue #3800), so the
    /// MCP and HTTP surfaces can classify it as retriable when it is
    /// transient. `entries_placed` is the prefix of this call already in the
    /// ring.
    fn map_append_blocked(
        &self,
        blocked: AppendBlocked,
        stripe: &WalStripe,
        drainer: WalDrainer,
        batch_len: usize,
        entries_placed: usize,
    ) -> Error {
        match blocked.kind {
            AppendBlockedKind::Closed => Error::Storage(StorageError::WalError {
                reason: "WAL buffer closed".to_string(),
            }),
            AppendBlockedKind::TimedOut { waited } => {
                self.backpressure_timeout(stripe, waited, drainer, batch_len, entries_placed)
            }
        }
    }

    /// The typed [`StorageError::WalBackpressureTimeout`] (Issue #3800).
    fn backpressure_timeout(
        &self,
        stripe: &WalStripe,
        waited: std::time::Duration,
        drainer: WalDrainer,
        batch_len: usize,
        entries_placed: usize,
    ) -> Error {
        Error::Storage(StorageError::WalBackpressureTimeout(
            WalBackpressureTimeout {
                stripe: stripe.id(),
                waited_ms: u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
                bound_ms: self.config.max_append_block_ms,
                batch_len,
                entries_placed,
                ring_capacity: stripe.capacity(),
                drainer,
                // `ConcurrentWalSystem` sets this from `is_healthy()`.
                flusher_healthy: true,
            },
        ))
    }

    /// Append an operation (async mode - returns immediately after buffering).
    ///
    /// The entry is buffered in a stripe's ring buffer and will be
    /// flushed to disk by the background flush coordinator.
    ///
    /// Note: "async" here means no durability wait (not non-blocking).
    /// This method will block if the buffer is full until space becomes
    /// available (backpressure), using exponential backoff.
    ///
    /// # Returns
    ///
    /// The allocated LSN for this entry.
    pub fn append_async(&self, operation: WalOperation) -> Result<LSN> {
        self.check_not_shutting_down()?;
        let _guard = ActiveBatchGuard::new(&self.active_batches);

        let capacity = checked_entry_capacity(&operation)?;
        let lsn = self.allocate_lsns(1);
        let mut reservation = LsnReservation::new(&self.lsn_holes, lsn, 1);
        let data = self.serialize_entry(lsn, &operation, capacity)?;
        let stripe = self.get_stripe();

        match stripe.append_blocking_until(lsn, data, &mut self.append_deadline()) {
            Ok(()) => {
                reservation.placed();
                self.total_appends.fetch_add(1, Ordering::Relaxed);
                Ok(lsn)
            }
            Err(blocked) => Err(self.map_append_blocked(blocked, stripe, self.async_drainer, 1, 0)),
        }
    }

    /// Append an operation (sync mode - waits for durability).
    ///
    /// The entry is buffered and the caller blocks until it is
    /// durably flushed to disk.
    ///
    /// # Returns
    ///
    /// - `Ok(lsn)` - The entry is now durable
    /// - `Err(...)` - Flush failed
    pub fn append_sync(&self, operation: WalOperation) -> Result<LSN> {
        self.check_not_shutting_down()?;
        let _guard = ActiveBatchGuard::new(&self.active_batches);

        let capacity = checked_entry_capacity(&operation)?;
        let lsn = self.allocate_lsns(1);
        let mut reservation = LsnReservation::new(&self.lsn_holes, lsn, 1);
        let data = self.serialize_entry(lsn, &operation, capacity)?;
        let stripe = self.get_stripe();

        match stripe.append_sync(lsn, data) {
            Ok(handle) => {
                reservation.placed();
                self.total_appends.fetch_add(1, Ordering::Relaxed);
                // Wait for flush, with a deadlock-detection timeout (Issue #3802).
                // Aligned with the group-commit acquire timeout stance (120s):
                // deadlock detection, not an SLA.
                handle
                    .wait_timeout(std::time::Duration::from_secs(120))
                    .map_err(|e| {
                        Error::Storage(StorageError::WalError {
                            reason: format!("WAL flush failed: {}", e),
                        })
                    })?;
                Ok(lsn)
            }
            Err(_entry) => Err(Error::Storage(StorageError::WalError {
                reason: "WAL buffer full - backpressure".to_string(),
            })),
        }
    }

    /// Append an operation with a completion handle (for group commit).
    ///
    /// Returns with a handle that can be used to wait for durability later.
    /// This method blocks while the buffer is full (backpressure), bounded by
    /// `max_append_block_ms` exactly as the async path is (Issue #3798): this
    /// is the append `DurabilityMode::Synchronous` uses, and that mode runs no
    /// background flusher at all, so an unbounded wait here would have nobody
    /// left to end it.
    pub fn append_with_handle(&self, operation: WalOperation) -> Result<(LSN, CompletionHandle)> {
        self.check_not_shutting_down()?;
        let _guard = ActiveBatchGuard::new(&self.active_batches);

        let capacity = checked_entry_capacity(&operation)?;
        let lsn = self.allocate_lsns(1);
        let mut reservation = LsnReservation::new(&self.lsn_holes, lsn, 1);
        let data = self.serialize_entry(lsn, &operation, capacity)?;
        let stripe = self.get_stripe();

        match stripe.append_sync_blocking_until(lsn, data, &mut self.append_deadline()) {
            Ok(handle) => {
                reservation.placed();
                self.total_appends.fetch_add(1, Ordering::Relaxed);
                Ok((lsn, handle))
            }
            Err(blocked) => {
                Err(self.map_append_blocked(blocked, stripe, WalDrainer::CallingThread, 1, 0))
            }
        }
    }

    /// Append a batch of operations efficiently (async mode - returns immediately).
    ///
    /// This method optimizes for high-throughput workloads by:
    /// - Allocating all LSNs in a single atomic operation
    /// - Serializing all entries into pre-allocated buffers
    /// - Reducing per-operation overhead
    ///
    /// # Performance Benefits
    ///
    /// Compared to calling `append_async()` multiple times:
    /// - Single LSN allocation for all operations (vs N atomic operations)
    /// - Better CPU cache locality during serialization
    /// - Reduced lock contention on stripe buffers
    ///
    /// # Arguments
    ///
    /// * `operations` - Vector of operations to append
    ///
    /// # Returns
    ///
    /// Vector of allocated LSNs in the same order as the operations.
    /// Returns an empty vector if `operations` is empty.
    ///
    /// # Failure atomicity
    ///
    /// Serializing all entries before appending any guarantees zero WAL residue
    /// on a **serialization** failure (e.g. an oversized entry rejected by the
    /// `MAX_WAL_ENTRY_SIZE` guard): no prefix is written, flushed, or replayed.
    /// A phase-2 append failure (the stripe closes mid-batch, or the #3798
    /// bound elapses) can leave a prefix. The bound returns
    /// [`StorageError::WalBackpressureTimeout`] with `entries_placed` set. A
    /// framed prefix has no `CommitTx`, so recovery discards it (#3413).
    ///
    /// # Example
    ///
    /// ```ignore
    /// let ops = vec![
    ///     WalOperation::CreateNode { /* ... */ },
    ///     WalOperation::CreateEdge { /* ... */ },
    ///     WalOperation::UpdateNode { /* ... */ },
    /// ];
    ///
    /// let lsns = wal.append_batch(ops)?;
    /// assert_eq!(lsns.len(), 3);
    /// ```
    pub fn append_batch(&self, operations: Vec<WalOperation>) -> Result<Vec<LSN>> {
        self.append_batch_drained_by(operations, self.async_drainer)
    }

    /// [`append_batch`](Self::append_batch) with an explicit drainer
    /// (Issue #3800).
    ///
    /// The group-commit commit path holds the membership lock across its
    /// append, so it passes [`WalDrainer::BlockedFlusher`].
    pub(crate) fn append_batch_drained_by(
        &self,
        operations: Vec<WalOperation>,
        drainer: WalDrainer,
    ) -> Result<Vec<LSN>> {
        self.check_not_shutting_down()?;
        let _guard = ActiveBatchGuard::new(&self.active_batches);

        // Handle empty batch early
        if operations.is_empty() {
            return Ok(Vec::new());
        }

        // Before LSN allocation: a refused batch leaves no LSN hole.
        self.check_batch_fits(operations.len(), drainer)?;

        let count = operations.len() as u64;

        // Defensive check: ensure count > 0 to prevent panic in allocate_batch
        debug_assert!(count > 0, "count should be > 0 after empty check");

        // Size check before LSN allocation: an oversized entry takes no LSN,
        // so it leaves no hole (Issue #3897).
        let capacities = operations
            .iter()
            .map(checked_entry_capacity)
            .collect::<Result<Vec<_>>>()?;

        // Allocate all LSNs in a single atomic operation
        let first_lsn = self.allocate_lsns(count);
        // Issue #3897: on any failure from here, the LSNs not placed become a
        // recorded hole, so the replication feed can step over them.
        let mut reservation = LsnReservation::new(&self.lsn_holes, first_lsn, count);

        // Phase 1 (fallible): serialize EVERY entry up front. Only once all
        // entries have serialized successfully do we begin appending. If any
        // entry fails to serialize (e.g. an oversized entry rejected by the
        // MAX_WAL_ENTRY_SIZE guard), we return the error WITHOUT having
        // appended anything, so a SERIALIZATION failure leaves ZERO WAL residue
        // -- no prefix is written, flushed, or replayed on recovery
        // (Issue #3414). (A phase-2 append failure is a distinct, narrower case
        // scoped out below.)
        //
        // The reserved LSN range stays unwritten on failure. Rolling back the
        // shared atomic allocator would be unsound under concurrent batches,
        // so we reserve up front and bail without appending. `reservation`
        // records the range as a settled hole (Issue #3897): recovery ignores
        // it, and the replication feed steps over it.
        let mut serialized: Vec<(LSN, Vec<u8>)> = Vec::with_capacity(count as usize);
        for (idx, (operation, capacity)) in operations.iter().zip(capacities).enumerate() {
            let lsn = LSN(first_lsn.0 + idx as u64);
            let data = self.serialize_entry(lsn, operation, capacity)?;
            serialized.push((lsn, data));
        }

        // Phase 2 (append): every entry serialized successfully, so append
        // them all. Two ways this can fail: the stripe is closed mid-batch
        // during teardown (abnormal shutdown), or the #3798 bound elapses with
        // the ring still full -- the latter is reachable in normal operation
        // whenever nothing is draining. Either can leave a partial prefix;
        // that residue is out of scope here and is covered by the WAL
        // transaction-framing work (Issue #3413), which discards a prefix with
        // no commit marker at recovery.
        //
        // ONE deadline threaded through every entry: consecutive blocked
        // entries with no room appearing between them are one stall, not one
        // each. `note_progress` restarts the window after each placed entry,
        // so the bound measures time WITHOUT progress -- a batch that is being
        // drained the whole way through completes however long it takes, and
        // only a genuinely undrained buffer trips it (Issue #3798 review
        // round 2).
        //
        // A batch that keeps inching forward is therefore never failed by the
        // bound, however long the CALL takes -- and the commit clock is held
        // for all of it. That tradeoff is deliberate (failing a slow bulk
        // import against a healthy flusher was the worse bug), but it must not
        // be silent: `report_slow_batch_progress` narrates it once per elapsed
        // bound so a degraded-but-alive drainer is diagnosable instead of
        // looking like a hang with `is_healthy()` reporting true.
        let mut deadline = self.append_deadline();
        let total_entries = serialized.len();
        let mut slow_call_since: Option<std::time::Instant> = None;
        let mut stall_reports: u32 = 0;
        let mut lsns = Vec::with_capacity(serialized.len());
        for (placed, (lsn, data)) in serialized.into_iter().enumerate() {
            lsns.push(lsn);
            let stripe = self.get_stripe();

            match stripe.append_blocking_until(lsn, data, &mut deadline) {
                Ok(()) => {
                    reservation.placed();
                    self.total_appends.fetch_add(1, Ordering::Relaxed);
                    // Only an entry that actually waited reaches the clock:
                    // `armed_at` is `Some` exactly while a stall window is
                    // open, so the healthy fast path reads no time at all.
                    if let Some(armed_at) = deadline.armed_at() {
                        let origin = *slow_call_since.get_or_insert(armed_at);
                        self.report_slow_batch_progress(
                            origin,
                            placed + 1,
                            total_entries,
                            &mut stall_reports,
                        );
                    }
                    deadline.note_progress();
                }
                Err(blocked) => {
                    #[cfg(test)]
                    self.record_batch_deadline_arms(&deadline);
                    return Err(self.map_append_blocked(
                        blocked,
                        stripe,
                        drainer,
                        total_entries,
                        placed,
                    ));
                }
            }
        }

        #[cfg(test)]
        self.record_batch_deadline_arms(&deadline);
        Ok(lsns)
    }

    /// Append a batch of operations efficiently (sync mode - returns handles to wait on).
    ///
    /// This method mirrors `append_batch` but returns completion handles for each operation,
    /// allowing the caller to wait for durability.
    ///
    /// # Returns
    ///
    /// A tuple containing:
    /// - Vector of allocated LSNs
    /// - Vector of completion handles corresponding to each operation
    ///
    /// # Failure atomicity
    ///
    /// Serializing all entries before appending any guarantees zero WAL residue
    /// on a **serialization** failure. A phase-2 append failure (the stripe
    /// closes mid-batch, or the #3798 bound elapses) can leave a prefix; see
    /// [`append_batch`](Self::append_batch).
    pub fn append_batch_with_handles(
        &self,
        operations: Vec<WalOperation>,
    ) -> Result<(Vec<LSN>, Vec<CompletionHandle>)> {
        self.check_not_shutting_down()?;
        let _guard = ActiveBatchGuard::new(&self.active_batches);

        // Handle empty batch early
        if operations.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        // Before LSN allocation: a refused batch leaves no LSN hole.
        self.check_batch_fits(operations.len(), WalDrainer::CallingThread)?;

        let count = operations.len() as u64;

        // Defensive check: ensure count > 0 to prevent panic in allocate_batch
        debug_assert!(count > 0, "count should be > 0 after empty check");

        // Size check before LSN allocation: an oversized entry takes no LSN,
        // so it leaves no hole (Issue #3897).
        let capacities = operations
            .iter()
            .map(checked_entry_capacity)
            .collect::<Result<Vec<_>>>()?;

        // Allocate all LSNs in a single atomic operation
        let first_lsn = self.allocate_lsns(count);
        // Issue #3897: on any failure from here, the LSNs not placed become a
        // recorded hole, so the replication feed can step over them.
        let mut reservation = LsnReservation::new(&self.lsn_holes, first_lsn, count);

        // Phase 1 (fallible): serialize EVERY entry up front, exactly as in
        // `append_batch`. A SERIALIZATION failure (e.g. an oversized entry)
        // returns the error WITHOUT appending anything, so it leaves ZERO WAL
        // residue -- nothing is written, flushed, or replayed (Issue #3414).
        // The reserved-but-unwritten LSN range becomes a settled hole (see
        // `append_batch`).
        let mut serialized: Vec<(LSN, Vec<u8>)> = Vec::with_capacity(count as usize);
        for (idx, (operation, capacity)) in operations.iter().zip(capacities).enumerate() {
            let lsn = LSN(first_lsn.0 + idx as u64);
            let data = self.serialize_entry(lsn, operation, capacity)?;
            serialized.push((lsn, data));
        }

        // Phase 2 (append): every entry serialized successfully, so append
        // them all. A failure here is either a stripe closed mid-batch during
        // teardown or the #3798 bound elapsing on a ring nobody drained, and
        // could leave a partial prefix; that residue is out of scope here and
        // is covered by the WAL transaction-framing work (Issue #3413).
        //
        // ONE deadline threaded through every entry (see `append_batch`). It
        // matters most here: this is the handle-returning path, whose only
        // drainer is the caller itself once this method returns, so a batch
        // bigger than the ring can never fit and must be refused promptly
        // rather than parked per entry. `note_progress` cannot rescue that
        // case -- the entries that fit make progress, and the one that cannot
        // then stalls for the full bound against a buffer nothing will drain.
        let mut deadline = self.append_deadline();
        let total_entries = serialized.len();
        let mut lsns = Vec::with_capacity(serialized.len());
        let mut handles = Vec::with_capacity(serialized.len());
        for (lsn, data) in serialized {
            lsns.push(lsn);
            let stripe = self.get_stripe();

            match stripe.append_sync_blocking_until(lsn, data, &mut deadline) {
                Ok(handle) => {
                    reservation.placed();
                    self.total_appends.fetch_add(1, Ordering::Relaxed);
                    handles.push(handle);
                    deadline.note_progress();
                }
                Err(blocked) => {
                    return Err(self.map_append_blocked(
                        blocked,
                        stripe,
                        WalDrainer::CallingThread,
                        total_entries,
                        handles.len(),
                    ));
                }
            }
        }

        Ok((lsns, handles))
    }

    /// Serialize a WAL entry to bytes.
    ///
    /// # Performance Optimization
    ///
    /// Pre-allocates buffer capacity based on operation type to avoid reallocations
    /// during serialization.
    ///
    /// This implementation avoids `WalOperation::clone()` and eliminates the
    /// need for a temporary buffer copy, reducing both CPU and memory overhead.
    fn serialize_entry(
        &self,
        lsn: LSN,
        operation: &WalOperation,
        estimated_capacity: usize,
    ) -> Result<Vec<u8>> {
        let mut buffer = Vec::with_capacity(estimated_capacity);

        // Generate timestamp
        let timestamp = crate::core::temporal::time::now();

        // Serialize directly into the buffer without creating an intermediate WalEntry
        super::serialization::serialize_operation_into(lsn, timestamp, operation, &mut buffer)?;

        Ok(buffer)
    }

    /// Drain all pending entries from all stripes.
    ///
    /// This is called by the flush coordinator. Entries are returned
    /// sorted by LSN to ensure correct write order.
    pub fn drain_all(&self) -> Vec<PendingEntry> {
        let total_pending: usize = self.stripes.iter().map(|s| s.pending_count()).sum();
        let mut all_entries = Vec::with_capacity(total_pending);

        for stripe in &self.stripes {
            all_entries.extend(stripe.drain());
        }

        // Sort by LSN to restore global order
        all_entries.sort_by_key(|e| e.lsn);

        all_entries
    }

    /// Drain entries from a specific stripe.
    pub fn drain_stripe(&self, stripe_id: usize) -> Vec<PendingEntry> {
        self.stripes
            .get(stripe_id)
            .map(|s| s.drain())
            .unwrap_or_default()
    }

    /// Get metrics for all stripes.
    pub fn stripe_metrics(&self) -> Vec<StripeMetrics> {
        self.stripes.iter().map(|s| s.metrics()).collect()
    }

    /// Close the WAL, preventing new appends.
    pub fn close(&self) {
        for stripe in &self.stripes {
            stripe.close();
        }
    }

    /// Gracefully shutdown the WAL.
    ///
    /// This signals that shutdown is requested (preventing new batches), then
    /// lets in-flight batches that are still making progress finish before
    /// closing the ring buffers, so a batch being drained by a healthy flusher
    /// is never cut mid-way into a partial prefix.
    ///
    /// The drain wait is progress-aware: it ends once no appender has placed
    /// an entry for a short grace window (`max_append_block_ms`, capped at 1
    /// second; 1 second when unbounded). A writer wedged on a buffer nobody
    /// drains therefore cannot stall shutdown: once the window elapses the
    /// buffers are closed and it exits via the `Closed` path (Issue #3801).
    /// The post-close wait has a bounded deadline (`max_append_block_ms`,
    /// minimum 1 second).
    pub fn shutdown_graceful(&self) -> ShutdownOutcome {
        use std::time::{Duration, Instant};

        // 1. Signal shutdown (prevents new batches).
        self.shutdown_requested.store(true, Ordering::SeqCst);

        // 2. Let in-flight batches drain while they make progress. Closing
        //    first would refuse the rest of a batch the flusher is actively
        //    draining, leaving a partial prefix behind; closing only after an
        //    unbounded wait deadlocks on a wedged appender when
        //    `max_append_block_ms == 0` (the spinner waits for the appender,
        //    the appender waits for space or close, and close never comes).
        //    A no-progress window gets both right.
        let block_ms = self.config.max_append_block_ms;
        let grace = Duration::from_millis(if block_ms == 0 {
            1_000
        } else {
            block_ms.min(1_000)
        });
        let mut last_appends = self.total_appends.load(Ordering::Relaxed);
        let mut last_progress = Instant::now();
        while self.active_batches.load(Ordering::SeqCst) > 0 {
            let appends = self.total_appends.load(Ordering::Relaxed);
            if appends != last_appends {
                last_appends = appends;
                last_progress = Instant::now();
            } else if last_progress.elapsed() >= grace {
                break;
            }
            std::thread::yield_now();
        }

        // 3. Close buffers: unblocks any appender still parked in a blocking
        //    append via the existing `Closed` path.
        self.close();

        // 4. Wait for remaining active batches with a bounded deadline.
        let bound_ms = block_ms.max(1_000);
        let deadline = Instant::now() + Duration::from_millis(bound_ms);
        loop {
            let active = self.active_batches.load(Ordering::SeqCst);
            if active == 0 {
                return ShutdownOutcome::Completed;
            }
            if Instant::now() >= deadline {
                return ShutdownOutcome::TimedOut {
                    active_batches: active,
                };
            }
            std::thread::yield_now();
        }
    }

    /// Check if the WAL is closed.
    pub fn is_closed(&self) -> bool {
        self.stripes.first().map(|s| s.is_closed()).unwrap_or(true)
    }

    /// Set the next LSN (for recovery).
    pub fn set_next_lsn(&self, lsn: LSN) {
        self.lsn_allocator.set_next(lsn);
    }

    /// Allocate `count` consecutive LSNs and return the first.
    ///
    /// Seals the hole ledger first (Issue #3897): restored holes at or above
    /// the seed become free LSNs again. After the first call this is one
    /// atomic load.
    #[inline]
    fn allocate_lsns(&self, count: u64) -> LSN {
        self.seal_lsn_holes();
        if count == 1 {
            self.lsn_allocator.allocate()
        } else {
            self.lsn_allocator.allocate_batch(count).0
        }
    }

    /// Seal the hole ledger at the current allocator seed (Issue #3897).
    ///
    /// Call after recovery seeds the allocator, so the feed can use holes
    /// from before a restart before the first new write. Each allocation
    /// also calls it. Only the first call has an effect.
    pub(crate) fn seal_lsn_holes(&self) {
        self.lsn_holes.seal(|| self.lsn_allocator.current().0);
    }

    /// Whether recorded holes cover each LSN in `[start, end)` (Issue #3897).
    ///
    /// A hole is an LSN that a failed append reserved and did not place. No
    /// write fills it. The replication feed skips only such gaps.
    pub(crate) fn lsn_gap_is_settled(&self, start: LSN, end: LSN) -> bool {
        self.lsn_holes.is_settled(start.0, end.0)
    }

    /// Remove all recorded holes, also from disk (Issue #3897). See
    /// [`LsnHoleLedger::clear`].
    pub(crate) fn clear_lsn_holes(&self) {
        self.lsn_holes.clear();
    }

    /// Remove recorded holes that end at or below `lsn` (Issue #3897).
    pub(crate) fn forget_lsn_holes_below(&self, lsn: LSN) {
        self.lsn_holes.forget_below(lsn.0);
    }

    /// Get the WAL directory.
    pub fn wal_dir(&self) -> &Path {
        &self.config.wal_dir
    }

    /// Get the configuration.
    pub fn config(&self) -> &ConcurrentWalConfig {
        &self.config
    }
}

/// Aggregate metrics for the concurrent WAL.
#[derive(Debug, Clone)]
pub struct ConcurrentWalMetrics {
    /// Total entries appended across all stripes.
    pub total_appends: u64,
    /// Current LSN.
    pub current_lsn: LSN,
    /// Per-stripe metrics.
    pub stripes: Vec<StripeMetrics>,
    /// Total pending entries across all stripes.
    pub total_pending: usize,
}

impl ConcurrentWal {
    /// Get aggregate metrics.
    pub fn metrics(&self) -> ConcurrentWalMetrics {
        let stripes = self.stripe_metrics();
        let total_pending: usize = stripes.iter().map(|s| s.pending_count).sum();

        ConcurrentWalMetrics {
            total_appends: self.total_appends(),
            current_lsn: self.current_lsn(),
            stripes,
            total_pending,
        }
    }
}

/// The serialized size estimate of `operation`, or `CapacityExceeded` when
/// it is over [`super::entry::MAX_WAL_ENTRY_SIZE`]. Security check: it limits
/// entry size to prevent DoS.
fn checked_entry_capacity(operation: &WalOperation) -> Result<usize> {
    let estimated = super::estimate_entry_capacity(operation);
    if estimated > super::entry::MAX_WAL_ENTRY_SIZE {
        return Err(Error::Storage(StorageError::CapacityExceeded {
            resource: "WAL entry size".to_string(),
            current: estimated,
            limit: super::entry::MAX_WAL_ENTRY_SIZE,
        }));
    }
    Ok(estimated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GLOBAL_INTERNER;
    use crate::core::id::NodeId;
    use crate::core::property::PropertyMap;
    use crate::core::temporal::time;
    use std::sync::Arc;
    use std::thread;
    use tempfile::tempdir;

    pub(super) fn test_operation() -> WalOperation {
        WalOperation::CreateNode {
            node_id: NodeId::new(1).unwrap(),
            label: GLOBAL_INTERNER.intern("Test").unwrap(),
            properties: PropertyMap::new(),
            valid_from: time::now(),
            provenance: None,
        }
    }

    // ============================================================
    // TDD Tests - Written FIRST to define expected behavior
    // ============================================================

    #[test]
    fn test_concurrent_wal_creation() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        assert_eq!(wal.num_stripes(), DEFAULT_NUM_STRIPES);
        assert_eq!(wal.current_lsn(), LSN(1));
        assert_eq!(wal.total_appends(), 0);
    }

    #[test]
    fn test_concurrent_wal_custom_stripes() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(8);
        let wal = ConcurrentWal::new(config).unwrap();

        assert_eq!(wal.num_stripes(), 8);
    }

    #[test]
    fn test_concurrent_wal_stripe_rounding() {
        let dir = tempdir().unwrap();
        // 10 should round up to 16
        let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(10);
        let wal = ConcurrentWal::new(config).unwrap();

        assert_eq!(wal.num_stripes(), 16);
    }

    #[test]
    fn test_append_async_allocates_lsn() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        let lsn1 = wal.append_async(test_operation()).unwrap();
        let lsn2 = wal.append_async(test_operation()).unwrap();
        let lsn3 = wal.append_async(test_operation()).unwrap();

        assert_eq!(lsn1, LSN(1));
        assert_eq!(lsn2, LSN(2));
        assert_eq!(lsn3, LSN(3));
        assert_eq!(wal.total_appends(), 3);
    }

    #[test]
    fn test_append_with_handle() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        let (lsn, handle) = wal.append_with_handle(test_operation()).unwrap();

        assert_eq!(lsn, LSN(1));
        assert!(!handle.is_complete());
    }

    #[test]
    fn test_drain_all_sorted_by_lsn() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(4);
        let wal = ConcurrentWal::new(config).unwrap();

        // Append from multiple threads to different stripes
        let wal = Arc::new(wal);
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let wal = Arc::clone(&wal);
                thread::spawn(move || {
                    for _ in 0..10 {
                        wal.append_async(test_operation()).unwrap();
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }

        // Drain should return entries sorted by LSN
        let entries = wal.drain_all();
        assert_eq!(entries.len(), 40);

        // Verify sorted order
        for i in 1..entries.len() {
            assert!(entries[i].lsn > entries[i - 1].lsn);
        }
    }

    #[test]
    fn test_stripe_affinity() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(16);
        let wal = ConcurrentWal::new(config).unwrap();

        // Same thread should always use same stripe
        let stripe1 = wal.get_stripe().id();
        let stripe2 = wal.get_stripe().id();
        let stripe3 = wal.get_stripe().id();

        assert_eq!(stripe1, stripe2);
        assert_eq!(stripe2, stripe3);
    }

    #[test]
    fn test_concurrent_appends() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(8);
        let wal = Arc::new(ConcurrentWal::new(config).unwrap());

        let num_threads = 8;
        let appends_per_thread = 100;

        let handles: Vec<_> = (0..num_threads)
            .map(|_| {
                let wal = Arc::clone(&wal);
                thread::spawn(move || {
                    for _ in 0..appends_per_thread {
                        wal.append_async(test_operation()).unwrap();
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(
            wal.total_appends(),
            (num_threads * appends_per_thread) as u64
        );
        assert_eq!(
            wal.current_lsn(),
            LSN((num_threads * appends_per_thread + 1) as u64)
        );
    }

    #[test]
    fn test_close_prevents_appends() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        wal.close();
        assert!(wal.is_closed());

        let result = wal.append_async(test_operation());
        assert!(result.is_err());
    }

    #[test]
    fn test_metrics() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(4);
        let wal = ConcurrentWal::new(config).unwrap();

        // Append some entries
        for _ in 0..10 {
            wal.append_async(test_operation()).unwrap();
        }

        let metrics = wal.metrics();
        assert_eq!(metrics.total_appends, 10);
        assert_eq!(metrics.current_lsn, LSN(11));
        assert_eq!(metrics.stripes.len(), 4);
        assert_eq!(metrics.total_pending, 10);
    }

    #[test]
    fn test_set_next_lsn() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        wal.set_next_lsn(LSN(1000));
        assert_eq!(wal.current_lsn(), LSN(1000));

        let lsn = wal.append_async(test_operation()).unwrap();
        assert_eq!(lsn, LSN(1000));
    }

    #[test]
    fn test_drain_stripe() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(4);
        let wal = ConcurrentWal::new(config).unwrap();

        // Append and check which stripe got it
        wal.append_async(test_operation()).unwrap();

        // One stripe should have an entry
        let total: usize = (0..4).map(|i| wal.drain_stripe(i).len()).sum();
        assert_eq!(total, 1);
    }

    #[test]
    fn test_completion_notification_via_drain() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        let (_lsn, handle) = wal.append_with_handle(test_operation()).unwrap();
        assert!(!handle.is_complete());

        // Drain and notify
        let entries = wal.drain_all();
        for entry in &entries {
            entry.notify_completion();
        }

        assert!(handle.is_complete());
    }

    // ============================================================
    // Batch Append Tests (Issue #219)
    // ============================================================

    #[test]
    fn test_append_batch_allocates_consecutive_lsns() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        let ops = vec![test_operation(), test_operation(), test_operation()];

        let lsns = wal.append_batch(ops).unwrap();

        assert_eq!(lsns.len(), 3);
        assert_eq!(lsns[0], LSN(1));
        assert_eq!(lsns[1], LSN(2));
        assert_eq!(lsns[2], LSN(3));
        assert_eq!(wal.total_appends(), 3);
    }

    #[test]
    fn test_append_batch_empty_operations() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        let ops: Vec<WalOperation> = vec![];
        let lsns = wal.append_batch(ops).unwrap();

        assert_eq!(lsns.len(), 0);
        assert_eq!(wal.total_appends(), 0);
    }

    #[test]
    fn test_append_batch_single_operation() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        let ops = vec![test_operation()];
        let lsns = wal.append_batch(ops).unwrap();

        assert_eq!(lsns.len(), 1);
        assert_eq!(lsns[0], LSN(1));
        assert_eq!(wal.total_appends(), 1);
    }

    #[test]
    fn test_append_batch_many_operations() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        // Create 100 operations to test batch efficiency
        let now = time::now();
        let ops: Vec<WalOperation> = (0..100)
            .map(|i| WalOperation::CreateNode {
                node_id: NodeId::new(i + 1).unwrap(),
                label: GLOBAL_INTERNER.intern(format!("Node{}", i)).unwrap(),
                properties: PropertyMap::new(),
                valid_from: now,
                provenance: None,
            })
            .collect();

        let lsns = wal.append_batch(ops).unwrap();

        assert_eq!(lsns.len(), 100);
        assert_eq!(lsns[0], LSN(1));
        assert_eq!(lsns[99], LSN(100));
        assert_eq!(wal.total_appends(), 100);
    }

    #[test]
    fn test_append_batch_with_drain() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        let ops = vec![test_operation(), test_operation()];
        let lsns = wal.append_batch(ops).unwrap();

        let entries = wal.drain_all();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].lsn, lsns[0]);
        assert_eq!(entries[1].lsn, lsns[1]);
    }

    #[test]
    fn test_append_batch_interleaved_with_single() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config).unwrap();

        // Single append
        let lsn1 = wal.append_async(test_operation()).unwrap();

        // Batch append
        let batch_lsns = wal
            .append_batch(vec![test_operation(), test_operation()])
            .unwrap();

        // Another single append
        let lsn4 = wal.append_async(test_operation()).unwrap();

        assert_eq!(lsn1, LSN(1));
        assert_eq!(batch_lsns[0], LSN(2));
        assert_eq!(batch_lsns[1], LSN(3));
        assert_eq!(lsn4, LSN(4));
        assert_eq!(wal.total_appends(), 4);
    }

    #[test]
    fn test_concurrent_wal_accessors() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path());
        let wal = ConcurrentWal::new(config.clone()).unwrap();

        assert_eq!(wal.wal_dir(), dir.path());
        assert_eq!(wal.config().num_stripes, config.num_stripes);
        assert!(wal.stripe(0).is_some());
        assert!(wal.stripe(1000).is_none());
    }

    // ── Issue #3798 review round: the bound must cover EVERY blocking append,
    //    and must bound the CALL rather than each entry inside it ───────────
    //
    // Every probe here runs on a detached worker behind a `recv_timeout`
    // watchdog: the property under test is "does this call ever return?", so a
    // test that joined the worker would hang the suite instead of failing it.

    /// Upper bound on any cross-thread probe in this section.
    const APPEND_WATCHDOG: std::time::Duration = std::time::Duration::from_secs(5);

    /// A one-stripe WAL whose ring buffer holds `capacity` entries and whose
    /// blocking appends give up after `bound_ms`.
    pub(super) fn wedged_wal(
        dir: &std::path::Path,
        capacity: usize,
        bound_ms: u64,
    ) -> Arc<ConcurrentWal> {
        let config = ConcurrentWalConfig::new(dir)
            .with_num_stripes(1)
            .with_stripe_capacity(capacity)
            .with_max_append_block_ms(bound_ms);
        Arc::new(ConcurrentWal::new(config).expect("WAL construction must succeed"))
    }

    /// `append_with_handle` -- the Synchronous-mode append path -- must honor
    /// the same bound `append_async` got: a full ring buffer that nobody is
    /// draining hands back a diagnosable error instead of parking the writer
    /// forever.
    #[test]
    fn test_append_with_handle_is_bounded_on_a_full_buffer() {
        use std::sync::mpsc;

        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 200);

        let (tx, rx) = mpsc::channel();
        let worker = Arc::clone(&wal);
        // Detached on purpose: while the sync path is unbounded this worker
        // never returns, so the watchdog below is what decides pass/fail.
        thread::spawn(move || {
            // Two slots, four attempts, and nothing ever drains: the third
            // append has nowhere to go.
            for _ in 0..4 {
                if let Err(e) = worker.append_with_handle(test_operation()) {
                    let _ = tx.send(Some(e.to_string()));
                    return;
                }
            }
            let _ = tx.send(None);
        });

        let outcome = rx.recv_timeout(APPEND_WATCHDOG).expect(
            "append_with_handle never returned: the Synchronous append path still blocks \
             forever on a full, undrained ring buffer (Issue #3798 review round)",
        );
        let message = outcome.expect(
            "every append succeeded against a 2-slot buffer that was never drained -- the \
             bound was not applied at all",
        );
        assert!(
            message.contains("ring buffer full"),
            "the error must name what filled up, got: {message}"
        );
        assert!(
            message.contains("no consumer"),
            "the Synchronous-path error must name the missing consumer (there is no \
             background flusher in this mode), got: {message}"
        );
    }

    /// Issue #3800: every bounded append path returns the typed timeout, with
    /// the stripe, the wait, the batch size, the placed prefix, and the
    /// drainer.
    #[test]
    fn bounded_append_paths_report_typed_backpressure_timeout() {
        use crate::core::error::{WalBackpressureTimeout, WalDrainer};

        const BOUND_MS: u64 = 50;

        fn timeout_of(e: Error) -> WalBackpressureTimeout {
            match e {
                Error::Storage(StorageError::WalBackpressureTimeout(t)) => t,
                other => panic!("expected WalBackpressureTimeout, got: {other:?}"),
            }
        }
        fn check(t: &WalBackpressureTimeout, drainer: WalDrainer, len: usize, placed: usize) {
            assert_eq!(t.drainer, drainer, "{t:?}");
            assert_eq!(t.batch_len, len, "{t:?}");
            assert_eq!(t.entries_placed, placed, "{t:?}");
            assert_eq!(t.ring_capacity, 2, "{t:?}");
            assert_eq!(t.stripe, 0, "{t:?}");
            assert_eq!(t.bound_ms, BOUND_MS, "{t:?}");
            assert!(t.waited_ms >= BOUND_MS, "{t:?}");
            assert!(t.flusher_healthy && t.is_transient(), "{t:?}");
        }
        let ops = |n: usize| -> Vec<WalOperation> { (0..n).map(|_| test_operation()).collect() };

        // Single-entry paths against a full ring: nothing placed.
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, BOUND_MS);
        wal.append_batch(ops(2)).unwrap();
        let t = timeout_of(wal.append_async(test_operation()).unwrap_err());
        check(&t, WalDrainer::BackgroundFlusher, 1, 0);
        let t = timeout_of(wal.append_with_handle(test_operation()).unwrap_err());
        check(&t, WalDrainer::CallingThread, 1, 0);

        // Batch paths: one slot is taken, so a 2-entry batch places 1.
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, BOUND_MS);
        wal.append_async(test_operation()).unwrap();
        let t = timeout_of(wal.append_batch(ops(2)).unwrap_err());
        check(&t, WalDrainer::BackgroundFlusher, 2, 1);

        for drainer in [WalDrainer::BlockedFlusher, WalDrainer::CallingThread] {
            let dir = tempdir().unwrap();
            let wal = wedged_wal(dir.path(), 2, BOUND_MS);
            wal.append_async(test_operation()).unwrap();
            let result = match drainer {
                WalDrainer::CallingThread => wal.append_batch_with_handles(ops(2)).map(|_| ()),
                _ => wal.append_batch_drained_by(ops(2), drainer).map(|_| ()),
            };
            check(&timeout_of(result.unwrap_err()), drainer, 2, 1);
        }

        // A free background flusher can drain during the append, so a batch
        // larger than the ring waits for it.
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, BOUND_MS);
        let t = timeout_of(wal.append_batch(ops(3)).unwrap_err());
        check(&t, WalDrainer::BackgroundFlusher, 3, 2);
    }

    /// Issue #3898: `wait_for_room` refuses a batch larger than the ring,
    /// stops on a closed ring, wakes the drainer before each nap, and returns
    /// once a drain frees room.
    #[test]
    fn wait_for_room_contract() {
        use std::sync::atomic::AtomicUsize;
        let ops = |n: usize| -> Vec<WalOperation> { (0..n).map(|_| test_operation()).collect() };
        let no_wake = || {};

        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 5_000);
        let mut deadline = wal.append_deadline();
        assert!(matches!(
            wal.wait_for_room(3, &mut deadline, &no_wake),
            Err(Error::Storage(StorageError::CapacityExceeded {
                current: 3,
                limit: 2,
                ..
            }))
        ));

        // Full ring: a drainer frees it after some wake-ups.
        wal.append_batch(ops(2)).unwrap();
        let wakes = AtomicUsize::new(0);
        let wake = || {
            if wakes.fetch_add(1, Ordering::Relaxed) == 3 {
                drop(wal.drain_all());
            }
        };
        let mut deadline = wal.append_deadline();
        wal.wait_for_room(2, &mut deadline, &wake)
            .expect("the drain frees room");
        assert!(wakes.load(Ordering::Relaxed) >= 4);

        // Progress restarts the bound: each round frees one more slot, and
        // the whole wait (4 rounds of 60 ms) outlives the 200 ms bound. The
        // 140 ms gap margin absorbs sleep overshoot on slow CI hosts (macOS).
        let dir = tempdir().unwrap();
        let slow = wedged_wal(dir.path(), 4, 200);
        slow.append_batch(ops(4)).unwrap();
        let started = std::time::Instant::now();
        let last = std::cell::Cell::new(started);
        let round = std::cell::Cell::new(0usize);
        let wake = || {
            if last.get().elapsed() >= std::time::Duration::from_millis(60) {
                last.set(std::time::Instant::now());
                round.set(round.get() + 1);
                drop(slow.drain_all());
                // Free slots after this round: 1, 2, 3, then 4.
                if round.get() < 4 {
                    slow.append_batch(ops(4 - round.get())).unwrap();
                }
            }
        };
        let mut deadline = slow.append_deadline();
        slow.wait_for_room(4, &mut deadline, &wake)
            .expect("each round is progress, so the bound restarts");
        assert!(started.elapsed() > std::time::Duration::from_millis(200));

        // Closed ring: stop at once.
        wal.append_batch(ops(2)).unwrap();
        wal.stripe(0).unwrap().close();
        let mut deadline = wal.append_deadline();
        let err = wal.wait_for_room(1, &mut deadline, &no_wake).unwrap_err();
        assert!(err.to_string().contains("WAL buffer closed"), "{err}");
    }

    /// Issue #3800: a batch larger than the ring, with a drainer that cannot
    /// drain during the append, fails at once. It waits for nothing, places
    /// nothing, and takes no LSN.
    #[test]
    fn unfittable_batch_fails_fast_without_residue() {
        use crate::core::error::WalDrainer;
        use std::time::{Duration, Instant};

        // A 60 s bound: a wait for it would hit the watchdog.
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 60_000);
        let ops = || -> Vec<WalOperation> { (0..3).map(|_| test_operation()).collect() };

        let started = Instant::now();
        let results = [
            wal.append_batch_drained_by(ops(), WalDrainer::BlockedFlusher)
                .map(|_| ()),
            wal.append_batch_drained_by(ops(), WalDrainer::CallingThread)
                .map(|_| ()),
            wal.append_batch_with_handles(ops()).map(|_| ()),
        ];
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "no wait for the bound"
        );
        for result in results {
            match result {
                Err(Error::Storage(StorageError::CapacityExceeded {
                    resource,
                    current,
                    limit,
                })) => {
                    assert_eq!((current, limit), (3, 2));
                    assert!(resource.contains("can never fit"), "{resource}");
                }
                other => panic!("expected CapacityExceeded, got: {other:?}"),
            }
        }
        assert_eq!(
            wal.current_lsn(),
            LSN::initial(),
            "a refused batch takes no LSN"
        );
        assert_eq!(wal.drain_all().len(), 0, "a refused batch places nothing");
    }

    /// A closed buffer is not backpressure: it keeps the historical
    /// `WalError` text (Issue #3800 leaves it unchanged).
    #[test]
    fn closed_buffer_stays_wal_error() {
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 50);
        for _ in 0..2 {
            wal.append_async(test_operation()).unwrap();
        }
        wal.stripe(0).unwrap().close();
        match wal.append_async(test_operation()).unwrap_err() {
            Error::Storage(StorageError::WalError { reason }) => {
                assert_eq!(reason, "WAL buffer closed");
            }
            other => panic!("expected WalError, got: {other:?}"),
        }
    }

    /// A batch larger than the whole ring can hold must fail diagnosably
    /// instead of self-deadlocking: in Synchronous mode the calling thread is
    /// the only drainer, and it does not drain until after the batch returns.
    #[test]
    fn test_append_batch_with_handles_refuses_an_unfittable_batch() {
        use std::sync::mpsc;

        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 200);

        let (tx, rx) = mpsc::channel();
        let worker = Arc::clone(&wal);
        thread::spawn(move || {
            let ops: Vec<WalOperation> = (0..6).map(|_| test_operation()).collect();
            let _ = tx.send(
                worker
                    .append_batch_with_handles(ops)
                    .err()
                    .map(|e| e.to_string()),
            );
        });

        let outcome = rx.recv_timeout(APPEND_WATCHDOG).expect(
            "append_batch_with_handles never returned for a batch larger than the ring: it \
             self-deadlocks (Issue #3798 review round)",
        );
        let message =
            outcome.expect("a 6-op batch cannot fit in a 2-slot ring buffer, yet it succeeded");
        assert!(
            message.contains("can never fit") && message.contains("stripe_capacity"),
            "the error must say the batch can never fit and how to fix it, got: {message}"
        );
    }

    /// The bound detects a STALL, and one stall is armed once no matter how
    /// many entries the batch still has to place.
    ///
    /// This is the structural half of what the old wall-clock assertion tried
    /// to say. Nothing drains here, so the batch makes no progress at all: the
    /// deadline must arm on the first blocked entry and never again, and the
    /// call must return after ONE bound rather than after one per entry. The
    /// upper bound is watchdog-scale on purpose -- a tight wall-clock ceiling
    /// is a starvation flake on a loaded runner, and the arm count is the
    /// property, not the clock (Issue #3798 review round 2).
    #[test]
    fn test_append_batch_arms_one_stall_window_for_the_whole_call() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        const BOUND_MS: u64 = 200;

        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, BOUND_MS);

        // Fill the ring first, so entry 0 of the batch already has to wait,
        // and leave it full: no progress is possible for the whole call.
        for _ in 0..2 {
            wal.append_async(test_operation())
                .expect("filling a fresh 2-slot ring must succeed");
        }

        let (tx, rx) = mpsc::channel();
        let worker = Arc::clone(&wal);
        thread::spawn(move || {
            let ops: Vec<WalOperation> = (0..5).map(|_| test_operation()).collect();
            let started = Instant::now();
            let result = worker.append_batch(ops);
            let _ = tx.send((started.elapsed(), result.is_err()));
        });

        let (elapsed, failed) = rx
            .recv_timeout(APPEND_WATCHDOG)
            .expect("append_batch never returned against a ring nobody drains");

        assert!(
            failed,
            "nothing drained the ring, so the batch must report the stall rather than succeed"
        );
        assert_eq!(
            wal.last_batch_deadline_arms(),
            1,
            "a batch that never made progress must arm exactly ONE stall window, not one \
             per entry (Issue #3798 review round 2)"
        );
        assert!(
            elapsed >= Duration::from_millis(BOUND_MS),
            "append_batch gave up after {elapsed:?}, short of its own {BOUND_MS}ms bound"
        );
        assert!(
            elapsed < APPEND_WATCHDOG,
            "append_batch took {elapsed:?}: far past any plausible single stall window"
        );
    }

    /// A batch that keeps making progress must COMPLETE, however long it takes.
    ///
    /// The bound is a stall detector, not a throughput SLA. Arming it once for
    /// the whole call made a large bulk-import batch fail mid-flight against a
    /// perfectly healthy, actively draining flusher -- and blame it for being
    /// dead. Legacy backpressure completed here; so must this.
    #[test]
    fn test_append_batch_completes_while_the_drainer_keeps_making_room() {
        let run = slow_drain_batch(SLOW_DRAIN_ENTRIES);

        assert!(
            run.error.is_none(),
            "a {}-entry batch that was drained the whole way through failed anyway: {:?}. \
             The bound is measuring total call time instead of time WITHOUT progress, so a \
             slow bulk import is falsely reported as a dead flusher.",
            SLOW_DRAIN_ENTRIES,
            run.error
        );
        // Without this the harness could drift until the whole call fits
        // inside one window, and the test would pass against a plain
        // total-time bound -- covering nothing.
        assert!(
            run.elapsed > std::time::Duration::from_millis(SLOW_DRAIN_BOUND_MS),
            "the call finished in {:?}, inside its own {SLOW_DRAIN_BOUND_MS}ms bound: the \
             harness no longer exercises a call that outlives the bound",
            run.elapsed
        );
    }

    /// A batch the bound lets run must not run SILENTLY.
    ///
    /// Keeping the progress-based bound means one call can hold the commit
    /// path for many multiples of it against a degraded-but-alive drainer,
    /// serializing every other writer while `is_healthy()` answers `true`.
    /// That is the accepted tradeoff, so the duty is narration: the call must
    /// emit a diagnostic for each stall window it outlives (Issue #3798 review
    /// round 3). Asserted through a counter rather than by capturing stderr,
    /// which is neither portable nor thread-safe here.
    #[test]
    fn test_a_slow_but_progressing_batch_narrates_each_stall_window() {
        let run = slow_drain_batch(SLOW_DRAIN_ENTRIES);

        assert!(
            run.error.is_none(),
            "harness precondition: the batch must complete, got {:?}",
            run.error
        );
        assert!(
            run.elapsed > std::time::Duration::from_millis(SLOW_DRAIN_BOUND_MS),
            "harness precondition: the call must outlive one {SLOW_DRAIN_BOUND_MS}ms window, \
             took {:?}",
            run.elapsed
        );
        assert!(
            run.diagnostics >= 1,
            "a batch that held the commit path for {:?} -- past its own \
             {SLOW_DRAIN_BOUND_MS}ms stall window -- emitted no diagnostic at all. A slow \
             drainer would be indistinguishable from a hang.",
            run.elapsed
        );
    }

    /// Stall bound for the slow-drainer harness.
    ///
    /// 60x the drain interval: the flake this replaces used a 150ms bound
    /// against the same 25ms drainer, so a single deschedule longer than six
    /// drain rounds on a loaded runner failed the run. At 1500ms the drainer
    /// has to lose sixty consecutive rounds before any window is at risk,
    /// while `SLOW_DRAIN_ENTRIES` still keeps the whole call well past one
    /// window (Issue #3798 review round 3).
    const SLOW_DRAIN_BOUND_MS: u64 = 1500;
    /// How often the harness drainer frees the ring.
    const SLOW_DRAIN_EVERY: std::time::Duration = std::time::Duration::from_millis(25);
    /// 200 entries through a 2-slot ring is ~100 drain rounds at ~25ms each
    /// (~2.5s), so the CALL comfortably outlives the 1500ms bound while no
    /// single STALL exceeds ~25ms.
    const SLOW_DRAIN_ENTRIES: usize = 200;

    /// What one slow-but-drained `append_batch` call did.
    struct SlowDrainRun {
        error: Option<String>,
        elapsed: std::time::Duration,
        diagnostics: u64,
    }

    /// Run `entries` through a 2-slot ring that a background thread drains
    /// every [`SLOW_DRAIN_EVERY`], i.e. a drainer that is alive and making
    /// room but far slower than the writer.
    ///
    /// The append runs on a detached worker behind a `recv_timeout`: the
    /// property under test is "does this call ever return?", so joining it
    /// would hang the suite instead of failing it. The watchdog is sized off
    /// the expected duration with a wide multiplier rather than off
    /// `APPEND_WATCHDOG`, which is far too tight for a deliberately slow run.
    fn slow_drain_batch(entries: usize) -> SlowDrainRun {
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;
        use std::time::Instant;

        let expected = SLOW_DRAIN_EVERY * ((entries / 2) as u32);
        let watchdog = expected * 20;

        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, SLOW_DRAIN_BOUND_MS);

        let stop = Arc::new(AtomicBool::new(false));
        let drainer = Arc::clone(&wal);
        let drainer_stop = Arc::clone(&stop);
        let drain_thread = thread::spawn(move || {
            while !drainer_stop.load(Ordering::Relaxed) {
                thread::sleep(SLOW_DRAIN_EVERY);
                drop(drainer.drain_all());
            }
        });

        let (tx, rx) = mpsc::channel();
        let worker = Arc::clone(&wal);
        thread::spawn(move || {
            let ops: Vec<WalOperation> = (0..entries).map(|_| test_operation()).collect();
            let started = Instant::now();
            let error = worker.append_batch(ops).err().map(|e| e.to_string());
            let _ = tx.send((error, started.elapsed()));
        });

        let (error, elapsed) = rx
            .recv_timeout(watchdog)
            .expect("append_batch never returned against a slow but healthy drainer");
        stop.store(true, Ordering::Relaxed);
        let _ = drain_thread.join();

        SlowDrainRun {
            error,
            elapsed,
            diagnostics: wal.slow_batch_diagnostics(),
        }
    }
    /// In `Synchronous` mode there is NO background flusher, yet the real
    /// write-transaction path appends through `append_batch_async`.
    ///
    /// Hard-coding the flusher attribution there sends an operator to
    /// `is_healthy()`, which that mode reports as `true` by construction (no
    /// flush thread means no heartbeat that could ever go stale) -- a dead end
    /// dressed up as a lead.
    #[test]
    fn test_synchronous_mode_async_append_blames_the_caller_not_a_flusher() {
        use crate::storage::wal::concurrent_system::{
            ConcurrentWalSystem, ConcurrentWalSystemConfig,
        };
        use crate::storage::wal::durability::DurabilityMode;
        use std::sync::mpsc;

        let dir = tempdir().unwrap();
        let mut config = ConcurrentWalSystemConfig::new(dir.path())
            .with_durability_mode(DurabilityMode::Synchronous)
            .with_num_stripes(1)
            .with_max_append_block_ms(200);
        config.stripe_capacity = 2;

        let system = Arc::new(ConcurrentWalSystem::new(config).expect("system construction"));

        let (tx, rx) = mpsc::channel();
        let worker = Arc::clone(&system);
        // Detached behind a watchdog: the property is "does this ever answer?".
        thread::spawn(move || {
            // The first batch fills the 2-slot ring. Synchronous mode drains
            // only in `commit()`, so the second batch finds the ring full.
            let ops = || -> Vec<WalOperation> { (0..2).map(|_| test_operation()).collect() };
            let first = worker.append_batch_async(ops());
            let second = worker.append_batch_async(ops());
            let _ = tx.send(match (first, second) {
                (Ok(_), Err(e)) => e.to_string(),
                _ => String::new(),
            });
        });

        let message = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("append_batch_async never returned on a full, undrained ring");
        assert!(
            !message.is_empty(),
            "the second batch found a full ring that nothing drains, yet it succeeded"
        );
        assert!(
            message.contains("no consumer is draining the buffer"),
            "Synchronous mode has no flusher, so the async append must name the calling \
             thread as the drainer, got: {message}"
        );
        assert!(
            !message.contains("background flusher"),
            "the message blames a background flusher this durability mode never starts, \
             and points at is_healthy(), which is constitutionally true here: {message}"
        );
    }
}

#[cfg(test)]
mod sentry_tests {
    use super::tests::{test_operation, wedged_wal};
    use super::*;
    use crate::GLOBAL_INTERNER;
    use crate::core::id::NodeId;
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;
    use crate::storage::wal::entry::MAX_WAL_ENTRY_SIZE;
    use std::sync::Arc;
    use std::thread;
    use tempfile::tempdir;

    /// 🎯 Target: MAX_WAL_ENTRY_SIZE boundary check
    /// 💣 Risk: Off-by-one errors (e.g. `>` becoming `>=`) could reject valid max-size entries.
    /// 🧪 Strategy: Construct an entry exactly at the size limit.
    /// 🔬 Verification: Ensure append succeeds.
    #[test]
    fn test_append_entry_exactly_max_size_succeeds() {
        let dir = tempdir().unwrap();
        // Increase segment size to accommodate large entry
        let config = ConcurrentWalConfig::new(dir.path()).with_segment_size(MAX_WAL_ENTRY_SIZE * 2);
        let wal = ConcurrentWal::new(config).unwrap();

        // Calculate size needed for payload
        // CreateNode overhead:
        // Fixed: 24 bytes (LSN + Time + Checksum)
        // Variable: 1 (op) + 8 (node_id) + 8 (label [len:4]["Test":4], #3506)
        //           + 12 (time) = 29 bytes
        // PropertyMap overhead:
        // 4 (count) + 4 (key_len) + key_bytes + 1 (tag_string) + 4 (val_len) + val_bytes

        // Let's use a key "k" (1 byte)
        // Overhead = 24 + 29 + 4 + 4 + 1 + 1 + 4 + 1 (provenance presence byte) = 68 bytes
        // Total = 68 + val_bytes
        // Target = MAX_WAL_ENTRY_SIZE
        // val_bytes = MAX_WAL_ENTRY_SIZE - 68

        let overhead = 68;
        let target_val_len = MAX_WAL_ENTRY_SIZE - overhead;

        // Create a string of target length
        // We use repeat to create it efficiently
        let big_string = "x".repeat(target_val_len);

        let properties = PropertyMapBuilder::new().insert("k", big_string).build();

        let op = WalOperation::CreateNode {
            node_id: NodeId::new(1).unwrap(),
            label: GLOBAL_INTERNER.intern("Test").unwrap(),
            properties,
            valid_from: time::now(),
            provenance: None,
        };

        // Verify our math was correct
        let estimated = crate::storage::wal::estimate_entry_capacity(&op);
        assert_eq!(
            estimated, MAX_WAL_ENTRY_SIZE,
            "Entry size calculation incorrect"
        );

        // Attempt append - should succeed
        let result = wal.append_async(op);
        assert!(
            result.is_ok(),
            "Failed to append entry of exactly MAX_WAL_ENTRY_SIZE: {:?}",
            result.err()
        );
    }

    /// 🎯 Target: MAX_WAL_ENTRY_SIZE boundary check
    /// 💣 Risk: Missing check or loose check (e.g. removing check entirely) allows DoS.
    /// 🧪 Strategy: Construct an entry 1 byte over the limit.
    /// 🔬 Verification: Ensure append fails with CapacityExceeded.
    #[test]
    fn test_append_entry_exceeding_max_size_fails() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path()).with_segment_size(MAX_WAL_ENTRY_SIZE * 2);
        let wal = ConcurrentWal::new(config).unwrap();

        // Use same calculation as above but +1 byte
        let overhead = 68;
        let target_val_len = MAX_WAL_ENTRY_SIZE - overhead + 1;

        let big_string = "x".repeat(target_val_len);

        let properties = PropertyMapBuilder::new().insert("k", big_string).build();

        let op = WalOperation::CreateNode {
            node_id: NodeId::new(1).unwrap(),
            label: GLOBAL_INTERNER.intern("Test").unwrap(),
            properties,
            valid_from: time::now(),
            provenance: None,
        };

        // Verify size
        let estimated = crate::storage::wal::estimate_entry_capacity(&op);
        assert_eq!(
            estimated,
            MAX_WAL_ENTRY_SIZE + 1,
            "Entry size calculation incorrect"
        );

        // Attempt append - should fail
        let result = wal.append_async(op);
        assert!(result.is_err(), "Should have rejected oversized entry");

        match result {
            Err(Error::Storage(StorageError::CapacityExceeded { current, limit, .. })) => {
                assert_eq!(current, MAX_WAL_ENTRY_SIZE + 1);
                assert_eq!(limit, MAX_WAL_ENTRY_SIZE);
            }
            _ => panic!("Expected CapacityExceeded error, got {:?}", result),
        }
    }

    // ── Issue #3897: a failed append leaves a settled LSN hole ─────────────

    fn oversized_operation() -> WalOperation {
        let properties = PropertyMapBuilder::new()
            .insert("k", "x".repeat(MAX_WAL_ENTRY_SIZE))
            .build();
        WalOperation::CreateNode {
            node_id: NodeId::new(1).unwrap(),
            label: GLOBAL_INTERNER.intern("Test").unwrap(),
            properties,
            valid_from: time::now(),
            provenance: None,
        }
    }

    /// A timed-out batch: the placed prefix is not a hole, the tail is.
    #[test]
    fn timed_out_batch_tail_is_a_settled_hole() {
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 50);
        wal.append_async(test_operation()).unwrap(); // LSN 1
        let err = wal
            .append_batch(vec![test_operation(), test_operation(), test_operation()])
            .unwrap_err(); // LSNs 2..=4; 2 is placed
        assert!(
            matches!(err, Error::Storage(StorageError::WalBackpressureTimeout(_))),
            "{err:?}"
        );
        assert!(!wal.lsn_gap_is_settled(LSN(1), LSN(2)), "LSN 1 is placed");
        assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)), "LSN 2 is placed");
        assert!(wal.lsn_gap_is_settled(LSN(3), LSN(5)));
        assert!(!wal.lsn_gap_is_settled(LSN(3), LSN(6)), "LSN 5 is free");
    }

    /// The handle-returning batch path records its tail too.
    #[test]
    fn timed_out_handle_batch_tail_is_a_settled_hole() {
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 50);
        wal.append_async(test_operation()).unwrap(); // LSN 1
        assert!(
            wal.append_batch_with_handles(vec![test_operation(), test_operation()])
                .is_err()
        ); // LSN 2 placed, 3 not
        assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)));
        assert!(wal.lsn_gap_is_settled(LSN(3), LSN(4)));
    }

    /// Single-entry timeouts: `append_async` and `append_with_handle`.
    #[test]
    fn timed_out_single_appends_are_settled_holes() {
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 50);
        wal.append_batch(vec![test_operation(), test_operation()])
            .unwrap(); // LSNs 1, 2 fill the ring
        assert!(wal.append_async(test_operation()).is_err()); // LSN 3
        assert!(wal.append_with_handle(test_operation()).is_err()); // LSN 4
        assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)));
        assert!(wal.lsn_gap_is_settled(LSN(3), LSN(5)));
    }

    /// A failure after allocation with nothing placed makes the whole band a
    /// hole.
    #[test]
    fn timed_out_batch_with_nothing_placed_is_a_whole_hole() {
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 50);
        wal.append_batch(vec![test_operation(), test_operation()])
            .unwrap(); // LSNs 1, 2 fill the ring
        assert!(
            wal.append_batch(vec![test_operation(), test_operation()])
                .is_err()
        ); // LSNs 3, 4
        assert!(wal.lsn_gap_is_settled(LSN(3), LSN(5)));
        assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)));
    }

    /// An oversized entry fails its size check before allocation: it takes no
    /// LSN and leaves no hole, on each append path.
    #[test]
    fn oversized_entry_takes_no_lsn() {
        let dir = tempdir().unwrap();
        let config = ConcurrentWalConfig::new(dir.path()).with_segment_size(MAX_WAL_ENTRY_SIZE * 2);
        let wal = ConcurrentWal::new(config).unwrap();
        wal.append_async(test_operation()).unwrap(); // LSN 1
        assert!(
            wal.append_batch(vec![test_operation(), oversized_operation()])
                .is_err()
        );
        assert!(wal.append_async(oversized_operation()).is_err());
        assert!(wal.append_with_handle(oversized_operation()).is_err());
        assert!(wal.append_sync(oversized_operation()).is_err());
        assert!(
            wal.append_batch_with_handles(vec![oversized_operation()])
                .is_err()
        );
        assert_eq!(wal.current_lsn(), LSN(2), "no LSN was taken");
        assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)));
    }

    /// A refused batch (fail-fast, before allocation) leaves no hole, and a
    /// successful append leaves none.
    #[test]
    fn successful_and_refused_appends_leave_no_hole() {
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 50);
        wal.append_batch(vec![test_operation()]).unwrap(); // LSN 1
        assert!(
            wal.append_batch_with_handles(vec![test_operation(); 3])
                .is_err()
        ); // refused, no LSN
        assert!(!wal.lsn_gap_is_settled(LSN(1), LSN(2)));
        assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)));
        assert_eq!(wal.current_lsn(), LSN(2));
    }

    /// A seeded start LSN settles nothing: after a promotion or a truncation,
    /// the LSNs below it are history that this WAL does not hold.
    #[test]
    fn set_next_lsn_settles_no_lower_lsn() {
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 50);
        wal.set_next_lsn(LSN(100));
        wal.append_async(test_operation()).unwrap(); // LSN 100
        assert!(!wal.lsn_gap_is_settled(LSN(10), LSN(100)));
    }

    /// Holes persist in the WAL directory. A restart trusts those below the
    /// new seed.
    #[test]
    fn holes_survive_a_wal_restart() {
        let dir = tempdir().unwrap();
        {
            let wal = wedged_wal(dir.path(), 2, 50);
            wal.append_batch(vec![test_operation(), test_operation()])
                .unwrap(); // LSNs 1, 2
            assert!(wal.append_async(test_operation()).is_err()); // LSN 3
        }
        let wal = wedged_wal(dir.path(), 2, 50);
        wal.set_next_lsn(LSN(10));
        wal.seal_lsn_holes();
        assert!(wal.lsn_gap_is_settled(LSN(3), LSN(4)));
        assert!(!wal.lsn_gap_is_settled(LSN(4), LSN(10)));
    }

    /// 🎯 Target: Thread-local stripe affinity caching.
    /// 💣 Risk: Cached stripe indices from a large WAL (e.g. 32 stripes) can be out of bounds
    ///          when reused by a thread accessing a small WAL (e.g. 4 stripes).
    /// 🧪 Strategy: Spawn threads, force access to large WAL, then small WAL.
    /// 🔬 Verification: Ensure no panic.
    #[test]
    fn test_thread_local_switching_between_sizes() {
        use std::thread;

        // Run multiple threads to ensure we hit a case where hash % 32 > 3
        let handles: Vec<_> = (0..10)
            .map(|_| {
                thread::spawn(|| {
                    // 1. Large WAL (32 stripes)
                    let dir_large = tempdir().unwrap();
                    let config_large =
                        ConcurrentWalConfig::new(dir_large.path()).with_num_stripes(32);
                    let wal_large = ConcurrentWal::new(config_large).unwrap();

                    let op = WalOperation::CreateNode {
                        node_id: NodeId::new(1).unwrap(),
                        label: GLOBAL_INTERNER.intern("Test").unwrap(),
                        properties: PropertyMapBuilder::new().build(),
                        valid_from: time::now(),
                        provenance: None,
                    };

                    // This populates the thread-local cache with an index in [0, 31]
                    wal_large.append_async(op.clone()).unwrap();

                    // 2. Small WAL (4 stripes)
                    let dir_small = tempdir().unwrap();
                    let config_small =
                        ConcurrentWalConfig::new(dir_small.path()).with_num_stripes(4);
                    let wal_small = ConcurrentWal::new(config_small).unwrap();

                    // This should reuse the cached index. If index > 3, it will panic
                    // unless the implementation correctly re-checks or uses a hash.
                    wal_small.append_async(op).unwrap();
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }
    }

    /// Issue #3801: `shutdown_graceful` must not deadlock on a wedged appender.
    ///
    /// A writer parked in a blocking append (unbounded when
    /// `max_append_block_ms == 0`) used to deadlock shutdown: the spinner
    /// waited for the appender, the appender waited for buffer space or close,
    /// and close never came because it ran after the spin. Now buffers close
    /// first (the appender exits via the `Closed` path) and the wait has a
    /// deadline.
    ///
    /// Deterministic: the appender is wedged on a 2-slot buffer that is never
    /// drained; the only way shutdown completes is via the close-first path.
    #[test]
    fn test_shutdown_graceful_unblocks_wedged_appender() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let dir = tempdir().unwrap();
        // 2-slot buffer, unbounded append: the third append parks forever
        // unless the buffers are closed.
        let wal = wedged_wal(dir.path(), 2, 0);

        // Fill the buffer.
        wal.append_batch(vec![test_operation(), test_operation()])
            .expect("initial fill succeeds");

        // Wedge an appender: it blocks on the full buffer.
        let (tx, rx) = mpsc::channel();
        let worker = Arc::clone(&wal);
        thread::spawn(move || {
            let result = worker.append_batch(vec![test_operation()]);
            let _ = tx.send(result.is_err());
        });

        // Give the worker time to park in the append.
        thread::sleep(Duration::from_millis(100));

        // Shutdown must complete within the bound, not hang forever.
        let start = Instant::now();
        let outcome = wal.shutdown_graceful();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "shutdown_graceful deadlocked on a wedged appender (took {elapsed:?})"
        );
        assert_eq!(
            outcome,
            ShutdownOutcome::Completed,
            "the close should have unblocked the appender via the Closed path"
        );

        // The wedged appender must have exited with an error (via Closed).
        assert!(
            rx.recv_timeout(Duration::from_secs(1))
                .expect("appender thread alive"),
            "the wedged appender should have been unblocked by the close"
        );
    }

    /// Issue #3801 follow-up: closing the buffers must not cut a batch that a
    /// healthy drainer is still making room for.
    ///
    /// A 4-entry batch on a 2-slot buffer only completes as the drainer frees
    /// slots. Shutdown is requested while the batch is still mid-flight; the
    /// progress-aware drain must let it finish rather than close the buffers
    /// under it and leave a partial prefix behind.
    #[test]
    fn test_shutdown_graceful_lets_progressing_batch_finish() {
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 0);

        let running = Arc::new(AtomicBool::new(true));
        let drained = Arc::new(std::sync::Mutex::new(0usize));
        let drainer = {
            let wal = Arc::clone(&wal);
            let running = Arc::clone(&running);
            let drained = Arc::clone(&drained);
            thread::spawn(move || {
                while running.load(Ordering::SeqCst) {
                    *drained.lock().unwrap() += wal.drain_all().len();
                    // Slow drainer: the batch needs several rounds to finish.
                    thread::sleep(Duration::from_millis(100));
                }
                *drained.lock().unwrap() += wal.drain_all().len();
            })
        };

        let writer = {
            let wal = Arc::clone(&wal);
            thread::spawn(move || wal.append_batch((0..4).map(|_| test_operation()).collect()))
        };

        // Wait until the batch is in flight but cannot yet have finished.
        while wal.total_appends() == 0 {
            thread::yield_now();
        }
        let outcome = wal.shutdown_graceful();

        running.store(false, Ordering::SeqCst);
        drainer.join().unwrap();
        let result = writer.join().unwrap();

        assert_eq!(outcome, ShutdownOutcome::Completed);
        assert!(
            result.is_ok(),
            "a batch the drainer was making room for must not be cut by shutdown: {result:?}"
        );
        assert_eq!(*drained.lock().unwrap(), 4, "expected the full batch");
    }

    /// The progress-aware drain only waits while batches are in flight: an
    /// idle WAL must shut down immediately rather than sit out the
    /// no-progress grace window (1 s with an unbounded `max_append_block_ms`).
    #[test]
    fn test_shutdown_graceful_idle_returns_without_waiting_out_grace() {
        use std::time::{Duration, Instant};

        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 0);
        wal.append_batch(vec![test_operation()])
            .expect("append on an open WAL succeeds");

        let start = Instant::now();
        let outcome = wal.shutdown_graceful();
        let elapsed = start.elapsed();

        assert_eq!(outcome, ShutdownOutcome::Completed);
        assert!(
            elapsed < Duration::from_millis(500),
            "idle shutdown waited out the grace window (took {elapsed:?})"
        );
    }
}
