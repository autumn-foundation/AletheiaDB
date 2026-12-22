//! Lock-free ring buffer for concurrent WAL appends.
//!
//! This module provides a multi-producer single-consumer (MPSC) ring buffer
//! designed for high-throughput WAL operations. Multiple writer threads can
//! append entries concurrently with minimal contention.
//!
//! # Design
//!
//! The ring buffer uses a sequence-based approach inspired by the LMAX Disruptor:
//! - Each slot has a sequence number indicating its state
//! - Writers claim slots via atomic compare-and-swap on `write_pos`
//! - After writing, they update the slot's sequence to signal completion
//! - The consumer (flush thread) drains completed slots in order
//!
//! # Memory Ordering
//!
//! The implementation uses careful memory ordering to ensure correctness:
//! - `write_pos` CAS uses `AcqRel` to synchronize slot claims
//! - Sequence stores use `Release` after writing data
//! - Sequence loads use `Acquire` before reading data
//! - `read_pos` CAS uses `AcqRel` to synchronize draining
//!
//! # Performance
//!
//! - **Append latency**: ~50-100ns (single CAS on fast path)
//! - **Contention**: Scales linearly with writers up to ~64 threads
//! - **False sharing**: Mitigated by cache-line padding
//!
//! # Backpressure
//!
//! When the buffer is full, writers spin briefly then yield. This provides
//! natural backpressure without blocking the flush thread.
//!
//! # Position Counter Wraparound
//!
//! The ring buffer uses `u64` counters for `write_pos` and `read_pos`, which
//! wrap around after 2^64 operations using `wrapping_add`. At 500K operations
//! per second, overflow would occur after approximately 1.2 million years.
//!
//! **Theoretical limitation**: The sequence-based slot availability logic uses
//! direct integer comparison (`==`, `<`, `>`). After position counter wraparound,
//! these comparisons would produce incorrect results, causing the buffer to
//! become unusable. This is a documented theoretical limitation rather than a
//! practical concern.
//!
//! **Sequence number lifecycle**:
//! 1. Initially: `sequence[i] = i` for each slot
//! 2. After write: `sequence = pos + 1` (signals data ready)
//! 3. After read: `sequence = pos + capacity` (signals slot available)
//!
//! The comparison `current_seq < expected_seq` at line 526 assumes monotonic
//! growth, which breaks after u64 wraparound. For systems requiring true
//! infinite operation, a restart-based reset mechanism would be needed.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use super::LSN;

/// Default capacity for WAL ring buffers (must be power of 2).
pub const DEFAULT_RING_BUFFER_CAPACITY: usize = 1024;

/// Backpressure configuration for ring buffer operations.
///
/// Controls how writers behave when the buffer is full, using an
/// exponential backoff strategy to balance latency vs CPU usage.
///
/// # Strategy
///
/// 1. **Spin phase**: Start with `initial_spins` iterations, doubling each
///    retry up to `max_spins`. Uses `spin_loop()` hint for efficiency.
///
/// 2. **Yield phase**: After max spins, yield the thread. For blocking
///    operations, sleep with exponential backoff from `base_sleep_us` to
///    `max_sleep_us`.
///
/// # Tuning Guidelines
///
/// - **Low-latency workloads**: Higher `initial_spins` (100-1000), lower sleep times
/// - **High-throughput batch**: Lower `initial_spins` (10-50), higher sleep times
/// - **Mixed workloads**: Use defaults, which balance both
#[derive(Debug, Clone)]
pub struct BackpressureConfig {
    /// Initial spin loop iterations on first contention (default: 10).
    pub initial_spins: u32,
    /// Maximum spin iterations before yielding (default: 1000).
    /// Spins double each retry: 10 → 20 → 40 → ... → 1000.
    pub max_spins: u32,
    /// Base sleep duration in microseconds for blocking backoff (default: 1).
    pub base_sleep_us: u64,
    /// Maximum sleep duration in microseconds (default: 1000 = 1ms).
    /// Sleeps double each retry: 1µs → 2µs → 4µs → ... → 1000µs.
    pub max_sleep_us: u64,
}

impl BackpressureConfig {
    /// Validate the configuration to prevent invalid states (e.g. infinite loops).
    pub fn validate(&self) -> Result<(), String> {
        if self.initial_spins == 0 {
            return Err("initial_spins must be > 0 to prevent infinite spin loops".to_string());
        }
        if self.max_spins < self.initial_spins {
            return Err("max_spins must be >= initial_spins".to_string());
        }
        Ok(())
    }
}

impl Default for BackpressureConfig {
    fn default() -> Self {
        Self {
            initial_spins: 10,
            max_spins: 1000,
            base_sleep_us: 1,
            max_sleep_us: 1000,
        }
    }
}

impl BackpressureConfig {
    /// Configuration optimized for low-latency operations.
    ///
    /// More aggressive spinning, shorter sleeps. Use when latency matters
    /// more than CPU efficiency.
    pub fn low_latency() -> Self {
        Self {
            initial_spins: 100,
            max_spins: 10_000,
            base_sleep_us: 1,
            max_sleep_us: 100,
        }
    }

