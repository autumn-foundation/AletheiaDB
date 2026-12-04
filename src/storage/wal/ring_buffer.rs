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
            .wait_while(guard, |_| {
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
            .wait_timeout_while(guard, timeout, |_| {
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
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    #[test]
    fn test_completion_notifier_success() {
        let notifier = CompletionNotifier::new();
        assert!(!notifier.is_complete());

        notifier.notify_success();
        assert!(notifier.is_complete());

        // Wait should return immediately
        assert!(notifier.wait().is_ok());
    }

    #[test]
    fn test_backpressure_config_equal_spins() {
        let config = BackpressureConfig {
            initial_spins: 10,
            max_spins: 10, // Equal is valid
            base_sleep_us: 1,
            max_sleep_us: 10,
        };
        // Should not panic
        let _ = WalRingBuffer::with_config(1024, config);
    }

    #[test]
    fn test_completion_notifier_error() {
        let notifier = CompletionNotifier::new();

        notifier.notify_error("test error");
        assert!(notifier.is_complete());

        let result = notifier.wait();
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "test error");
    }

    #[test]
    fn test_completion_handle_wait() {
        let notifier = Arc::new(CompletionNotifier::new());
        let handle = CompletionHandle(Arc::clone(&notifier));

        // Spawn thread to notify after a short delay
        let notifier_clone = Arc::clone(&notifier);
        let t = thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(10));
            notifier_clone.notify_success();
        });

        // Wait should block until notified
        assert!(handle.wait().is_ok());
        t.join().unwrap();
    }

    #[test]
    fn test_ring_buffer_capacity_rounding() {
        let buf = WalRingBuffer::new(100);
        // Should round up to 128 (next power of 2)
        assert_eq!(buf.capacity(), 128);

        let buf = WalRingBuffer::new(64);
        assert_eq!(buf.capacity(), 64);

        let buf = WalRingBuffer::new(1);
        assert_eq!(buf.capacity(), 1);
    }

    #[test]
    fn test_ring_buffer_single_thread() {
        let buf = WalRingBuffer::new(16);

        // Append some entries
        for i in 0..10 {
            let entry = PendingEntry::new_async(LSN(i), vec![i as u8]);
            assert!(buf.try_append(entry).is_ok());
        }

        assert_eq!(buf.len_approx(), 10);

        // Drain entries
        let entries = buf.drain();
        assert_eq!(entries.len(), 10);

        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(entry.lsn, LSN(i as u64));
            assert_eq!(entry.data, vec![i as u8]);
        }

        assert!(buf.is_empty_approx());
    }

    #[test]
    fn test_ring_buffer_full() {
        let buf = WalRingBuffer::new(4);

        // Fill the buffer
        for i in 0..4 {
            let entry = PendingEntry::new_async(LSN(i), vec![]);
            assert!(buf.try_append(entry).is_ok());
        }

        // Next append should fail
        let entry = PendingEntry::new_async(LSN(4), vec![]);
        assert!(buf.try_append(entry).is_err());
    }

    #[test]
    fn test_ring_buffer_closed() {
        let buf = WalRingBuffer::new(16);

        buf.close();
        assert!(buf.is_closed());

        let entry = PendingEntry::new_async(LSN(0), vec![]);
        assert!(buf.try_append(entry).is_err());
    }

    #[test]
    fn test_ring_buffer_drain_empty() {
        let buf = WalRingBuffer::new(16);

        let entries = buf.drain();
        assert!(entries.is_empty());
    }

    #[test]
    fn test_ring_buffer_concurrent_producers() {
        let buf = Arc::new(WalRingBuffer::new(1024));
        let num_threads = 8;
        let entries_per_thread = 100;
        let total_appended = Arc::new(AtomicUsize::new(0));

        let handles: Vec<_> = (0..num_threads)
            .map(|thread_id| {
                let buf = Arc::clone(&buf);
                let total = Arc::clone(&total_appended);

                thread::spawn(move || {
                    for i in 0..entries_per_thread {
                        let lsn = LSN((thread_id * entries_per_thread + i) as u64);
                        let entry = PendingEntry::new_async(lsn, vec![thread_id as u8, i as u8]);

                        // Use blocking append to handle potential full buffer
                        if buf.append_blocking(entry).is_ok() {
                            total.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                })
            })
            .collect();

        // Wait for all producers
        for h in handles {
            h.join().unwrap();
        }

        // Drain and verify
        let entries = buf.drain();
        let total = total_appended.load(Ordering::Relaxed);

        assert_eq!(entries.len(), total);
        assert_eq!(total, num_threads * entries_per_thread);
    }

    #[test]
    fn test_pending_entry_sync_mode() {
        let (entry, handle) = PendingEntry::new_sync(LSN(42), vec![1, 2, 3]);

        assert_eq!(entry.lsn, LSN(42));
        assert_eq!(entry.data, vec![1, 2, 3]);
        assert!(entry.completion.is_some());
        assert!(!handle.is_complete());

        entry.notify_completion();
        assert!(handle.is_complete());
    }

    #[test]
    fn test_ring_buffer_slot_reuse() {
        // Note: This tests SLOT reuse (cycling through buffer slots), NOT position
        // counter wraparound (u64 overflow). See module docs for position overflow
        // limitations.
        let buf = WalRingBuffer::new(4);

        // First cycle - fill and drain
        for i in 0..4 {
            let entry = PendingEntry::new_async(LSN(i), vec![i as u8]);
            assert!(buf.try_append(entry).is_ok());
        }
        let entries = buf.drain();
        assert_eq!(entries.len(), 4);

        // Second cycle - should reuse slots
        for i in 4..8 {
            let entry = PendingEntry::new_async(LSN(i), vec![i as u8]);
            assert!(buf.try_append(entry).is_ok());
        }
        let entries = buf.drain();
        assert_eq!(entries.len(), 4);

        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(entry.lsn, LSN((i + 4) as u64));
        }
    }

    #[test]
    fn test_ring_buffer_many_cycles() {
        // Test extensive slot reuse to verify sequence number progression is correct
        // over many cycles. This doesn't test u64 position overflow (which would
        // require 2^64 operations), but validates the sequence logic works for
        // realistic long-running scenarios.
        let buf = WalRingBuffer::new(4);

        // Run 1000 cycles (4000 operations total)
        for cycle in 0..1000u64 {
            for i in 0..4 {
                let lsn = LSN(cycle * 4 + i);
                let entry = PendingEntry::new_async(lsn, vec![(lsn.0 % 256) as u8]);
                assert!(
                    buf.try_append(entry).is_ok(),
                    "Failed at cycle {}, entry {}",
                    cycle,
                    i
                );
            }

            let entries = buf.drain();
            assert_eq!(entries.len(), 4, "Drain failed at cycle {}", cycle);

            // Verify LSNs are correct
            for (i, entry) in entries.iter().enumerate() {
                assert_eq!(
                    entry.lsn,
                    LSN(cycle * 4 + i as u64),
                    "Wrong LSN at cycle {}, entry {}",
                    cycle,
                    i
                );
            }
        }
    }

    #[test]
    fn test_ring_buffer_interleaved_append_drain() {
        let buf = WalRingBuffer::new(8);

        // Interleave appends and drains
        for cycle in 0..10 {
            for i in 0..3 {
                let lsn = LSN((cycle * 3 + i) as u64);
                let entry = PendingEntry::new_async(lsn, vec![]);
                assert!(buf.try_append(entry).is_ok());
            }

            let entries = buf.drain();
            assert_eq!(entries.len(), 3);
        }
    }

    #[test]
    fn test_backpressure_config_default() {
        let config = BackpressureConfig::default();
        assert_eq!(config.initial_spins, 10);
        assert_eq!(config.max_spins, 1000);
        assert_eq!(config.base_sleep_us, 1);
        assert_eq!(config.max_sleep_us, 1000);
    }

    #[test]
    fn test_backpressure_config_presets() {
        let low_latency = BackpressureConfig::low_latency();
        assert!(low_latency.initial_spins > BackpressureConfig::default().initial_spins);
        assert!(low_latency.max_sleep_us < BackpressureConfig::default().max_sleep_us);

        let high_throughput = BackpressureConfig::high_throughput();
        assert!(high_throughput.initial_spins < BackpressureConfig::default().initial_spins);
        assert!(high_throughput.max_sleep_us > BackpressureConfig::default().max_sleep_us);
    }

    #[test]
    fn test_ring_buffer_with_custom_backpressure() {
        let config = BackpressureConfig {
            initial_spins: 5,
            max_spins: 50,
            base_sleep_us: 10,
            max_sleep_us: 100,
        };
        let buf = WalRingBuffer::with_config(4, config);

        // Should work normally
        let entry = PendingEntry::new_async(LSN(1), vec![1, 2, 3]);
        assert!(buf.try_append(entry).is_ok());

        let entries = buf.drain();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn test_backpressure_exponential_spin() {
        // Create a buffer with very low spin limits to test backoff kicks in quickly
        let config = BackpressureConfig {
            initial_spins: 2,
            max_spins: 8, // 2 -> 4 -> 8 (3 rounds)
            base_sleep_us: 0,
            max_sleep_us: 0,
        };
        let buf = WalRingBuffer::with_config(2, config);

        // Fill the buffer
        buf.try_append(PendingEntry::new_async(LSN(1), vec![]))
            .unwrap();
        buf.try_append(PendingEntry::new_async(LSN(2), vec![]))
            .unwrap();

        // Next append should fail after exponential backoff
        let result = buf.try_append(PendingEntry::new_async(LSN(3), vec![]));
        assert!(result.is_err());
    }

    #[test]
    fn test_concurrent_append_and_drain() {
        use std::sync::{Barrier, atomic::AtomicBool};

        // Setup: Small buffer to force contention and wraps
        let buf = Arc::new(WalRingBuffer::new(16));
        let num_producers = 4;
        let items_per_producer = 1000;
        let total_items = num_producers * items_per_producer;

        let barrier = Arc::new(Barrier::new(num_producers + 1));
        let producers_done = Arc::new(AtomicBool::new(false));

        let mut handles = Vec::new();

        // Spawn producers
        for p in 0..num_producers {
            let buf = Arc::clone(&buf);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                for i in 0..items_per_producer {
                    let val = (p * items_per_producer + i) as u64;
                    let entry = PendingEntry::new_async(LSN(val), val.to_le_bytes().to_vec());
                    buf.append_blocking(entry).unwrap();
                }
            }));
        }

        // Spawn consumer
        let buf_clone = Arc::clone(&buf);
        let barrier_clone = Arc::clone(&barrier);
        let done_flag = Arc::clone(&producers_done);

        let consumer_handle = thread::spawn(move || {
            let mut drained_count = 0;
            let mut checksum = 0u64;

            barrier_clone.wait();

            while drained_count < total_items {
                let entries = buf_clone.drain();
                if entries.is_empty() {
                    // Check if producers are done when buffer is empty to avoid infinite loop
                    // if for some reason we missed items (though logic below expects total_items)
                    // This usage of done_flag is effectively just a liveness check/safety valve in this loop
                    if done_flag.load(Ordering::Acquire) && drained_count < total_items {
                        // In a real test we expect to get everything, so just yield.
                        // But we use the flag to silence the unused variable warning
                        // and logically it makes sense to check if we should stop.
                    }
                    thread::yield_now();
                    continue;
                }

                for entry in entries {
                    drained_count += 1;
                    // Verify data integrity
                    // Access data by reference since Drop implementation prevents moving fields
                    let val = u64::from_le_bytes(entry.data.as_slice().try_into().unwrap());
                    checksum = checksum.wrapping_add(val);
                }
            }
            (drained_count, checksum)
        });

        // Wait for producers
        for h in handles {
            h.join().unwrap();
        }
        producers_done.store(true, Ordering::Release);

        // Wait for consumer
        let (drained, checksum) = consumer_handle.join().unwrap();

        assert_eq!(drained, total_items);

        // Calculate expected checksum
        let expected_checksum = (0..total_items as u64).fold(0u64, |sum, i| sum.wrapping_add(i));
        assert_eq!(checksum, expected_checksum);
    }

    #[test]
    fn test_drop_safety() {
        let buf = WalRingBuffer::new(16);
        // Fill partially
        for i in 0..5 {
            buf.try_append(PendingEntry::new_async(LSN(i as u64), vec![]))
                .unwrap();
        }
        assert_eq!(buf.len_approx(), 5);
        // Drop should not panic
        drop(buf);
    }

    #[test]
    fn test_completion_notifier_multiple_waiters() {
        let notifier = Arc::new(CompletionNotifier::new());
        let handle = CompletionHandle(Arc::clone(&notifier));
        let num_waiters = 10;
        let mut handles = Vec::new();

        for _ in 0..num_waiters {
            let h = handle.clone();
            handles.push(thread::spawn(move || {
                h.wait().unwrap();
            }));
        }

        // Wait a bit to ensure they are all blocked
        thread::sleep(std::time::Duration::from_millis(10));

        // Notify
        notifier.notify_success();

        // Join all
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn test_ring_buffer_getters() {
        let buf = WalRingBuffer::new(1024);
        assert_eq!(buf.capacity(), 1024);
        assert!(!buf.is_closed());
        buf.close();
        assert!(buf.is_closed());
    }

    #[cfg(test)]
    impl WalRingBuffer {
        /// Helper to inject wraparound state for testing.
        ///
        /// This method is only available in test builds and allows tests to
        /// set up specific wraparound scenarios by directly manipulating the
        /// internal write/read positions and slot sequences.
        ///
        /// Needs `&mut self`, so no other thread can access the buffer. It uses
        /// `Ordering::Relaxed` and clears all slot entries.
        pub fn set_state_for_wraparound_test(&mut self, write_pos: u64, read_pos: u64) {
            // Set positions
            self.write_pos.store(write_pos, Ordering::Relaxed);
            self.read_pos.store(read_pos, Ordering::Relaxed);

            // Initialize slots to represent an empty buffer at this position.
            // For an empty buffer, each slot should be available for writing when
            // the write position reaches it.
            //
            // Key insight: For position P, slot[P % capacity] needs sequence == P
            // to be available for writing.
            //
            // We initialize the next `capacity` positions starting from write_pos,
            // ensuring proper handling of wraparound (e.g., u64::MAX -> 0).
            for i in 0..self.capacity {
                // Calculate the position that will write to this slot next
                let slot_pos = write_pos.wrapping_add(i as u64);

                // Determine which slot index this position maps to
                let slot_idx = (slot_pos % self.capacity as u64) as usize;

                // Make slot available for writing at its position
                self.slots[slot_idx]
                    .sequence
                    .store(slot_pos, Ordering::Relaxed);

                // Clear entries
                // SAFETY: `&mut self` gives exclusive access. No producer or
                // consumer can touch the slot during the reset.
                unsafe {
                    *self.slots[slot_idx].entry.get() = None;
                }
            }
        }
    }

    #[test]
    fn test_wraparound_append_no_panic() {
        // Test that appending near u64::MAX doesn't panic due to integer overflow
        let mut buf = WalRingBuffer::new(4);

        // Set write position to be just before u64::MAX
        let start_pos = u64::MAX - 2;
        buf.set_state_for_wraparound_test(start_pos, start_pos);

        // Appending should succeed and wrap around without panicking
        for i in 0..4 {
            let lsn = LSN(i);
            let entry = PendingEntry::new_async(lsn, vec![]);
            buf.try_append(entry)
                .expect("Append should not panic near wraparound");
        }

        // Verify write position has wrapped
        let expected_pos = start_pos.wrapping_add(4);
        assert_eq!(buf.write_pos.load(Ordering::Relaxed), expected_pos);
    }

    #[test]
    fn test_wraparound_drain_no_panic() {
        // Test that drain uses wrapping_add (no panic in debug mode)
        let mut buf = WalRingBuffer::new(4);

        // Set read position to be just before u64::MAX
        let start_pos = u64::MAX - 2;
        buf.set_state_for_wraparound_test(start_pos, start_pos);

        // Fill the buffer
        for i in 0..4 {
            let lsn = LSN(i);
            let entry = PendingEntry::new_async(lsn, vec![]);
            buf.try_append(entry).expect("Should append");
        }

        // Draining should succeed and wrap around without panicking
        let entries = buf.drain();
        assert_eq!(entries.len(), 4, "Should drain all entries near wraparound");

        // Verify read position has wrapped
        let expected_pos = start_pos.wrapping_add(4);
        assert_eq!(buf.read_pos.load(Ordering::Relaxed), expected_pos);
    }

    #[test]
    fn test_wraparound_logic() {
        // Test that wrapping arithmetic correctly handles sequence comparisons
        let capacity = 4;
        let mut buf = WalRingBuffer::new(capacity);

        // Set state to be near u64::MAX to force wraparound
        let start_pos = u64::MAX - (capacity as u64 / 2);
        buf.set_state_for_wraparound_test(start_pos, start_pos);

        // 1. Append `capacity` items, which should wrap around u64::MAX
        for i in 0..capacity {
            let lsn = LSN(i as u64);
            let entry = PendingEntry::new_async(lsn, vec![i as u8]);
            assert!(
                buf.try_append(entry).is_ok(),
                "Append should succeed when buffer has space"
            );
        }

        // 2. Buffer should now be full, next append should fail
        let full_entry = PendingEntry::new_async(LSN(capacity as u64), vec![]);
        assert!(
            buf.try_append(full_entry).is_err(),
            "Append should fail when buffer is full across wraparound"
        );

        // 3. Drain all `capacity` items, which should also wrap around
        let entries = buf.drain();
        assert_eq!(
            entries.len(),
            capacity,
            "Should drain all appended entries across wraparound"
        );
        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(entry.data, vec![i as u8]);
        }

        // 4. Buffer should be empty now
        assert!(
            buf.drain().is_empty(),
            "Buffer should be empty after draining"
        );

        // 5. Test one more append/drain cycle to ensure state is correct
        let final_entry = PendingEntry::new_async(LSN(100), vec![100]);
        assert!(buf.try_append(final_entry).is_ok());
        let final_drained = buf.drain();
        assert_eq!(final_drained.len(), 1);
        assert_eq!(final_drained[0].data, vec![100]);
    }

    #[test]
    fn test_havoc_ring_buffer_len_approx_wraparound() {
        // 👺 HAVOC: Trigger u64 wraparound to prove len_approx underflows and breaks.
        let capacity = 4;
        let mut buf = WalRingBuffer::new(capacity);

        // Simulate being near u64::MAX
        let start_pos = u64::MAX - 2;
        buf.set_state_for_wraparound_test(start_pos, start_pos);

        // Append 3 items. write_pos will wrap around.
        for i in 0..3 {
            buf.try_append(PendingEntry::new_async(LSN(i), vec![]))
                .unwrap();
        }

        // At this point:
        // read_pos = u64::MAX - 2
        // write_pos = (u64::MAX - 2) + 3 = u64::MAX + 1 = 0
        //
        // Using saturating_sub: 0.saturating_sub(u64::MAX - 2) == 0
        // BUT there are 3 items in the buffer!

        let len = buf.len_approx();
        assert_eq!(
            len, 3,
            "👺 HAVOC SUCCESS: len_approx() failed on wraparound! Expected 3, got {}",
            len
        );
    }

    #[test]
    #[should_panic(expected = "Ring buffer capacity must be > 0")]
    fn test_ring_buffer_zero_capacity() {
        let _ = WalRingBuffer::new(0);
    }

    #[test]
    #[should_panic(expected = "Invalid BackpressureConfig: \"max_spins must be >= initial_spins\"")]
    fn test_backpressure_invalid_config() {
        let config = BackpressureConfig {
            initial_spins: 100,
            max_spins: 10, // Invalid: max < initial
            base_sleep_us: 1,
            max_sleep_us: 10,
        };
        let _ = WalRingBuffer::with_config(1024, config);
    }

    // ── Issue #3798: bounded blocking append ─────────────────────────────
    //
    // A writer that blocks forever on a full ring buffer (because the flush
    // thread died) is indistinguishable from a hung process. These two tests
    // pin the contract: the deadline is honored, and the closed-buffer
    // semantics of BOTH entry points are unchanged.

    /// A full buffer with no consumer must hand the entry back once the
    /// caller's deadline elapses -- never block the writer forever.
    #[test]
    fn test_append_blocking_until_times_out_on_full_buffer() {
        use std::sync::mpsc;
        use std::time::Duration;

        // Capacity 2, filled to the brim, and deliberately never drained.
        let buf = Arc::new(WalRingBuffer::new(2));
        for i in 0..2 {
            buf.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
                .expect("filling a fresh capacity-2 buffer must succeed");
        }

        let (tx, rx) = mpsc::channel();
        let worker_buf = Arc::clone(&buf);
        // Detached on purpose: while the deadline is unenforced this worker
        // never returns, so the TEST must never join it -- the watchdog
        // recv_timeout below is what decides pass/fail.
        thread::spawn(move || {
            let entry = PendingEntry::new_async(LSN(99), vec![7, 7, 7]);
            let mut deadline = AppendDeadline::from_millis(100);
            let _ = tx.send(worker_buf.append_blocking_until(entry, &mut deadline));
        });

        let result = rx.recv_timeout(Duration::from_secs(5)).expect(
            "append_blocking_until(bounded deadline) never returned within 5s: a full ring \
             buffer with no consumer still blocks the writer forever (Issue #3798)",
        );

        let blocked = result.expect_err("append must not succeed against a full, undrained buffer");
        let AppendBlocked { entry, kind } = blocked;
        match kind {
            AppendBlockedKind::TimedOut { waited } => assert!(
                waited >= Duration::from_millis(100),
                "reported wait ({:?}) must cover the requested 100ms deadline",
                waited
            ),
            other => panic!("expected AppendBlockedKind::TimedOut, got {:?}", other),
        }
        assert_eq!(entry.lsn, LSN(99), "the entry must be handed back intact");
        assert_eq!(
            entry.data,
            vec![7, 7, 7],
            "the payload must be handed back intact"
        );
    }

    /// Regression guard (passes before AND after the bounded-append fix):
    /// a closed buffer is reported as `Closed` on the bounded entry point, and
    /// the legacy `append_blocking` keeps returning its legacy `Err(entry)`.
    #[test]
    fn test_append_blocking_preserves_closed_semantics() {
        let buf = WalRingBuffer::new(2);
        for i in 0..2 {
            buf.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
                .expect("filling a fresh capacity-2 buffer must succeed");
        }
        buf.close();

        let mut deadline = AppendDeadline::from_millis(100);
        let blocked = buf
            .append_blocking_until(PendingEntry::new_async(LSN(50), vec![1, 2]), &mut deadline)
            .expect_err("a closed buffer must refuse the append");
        assert!(
            matches!(blocked.kind, AppendBlockedKind::Closed),
            "a closed buffer must report Closed, not a timeout: {:?}",
            blocked.kind
        );
        assert_eq!(blocked.entry.lsn, LSN(50));
        assert_eq!(blocked.entry.data, vec![1, 2]);

        // Legacy entry point: unchanged signature, unchanged return value.
        let returned = buf
            .append_blocking(PendingEntry::new_async(LSN(51), vec![3]))
            .expect_err("a closed buffer must return the entry to the caller");
        assert_eq!(returned.lsn, LSN(51));
        assert_eq!(returned.data, vec![3]);
    }

    /// Closed beats TimedOut even when the deadline is ALREADY in the past.
    ///
    /// The precedence is only really discriminated by this case: with a
    /// deadline still in the future, a "check the cheap deadline first"
    /// refactor would pass the test above unchanged while turning every
    /// orderly shutdown into a spurious stall alarm.
    #[test]
    fn test_closed_beats_an_already_elapsed_deadline() {
        let buf = WalRingBuffer::new(2);
        for i in 0..2 {
            buf.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
                .expect("filling a fresh capacity-2 buffer must succeed");
        }
        buf.close();

        let mut spent = AppendDeadline::already_elapsed();
        let blocked = buf
            .append_blocking_until(PendingEntry::new_async(LSN(60), vec![9]), &mut spent)
            .expect_err("a closed buffer must refuse the append");
        assert!(
            matches!(blocked.kind, AppendBlockedKind::Closed),
            "shutdown is the permanent, actionable answer and must be reported even once the \
             deadline has run out, got: {:?}",
            blocked.kind
        );
        assert_eq!(blocked.entry.lsn, LSN(60));
    }

    /// An append that never has to wait must not read the clock.
    ///
    /// The deadline arms itself on the first blocked turn, so "did it arm?" is
    /// the observable proxy for "did the steady-state append pay for a bound
    /// it never used?" (Issue #3798 review round).
    #[test]
    fn test_deadline_is_not_armed_by_an_append_that_never_blocks() {
        let buf = WalRingBuffer::new(4);

        let mut deadline = AppendDeadline::from_millis(30_000);
        buf.append_blocking_until(PendingEntry::new_async(LSN(1), vec![1]), &mut deadline)
            .expect("an append into a buffer with room must succeed");
        assert!(
            !deadline.is_armed(),
            "the success fast path armed the deadline: it is paying for clock reads it never \
             uses"
        );

        // ...and it does arm once an append actually has to wait.
        let full = WalRingBuffer::new(2);
        for i in 0..2 {
            full.try_append(PendingEntry::new_async(LSN(10 + i), vec![i as u8]))
                .expect("filling a fresh capacity-2 buffer must succeed");
        }
        let mut bounded = AppendDeadline::from_millis(20);
        let _ = full.append_blocking_until(PendingEntry::new_async(LSN(3), vec![3]), &mut bounded);
        assert!(
            bounded.is_armed(),
            "a blocked append must arm the deadline, otherwise the reported wait is meaningless"
        );
    }

    /// Consecutive blocked entries sharing one deadline are ONE stall window.
    ///
    /// The structural form of the "shared across the batch" property: no
    /// wall-clock ceiling, just the arm count (Issue #3798 review round 2).
    #[test]
    fn test_shared_deadline_arms_once_across_a_no_progress_sequence() {
        let full = WalRingBuffer::new(2);
        for i in 0..2 {
            full.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
                .expect("filling a fresh capacity-2 buffer must succeed");
        }

        let mut deadline = AppendDeadline::from_millis(20);
        for i in 0..4u64 {
            let blocked = full
                .append_blocking_until(
                    PendingEntry::new_async(LSN(100 + i), vec![9]),
                    &mut deadline,
                )
                .expect_err("nothing drains this buffer, so every attempt must be refused");
            assert!(matches!(blocked.kind, AppendBlockedKind::TimedOut { .. }));
        }

        assert_eq!(
            deadline.arm_count(),
            1,
            "a sequence with no progress between attempts must share one stall window, not \
             re-arm per entry"
        );
    }

    /// Progress restarts the stall window, so a slow-but-draining consumer
    /// never trips the bound.
    ///
    /// This is the semantic the bound exists for: it detects "nothing drained
    /// this for `bound`", not "this call took longer than `bound`".
    #[test]
    fn test_note_progress_restarts_the_stall_window() {
        let buf = WalRingBuffer::new(2);
        let mut deadline = AppendDeadline::from_millis(20);

        // Fill it, then block once so the window is armed.
        for i in 0..2 {
            buf.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
                .expect("filling a fresh capacity-2 buffer must succeed");
        }
        let _ = buf.append_blocking_until(PendingEntry::new_async(LSN(70), vec![7]), &mut deadline);
        assert_eq!(deadline.arm_count(), 1, "the first stall must arm once");
        assert!(deadline.is_armed());

        // A placed entry ends the window...
        drop(buf.drain());
        buf.append_blocking_until(PendingEntry::new_async(LSN(71), vec![7]), &mut deadline)
            .expect("a drained buffer has room");
        deadline.note_progress();
        assert!(
            !deadline.is_armed(),
            "progress must close the stall window, otherwise a slow bulk import is judged \
             against the clock of its very first stall"
        );

        // ...and the next stall opens a fresh one.
        buf.try_append(PendingEntry::new_async(LSN(72), vec![7]))
            .expect("one slot is still free");
        let _ = buf.append_blocking_until(PendingEntry::new_async(LSN(73), vec![7]), &mut deadline);
        assert_eq!(
            deadline.arm_count(),
            2,
            "the stall after progress must be measured from its own start"
        );
    }

    /// An absurd configured bound must never panic the write path.
    ///
    /// `Instant + Duration` PANICS on overflow, and `max_append_block_ms` is a
    /// `u64` an operator can set to anything. A misconfigured number crashing
    /// a writer would be strictly worse than the stall it guards against
    /// (Issue #3798 review round 2).
    ///
    /// Whether `u64::MAX` ms actually overflows is platform-dependent (a
    /// Linux `Instant` has decades of headroom past it; a tick-counter one
    /// does not), so the portable contract is asserted instead: asking for the
    /// limit must not panic, and the answer must be either "unbounded" or a
    /// limit far enough out to behave as one.
    #[test]
    fn test_absurd_bound_is_treated_as_unbounded_instead_of_panicking() {
        let mut absurd = AppendDeadline::from_millis(u64::MAX);
        if let Some(limit) = absurd.limit() {
            assert!(
                limit
                    > std::time::Instant::now()
                        .checked_add(std::time::Duration::from_secs(3600))
                        .expect("an hour of headroom is representable everywhere"),
                "a representable absurd bound must still be effectively unbounded"
            );
        }

        // ...and it behaves that way against a real buffer: the append waits
        // for the drain rather than dying on an overflowing add.
        let buf = Arc::new(WalRingBuffer::new(2));
        for i in 0..2 {
            buf.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
                .expect("filling a fresh capacity-2 buffer must succeed");
        }

        let drainer = Arc::clone(&buf);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(drainer.drain());
        });

        let mut deadline = AppendDeadline::from_millis(u64::MAX);
        buf.append_blocking_until(PendingEntry::new_async(LSN(80), vec![8]), &mut deadline)
            .expect("an absurd bound must block until room appears, not panic or time out");
        handle.join().expect("drainer panicked");
    }

    #[test]
    #[should_panic(
        expected = "Invalid BackpressureConfig: \"initial_spins must be > 0 to prevent infinite spin loops\""
    )]
    fn test_backpressure_zero_initial_spins() {
        let config = BackpressureConfig {
            initial_spins: 0, // Invalid
            max_spins: 10,
            base_sleep_us: 1,
            max_sleep_us: 10,
        };
        let _ = WalRingBuffer::with_config(1024, config);
    }
}

