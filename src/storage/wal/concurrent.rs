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
//! **Frames larger than one stripe**: when nothing can drain the ring during an
//! append (Synchronous mode, and the group-commit commit path), a batch with
//! more entries than the ring has slots goes whole into a slot that holds one
//! such batch. The next drain takes it. See the `oversized` module.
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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::lsn_allocator::LsnAllocator;
use super::lsn_holes::{LsnHoleLedger, LsnReservation};
use super::oversized::{OversizedFrameSlot, PutRefused};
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
            segments_to_retain: crate::config::DEFAULT_SEGMENTS_TO_RETAIN,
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
    /// Holds a frame that is larger than one stripe ring (Issue #4106).
    oversized: OversizedFrameSlot,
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
    /// Wakes the background flusher. An append that drains through
    /// [`WalDrainer::BackgroundFlusher`] calls it before each nap on a full
    /// stripe, so the flusher drains now instead of at its next timer tick.
    ///
    /// Set by `ConcurrentWalSystem::new` in `Async` mode. `None` (a directly
    /// constructed `ConcurrentWal`, or any other mode) wakes nothing.
    drain_waker: Option<Arc<dyn Fn() + Send + Sync>>,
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

impl Drop for ActiveBatchGuard<'_> {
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
            oversized: OversizedFrameSlot::default(),
            num_stripes,
            stripe_mask,
            total_appends: AtomicU64::new(0),
            shutdown_requested: AtomicBool::new(false),
            active_batches: AtomicUsize::new(0),
            async_drainer: WalDrainer::BackgroundFlusher,
            drain_waker: None,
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

    /// Install the hook that wakes the background flusher (see
    /// `drain_waker`). It runs on a writer thread that may hold the
    /// `current_timestamp` commit lock, so it must not block and must not
    /// take any lock the flusher holds while it drains.
    pub(crate) fn set_drain_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.drain_waker = Some(waker);
    }

    /// Wake the background flusher if `drainer` is the one that frees slots
    /// during this append. A drainer that cannot drain now
    /// ([`WalDrainer::BlockedFlusher`], [`WalDrainer::CallingThread`]) is
    /// not woken: it would find nothing it may drain.
    fn wake_drainer(&self, drainer: WalDrainer) {
        if drainer.drains_during_append()
            && let Some(wake) = &self.drain_waker
        {
            wake();
        }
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
            "WAL append_batch is progressing but slow: {placed}/{total} entries placed after {elapsed_ms}ms, \
             which is past {due} stall window(s) of {bound_ms}ms. The drainer is alive (each window \
             saw progress, so the batch is NOT being failed), but it is freeing slots \
             barely fast enough, and this call holds the commit path for its whole \
             duration. Consider is_healthy(), the flush thread's stats, and disk \
             throughput."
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

    /// How many times a blocking append found its stripe full and napped,
    /// summed over every stripe. A work counter for backpressure.
    pub fn backpressure_naps(&self) -> u64 {
        self.stripes.iter().map(WalStripe::blocked_naps).sum()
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

    /// Returns `true` if a batch of `batch_len` entries is too large for the
    /// ring, so it goes into the oversized-frame slot (Issue #4106).
    ///
    /// Only for a drainer that cannot drain during the append. With a free
    /// background flusher, the ring drains while the batch goes in.
    fn is_oversized(&self, batch_len: usize, drainer: WalDrainer) -> bool {
        !drainer.drains_during_append() && batch_len > self.get_stripe().capacity()
    }

    /// The number of entries of a `batch_len` frame that can go in now, for a
    /// frame that nothing drains while it is placed.
    ///
    /// A frame larger than the ring uses the oversized-frame slot, which is
    /// free or not.
    fn free_slots_for(&self, batch_len: usize) -> usize {
        let stripe = self.get_stripe();
        if self.is_oversized(batch_len, WalDrainer::BlockedFlusher) {
            return if self.oversized.len() == 0 {
                batch_len
            } else {
                0
            };
        }
        stripe.capacity().saturating_sub(stripe.pending_count())
    }

    /// Returns `true` if the stripe ring of the calling thread has
    /// `batch_len` free slots (Issue #3898). For a frame larger than the
    /// ring, returns `true` if the oversized-frame slot is free (Issue
    /// #4106).
    ///
    /// The count is exact only while no drain runs. The group-commit commit
    /// path reads it under the membership lock, which every flusher drain
    /// holds. A wrong count does not cause wrong data: the append then waits.
    pub(crate) fn has_room_for(&self, batch_len: usize) -> bool {
        self.free_slots_for(batch_len) >= batch_len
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
        let stripe = self.get_stripe();
        let free = || self.free_slots_for(batch_len);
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

    /// Put a frame larger than the ring into the oversized-frame slot
    /// (Issue #4106).
    ///
    /// The frame goes in whole or not at all, so a failure leaves no prefix.
    /// If the slot holds another frame, wait until a drain takes it, bounded
    /// by [`Self::append_deadline`]. The group-commit commit path checks
    /// [`Self::has_room_for`] first, so it does not wait here.
    ///
    /// # Errors
    ///
    /// - [`StorageError::WalBackpressureTimeout`] with no entries placed, if
    ///   the bound elapses.
    /// - A `WalError` if the WAL is closed.
    fn place_oversized(
        &self,
        mut frame: Vec<PendingEntry>,
        reservation: &mut LsnReservation<'_>,
        drainer: WalDrainer,
    ) -> Result<()> {
        let batch_len = frame.len();
        let mut deadline = self.append_deadline();
        let mut nap = std::time::Duration::from_micros(10);
        loop {
            frame = match self.oversized.try_put(frame) {
                Ok(()) => {
                    reservation.placed_all();
                    self.total_appends
                        .fetch_add(batch_len as u64, Ordering::Relaxed);
                    return Ok(());
                }
                Err(PutRefused::Closed) => {
                    return Err(Error::Storage(StorageError::WalError {
                        reason: "WAL buffer closed".to_string(),
                    }));
                }
                Err(PutRefused::Occupied(frame)) => frame,
            };
            if let Some(limit) = deadline.limit()
                && std::time::Instant::now() >= limit
            {
                return Err(self.backpressure_timeout(
                    self.get_stripe(),
                    deadline.waited(),
                    drainer,
                    batch_len,
                    0,
                ));
            }
            std::thread::sleep(nap);
            nap = (nap * 2).min(std::time::Duration::from_millis(1));
        }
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

        let drainer = self.async_drainer;
        match stripe.append_blocking_until_waking(lsn, data, &mut self.append_deadline(), &|| {
            self.wake_drainer(drainer);
        }) {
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
                            reason: format!("WAL flush failed: {e}"),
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

        // Nothing drains the ring during this append and the batch is larger
        // than the ring: hand it over whole (Issue #4106).
        if self.is_oversized(serialized.len(), drainer) {
            let (lsns, frame) = serialized
                .into_iter()
                .map(|(lsn, data)| (lsn, PendingEntry::new_async(lsn, data)))
                .unzip();
            self.place_oversized(frame, &mut reservation, drainer)?;
            return Ok(lsns);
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

            match stripe.append_blocking_until_waking(lsn, data, &mut deadline, &|| {
                self.wake_drainer(drainer);
            }) {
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

        // The caller drains only after this method returns, and the batch is
        // larger than the ring: hand it over whole (Issue #4106).
        if self.is_oversized(serialized.len(), WalDrainer::CallingThread) {
            let mut lsns = Vec::with_capacity(serialized.len());
            let mut handles = Vec::with_capacity(serialized.len());
            let mut frame = Vec::with_capacity(serialized.len());
            for (lsn, data) in serialized {
                let (entry, handle) = PendingEntry::new_sync(lsn, data);
                lsns.push(lsn);
                handles.push(handle);
                frame.push(entry);
            }
            self.place_oversized(frame, &mut reservation, WalDrainer::CallingThread)?;
            return Ok((lsns, handles));
        }

        // Phase 2 (append): every entry serialized successfully, so append
        // them all. A failure here is either a stripe closed mid-batch during
        // teardown or the #3798 bound elapsing on a ring nobody drained, and
        // could leave a partial prefix; that residue is out of scope here and
        // is covered by the WAL transaction-framing work (Issue #3413).
        //
        // ONE deadline threaded through every entry (see `append_batch`). The
        // batch is no larger than the ring, so an entry waits only if other
        // entries already fill the ring.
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

    /// Drain all pending entries from all stripes and the oversized-frame
    /// slot.
    ///
    /// This is called by the flush coordinator. Entries are returned
    /// sorted by LSN to ensure correct write order.
    pub fn drain_all(&self) -> Vec<PendingEntry> {
        let total_pending: usize = self.stripes.iter().map(|s| s.pending_count()).sum();
        let mut all_entries = Vec::with_capacity(total_pending);

        for stripe in &self.stripes {
            all_entries.extend(stripe.drain());
        }
        all_entries.append(&mut self.oversized.take());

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
        self.oversized.close();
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
    /// Total pending entries across all stripes, plus the entries of a frame
    /// that is larger than one stripe ring.
    pub total_pending: usize,
}

impl ConcurrentWal {
    /// Get aggregate metrics.
    pub fn metrics(&self) -> ConcurrentWalMetrics {
        let stripes = self.stripe_metrics();
        let total_pending: usize =
            stripes.iter().map(|s| s.pending_count).sum::<usize>() + self.oversized.len();

        ConcurrentWalMetrics {
            total_appends: self.total_appends(),
            current_lsn: self.current_lsn(),
            stripes,
            total_pending,
        }
    }
}

/// The serialized size estimate of `operation`, or `CapacityExceeded` when
/// it is over [`super::entry::MAX_WAL_ENTRY_SIZE`] or has more properties than
/// the log reader takes. Security check: it limits entry size to prevent DoS,
/// and it runs before an LSN is allocated, so a refused entry leaves no hole.
fn checked_entry_capacity(operation: &WalOperation) -> Result<usize> {
    if let WalOperation::CreateNode { properties, .. }
    | WalOperation::CreateEdge { properties, .. }
    | WalOperation::UpdateNode { properties, .. }
    | WalOperation::UpdateEdge { properties, .. } = operation
    {
        properties.check_entry_count()?;
    }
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
mod tests;

#[cfg(test)]
mod sentry_tests;