    /// Configuration optimized for high-throughput batch operations.
    ///
    /// Less spinning, longer sleeps. Use when throughput matters more
    /// than individual operation latency.
    pub fn high_throughput() -> Self {
        Self {
            initial_spins: 5,
            max_spins: 100,
            base_sleep_us: 10,
            max_sleep_us: 10_000,
        }
    }
}

/// Why a blocking append gave up without placing its entry (Issue #3798).
///
/// A writer that blocks forever on a full ring buffer is indistinguishable
/// from a hung process, so the blocking append reports *why* it stopped
/// waiting instead of never returning.
#[derive(Debug)]
pub enum AppendBlockedKind {
    /// The buffer was closed (shutdown); waiting longer would never help.
    Closed,
    /// The caller's deadline elapsed while the buffer stayed full.
    TimedOut {
        /// How long the caller actually waited before giving up.
        waited: std::time::Duration,
    },
}

/// The bound on how long a blocking append may wait **without making
/// progress** (Issue #3798).
///
/// Three properties the plain `Option<Instant>` it replaces could not express:
///
/// - **Lazy**: the clock is read only when an append actually has to wait, so
///   the steady-state append -- which places its entry on the first
///   `try_append` and never sleeps -- pays no clock read at all.
/// - **Shared across a batch**: one value is created by the top-level append
///   and threaded through every entry, so consecutive blocked entries with no
///   room appearing between them are ONE stall window, not one each.
/// - **Reset by progress**: [`Self::note_progress`] disarms it, so the window
///   is re-armed from scratch the next time an entry actually blocks.
///
/// # What this bound is, and is not (Issue #3798 review round 2)
///
/// It is a **stall detector**: "nothing has drained this buffer for
/// `bound`". It is deliberately **not** a cap on total call time. A batch
/// that keeps getting room -- a large bulk import against a healthy but slow
/// flusher -- takes as long as it takes and COMPLETES; only an interval of
/// `bound` with no progress at all is a stall. The earlier per-call cap failed
/// such a batch mid-flight and blamed a flusher that was draining the whole
/// time, which is both a false alarm and a regression against the legacy
/// unbounded backpressure that completed.
///
/// A single entry's semantics are unchanged: it can only ever arm once.
///
/// Construct one per top-level append, then hand `&mut` down the stack.
#[derive(Debug)]
pub struct AppendDeadline {
    /// How long the call may wait without progress; `None` = unbounded.
    bound: Option<std::time::Duration>,
    /// When the current stall began (armed on first blocked turn, cleared by
    /// [`Self::note_progress`]).
    armed: Option<std::time::Instant>,
    /// How many times this deadline has been armed. Test-only: it is how the
    /// "one stall window per uninterrupted stall" property is asserted without
    /// a flaky wall-clock ceiling.
    #[cfg(test)]
    arms: u32,
}

impl AppendDeadline {
    /// A bound of `ms` milliseconds; `0` means unbounded (legacy blocking).
    #[inline]
    pub fn from_millis(ms: u64) -> Self {
        Self {
            bound: (ms != 0).then(|| std::time::Duration::from_millis(ms)),
            armed: None,
            #[cfg(test)]
            arms: 0,
        }
    }

    /// No bound: wait for as long as it takes, exactly as before #3798.
    #[inline]
    pub fn unbounded() -> Self {
        Self {
            bound: None,
            armed: None,
            #[cfg(test)]
            arms: 0,
        }
    }

    /// A bound that has already run out, for tests that need to discriminate
    /// the deadline check against another exit (see the Closed-beats-TimedOut
    /// precedence on [`WalRingBuffer::append_blocking_until`]).
    #[cfg(test)]
    pub(crate) fn already_elapsed() -> Self {
        Self {
            bound: Some(std::time::Duration::ZERO),
            armed: Some(std::time::Instant::now()),
            arms: 1,
        }
    }

    /// Record that the caller placed an entry, ending the current stall window.
    ///
    /// The next entry that has to block starts a fresh window. This is what
    /// makes the bound measure time WITHOUT progress rather than total call
    /// time (Issue #3798 review round 2); a caller that never calls it gets
    /// exactly the single-window behavior a single entry has always had.
    #[inline]
    pub(crate) fn note_progress(&mut self) {
        self.armed = None;
    }

    /// When the CURRENT stall window began, or `None` if the caller is not
    /// stalled right now.
    ///
    /// Read between an append returning `Ok` and the matching
    /// [`Self::note_progress`], this answers "did that entry actually have to
    /// wait?" -- and if so hands back the instant it started waiting, so a
    /// caller can charge the wait to the whole call without reading the clock
    /// again. Entries that sail straight through never armed, so they return
    /// `None` and cost nothing (Issue #3798 review round 3).
    #[inline]
    pub(crate) fn armed_at(&self) -> Option<std::time::Instant> {
        self.armed
    }