#[cfg(test)]
mod sentry_tests {
    use super::*;

    #[test]
    fn test_sentry_dropped_entry_notifies_error() {
        // 🛡️ Sentry: Verify that dropping a PendingEntry notifies the waiter with an error.
        // This prevents deadlocks if an entry is dropped (e.g. on full buffer or panic)
        // while a thread is waiting for sync persistence.

        let (entry, handle) = PendingEntry::new_sync(LSN(100), vec![]);

        // Ensure initially pending
        assert!(!handle.is_complete(), "Handle should be pending initially");

        // Drop the entry immediately without flushing
        drop(entry);

        // The handle should report an error because the entry was dropped before completion
        // If this fails (handle remains pending), it means we have a deadlock risk
        assert!(
            handle.is_complete(),
            "Handle should be complete (error) after entry drop"
        );

        let result = handle.wait();
        assert!(result.is_err(), "Handle should return error");
        let err = result.unwrap_err();
        assert!(
            err.contains("PendingEntry dropped"),
            "Error should mention dropped entry"
        );
    }

    #[test]
    fn test_buffer_drop_notifies_waiters() {
        // 🛡️ Sentry: Verify that dropping the WalRingBuffer (e.g. during shutdown or panic)
        // correctly drops all pending entries, which in turn triggers their error notification.
        // This ensures no threads are left hanging waiting for a flush that will never happen.

        let buf = WalRingBuffer::new(16);
        let (entry, handle) = PendingEntry::new_sync(LSN(100), vec![]);

        // Append entry to buffer
        buf.try_append(entry).expect("Append should succeed");

        // Verify it hasn't been flushed/completed yet
        assert!(!handle.is_complete());

        // Drop the buffer. The entry is inside.
        // This simulates a shutdown or crash where the buffer is destroyed before flush.
        drop(buf);

        // The handle MUST return an error. If it blocks or returns Ok, we have a problem.
        let result = handle.wait();
        assert!(
            result.is_err(),
            "Waiter should be notified of error on buffer drop"
        );

        let err = result.unwrap_err();
        assert!(
            err.contains("PendingEntry dropped"),
            "Error should identify that entry was dropped"
        );
    }