    /// The instant this stall must give up by, arming the clock on first use.
    ///
    /// `None` for an unbounded deadline -- and in that case no clock is read,
    /// ever -- and also for a bound so large that `Instant + bound` is not
    /// representable. Adding unchecked would PANIC on the write path for an
    /// absurd-but-accepted configured value (`u64::MAX` ms); a misconfigured
    /// number must degrade to "unbounded", never crash a writer.
    #[inline]
    pub(crate) fn limit(&mut self) -> Option<std::time::Instant> {
        let bound = self.bound?;
        let armed = match self.armed {
            Some(at) => at,
            None => {
                let now = std::time::Instant::now();
                self.armed = Some(now);
                #[cfg(test)]
                {
                    self.arms += 1;
                }
                now
            }
        };
        armed.checked_add(bound)
    }

    /// How long the current stall has lasted, measured from the arm instant.
    ///
    /// Zero for a call that never waited (and therefore never armed). After a
    /// [`Self::note_progress`], this measures the CURRENT stall, not the whole
    /// call -- which is exactly what the timeout message should report.
    pub(crate) fn waited(&self) -> std::time::Duration {
        self.armed
            .map(|armed| armed.elapsed())
            .unwrap_or(std::time::Duration::ZERO)
    }

    /// Whether a stall window is currently open, i.e. whether the caller has
    /// blocked since the last progress. Test-only: it is how the *absence* of
    /// a clock read on the success fast path is asserted.
    #[cfg(test)]
    pub(crate) fn is_armed(&self) -> bool {
        self.armed.is_some()
    }

    /// How many stall windows this deadline has opened. Test-only.
    #[cfg(test)]
    pub(crate) fn arm_count(&self) -> u32 {
        self.arms
    }
}

/// A blocking append that did not place its entry.
///
/// The entry is handed back intact (exactly like the legacy `Err(entry)`
/// return) so the caller can retry it, report it, or drop it.
#[derive(Debug)]
pub struct AppendBlocked {
    /// The entry that was *not* appended, returned to its owner.
    pub entry: PendingEntry,
    /// Why the append gave up.
    pub kind: AppendBlockedKind,
}

/// A pending WAL entry waiting to be flushed to disk.
#[derive(Debug)]
pub struct PendingEntry {
    /// Pre-allocated LSN from the global allocator.
    pub lsn: LSN,
    /// Pre-serialized entry data (includes LSN, timestamp, checksum, operation).
    pub data: Vec<u8>,
    /// Optional completion notifier for sync modes.
    /// When set, the caller is waiting for this entry to be durably flushed.
    pub completion: Option<Arc<CompletionNotifier>>,
}

impl PendingEntry {
    /// Create a new pending entry for async mode (no completion notification).
    #[inline]
    pub fn new_async(lsn: LSN, data: Vec<u8>) -> Self {
        Self {
            lsn,
            data,
            completion: None,
        }
    }

    /// Create a new pending entry for sync mode (with completion notification).
    #[inline]
    pub fn new_sync(lsn: LSN, data: Vec<u8>) -> (Self, CompletionHandle) {
        let notifier = Arc::new(CompletionNotifier::new());
        let handle = CompletionHandle(Arc::clone(&notifier));
        let entry = Self {
            lsn,
            data,
            completion: Some(notifier),
        };
        (entry, handle)
    }

    /// Notify completion (called by flush coordinator after durable write).
    #[inline]
    pub fn notify_completion(&self) {
        if let Some(ref notifier) = self.completion {
            notifier.notify_success();
        }
    }

    /// Notify completion with error.
    #[inline]
    pub fn notify_error(&self, error: &str) {
        if let Some(ref notifier) = self.completion {
            notifier.notify_error(error);
        }
    }
}

impl Drop for PendingEntry {
    fn drop(&mut self) {
        // If the entry is dropped and hasn't been completed yet, notify an error.
        // This prevents deadlocks where a waiter hangs forever if the entry is discarded
        // (e.g. buffer full, panic, or explicit drop) without being flushed.
        #[allow(clippy::collapsible_if)]
        if let Some(ref notifier) = self.completion {
            if !notifier.is_complete() {
                notifier.notify_error("PendingEntry dropped before flush");
            }
        }
    }
}

/// Completion notification state.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionState {
    /// Entry is pending flush.
    Pending = 0,
    /// Entry has been durably flushed.
    Complete = 1,
    /// Flush failed with an error.
    Error = 2,
}

/// Notifier for synchronous completion waiting.
///
/// Writers that need durability guarantees create a `CompletionNotifier`
/// and wait on it after appending their entry. The flush coordinator
/// notifies all pending entries after fsync completes.
///
/// # Mutex Poisoning Recovery
///
/// This type uses `unwrap_or_else(|e| e.into_inner())` when acquiring mutex
/// locks. This pattern intentionally recovers from poisoned mutexes because:
///
/// 1. **Single-threaded notification**: The flush coordinator is the only
///    thread that notifies completion. If it panics, the mutex may be poisoned,
///    but the notification data (`error` string) is still valid.
///
/// 2. **Wait semantics are unchanged**: A waiting thread should either receive
///    the completion signal or an error. Mutex poisoning indicates the flush
///    thread panicked, which is itself an error condition we can report.
///
/// 3. **No invariant protection**: These mutexes protect coordination state
///    (error strings, condvar), not data invariants. Recovering the lock's
///    contents is safe because the state transitions are well-defined.
///
/// 4. **Fail-safe default**: If we can't determine the error, we return
///    "Unknown error" rather than propagating the panic.
#[derive(Debug)]
pub struct CompletionNotifier {
    /// Current state (Pending, Complete, or Error).
    state: AtomicU64,
    /// Error message if state is Error.
    error: Mutex<Option<String>>,
    /// Condition variable for blocking wait.
    condvar: Condvar,
    /// Mutex for condition variable (we only use it for condvar).
    wait_mutex: Mutex<()>,
}

impl CompletionNotifier {
    /// Create a new completion notifier in pending state.
    pub fn new() -> Self {
        Self {
            state: AtomicU64::new(CompletionState::Pending as u64),
            error: Mutex::new(None),
            condvar: Condvar::new(),
            wait_mutex: Mutex::new(()),
        }
    }

    /// Check if completion has been signaled (non-blocking).
    #[inline]
    pub fn is_complete(&self) -> bool {
        self.state.load(Ordering::Acquire) != CompletionState::Pending as u64
    }

    /// Notify successful completion.
    pub fn notify_success(&self) {
        // Acquire mutex to prevent lost wakeups
        // We must hold the mutex to ensure the waiter sees the state change
        // immediately after waking up or before going to sleep.
        let _guard = self.wait_mutex.lock().unwrap_or_else(|e| e.into_inner());
        self.state
            .store(CompletionState::Complete as u64, Ordering::Release);
        self.condvar.notify_all();
    }

    /// Notify completion with error.
    pub fn notify_error(&self, error: &str) {
        // Acquire mutex to prevent lost wakeups
        // Note: We acquire wait_mutex BEFORE error mutex to match the lock order in wait()
        // wait(): locks wait_mutex -> locks error mutex (if state is Error)
        let _guard = self.wait_mutex.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut err = self.error.lock().unwrap_or_else(|e| e.into_inner());
            *err = Some(error.to_string());
        }
        self.state
            .store(CompletionState::Error as u64, Ordering::Release);
        self.condvar.notify_all();
    }

    /// Wait for completion, blocking the current thread.
    ///
    /// # Returns
    ///
    /// - `Ok(())` if the entry was durably flushed
    /// - `Err(error)` if the flush failed
    pub fn wait(&self) -> Result<(), String> {
        let guard = self.wait_mutex.lock().unwrap_or_else(|e| e.into_inner());

        // Check if already complete
        let state = self.state.load(Ordering::Acquire);
        if state == CompletionState::Complete as u64 {
            return Ok(());
        }
        if state == CompletionState::Error as u64 {
            let err = self.error.lock().unwrap_or_else(|e| e.into_inner());
            return Err(err.clone().unwrap_or_else(|| "Unknown error".to_string()));
        }

        // Wait for notification
        let _guard = self
            .condvar
            .wait_while(guard, |()| {
                self.state.load(Ordering::Acquire) == CompletionState::Pending as u64
            })
            .unwrap_or_else(|e| e.into_inner());

        // Check final state
        let state = self.state.load(Ordering::Acquire);
        if state == CompletionState::Complete as u64 {
            Ok(())
        } else {
            let err = self.error.lock().unwrap_or_else(|e| e.into_inner());
            Err(err.clone().unwrap_or_else(|| "Unknown error".to_string()))
        }
    }

    /// Wait for completion with a timeout (Issue #3802).
    ///
    /// The unbounded `wait()` parks forever if the draining/flushing side
    /// dies — a silent stall. This variant bounds the wait for deadlock
    /// detection (not an SLA), aligned with the group-commit `wait_for_flush`
    /// timeout stance.
    ///
    /// # Returns
    ///
    /// - `Ok(())` if the entry was durably flushed
    /// - `Err(error)` if the flush failed, or if the timeout expired
    ///
    /// On timeout, the error carries the elapsed time and discloses that
    /// durability status is UNKNOWN: the entry was appended, so the background
    /// flusher may still make it durable even though this waiter gave up
    /// (see Issue #3799). The caller should include the LSN in its own error
    /// context, as this notifier does not know it.
    pub fn wait_timeout(&self, timeout: std::time::Duration) -> Result<(), String> {
        let start = std::time::Instant::now();
        let guard = self.wait_mutex.lock().unwrap_or_else(|e| e.into_inner());

        // Check if already complete
        let state = self.state.load(Ordering::Acquire);
        if state == CompletionState::Complete as u64 {
            return Ok(());
        }
        if state == CompletionState::Error as u64 {
            let err = self.error.lock().unwrap_or_else(|e| e.into_inner());
            return Err(err.clone().unwrap_or_else(|| "Unknown error".to_string()));
        }

        // Wait for notification, with a deadline.
        let (_guard, wait_result) = self
            .condvar
            .wait_timeout_while(guard, timeout, |()| {
                self.state.load(Ordering::Acquire) == CompletionState::Pending as u64
            })
            .unwrap_or_else(|e| e.into_inner());

        if wait_result.timed_out() {
            let elapsed = start.elapsed();
            return Err(format!(
                "Completion wait timed out after {elapsed:?}; durability status UNKNOWN: \
                 the entry was appended and the background flusher may still make it \
                 durable (see Issue #3799)"
            ));
        }

        // Check final state
        let state = self.state.load(Ordering::Acquire);
        if state == CompletionState::Complete as u64 {
            Ok(())
        } else {
            let err = self.error.lock().unwrap_or_else(|e| e.into_inner());
            Err(err.clone().unwrap_or_else(|| "Unknown error".to_string()))
        }
    }
}