    #[test]
    fn test_drain_stops_at_gap() {
        // 🛡️ Sentry: Verify that drain() strictly adheres to sequence numbers and stops
        // at the first gap. This ensures we never flush entries out of order.
        //
        // Scenario:
        // - Buffer capacity 4
        // - Write Pos 2 (expecting Slot 0 and Slot 1 to be filled)
        // - Slot 1 is READY (seq updated)
        // - Slot 0 is NOT READY (seq not updated)
        //
        // Outcome:
        // - drain() should see Slot 0 is not ready and return NOTHING.
        // - It must NOT skip Slot 0 and return Slot 1.

        let mut buf = WalRingBuffer::new(4);

        // Initialize state: write_pos=2, read_pos=0.
        // set_state_for_wraparound_test initializes slots starting from write_pos.
        // For write_pos=2:
        // - Slot 2 (pos 2): seq 2
        // - Slot 3 (pos 3): seq 3
        // - Slot 0 (pos 4): seq 4
        // - Slot 1 (pos 5): seq 5
        buf.set_state_for_wraparound_test(2, 0);

        // Manually overwrite Slot 0 to simulate a GAP (write started but not ready).
        // For read_pos=0, expected_seq is 1.
        // We set seq=0 (initial state), so 0 < 1. This is a true "behind" gap.
        buf.slots[0].sequence.store(0, Ordering::Relaxed);
        let (entry0, _) = PendingEntry::new_sync(LSN(0), vec![0]);
        // SAFETY: single-threaded test; no producer or consumer is running, so the access is unique.
        unsafe {
            *buf.slots[0].entry.get() = Some(entry0);
        }

        // Manually overwrite Slot 1 to simulate READY (write completed).
        // For read_pos=1, expected_seq is 2.
        // We set seq=2 (ready state).
        buf.slots[1].sequence.store(2, Ordering::Relaxed);
        let (entry1, _) = PendingEntry::new_sync(LSN(1), vec![1]);
        // SAFETY: single-threaded test; no producer or consumer is running, so the access is unique.
        unsafe {
            *buf.slots[1].entry.get() = Some(entry1);
        }

        // Attempt drain
        let drained = buf.drain();

        // 🛡️ CRITICAL ASSERTION: Must be empty!
        // If it returns [entry1], we have violated ordering guarantees.
        // drain() should see Slot 0's seq(0) != expected(1) and stop.
        assert!(
            drained.is_empty(),
            "Drain must stop at gap (slot 0) even if subsequent slots (slot 1) are ready"
        );

        // Now "fix" the gap by marking Slot 0 as READY.
        // Position 0. Ready sequence = 0 + 1 = 1.
        buf.slots[0].sequence.store(1, Ordering::Relaxed);

        // Attempt drain again
        let drained_retry = buf.drain();

        // Should now get both entries in order
        assert_eq!(
            drained_retry.len(),
            2,
            "Should drain both entries after gap is filled"
        );
        assert_eq!(drained_retry[0].lsn, LSN(0));
        assert_eq!(drained_retry[1].lsn, LSN(1));
    }