impl Default for CompletionNotifier {
    fn default() -> Self {
        Self::new()
    }
}

/// Handle for waiting on completion.
///
/// This is returned to callers who need to wait for their entry to be
/// durably flushed. The handle can be used to block until completion
/// or to poll for completion status.
#[derive(Debug, Clone)]
pub struct CompletionHandle(pub(crate) Arc<CompletionNotifier>);

impl CompletionHandle {
    /// Wait for the entry to be durably flushed, blocking the current thread.
    ///
    /// # Returns
    ///
    /// - `Ok(())` if the entry was durably flushed
    /// - `Err(error)` if the flush failed
    pub fn wait(self) -> Result<(), String> {
        self.0.wait()
    }

    /// Wait for the entry to be durably flushed, with a timeout (Issue #3802).
    ///
    /// See [`CompletionNotifier::wait_timeout`] for the timeout semantics and
    /// the durability-unknown disclosure. The caller should include the LSN
    /// in its error context via `map_err`, as the handle does not carry it.
    pub fn wait_timeout(self, timeout: std::time::Duration) -> Result<(), String> {
        self.0.wait_timeout(timeout)
    }

    /// Check if completion has been signaled (non-blocking).
    #[inline]
    pub fn is_complete(&self) -> bool {
        self.0.is_complete()
    }
}

/// Internal slot state in the ring buffer.
///
/// The slot's sequence number indicates its state:
/// - `seq == expected_write_seq`: Slot is available for writing
/// - `seq == expected_write_seq + 1`: Slot contains data, ready for reading
/// - `seq == expected_read_seq + capacity`: Slot has been read, available again
struct Slot {
    /// The entry data (only valid when sequence indicates data is present).
    entry: UnsafeCell<Option<PendingEntry>>,
    /// Sequence number for coordinating access.
    /// Padded to avoid false sharing with adjacent slots.
    sequence: CacheLinePadded<AtomicU64>,
}

// SAFETY: Slot access is coordinated through atomic sequence numbers.
// The sequence protocol ensures only one thread accesses the entry at a time.
unsafe impl Send for Slot {}
// SAFETY: see `Send` above; shared access to a slot's entry is ordered by its sequence number.
unsafe impl Sync for Slot {}

/// Cache-line padded wrapper to avoid false sharing.
///
/// On most modern CPUs, cache lines are 64 bytes. By padding atomic
/// variables to this size, we prevent false sharing between adjacent slots.
#[repr(align(64))]
struct CacheLinePadded<T> {
    value: T,
}

impl<T> CacheLinePadded<T> {
    fn new(value: T) -> Self {
        Self { value }
    }
}

impl<T> std::ops::Deref for CacheLinePadded<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

/// Lock-free multi-producer single-consumer ring buffer for WAL entries.
///
/// This ring buffer allows multiple writer threads to append entries
/// concurrently while a single flush thread drains entries for writing
/// to disk.
///
/// # Thread Safety
///
/// - Multiple threads can call `try_append` concurrently (producers)
/// - Only one thread should call `drain` at a time (consumer)
/// - The ring buffer is `Send` and `Sync`
///
/// # Capacity
///
/// The capacity must be a power of 2 for efficient modulo operations.
/// If a non-power-of-2 is provided, it will be rounded up.
///
/// # Backpressure
///
/// When the buffer is full, writers use exponential backoff:
/// 1. Spin with doubling iterations (10 → 20 → 40 → ... → max)
/// 2. Yield/sleep with doubling duration (1µs → 2µs → ... → max)
///
/// Configure via [`BackpressureConfig`] for your workload.
pub struct WalRingBuffer {
    /// Pre-allocated slots.
    slots: Box<[Slot]>,
    /// Capacity (must be power of 2).
    capacity: usize,
    /// Mask for fast modulo (capacity - 1).
    mask: usize,
    /// Next position for writing (producers).
    /// Padded to avoid false sharing with read_pos.
    write_pos: CacheLinePadded<AtomicU64>,
    /// Next position for reading (consumer).
    /// Padded to avoid false sharing with write_pos.
    read_pos: CacheLinePadded<AtomicU64>,
    /// Flag indicating if the buffer is closed (no more appends allowed).
    closed: AtomicBool,
    /// Backpressure configuration.
    backpressure: BackpressureConfig,
    /// Work counter: how many times a blocking append found the buffer full
    /// and slept (or yielded) before it retried.
    blocked_naps: AtomicU64,
}

// SAFETY: WalRingBuffer access is coordinated through atomic operations.
// Producers and consumer never access the same slot simultaneously due to
// the sequence number protocol.
unsafe impl Send for WalRingBuffer {}
// SAFETY: see `Send` above; producers and the consumer never touch one slot at the same time.
unsafe impl Sync for WalRingBuffer {}

impl WalRingBuffer {
    /// Create a new ring buffer with the specified capacity and default backpressure.
    ///
    /// The capacity will be rounded up to the next power of 2.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is 0.
    pub fn new(capacity: usize) -> Self {
        Self::with_config(capacity, BackpressureConfig::default())
    }

    /// Create a new ring buffer with the specified capacity and backpressure config.
    ///
    /// The capacity will be rounded up to the next power of 2.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is 0.
    pub fn with_config(capacity: usize, backpressure: BackpressureConfig) -> Self {
        assert!(capacity > 0, "Ring buffer capacity must be > 0");
        backpressure.validate().expect("Invalid BackpressureConfig");

        // Round up to power of 2
        let capacity = capacity.next_power_of_two();
        let mask = capacity - 1;

        // Initialize slots with sequential sequence numbers
        let slots: Vec<Slot> = (0..capacity)
            .map(|i| Slot {
                entry: UnsafeCell::new(None),
                sequence: CacheLinePadded::new(AtomicU64::new(i as u64)),
            })
            .collect();

        Self {
            slots: slots.into_boxed_slice(),
            capacity,
            mask,
            write_pos: CacheLinePadded::new(AtomicU64::new(0)),
            read_pos: CacheLinePadded::new(AtomicU64::new(0)),
            closed: AtomicBool::new(false),
            blocked_naps: AtomicU64::new(0),
            backpressure,
        }
    }

    /// Create a new ring buffer with the default capacity and backpressure.
    pub fn with_default_capacity() -> Self {
        Self::new(DEFAULT_RING_BUFFER_CAPACITY)
    }

    /// Get the capacity of the ring buffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// How many times a blocking append found this buffer full and slept
    /// (or yielded) before it retried. A work counter for backpressure: it
    /// does not depend on how long each nap took.
    #[inline]
    pub fn blocked_naps(&self) -> u64 {
        self.blocked_naps.load(Ordering::Relaxed)
    }