    #[test]
    fn test_wraparound_boundary_check() {
        // 🛡️ Sentry: Verify try_append logic exactly at the u64::MAX boundary.
        // Specifically check the logic `distance_behind <= capacity`.

        let capacity = 4;
        let mut buf = WalRingBuffer::new(capacity);

        // Set state to u64::MAX.
        // We want write_pos = u64::MAX.
        let boundary = u64::MAX;
        buf.set_state_for_wraparound_test(boundary, boundary);

        // Slot for boundary (u64::MAX) is index 3.
        let slot_idx = (boundary % capacity as u64) as usize; // 3

        // Case 1: Simulate "Buffer Full" at boundary.
        // We want try_append to hit the `distance_behind` check and fail.
        // expected_seq = boundary (MAX).
        // We set current_seq to simulate it holding data from previous cycle (MAX - capacity + 1).
        // distance_behind = MAX - (MAX - 4 + 1) = 3.
        // 0 < 3 <= 4. Condition met -> Return Err.
        let busy_seq = boundary.wrapping_sub(capacity as u64).wrapping_add(1);
        buf.slots[slot_idx]
            .sequence
            .store(busy_seq, Ordering::Relaxed);

        let entry_fail = PendingEntry::new_async(LSN(1), vec![]);
        let result = buf.try_append(entry_fail);
        assert!(
            result.is_err(),
            "Should return error when buffer is full at boundary"
        );

        // Case 2: Simulate "Available" at boundary.
        // We set current_seq = boundary (MAX).
        // Condition `current_seq == expected_seq` -> Success.
        buf.slots[slot_idx]
            .sequence
            .store(boundary, Ordering::Relaxed);

        let entry_ok = PendingEntry::new_async(LSN(1), vec![]);
        assert!(
            buf.try_append(entry_ok).is_ok(),
            "Should append successfully when slot is available at boundary"
        );

        // New write_pos should be 0 (u64::MAX + 1 wrapped).
        assert_eq!(buf.write_pos.load(Ordering::Relaxed), 0);

        // Check the slot state updated correctly.
        // Logic: store(expected_seq.wrapping_add(1)) -> MAX + 1 -> 0.
        let seq = buf.slots[slot_idx].sequence.load(Ordering::Relaxed);
        assert_eq!(seq, 0, "Sequence should wrap to 0 after write at boundary");
    }
}