    /// Check if the buffer has been closed.
    #[inline]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Close the buffer, preventing new appends.
    ///
    /// Existing entries can still be drained. This is used during shutdown.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Try to append an entry to the ring buffer.
    ///
    /// This method is lock-free and may be called concurrently by multiple threads.
    ///
    /// # Returns
    ///
    /// - `Ok(())` if the entry was successfully appended
    /// - `Err(entry)` if the buffer is full or closed (entry is returned)
    ///
    /// # Performance
    ///
    /// This method has ~50-100ns latency on the fast path (single CAS).
    /// When the buffer is full, it uses exponential backoff spinning before
    /// returning an error.
    ///
    /// # Backpressure
    ///
    /// Uses exponential backoff: starts with `initial_spins` iterations,
    /// doubling each round until `max_spins` is reached, then returns `Err`.
    pub fn try_append(&self, entry: PendingEntry) -> Result<(), PendingEntry> {
        // Check if closed
        if self.is_closed() {
            return Err(entry);
        }

        let mut spin_count = 0u32;
        let mut current_spin_limit = self.backpressure.initial_spins;

        loop {
            let pos = self.write_pos.load(Ordering::Relaxed);
            let idx = (pos as usize) & self.mask;
            let slot = &self.slots[idx];

            // Expected sequence for this slot to be available for writing
            let expected_seq = pos;
            let current_seq = slot.sequence.load(Ordering::Acquire);

            if current_seq == expected_seq {
                // Slot is available - try to claim it
                match self.write_pos.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        // Successfully claimed the slot - write the entry
                        // SAFETY: We have exclusive access to this slot after successful CAS.
                        // The sequence protocol ensures the consumer won't read until we
                        // update the sequence number.
                        unsafe {
                            *slot.entry.get() = Some(entry);
                        }

                        // Signal that the slot is ready for reading
                        // Use wrapping_add to handle u64 wraparound gracefully
                        slot.sequence
                            .store(expected_seq.wrapping_add(1), Ordering::Release);

                        return Ok(());
                    }
                    Err(_) => {
                        // Lost the race - retry immediately
                        continue;
                    }
                }
            } else {
                // Use wrapping subtraction to handle u64 wraparound correctly
                // This calculates the "distance" from current_seq to expected_seq in
                // modulo 2^64 arithmetic.
                //
                // The slot can be in these states:
                // - seq == expected_seq: Available (handled above)
                // - seq < expected_seq: Buffer is full (consumer hasn't caught up)
                // - seq > expected_seq: Already processed (another producer advanced)
                let distance_behind = expected_seq.wrapping_sub(current_seq);

                if distance_behind > 0 && distance_behind <= self.capacity as u64 {
                    // Buffer is full - the slot is still occupied by a previous cycle
                    // current_seq is behind expected_seq (from previous wrap cycle)
                    spin_count += 1;

                    if spin_count >= current_spin_limit {
                        // Check if we've hit max spins
                        if current_spin_limit >= self.backpressure.max_spins {
                            return Err(entry);
                        }
                        // Exponential backoff: double the spin limit
                        // Warden: Use max(1) to ensure progress even if initial_spins was 0 (defense in depth)
                        current_spin_limit = (current_spin_limit.max(1).saturating_mul(2))
                            .min(self.backpressure.max_spins);
                        spin_count = 0;
                    }

                    std::hint::spin_loop();
                } else {
                    // current_seq > expected_seq: Another producer already claimed and finished this slot.
                    // Retry with fresh position.
                    continue;
                }
            }
        }
    }

    /// Append an entry, blocking if the buffer is full.
    ///
    /// This method will spin and sleep with exponential backoff while waiting
    /// for space.
    ///
    /// # Returns
    ///
    /// - `Ok(())` if the entry was successfully appended
    /// - `Err(entry)` if the buffer is closed
    ///
    /// # Backpressure
    ///
    /// After `try_append` exhausts spinning, this method sleeps with
    /// exponential backoff: starts at `base_sleep_us`, doubling each
    /// iteration until `max_sleep_us` is reached.
    pub fn append_blocking(&self, entry: PendingEntry) -> Result<(), PendingEntry> {
        // Unbounded wait, unmapped back to the legacy return value so this
        // method's contract is byte-for-byte what it always was.
        self.append_blocking_until(entry, &mut AppendDeadline::unbounded())
            .map_err(|blocked| blocked.entry)
    }

    /// Append an entry, blocking until space is available or `deadline` runs
    /// out.
    ///
    /// This is the bounded counterpart of [`Self::append_blocking`]: an
    /// [`AppendDeadline::unbounded`] reproduces the legacy unbounded wait
    /// exactly, while a bounded one guarantees a return within its bound even
    /// when the consumer (the background flush thread) has stopped draining.
    ///
    /// The deadline is taken by `&mut` and belongs to the whole top-level
    /// append: it arms itself the first time *any* entry has to wait, and an
    /// N-entry batch that threads one deadline through every entry shares that
    /// one stall window across consecutive blocked entries. A batch caller
    /// that reports each placed entry with [`AppendDeadline::note_progress`]
    /// restarts the window, so the bound measures time WITHOUT progress rather
    /// than total call time (Issue #3798 review round 2).
    ///
    /// # Returns
    ///
    /// - `Ok(())` if the entry was successfully appended
    /// - `Err(AppendBlocked)` carrying the entry back, with `kind` telling the
    ///   caller whether the buffer was closed or the deadline elapsed
    ///
    /// # Closed takes precedence over TimedOut (Issue #3798)
    ///
    /// A closed buffer is checked *before* the deadline on every retry, even
    /// once the deadline is already in the past: "shut down" is a permanent,
    /// actionable answer while "timed out" only says *keep waiting did not
    /// help*. Reporting the timeout first would turn an orderly shutdown into
    /// a spurious stall alarm.
    pub fn append_blocking_until(
        &self,
        entry: PendingEntry,
        deadline: &mut AppendDeadline,
    ) -> Result<(), AppendBlocked> {
        self.append_blocking_until_waking(entry, deadline, &|| {})
    }

    /// [`Self::append_blocking_until`] that calls `wake` before each nap on a
    /// full buffer.
    ///
    /// The consumer of a WAL stripe is the background flush thread, which
    /// otherwise runs only once per flush interval. An append that finds the
    /// buffer full calls `wake` so the consumer drains now instead of at its
    /// next timer tick. `wake` must not block and must not take a lock the
    /// consumer holds while it drains.
    pub fn append_blocking_until_waking(
        &self,
        entry: PendingEntry,
        deadline: &mut AppendDeadline,
        wake: &dyn Fn(),
    ) -> Result<(), AppendBlocked> {
        let mut current_entry = entry;
        let mut sleep_us = self.backpressure.base_sleep_us;

        loop {
            match self.try_append(current_entry) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if self.is_closed() {
                        return Err(AppendBlocked {
                            entry: e,
                            kind: AppendBlockedKind::Closed,
                        });
                    }

                    // First blocked turn arms the deadline; an append that
                    // never blocks reads no clock at all.
                    let limit = deadline.limit();

                    // Buffer is full - sleep with exponential backoff
                    let mut nap = std::time::Duration::from_micros(sleep_us);
                    if let Some(d) = limit {
                        let now = std::time::Instant::now();
                        // Bounded wait: give the entry back rather than
                        // parking a writer forever behind a consumer that
                        // stopped draining.
                        if now >= d {
                            return Err(AppendBlocked {
                                entry: e,
                                kind: AppendBlockedKind::TimedOut {
                                    waited: deadline.waited(),
                                },
                            });
                        }
                        // Never sleep clean past the deadline: clamp the last
                        // nap to what is left so the caller is answered at its
                        // deadline instead of one full quantum after it.
                        let remaining = d - now;
                        if remaining < nap {
                            nap = remaining;
                        }
                    }

                    self.blocked_naps.fetch_add(1, Ordering::Relaxed);
                    wake();
                    if sleep_us > 0 {
                        std::thread::sleep(nap);
                        // Double sleep time up to max
                        sleep_us = (sleep_us.saturating_mul(2)).min(self.backpressure.max_sleep_us);
                    } else {
                        // If base_sleep_us is 0, just yield
                        std::thread::yield_now();
                    }

                    current_entry = e;
                }
            }
        }
    }

    /// Drain all available entries from the ring buffer.
    ///
    /// This method should only be called by a single consumer thread.
    /// It returns all entries that are ready to be flushed, in LSN order
    /// (since entries are appended in LSN order to each stripe).
    ///
    /// # Returns
    ///
    /// A vector of pending entries ready for flushing. May be empty if
    /// no entries are available.
    pub fn drain(&self) -> Vec<PendingEntry> {
        let mut entries = Vec::new();

        loop {
            let pos = self.read_pos.load(Ordering::Relaxed);
            // SAFETY: idx is always < capacity because:
            // - self.mask = capacity - 1 (set in new())
            // - capacity is a power of 2
            // - (pos & mask) is equivalent to (pos % capacity)
            // - Therefore idx is in bounds [0, capacity)
            let idx = (pos as usize) & self.mask;
            let slot = &self.slots[idx];

            // Expected sequence for this slot to contain data
            // Use wrapping_add to handle u64 wraparound gracefully
            let expected_seq = pos.wrapping_add(1);
            let current_seq = slot.sequence.load(Ordering::Acquire);

            if current_seq == expected_seq {
                // Slot contains data - try to claim it for reading
                match self.read_pos.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        // Successfully claimed - read the entry
                        //
                        // SAFETY: Memory ordering guarantees exclusive access:
                        //
                        // 1. The CAS uses AcqRel ordering:
                        //    - Acquire: synchronizes with all prior Release stores,
                        //      including the producer's sequence.store(pos+1, Release)
                        //    - Release: prevents reordering of the entry read before CAS
                        //
                        // 2. The producer cannot write to this slot because:
                        //    - Producer checks: sequence.load(Acquire) == write_pos
                        //    - Current sequence is (pos + 1), not (pos + capacity)
                        //    - We only set sequence to (pos + capacity) AFTER reading
                        //
                        // 3. No other consumer can read because:
                        //    - This is single-consumer (flush coordinator only)
                        //    - We own read_pos after successful CAS
                        //
                        // 4. The Acquire in the CAS establishes happens-before with
                        //    the producer's Release store of the entry data.
                        // SAFETY: See the argument above. The CAS gives us exclusive access.
                        let entry = unsafe { (*slot.entry.get()).take() };

                        // Mark slot as available for writing again
                        // New sequence = pos + capacity (next write cycle)
                        // Use wrapping_add to handle u64 wraparound gracefully
                        slot.sequence
                            .store(pos.wrapping_add(self.capacity as u64), Ordering::Release);

                        if let Some(e) = entry {
                            entries.push(e);
                        }
                    }
                    Err(_) => {
                        // Lost the race (shouldn't happen with single consumer)
                        // but handle gracefully
                        continue;
                    }
                }
            } else {
                // No more ready entries (or slot not yet written)
                break;
            }
        }

        entries
    }

    /// Get the approximate number of entries in the buffer.
    ///
    /// This is an approximation because reads are not synchronized.
    /// Use for monitoring only, not for correctness decisions.
    #[inline]
    pub fn len_approx(&self) -> usize {
        let write = self.write_pos.load(Ordering::Relaxed);
        let read = self.read_pos.load(Ordering::Relaxed);
        write.wrapping_sub(read) as usize
    }

    /// Check if the buffer is approximately empty.
    #[inline]
    pub fn is_empty_approx(&self) -> bool {
        self.len_approx() == 0
    }
}

impl Drop for WalRingBuffer {
    fn drop(&mut self) {
        // Close the buffer and drain any remaining entries
        self.close();

        // Drain remaining entries to properly drop them
        let remaining = self.drain();
        if !remaining.is_empty() {
            // Log warning about dropped entries in debug builds
            #[cfg(debug_assertions)]
            eprintln!(
                "WalRingBuffer::drop: {} entries were not flushed",
                remaining.len()
            );
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sentry_tests;
