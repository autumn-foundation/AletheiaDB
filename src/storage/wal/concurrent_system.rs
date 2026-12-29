//! Unified Concurrent WAL System.
//!
//! This module provides [`ConcurrentWalSystem`], which combines the concurrent
//! WAL striped architecture with the flush coordinator into a single, cohesive
//! component that can be used as a drop-in replacement for the old `WriteAheadLog`.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────┐
//! │                    ConcurrentWalSystem                           │
//! │                                                                  │
//! │  ┌──────────────────────┐    ┌─────────────────────────────┐   │
//! │  │    ConcurrentWal     │    │     FlushCoordinator        │   │
//! │  │  (Striped Buffers)   │───▶│   (Segment Management)      │   │
//! │  └──────────────────────┘    └─────────────────────────────┘   │
//! │                                                                  │
//! │  ┌──────────────────────────────────────────────────────────┐  │
//! │  │                   Background Flush Thread                  │  │
//! │  │  - Drains stripes periodically                            │  │
//! │  │  - Writes to segment files                                │  │
//! │  │  - Notifies completion handles                            │  │
//! │  └──────────────────────────────────────────────────────────┘  │
//! └─────────────────────────────────────────────────────────────────┘
//! ```
//!
//! # Usage
//!
//! ```ignore
//! use aletheiadb::storage::wal::concurrent_system::{ConcurrentWalSystem, ConcurrentWalSystemConfig};
//!
//! let config = ConcurrentWalSystemConfig::new("data/wal");
//! let wal = ConcurrentWalSystem::new(config)?;
//!
//! // Async append (returns immediately)
//! let lsn = wal.append_async(operation)?;
//!
//! // Sync append (waits for durability)
//! let lsn = wal.append_sync(operation)?;
//!
//! // Shutdown gracefully
//! wal.shutdown();
//! ```

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use arc_swap::ArcSwapOption;

use super::concurrent::{ConcurrentWal, ConcurrentWalConfig, DEFAULT_MAX_APPEND_BLOCK_MS};
use super::flush_coordinator::{FlushCoordinator, FlushCoordinatorConfig, FlushStats};
use super::group_commit::{DEFAULT_ACQUIRE_TIMEOUT_MS, GroupCommitConfig, GroupCommitCoordinator};
use super::monotonic_micros;
use super::writer_lock::WriterSite;
use super::{LSN, WalOperation};
use crate::core::error::{Error, Result, StorageError, WalDrainer};
use crate::storage::dir_lock::DirLock;
use crate::storage::wal::DurabilityMode;

/// Outcome of [`ConcurrentWalSystem::append_abort_record`] (Issue #3799).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AbortRecordOutcome {
    /// The abort record is durable. Recovery will not replay the band.
    Durable,
    /// The abort record is not confirmed durable. The text says why. The band
    /// can still replay at recovery.
    NotConfirmed(String),
}

/// Configuration for the concurrent WAL system.
#[derive(Clone)]
pub struct ConcurrentWalSystemConfig {
    /// WAL directory path.
    pub wal_dir: PathBuf,
    /// Number of stripes (should be power of 2).
    pub num_stripes: usize,
    /// Ring buffer capacity per stripe.
    pub stripe_capacity: usize,
    /// Maximum segment size in bytes before rotation.
    pub segment_size: usize,
    /// Number of segments to retain.
    pub segments_to_retain: usize,
    /// Flush interval in milliseconds.
    pub flush_interval_ms: u64,
    /// Durability mode.
    pub durability_mode: DurabilityMode,
    /// Write buffer size for segment files.
    pub write_buffer_size: usize,
    /// Optional cipher for WAL entry encryption.
    ///
    /// When set, entries are encrypted before writing to disk and segments
    /// use version 2 format. Passed through to `FlushCoordinatorConfig`.
    pub wal_cipher: Option<Arc<dyn crate::encryption::cipher::Cipher>>,
    /// Optional provisioned WAL key version (Issue #488 version-provisioning).
    ///
    /// When set alongside `wal_cipher`, the WAL keyring is built at this version
    /// (via [`WalKeyring::single_versioned`]) instead of the hard-coded
    /// [`INITIAL_WAL_KEY_VERSION`], so a rotate-then-reopen stamps and reports
    /// the real on-disk version. `None` (the default) reproduces prior behavior
    /// exactly. Ignored when `wal_cipher` is `None` (a plaintext WAL has no
    /// keyring).
    pub wal_key_version: Option<u32>,
    /// Recovery policy for a crash-torn trailing entry (Issue #3433).
    ///
    /// When `true` (the default), [`ConcurrentWalSystem::read_from`] tolerates
    /// an undecodable trailing entry in the final WAL segment during replay;
    /// when `false`, any parse failure hard-errors (fail-stop recovery). See
    /// [`crate::config::WalConfig::tolerate_torn_tail`].
    pub tolerate_torn_tail: bool,
    /// Maximum time (milliseconds) a writer blocks on a full ring buffer
    /// before failing with a diagnosable error (Issue #3798).
    ///
    /// `0` means unbounded (legacy behavior: block forever). Plumbed straight
    /// through to [`ConcurrentWalConfig::max_append_block_ms`]; default
    /// [`DEFAULT_MAX_APPEND_BLOCK_MS`].
    pub max_append_block_ms: u64,
    /// Bound (milliseconds) on acquiring the group-commit coordinator's state
    /// mutex (Issue #3798) and on a foreground wait for the segment writer
    /// lock (Issue #3804).
    ///
    /// `0` means unbounded (legacy `Mutex::lock`). Plumbed through to
    /// [`GroupCommitConfig::acquire_timeout_ms`] (GroupCommit, AsyncBatched
    /// only) and to [`FlushCoordinatorConfig::writer_acquire_timeout_ms`]
    /// (all modes). Default [`DEFAULT_ACQUIRE_TIMEOUT_MS`].
    pub acquire_timeout_ms: u64,
}

impl std::fmt::Debug for ConcurrentWalSystemConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConcurrentWalSystemConfig")
            .field("wal_dir", &self.wal_dir)
            .field("num_stripes", &self.num_stripes)
            .field("stripe_capacity", &self.stripe_capacity)
            .field("segment_size", &self.segment_size)
            .field("segments_to_retain", &self.segments_to_retain)
            .field("flush_interval_ms", &self.flush_interval_ms)
            .field("durability_mode", &self.durability_mode)
            .field("write_buffer_size", &self.write_buffer_size)
            .field(
                "wal_cipher",
                &self.wal_cipher.as_ref().map(|c| c.algorithm_name()),
            )
            .field("wal_key_version", &self.wal_key_version)
            .field("tolerate_torn_tail", &self.tolerate_torn_tail)
            .field("max_append_block_ms", &self.max_append_block_ms)
            .field("acquire_timeout_ms", &self.acquire_timeout_ms)
            .finish()
    }
}

impl Default for ConcurrentWalSystemConfig {
    fn default() -> Self {
        Self {
            wal_dir: PathBuf::from("data/wal"),
            num_stripes: 16,
            stripe_capacity: 1024,
            segment_size: 64 * 1024 * 1024, // 64 MB
            segments_to_retain: 10,
            flush_interval_ms: 10,
            durability_mode: DurabilityMode::Synchronous,
            write_buffer_size: 64 * 1024, // 64 KB
            wal_cipher: None,
            wal_key_version: None,
            tolerate_torn_tail: true,
            max_append_block_ms: DEFAULT_MAX_APPEND_BLOCK_MS,
            acquire_timeout_ms: DEFAULT_ACQUIRE_TIMEOUT_MS,
        }
    }
}

impl ConcurrentWalSystemConfig {
    /// Create a new config with the specified WAL directory.
    pub fn new(wal_dir: impl Into<PathBuf>) -> Self {
        Self {
            wal_dir: wal_dir.into(),
            ..Default::default()
        }
    }

    /// Set the durability mode.
    pub fn with_durability_mode(mut self, mode: DurabilityMode) -> Self {
        self.durability_mode = mode;
        self
    }

    /// Set the number of stripes.
    pub fn with_num_stripes(mut self, num_stripes: usize) -> Self {
        self.num_stripes = num_stripes.next_power_of_two();
        self
    }

    /// Set the flush interval in milliseconds.
    pub fn with_flush_interval_ms(mut self, ms: u64) -> Self {
        self.flush_interval_ms = ms;
        self
    }

    /// Set the bound on blocking appends in milliseconds (Issue #3798).
    ///
    /// `0` disables the bound (legacy unbounded blocking).
    pub fn with_max_append_block_ms(mut self, ms: u64) -> Self {
        self.max_append_block_ms = ms;
        self
    }

    /// Set the bound on acquiring the group-commit state mutex, in
    /// milliseconds (Issue #3798).
    ///
    /// `0` disables the bound (legacy unbounded acquisition).
    pub fn with_acquire_timeout_ms(mut self, ms: u64) -> Self {
        self.acquire_timeout_ms = ms;
        self
    }
}

/// Signal for waking up the flush thread when batch is full.
struct FlushNotifier {
    /// Lock for condvar.
    lock: Mutex<bool>,
    /// Condvar to signal immediate flush.
    condvar: Condvar,
}

impl FlushNotifier {
    fn new() -> Self {
        Self {
            lock: Mutex::new(false),
            condvar: Condvar::new(),
        }
    }

    /// Signal the flush thread to wake up immediately.
    fn notify(&self) {
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        self.condvar.notify_one();
    }

    /// Wait for a signal or timeout, returns true if signaled.
    fn wait_timeout(&self, duration: Duration) -> bool {
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());

        // Check if already signaled before waiting.
        // This handles the race where notify() is called before we enter wait_timeout().
        if *guard {
            *guard = false; // Reset signal
            return true;
        }

        let (new_guard, result) = self
            .condvar
            .wait_timeout(guard, duration)
            .unwrap_or_else(|e| e.into_inner());
        guard = new_guard;

        let was_signaled = *guard && !result.timed_out();
        *guard = false; // Reset signal
        was_signaled
    }
}

/// Threshold for consecutive flush errors before logging a critical warning.
const FLUSH_ERROR_WARNING_THRESHOLD: u64 = 3;

/// Floor for the heartbeat staleness threshold (Issue #3798). Even a very
/// short flush interval gets at least this much slack before the flush thread
/// is judged stalled, so a scheduling hiccup never reads as a dead flusher.
///
/// Five seconds, not one: at the default intervals (1ms for GroupCommit, 10ms
/// otherwise) the floor IS the threshold, and a single slow fsync, a heavily oversubscribed CI runner, or
/// a `cargo llvm-cov` run can starve a background thread for well over a
/// second. A stalled flusher stays stalled, so waiting a few seconds longer to
/// say so costs nothing, while a false "unhealthy" costs an operator a page.
const MIN_HEARTBEAT_STALENESS: Duration = Duration::from_secs(5);

/// How long the flush heartbeat may go unchanged before the WAL is considered
/// unhealthy (Issue #3798): ten flush intervals, floored at
/// [`MIN_HEARTBEAT_STALENESS`].
///
/// Pure function of the configured interval so it can be reasoned about (and
/// tested) without spawning a flush thread.
fn heartbeat_staleness_threshold(flush_interval: Duration) -> Duration {
    (flush_interval * 10).max(MIN_HEARTBEAT_STALENESS)
}

// ---- flush-thread path: begin ----
//
// Everything between this marker and the matching end marker runs ON the
// background flush thread. A panic here kills the only consumer of the ring
// buffers, which is the #3798 stall itself, so the source guard
// `test_no_panicking_constructs_on_flush_thread_path` scans these regions for
// panicking constructs. Move the markers only together with the code.

/// Report a flush-thread error without ever panicking (Issue #3798).
///
/// A thin alias for the shared [`super::log_wal_diagnostic`], which carries
/// the EPIPE rationale for both this path and the group-commit lock
/// diagnostics (Issue #3798 review round 2). It stays a named function so the
/// call sites below read as flush-thread reporting rather than as generic
/// logging.
fn log_flush_error(message: &str) {
    super::log_wal_diagnostic(message);
}

/// Epoch hand-off shared by the flusher and the foreground drains
/// (Issue #3908).
///
/// The caller that drains the ring owns the epoch of the drained entries. It
/// calls `start_flush`, then `finish_flush`. The flusher, `flush()`, and the
/// key-rotation seal all use this one value. A failed write then fails every
/// transaction that was drained.
///
/// The two queues are leaf mutexes. No call is made while one is held.
struct EpochHandoff {
    group_commit: Option<Arc<GroupCommitCoordinator>>,
    /// Epochs that `start_flush` opened but `finish_flush` could not close,
    /// oldest first. The flusher retries them at the top of every cycle
    /// (Issue #3798).
    ///
    /// A dropped epoch freezes the durability frontier for good.
    /// `finish_flush` advances `flushed_epoch` only over a contiguous run.
    /// The outcome is `None` (success) or `Some(message)` (failure), because
    /// `Error` is not `Clone`. A queue never discards a failed outcome
    /// (Issue #3798 round 2).
    pending_finishes: Mutex<VecDeque<(u64, Option<String>)>>,
    /// A failure whose epoch could not be opened. The next epoch that opens
    /// covers the same transactions, so it carries the failure. The first
    /// failure wins (Issue #3798 round 2).
    carried_failure: Mutex<Option<String>>,
}

impl EpochHandoff {
    fn new(group_commit: Option<Arc<GroupCommitCoordinator>>) -> Self {
        Self {
            group_commit,
            pending_finishes: Mutex::new(VecDeque::new()),
            carried_failure: Mutex::new(None),
        }
    }

    /// Open the epoch for entries just drained.
    ///
    /// Call under the membership lock, right after the drain, so the two are
    /// one step (Issue #3805). Returns `Ok(None)` without a coordinator
    /// (Async mode). On `Err` no epoch opened: pass the outcome to
    /// [`Self::carry`].
    fn open(&self) -> Result<Option<u64>> {
        match self.group_commit.as_ref() {
            Some(gc) => gc.start_flush().map(Some),
            None => Ok(None),
        }
    }

    /// Deliver `outcome` to `epoch`, with any carried failure folded in.
    ///
    /// A refused `finish_flush` is queued, never dropped. Returns the
    /// refusal and the new queue depth so the caller can report it.
    fn finish(&self, epoch: u64, outcome: Result<()>) -> Option<(Error, usize)> {
        let gc = self.group_commit.as_ref()?;
        let carried = self
            .carried_failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let outcome = match (carried, outcome) {
            (None, outcome) => outcome,
            (Some(earlier), Ok(())) => Err(Error::other(earlier)),
            (Some(earlier), Err(current)) => {
                Err(Error::other(format!("{earlier}; and then {current}")))
            }
        };
        let stored = outcome.as_ref().err().map(|e| e.to_string());
        match gc.finish_flush(epoch, outcome) {
            Ok(()) => None,
            Err(err) => {
                let mut queue = self
                    .pending_finishes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                queue.push_back((epoch, stored));
                Some((err, queue.len()))
            }
        }
    }

    /// Keep a failure for the next epoch that opens. A success carries
    /// nothing.
    fn carry(&self, outcome: &Result<()>) {
        if let Err(e) = outcome {
            let mut carried = self
                .carried_failure
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if carried.is_none() {
                *carried = Some(e.to_string());
            }
        }
    }

    /// The oldest epoch that still needs `finish_flush`.
    fn front_pending(&self) -> Option<(u64, Option<String>)> {
        self.pending_finishes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .front()
            .cloned()
    }

    fn pop_pending(&self) {
        self.pending_finishes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
    }
}

/// Helper struct to encapsulate background flush logic.
struct BackgroundFlusher {
    wal: Arc<ConcurrentWal>,
    coordinator: Arc<FlushCoordinator>,
    shutdown: Arc<AtomicBool>,
    flush_notifier: Arc<FlushNotifier>,
    group_commit: Option<Arc<GroupCommitCoordinator>>,
    error_counter: Arc<AtomicU64>,
    interval: Duration,
    sync_on_flush: bool,
    /// Completed loop iterations, published so callers can prove this thread
    /// is still alive (Issue #3798).
    flush_heartbeat: Arc<AtomicU64>,
    /// Monotonic micros of the most recent heartbeat (Issue #3798).
    last_beat_micros: Arc<AtomicU64>,
    /// Non-poison coordinator errors survived instead of dying (Issue #3798).
    flush_cycle_errors: Arc<AtomicU64>,
    /// Test-only error injection for the flush cycle (Issue #3798). Held
    /// unconditionally so construction is cfg-uniform; only consulted under
    /// `#[cfg(test)]`.
    #[allow(dead_code)]
    test_inject_cycle_error: Arc<AtomicBool>,
    /// Epoch hand-off state, shared with foreground drains (Issue #3908).
    epochs: Arc<EpochHandoff>,
    /// Membership lock shared with [`ConcurrentWalSystem`] (Issue #3805).
    ///
    /// Held across `drain_all` + `start_flush` in every flush cycle, so a
    /// transaction's append→register cannot land between the drain and the
    /// epoch attribution. The I/O and `finish_flush` stay outside the lock.
    commit_membership: Arc<Mutex<()>>,
    /// Test-only: runs after a cycle drains the ring and before it writes,
    /// with the number of entries drained. Lets a test hold a cycle at that
    /// point.
    #[cfg(test)]
    test_after_drain: Option<Arc<dyn Fn(usize) + Send + Sync>>,
}

/// How many un-finished epochs the flusher will hold before it stops trying
/// (Issue #3798 review round 2).
///
/// Reaching this depth means `finish_flush` has been refused on ~1024
/// consecutive cycles — the coordinator lock has been unusable for minutes and
/// no waiter has been released in all that time. Neither of the alternatives
/// is defensible: dropping the oldest entry silently destroys the durability
/// outcome this queue exists to preserve, and growing without bound converts a
/// wedged lock into an OOM. So the flusher fails fast the same way a poisoned
/// coordinator lock does, with a message that names the real fault.
const MAX_PENDING_FINISHES: usize = 1024;

impl BackgroundFlusher {
    fn run(&self) {
        while !self.shutdown.load(Ordering::Relaxed) {
            self.perform_flush_cycle();
            // Publish liveness once per COMPLETED cycle, before parking
            // (Issue #3798). Bumping here and not after the wait is what makes
            // a wedged flusher observable: a thread asleep in `wait_timeout`
            // for an hour stops publishing, so its heartbeat goes stale while
            // a healthy flusher's advances every interval.
            self.flush_heartbeat.fetch_add(1, Ordering::Relaxed);
            self.last_beat_micros
                .store(monotonic_micros(), Ordering::Relaxed);
            // Wait for flush interval OR immediate signal (batch full)
            self.flush_notifier.wait_timeout(self.interval);
        }
        self.perform_final_flush();
    }

    /// React to a `GroupCommitCoordinator` error raised on the flush thread
    /// (Issue #3798).
    ///
    /// LOCK POISONING: a poisoned coordinator lock means a thread died holding
    /// it and the system is unrecoverable; failing fast is correct, because
    /// continuing would leave waiting transactions hanging indefinitely.
    ///
    /// EVERY OTHER ERROR is transient. Tearing the flush thread down over one
    /// is what converts a momentary coordinator hiccup into a permanent stall:
    /// nothing drains the ring buffers afterwards, so writers pile up behind a
    /// full buffer forever. Count it, log it, skip this cycle, and let the next
    /// interval retry; waiters remain protected by `wait_for_flush`'s own
    /// timeout.
    ///
    /// "Let the next interval retry" is only true because the errors that are
    /// NOT self-healing are retained rather than skipped: a `finish_flush`
    /// that leaves an epoch open is queued and re-driven by
    /// [`Self::drain_pending_finishes`] (skipping it would freeze the
    /// durability frontier for the life of the process), and a failing
    /// *outcome* whose `start_flush` was refused is carried to the next epoch
    /// that opens (skipping it would report a lost transaction as durable).
    fn note_cycle_error(&self, what: &str, err: &Error) {
        if let Error::Storage(StorageError::LockPoisoned { .. }) = err {
            panic!(
                "GroupCommitCoordinator lock poisoned - flush thread cannot continue \
                 (while {what}: {err})"
            );
        }

        self.flush_cycle_errors.fetch_add(1, Ordering::Relaxed);
        log_flush_error(&format!(
            "WAL flush cycle skipped: {what} failed ({err}); retrying next interval"
        ));
    }

    /// Retry every `finish_flush` a previous cycle could not deliver, oldest
    /// first.
    ///
    /// Runs FIRST in every cycle: the coordinator advances its durability
    /// frontier only over a contiguous epoch run, so a stranded epoch must
    /// land before the frontier can climb past it. Draining stops at the first
    /// entry that still fails, which preserves FIFO order — a later epoch must
    /// never be delivered while an older one is still queued behind it, or the
    /// queue would reorder outcomes relative to the epochs they belong to.
    ///
    /// WHY THIS IS SOUND (verified by reading `GroupCommitCoordinator::
    /// finish_flush`, not assumed):
    ///
    /// 1. **Late/out-of-order completion is already handled.** `finish_flush`
    ///    inserts the epoch into a `completed_epochs` `BTreeSet` and then
    ///    advances `flushed_epoch` only over the contiguous run starting at
    ///    `flushed_epoch + 1`. Finishing 6 before 5 therefore parks 6 in the
    ///    set until 5 lands, at which point both are released in one sweep.
    /// 2. **An error is recorded against ITS OWN epoch.** `finish_flush`
    ///    pushes `(epoch, message)` onto `recent_errors`, and `wait_for_flush`
    ///    scans that list for its own epoch number. Arrival order does not
    ///    enter into either side, so deferring delivery never misattributes an
    ///    outcome to a different epoch than the one it came from.
    ///
    /// SCOPE OF THAT GUARANTEE — it is about *epoch* attribution, not about
    /// which transactions an epoch's entries belong to. A transaction is a
    /// member of the epoch it REGISTERS into, and the membership lock (Issue
    /// #3805) is what keeps that aligned with flush membership: the
    /// write-transaction path holds it across append→register
    /// (`append_batch_and_commit`), and the flusher holds it across
    /// drain→`start_flush` (`drain_and_open_epoch`), so a cycle can no longer
    /// land inside the append→register window and drain a frame into epoch
    /// `X` while its transaction registers into `X + 1`. See
    /// `ConcurrentWalSystem::commit`'s "Race Condition Handling" for the full
    /// statement.
    ///
    /// `flush()` and the key-rotation seal use the same protocol through
    /// `drain_ring_and_open_epoch` (Issue #3908). They only push to the back of
    /// the queue. Only the flusher pops it. `finish_flush` accepts late epochs,
    /// so a retry is safe.
    ///
    /// Returns `true` when nothing is outstanding any more.
    fn drain_pending_finishes(&self) -> bool {
        let Some(gc) = self.group_commit.as_ref() else {
            return true;
        };

        loop {
            // `front_pending` frees its lock on return. `note_cycle_error` can
            // panic, so no lock may be held across it.
            let Some((epoch, stored)) = self.epochs.front_pending() else {
                return true;
            };

            let outcome = match &stored {
                None => Ok(()),
                Some(message) => Err(crate::core::error::Error::other(message.clone())),
            };
            match gc.finish_flush(epoch, outcome) {
                Ok(()) => {
                    self.epochs.pop_pending();
                }
                Err(err) => {
                    self.note_cycle_error("retrying the deferred group-commit finish_flush", &err);
                    return false;
                }
            }
        }
    }

    /// Advance the group-commit epoch for this cycle and hand `outcome` to its
    /// waiters.
    ///
    /// Split into explicit `start_flush` / `finish_flush` (rather than the
    /// fused `mark_flushed`) precisely so the two failures can be told apart:
    /// a failed `start_flush` opened no epoch, while a failed `finish_flush`
    /// has already advanced `current_epoch` and MUST be retried or the
    /// frontier never moves again.
    ///
    /// Open the group-commit epoch for this flush cycle (Issue #3805).
    ///
    /// Calls `start_flush()` to close the current epoch and open the next one.
    /// MUST be called under the membership lock, immediately after `drain_all`
    /// (see [`Self::drain_and_open_epoch`]): the drain and the epoch
    /// attribution are one atomic step, so a transaction's append→register
    /// cannot land between them.
    ///
    /// Returns `Ok(Some(epoch))` for the epoch the drained entries belong to,
    /// `Ok(None)` when there is no group-commit coordinator (Async mode — no
    /// epoch to attribute to), and `Err` when `start_flush` was refused. A
    /// refusal opens nothing, so the caller must still flush the drained
    /// entries and hand the outcome to [`Self::carry_flush_outcome`].
    fn open_flush_epoch(&self) -> Result<Option<u64>> {
        self.epochs.open().inspect_err(|err| {
            // No epoch was opened, so nothing is stranded and no waiter was
            // woken — but the drained entries still need flushing, and a
            // FAILING outcome still has nowhere to go. `current_epoch` did not
            // move, so the epoch this cycle would have flushed is the same one
            // the next cycle will open: the caller carries the failure to it
            // via `carry_flush_outcome` rather than losing it.
            self.note_cycle_error("starting the group-commit flush epoch", err);
        })
    }

    /// Deliver `outcome` to `epoch`'s waiters (Issue #3798, split for #3805).
    ///
    /// Folds in any failure carried from a cycle whose `start_flush` was
    /// refused (those transactions are covered by THIS epoch), then finishes
    /// the epoch. A refused `finish_flush` is queued on `pending_finishes`
    /// and retried at the top of the next cycle — never dropped.
    ///
    /// THE ONE INVARIANT HERE: an outcome is never dropped. A queued epoch
    /// defers *delivery*, it must not suppress the *outcome*. Suppressing it
    /// is what turned a failed disk flush into a silent success for those
    /// transactions (Issue #3798 review round 2).
    fn finish_flush_epoch(&self, epoch: u64, outcome: Result<()>) {
        if let Some((err, depth)) = self.epochs.finish(epoch, outcome) {
            self.note_cycle_error("finishing the group-commit flush epoch", &err);
            if depth > MAX_PENDING_FINISHES {
                // Same fail-fast reasoning as a poisoned coordinator lock: see
                // `MAX_PENDING_FINISHES` for why neither dropping nor growing
                // is an acceptable alternative.
                panic!(
                    "GroupCommitCoordinator has refused finish_flush for {MAX_PENDING_FINISHES} consecutive \
                     epochs (queue depth {depth}) - the state mutex is unusable and no \
                     transaction has reached durability in that time; flush thread cannot \
                     continue"
                );
            }
        }
    }

    /// Carry a failing outcome to the next epoch that opens (Issue #3798).
    ///
    /// Used when `start_flush` was refused: no epoch was opened, so the
    /// outcome has nowhere to be delivered yet. `current_epoch` did not move,
    /// so the next successfully opened epoch IS the epoch covering those
    /// transactions, and [`Self::finish_flush_epoch`] folds this in. A success
    /// carries nothing.
    fn carry_flush_outcome(&self, outcome: Result<()>) {
        self.epochs.carry(&outcome);
    }

    /// Drain the ring buffers and open the group-commit epoch for the drained
    /// entries as one atomic step under the membership lock (Issue #3805).
    ///
    /// Returns the drained entries and, when there was anything to attribute
    /// (entries or pending transactions), the result of opening the epoch.
    /// Run it with the segment writer lock held (see [`Self::drain_and_flush`]).
    /// The caller performs the I/O and delivers the outcome OUTSIDE the
    /// membership lock.
    fn drain_and_open_epoch(
        &self,
    ) -> (
        Vec<super::ring_buffer::PendingEntry>,
        Option<Result<Option<u64>>>,
    ) {
        let _membership = self
            .commit_membership
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entries = self.wal.drain_all();

        // Always try to advance the epoch when there are entries OR when
        // group commit has pending transactions. A non-poison failure to read
        // the pending batch size is treated as "nothing pending" for THIS
        // cycle only (see `note_cycle_error`).
        let should_mark_flushed = !entries.is_empty()
            || self
                .group_commit
                .as_ref()
                .is_some_and(|gc| match self.current_batch_size(gc) {
                    Ok(pending) => pending > 0,
                    Err(err) => {
                        self.note_cycle_error("reading the group-commit batch size", &err);
                        false
                    }
                });

        let opened = if should_mark_flushed {
            Some(self.open_flush_epoch())
        } else {
            None
        };
        (entries, opened)
    }

    /// Drain the ring, open the epoch, and write the drained entries, all
    /// under the segment writer lock.
    ///
    /// Lock order: `writer`, then `commit_membership`, the same as `flush()`.
    /// The membership lock covers only the drain and the epoch open (Issue
    /// #3805), so commits never wait on the write or the fsync.
    ///
    /// The drain must happen under `writer`. A drained entry is in neither
    /// the ring nor the segment until it is written, and `flush()` takes
    /// `writer` before it drains. A cycle that drained outside `writer` let a
    /// concurrent `flush()` find the ring empty and return `Ok` before an
    /// earlier append was on disk.
    ///
    /// Returns `None` when the cycle had nothing to attribute. Otherwise
    /// returns the result of opening the epoch and the flush outcome, for
    /// [`Self::finish_flush_epoch`] / [`Self::carry_flush_outcome`]. The
    /// caller delivers the outcome after `writer` is released.
    fn drain_and_flush(&self, sync: bool) -> Option<(Result<Option<u64>>, Result<()>)> {
        let mut opened = None;
        let result = self.coordinator.flush_drained_background(sync, || {
            let (entries, opened_epoch) = self.drain_and_open_epoch();
            opened = opened_epoch;
            #[cfg(test)]
            if let Some(hook) = &self.test_after_drain {
                hook(entries.len());
            }
            entries
        });
        let Some(opened) = opened else {
            // Nothing was drained and no epoch opened. The only error here is
            // a refused writer lock, which drained nothing.
            if let Err(err) = result {
                self.note_cycle_error("taking the segment writer lock", &err);
            }
            return None;
        };
        Some((opened, self.record_flush_result(result)))
    }

    /// Turn a flush result into the outcome for the epoch.
    ///
    /// Updates the consecutive-error counter and logs exactly as the old
    /// combined handler did.
    fn record_flush_result(&self, result: Result<FlushStats>) -> Result<()> {
        match result {
            Ok(_) => {
                // Reset error counter on success
                self.error_counter.store(0, Ordering::Relaxed);
                Ok(())
            }
            Err(e) => {
                // Track consecutive errors for health monitoring
                let errors = self.error_counter.fetch_add(1, Ordering::Relaxed) + 1;
                if errors == FLUSH_ERROR_WARNING_THRESHOLD {
                    log_flush_error(&format!(
                        "CRITICAL: WAL flush failed {errors} consecutive times. \
                         Data durability may be compromised. Last error: {e}"
                    ));
                } else {
                    log_flush_error(&format!("WAL flush error: {e}"));
                }

                // The failure still has to reach this epoch's waiters, so it
                // travels the same start/finish path a success does (as a new
                // error built from the string representation).
                Err(crate::core::error::Error::other(e.to_string()))
            }
        }
    }

    /// Test-only: drive a synthetic flush outcome through the epoch machinery,
    /// exactly as `perform_flush_cycle` would after `coordinator.flush()`
    /// returns.
    ///
    /// Opens the epoch (or carries the failure if the open is refused) and
    /// delivers `outcome` to it. Used by tests that need a failure to land on
    /// a *specific* cycle while a stranded epoch is outstanding, which no
    /// I/O-level fault injection can schedule deterministically.
    #[cfg(test)]
    fn simulate_flush_outcome(&self, outcome: Result<()>) {
        match self.open_flush_epoch() {
            Ok(Some(epoch)) => self.finish_flush_epoch(epoch, outcome),
            Ok(None) => {}
            Err(_) => self.carry_flush_outcome(outcome),
        }
    }

    fn perform_flush_cycle(&self) {
        self.drain_pending_finishes();

        // Issue #3805: drain + epoch-open is atomic under the membership lock;
        // the I/O and finish happen outside it, so commits never block on fsync.
        let Some((opened, outcome)) = self.drain_and_flush(self.sync_on_flush) else {
            return;
        };
        match opened {
            Ok(Some(epoch)) => self.finish_flush_epoch(epoch, outcome),
            Ok(None) => {
                // No group-commit coordinator (Async mode): the outcome was
                // counted and logged by `record_flush_result`; no epoch to finish.
            }
            Err(_) => self.carry_flush_outcome(outcome),
        }
    }

    /// Read the group-commit coordinator's pending batch size.
    ///
    /// Test builds can inject a synthetic (non-poison) error here, which flows
    /// through exactly the same downstream handling a real coordinator error
    /// would take — the point being to prove the flush thread survives it
    /// (Issue #3798) without having to poison a real lock.
    fn current_batch_size(&self, gc: &GroupCommitCoordinator) -> Result<usize> {
        #[cfg(test)]
        if self.test_inject_cycle_error.swap(false, Ordering::Relaxed) {
            return Err(Error::Storage(StorageError::WalError {
                reason: "injected test error".into(),
            }));
        }
        gc.current_batch_size()
    }

    fn perform_final_flush(&self) {
        // Last chance to land a stranded epoch before this thread is gone.
        // Same membership discipline as the regular cycle (Issue #3805).
        self.drain_pending_finishes();

        // The final flush always fsyncs: shutdown is the last chance to make
        // buffered entries durable.
        let Some((opened, outcome)) = self.drain_and_flush(true) else {
            return;
        };
        match opened {
            Ok(Some(epoch)) => self.finish_flush_epoch(epoch, outcome),
            Ok(None) => {}
            Err(_) => self.carry_flush_outcome(outcome),
        }
    }
}

// ---- flush-thread path: end ----

/// Unified concurrent WAL system.
///
/// This combines the striped concurrent WAL with the flush coordinator
/// and a background flush thread to provide a complete WAL solution.
pub struct ConcurrentWalSystem {
    /// The concurrent WAL with striped buffers.
    wal: Arc<ConcurrentWal>,
    /// The flush coordinator for segment management.
    coordinator: Arc<FlushCoordinator>,
    /// Handle to the background flush thread.
    flush_thread: Option<JoinHandle<()>>,
    /// Signal to stop the flush thread.
    shutdown_signal: Arc<AtomicBool>,
    /// Signal to wake up flush thread immediately (batch full).
    flush_notifier: Arc<FlushNotifier>,
    /// Durability mode.
    durability_mode: DurabilityMode,
    /// Group commit coordinator for epoch-based waiting (GroupCommit mode only).
    group_commit: Option<Arc<GroupCommitCoordinator>>,
    /// Counter for consecutive flush errors (for health monitoring).
    consecutive_flush_errors: Arc<AtomicU64>,
    /// Completed background-flusher loop iterations (Issue #3798). A strictly
    /// increasing value proves the flush thread is alive; a frozen one is the
    /// signal that writers are about to pile up behind a full ring buffer.
    flush_heartbeat: Arc<AtomicU64>,
    /// MONOTONIC micros of the most recent heartbeat — the [`monotonic_micros`]
    /// process-start `Instant` baseline, never the wallclock — seeded at
    /// construction so startup is a grace period rather than an instant
    /// staleness trip (Issue #3798).
    ///
    /// It must never become a wallclock reading: staleness is a duration
    /// measured across a window an NTP step or a VM suspend/resume can move.
    /// A step forward would report a healthy flusher as dead; a step backward
    /// would read the elapsed time as zero and mask a genuinely dead one —
    /// exactly the case the heartbeat exists to catch.
    last_beat_micros: Arc<AtomicU64>,
    /// Non-poison flush-cycle errors the flusher skipped instead of dying
    /// (Issue #3798).
    flush_cycle_errors: Arc<AtomicU64>,
    /// Configured background-flush interval, retained so the heartbeat
    /// staleness threshold scales with it (Issue #3798).
    flush_interval: Duration,
    /// Test-only staleness override in micros (`0` = use the computed
    /// threshold), so liveness tests need not wait real seconds.
    health_staleness_override_micros: AtomicU64,
    /// Test-only flush-cycle error injection, shared with the
    /// [`BackgroundFlusher`] (Issue #3798).
    #[allow(dead_code)] // Written by tests, read by the flusher under cfg(test).
    test_inject_cycle_error: Arc<AtomicBool>,
    /// Test-only: make the next flush in `settle_append_timeout` fail
    /// (Issue #3800).
    #[cfg(test)]
    test_fail_settle_flush: AtomicBool,
    /// Crash-torn-tail recovery policy applied by [`Self::read_from`]
    /// (Issue #3433).
    tolerate_torn_tail: bool,
    /// Optional WAL DEK keyring for encryption at rest, held in a runtime-swappable
    /// presence cell (Issues #3617, #3616). Retained so [`Self::read_from`] can
    /// decrypt encrypted segments during recovery replay — dispatching per segment
    /// on its `key_version` so a mixed old-DEK/new-DEK directory (an in-flight
    /// full-MEK rotation) replays correctly.
    ///
    /// The cell is a single `Arc<ArcSwapOption<..>>` **shared** (Arc-cloned) with
    /// the flush coordinator's config, so a runtime install (`None` → `Some`, Issue
    /// #3616 PR2) or a rotation's inner-generation advance (Issue #3617) is observed
    /// by both the write path (flush) and the recovery/`is_encrypted` path at once.
    /// Off-lock readers (`read_from`, `is_encrypted`, `wal_keyring`) `load()` it
    /// lock-free; the write path's reads stay serialized under the coordinator
    /// `writer` mutex, and the install stores into it inside the seal→reopen
    /// hand-off (see [`Self::install_wal_keyring`]).
    wal_keyring: Arc<ArcSwapOption<crate::encryption::wal_encryption::WalKeyring>>,
    /// Serializes runtime keyring installs (Issue #3616 PR2) so two concurrent
    /// installers cannot both observe the cell as `None`, both pass the presence
    /// check, and both run seal->store->reopen -- the second silently replacing
    /// the first keyring and producing an undecryptable segment. This mutex is
    /// held for the entire [`Self::install_wal_keyring`] body (presence check +
    /// seal + store + reopen) so a second concurrent installer blocks, then
    /// observes `Some`, and returns the existing rejection `Err`.
    ///
    /// Why a dedicated field: it is a private LEAF, taken only at the very top of
    /// install. The hot path (`append`/`flush`) never touches it, so it adds zero
    /// steady-state overhead; and because install itself never calls into
    /// `historical`/`current_timestamp`/cold, it is never held across any lock
    /// ordered after `wal` -- it merely wraps the presence check and the
    /// coordinator-`writer`-guarded seal->store->reopen hand-off.
    #[cfg(not(target_arch = "wasm32"))]
    install_lock: Mutex<()>,
    /// Membership lock for the append→register protocol (Issue #3805).
    ///
    /// The write-transaction path holds this across `append_batch_async` +
    /// `commit()` (group-commit registration), and the background flusher
    /// holds it across `drain_all` + `start_flush` (epoch attribution). This
    /// makes flush membership explicit: a flush cycle can never drain a
    /// transaction's entries into epoch X's batch while the transaction
    /// registers into X+1. Without it, a cycle that landed inside the
    /// append→register window drained the frame into X, failed that flush
    /// (dropping the entries), and the transaction went on to register into
    /// X+1 — where a later (possibly empty) successful flush acknowledged it.
    /// A false durability success.
    ///
    /// A private LEAF: taken only around the append/register pair and the
    /// drain/start_flush pair, never across I/O, never across any lock
    /// ordered after `wal`. The critical sections are microseconds (a ring
    /// drain and an epoch increment), so holding it does not serialize
    /// commits behind fsync.
    ///
    /// A commit does not wait for ring room while it holds this lock. See
    /// [`Self::lock_membership_with_room`] (Issue #3898).
    commit_membership: Arc<Mutex<()>>,
    /// Epoch hand-off shared with the flusher. A foreground drain delivers
    /// its outcome through it (Issue #3908).
    epochs: Arc<EpochHandoff>,
    /// The database's claim on its directories (Issue #4030). A transaction
    /// can outlive the database handle and still commit through this WAL, so
    /// the claim lasts as long as the WAL. Declared last: it drops after
    /// everything that writes.
    dir_lock: OnceLock<Arc<DirLock>>,
}

impl ConcurrentWalSystem {
    /// Create a new concurrent WAL system.
    pub fn new(config: ConcurrentWalSystemConfig) -> Result<Self> {
        // Create ConcurrentWal config
        let wal_config = ConcurrentWalConfig {
            wal_dir: config.wal_dir.clone(),
            num_stripes: config.num_stripes,
            stripe_capacity: config.stripe_capacity,
            segment_size: config.segment_size,
            segments_to_retain: config.segments_to_retain,
            max_append_block_ms: config.max_append_block_ms,
        };

        // Build the WAL DEK keyring from the configured cipher (Issue #3617). A
        // never-rotated encrypted WAL starts as a single-generation keyring
        // (stamps INITIAL_WAL_KEY_VERSION, decrypts any segment); a full-MEK
        // rotation later advances it to a second generation. Plaintext WALs have
        // no keyring.
        //
        // Issue #488 version-provisioning: when the durable `open()` path
        // resolves a provisioned key version from durable on-disk state, build
        // the keyring at that version (still `match_any`, so mixed/legacy
        // segments decrypt exactly as before) so new segments stamp the real
        // version and `current_version` reports it. `None` reproduces prior
        // behavior exactly.
        let initial_keyring = config.wal_cipher.clone().map(|cipher| {
            use crate::encryption::wal_encryption::WalKeyring;
            match config.wal_key_version {
                Some(v) => WalKeyring::single_versioned(cipher, v),
                None => WalKeyring::single(cipher),
            }
        });
        // One shared presence cell, cloned (Arc-cloned, same underlying cell) into
        // both the system and the coordinator so a runtime install or rotation is
        // observed by both the flush and recovery paths (Issues #3616, #3617).
        let wal_keyring = Arc::new(ArcSwapOption::from(initial_keyring.map(Arc::new)));

        // Create FlushCoordinator config
        let coordinator_config = FlushCoordinatorConfig {
            wal_dir: config.wal_dir,
            segment_size: config.segment_size,
            segments_to_retain: config.segments_to_retain,
            flush_interval_ms: config.flush_interval_ms,
            sync_on_flush: matches!(
                config.durability_mode,
                DurabilityMode::Synchronous | DurabilityMode::GroupCommit { .. }
            ),
            write_buffer_size: config.write_buffer_size,
            wal_keyring: Arc::clone(&wal_keyring),
            writer_acquire_timeout_ms: config.acquire_timeout_ms,
        };

        // Who drains the handle-less append paths depends on the durability
        // mode, and this is the only place that knows it (Issue #3798 review
        // round 2). The real write-transaction path uses the async batch
        // append in EVERY mode, and `Synchronous` starts no flush thread, so
        // without this a Synchronous-mode stall blamed a flusher that does not
        // exist and pointed at `is_healthy()`, which that mode reports as
        // `true` by construction.
        let mut wal_inner = ConcurrentWal::new(wal_config)?;
        wal_inner.set_async_drainer(match config.durability_mode {
            DurabilityMode::Synchronous => WalDrainer::CallingThread,
            _ => WalDrainer::BackgroundFlusher,
        });
        // Create flush notifier for batch-size-triggered flushes
        let flush_notifier = Arc::new(FlushNotifier::new());
        // Async mode: an append that finds its stripe full wakes the
        // flusher, which otherwise drains only once per flush interval: a
        // writer would sleep until the next tick while it holds the commit
        // lock. `notify` takes only the notifier's own leaf mutex, which the
        // flusher never holds while it drains. The group-commit modes
        // (`GroupCommit`, `AsyncBatched`) already wake the flusher before a
        // commit frame when the ring has no room (`lock_membership_with_room`,
        // Issue #3898), and their flush cycle fsyncs, so they keep their
        // timer for raw appends.
        if matches!(config.durability_mode, DurabilityMode::Async { .. }) {
            let notifier = Arc::clone(&flush_notifier);
            wal_inner.set_drain_waker(Arc::new(move || notifier.notify()));
        }
        let wal = Arc::new(wal_inner);
        let coordinator = Arc::new(FlushCoordinator::new(coordinator_config)?);
        let shutdown_signal = Arc::new(AtomicBool::new(false));

        // Create group commit coordinator for modes that need epoch tracking
        let group_commit = match config.durability_mode {
            DurabilityMode::GroupCommit {
                max_batch_size,
                max_delay_ms,
            } => Some(Arc::new(GroupCommitCoordinator::with_config(
                // `with_config`, not `new`: `new` discards everything but the
                // two batching knobs, which is what made the #3798
                // acquisition bound unreachable from any user config.
                GroupCommitConfig {
                    max_delay_ms,
                    max_batch_size,
                    acquire_timeout_ms: config.acquire_timeout_ms,
                    ..GroupCommitConfig::default()
                },
            ))),
            DurabilityMode::AsyncBatched {
                max_batch_size,
                max_delay_ms,
                ..
            } => Some(Arc::new(GroupCommitCoordinator::with_config(
                GroupCommitConfig {
                    max_delay_ms,
                    max_batch_size,
                    acquire_timeout_ms: config.acquire_timeout_ms,
                    ..GroupCommitConfig::default()
                },
            ))),
            _ => None,
        };

        // Create error counter for health monitoring
        let consecutive_flush_errors = Arc::new(AtomicU64::new(0));

        // Flusher liveness signals (Issue #3798). `last_beat_micros` starts at
        // construction time so a freshly started system has a full staleness
        // window of grace before it can be judged stalled.
        let flush_heartbeat = Arc::new(AtomicU64::new(0));
        let last_beat_micros = Arc::new(AtomicU64::new(monotonic_micros()));
        let flush_cycle_errors = Arc::new(AtomicU64::new(0));
        let test_inject_cycle_error = Arc::new(AtomicBool::new(false));
        let flush_interval = Duration::from_millis(config.flush_interval_ms);

        // Membership lock for the append→register protocol (Issue #3805),
        // shared with the background flush thread below.
        let commit_membership = Arc::new(Mutex::new(()));
        // Epoch hand-off, shared by the flusher and foreground drains
        // (Issue #3908).
        let epochs = Arc::new(EpochHandoff::new(group_commit.clone()));

        // Start background flush thread for async/group-commit modes
        // ---- flush-thread path: begin ----
        let flush_thread = if matches!(
            config.durability_mode,
            DurabilityMode::Async { .. }
                | DurabilityMode::GroupCommit { .. }
                | DurabilityMode::AsyncBatched { .. }
        ) {
            let wal_clone = Arc::clone(&wal);
            let coordinator_clone = Arc::clone(&coordinator);
            let shutdown_clone = Arc::clone(&shutdown_signal);
            let flush_notifier_clone = Arc::clone(&flush_notifier);
            let group_commit_clone = group_commit.clone();
            let error_counter_clone = Arc::clone(&consecutive_flush_errors);
            let heartbeat_clone = Arc::clone(&flush_heartbeat);
            let last_beat_clone = Arc::clone(&last_beat_micros);
            let cycle_errors_clone = Arc::clone(&flush_cycle_errors);
            let inject_clone = Arc::clone(&test_inject_cycle_error);
            let membership_clone = Arc::clone(&commit_membership);
            let epochs_clone = Arc::clone(&epochs);
            let sync_on_flush =
                matches!(config.durability_mode, DurabilityMode::GroupCommit { .. });

            Some(thread::spawn(move || {
                Self::flush_loop(
                    wal_clone,
                    coordinator_clone,
                    shutdown_clone,
                    flush_notifier_clone,
                    group_commit_clone,
                    error_counter_clone,
                    flush_interval,
                    sync_on_flush,
                    heartbeat_clone,
                    last_beat_clone,
                    cycle_errors_clone,
                    inject_clone,
                    membership_clone,
                    epochs_clone,
                );
            }))
        } else {
            None
        };
        // ---- flush-thread path: end ----

        Ok(Self {
            wal,
            coordinator,
            flush_thread,
            shutdown_signal,
            flush_notifier,
            durability_mode: config.durability_mode,
            group_commit,
            consecutive_flush_errors,
            flush_heartbeat,
            last_beat_micros,
            flush_cycle_errors,
            flush_interval,
            health_staleness_override_micros: AtomicU64::new(0),
            test_inject_cycle_error,
            #[cfg(test)]
            test_fail_settle_flush: AtomicBool::new(false),
            tolerate_torn_tail: config.tolerate_torn_tail,
            wal_keyring,
            #[cfg(not(target_arch = "wasm32"))]
            install_lock: Mutex::new(()),
            commit_membership,
            epochs,
            dir_lock: OnceLock::new(),
        })
    }

    /// Keep `lock` until this WAL closes (Issue #4030).
    pub(crate) fn hold_dir_lock(&self, lock: Arc<DirLock>) {
        // Open calls this once. A second lock would be a second claim on the
        // same directories, which `DirLock::acquire` refuses.
        let _ = self.dir_lock.set(lock);
    }

    // ---- flush-thread path: begin ----
    /// Background flush loop.
    ///
    /// Wakes up either when:
    /// - The flush interval expires (normal periodic flush)
    /// - The flush_notifier is signaled (batch size reached)
    /// - Shutdown is requested
    #[allow(clippy::too_many_arguments)]
    fn flush_loop(
        wal: Arc<ConcurrentWal>,
        coordinator: Arc<FlushCoordinator>,
        shutdown: Arc<AtomicBool>,
        flush_notifier: Arc<FlushNotifier>,
        group_commit: Option<Arc<GroupCommitCoordinator>>,
        error_counter: Arc<AtomicU64>,
        interval: Duration,
        sync_on_flush: bool,
        flush_heartbeat: Arc<AtomicU64>,
        last_beat_micros: Arc<AtomicU64>,
        flush_cycle_errors: Arc<AtomicU64>,
        test_inject_cycle_error: Arc<AtomicBool>,
        commit_membership: Arc<Mutex<()>>,
        epochs: Arc<EpochHandoff>,
    ) {
        let flusher = BackgroundFlusher {
            wal,
            coordinator,
            shutdown,
            flush_notifier,
            group_commit,
            error_counter,
            interval,
            sync_on_flush,
            flush_heartbeat,
            last_beat_micros,
            flush_cycle_errors,
            test_inject_cycle_error,
            epochs,
            commit_membership,
            #[cfg(test)]
            test_after_drain: None,
        };
        flusher.run();
    }
    // ---- flush-thread path: end ----

    /// Finish a WAL backpressure timeout (Issue #3800).
    ///
    /// 1. Record flusher health in the error. A flusher that is down does not
    ///    drain the ring, so a retry cannot succeed. The commit path blocks
    ///    the flusher itself, so a stale heartbeat proves nothing there: only
    ///    flush errors count.
    /// 2. In Synchronous mode no background thread drains the ring. A timed-out
    ///    batch leaves its prefix in the ring, and that prefix blocks every
    ///    later append. Drain and flush the ring, so a retry can succeed. A
    ///    framed prefix has no `CommitTx`, so recovery discards it.
    ///
    /// If that flush fails, the drained entries can be lost. The result is
    /// then a `WalError` with durability status UNKNOWN, not a retriable
    /// timeout.
    fn settle_append_timeout<T>(&self, result: Result<T>) -> Result<T> {
        let Err(Error::Storage(StorageError::WalBackpressureTimeout(mut timeout))) = result else {
            return result;
        };
        timeout.flusher_healthy = match timeout.drainer {
            WalDrainer::BackgroundFlusher => self.is_healthy(),
            WalDrainer::BlockedFlusher => self.consecutive_flush_errors() == 0,
            _ => true,
        };
        if matches!(self.durability_mode, DurabilityMode::Synchronous)
            && let Err(e) = self.flush_after_timeout()
        {
            return Err(Error::Storage(StorageError::WalError {
                reason: format!(
                    "{timeout}. The flush of the ring after the timeout then failed: {e}. \
                         Entries already in the ring can be lost. The durability status is \
                         UNKNOWN."
                ),
            }));
        }
        Err(Error::Storage(StorageError::WalBackpressureTimeout(
            timeout,
        )))
    }

    /// The flush step of [`Self::settle_append_timeout`]. Tests can make it
    /// fail.
    ///
    /// Drains under the segment writer lock, like every other drainer, so a
    /// concurrent `flush()` cannot return while these entries are drained but
    /// not written.
    fn flush_after_timeout(&self) -> Result<()> {
        #[cfg(test)]
        if self.test_fail_settle_flush.swap(false, Ordering::Relaxed) {
            return Err(Error::Storage(StorageError::IoError(
                "injected flush failure".to_string(),
            )));
        }
        self.coordinator
            .flush_drained(WriterSite::AppendBatch, true, || self.wal.drain_all())
            .map(|_| ())
    }

    /// Append an operation asynchronously (fire and forget).
    ///
    /// For `DurabilityMode::Synchronous`, this blocks until durable.
    /// For other modes, this returns immediately.
    pub fn append(&self, operation: WalOperation) -> Result<LSN> {
        match self.durability_mode {
            DurabilityMode::Synchronous => self.append_sync(operation),
            DurabilityMode::Async { .. }
            | DurabilityMode::GroupCommit { .. }
            | DurabilityMode::AsyncBatched { .. } => self.append_async(operation),
        }
    }

    /// Append an operation asynchronously (returns immediately).
    ///
    /// The entry is buffered and will be flushed by the background thread.
    pub fn append_async(&self, operation: WalOperation) -> Result<LSN> {
        self.settle_append_timeout(self.wal.append_async(operation))
    }

    /// Append a batch of operations to the buffer without flushing (returns immediately).
    ///
    /// This is the batch counterpart of [`append_async`](Self::append_async): it buffers
    /// every operation under a single atomic LSN allocation (the Issue #219 win) and lets
    /// the configured durability path flush them later. Like `append_async`, it performs
    /// **no** durability-mode branching — callers that need a flush still call
    /// [`commit`](Self::commit) afterwards, which honors the active `DurabilityMode`. This
    /// keeps the transaction commit path's behavior identical across Sync/Async/GroupCommit
    /// while routing multi-operation transactions through the efficient batch append.
    pub fn append_batch_async(&self, operations: Vec<WalOperation>) -> Result<Vec<LSN>> {
        self.settle_append_timeout(self.wal.append_batch(operations))
    }

    /// Append a batch and register it for group commit as ONE atomic
    /// membership step (Issue #3805).
    ///
    /// In GroupCommit/AsyncBatched modes (when a group-commit coordinator is
    /// present), holds the membership lock across `append_batch_async` +
    /// `commit()` (group-commit registration), so the background flusher
    /// cannot land a drain+epoch-open between the two. Without this, a flush
    /// cycle in the append→register window drained the transaction's frame
    /// into epoch X's batch, failed that flush (dropping the entries), and the
    /// transaction then registered into X+1 — where a later (possibly empty)
    /// successful flush acknowledged it. A false durability success.
    ///
    /// In Synchronous mode the lock is NOT held: `commit()` performs the fsync
    /// inline, and holding the membership lock across disk I/O would serialize
    /// all commits on disk latency. There is no epoch to misattribute to in
    /// Synchronous or Async modes, so the lock buys nothing there.
    ///
    /// This is the method the write-transaction path must use. Calling
    /// `append_batch_async` and `commit()` separately re-opens the race.
    ///
    /// If the ring has no room for the whole batch, the call releases the
    /// lock and waits for the flusher to drain (Issue #3898). It places no
    /// entry without the lock.
    ///
    /// # Returns
    ///
    /// `(base_lsn, wait_epoch)`: the lowest LSN allocated for the batch
    /// (`None` for an empty batch), and the group-commit epoch to wait on
    /// (`None` for modes without epoch tracking).
    pub fn append_batch_and_commit(
        &self,
        operations: Vec<WalOperation>,
    ) -> Result<(Option<LSN>, Option<u64>)> {
        // The membership lock is only needed when a group-commit coordinator
        // is present (GroupCommit/AsyncBatched modes): it serializes the
        // append→register pair against the flusher's drain→epoch-open pair.
        //
        // In Synchronous mode `commit()` performs the fsync inline — holding
        // the lock across that I/O would serialize all commits on disk
        // latency, defeating the purpose of a short membership critical
        // section. In Async mode there is no registration at all. And when
        // there is no coordinator there is no epoch to be misattributed to, so
        // the lock buys nothing.
        let (base_lsn, commit) = self.append_frame_and_commit(operations)?;
        Ok((base_lsn, commit?))
    }

    /// Like [`Self::append_batch_and_commit`], but keeps the base LSN when the
    /// commit step fails after the append (Issue #3799).
    ///
    /// The outer `Err` means the append failed. The inner `Err` means the batch
    /// is in the ring buffer and the commit step failed. The flusher can still
    /// write the batch, so the caller must write an abort record for it.
    pub(crate) fn append_frame_and_commit(
        &self,
        operations: Vec<WalOperation>,
    ) -> Result<(Option<LSN>, Result<Option<u64>>)> {
        // See `append_batch_and_commit` for when the membership lock is needed.
        let _membership = match self.group_commit {
            Some(_) => {
                Some(self.settle_append_timeout(self.lock_membership_with_room(operations.len()))?)
            }
            None => None,
        };
        // Issue #3800: while this append holds the membership lock, the
        // flusher cannot drain.
        let drainer = if self.group_commit.is_some() {
            WalDrainer::BlockedFlusher
        } else {
            self.wal.async_drainer()
        };
        let lsns =
            self.settle_append_timeout(self.wal.append_batch_drained_by(operations, drainer))?;
        Ok((lsns.first().copied(), self.commit()))
    }

    /// Take the membership lock when the ring has room for the whole frame
    /// (Issue #3898).
    ///
    /// The flusher needs the lock to drain. If the ring is full, release the
    /// lock, wake the flusher, and wait for room. Take the lock again and
    /// check again: a raw append can fill the ring while the lock is free.
    ///
    /// The frame is placed only under the lock, so the flusher never drains
    /// part of a frame. The whole frame stays in one epoch, and recovery
    /// never sees a frame without its `BeginTx` (Issue #3805).
    fn lock_membership_with_room(&self, batch_len: usize) -> Result<MutexGuard<'_, ()>> {
        let mut deadline = self.wal.append_deadline();
        loop {
            let guard = self
                .commit_membership
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if self.wal.has_room_for(batch_len) {
                return Ok(guard);
            }
            drop(guard);
            self.wal
                .wait_for_room(batch_len, &mut deadline, &|| self.flush_notifier.notify())?;
        }
    }

    /// Append an abort record for the band at `begin_lsn` and try to make it
    /// durable (Issue #3799).
    ///
    /// Durability follows the mode: `Synchronous` flushes and waits on the
    /// record's completion handle; `GroupCommit` waits for the record's epoch. A mode that does not wait
    /// for durability (`Async`, `AsyncBatched`) cannot confirm it. This call
    /// never fails: a failure becomes [`AbortRecordOutcome::NotConfirmed`].
    pub(crate) fn append_abort_record(&self, tx_id: u64, begin_lsn: LSN) -> AbortRecordOutcome {
        if matches!(self.durability_mode, DurabilityMode::Synchronous) {
            // Wait on the record's own completion handle. A plain `commit()`
            // can return before the flush of another thread that drained the
            // record completes.
            return match self.append_sync(WalOperation::AbortTx { tx_id, begin_lsn }) {
                Ok(_) => AbortRecordOutcome::Durable,
                Err(e) => AbortRecordOutcome::NotConfirmed(format!(
                    "the synchronous flush of the abort record failed: {e}"
                )),
            };
        }
        let record = vec![WalOperation::AbortTx { tx_id, begin_lsn }];
        let epoch = match self.append_frame_and_commit(record) {
            Ok((_, Ok(epoch))) => epoch,
            Ok((_, Err(e))) => {
                return AbortRecordOutcome::NotConfirmed(format!(
                    "the abort record was appended, but its commit step failed: {e}"
                ));
            }
            Err(e) => {
                return AbortRecordOutcome::NotConfirmed(format!(
                    "the abort record could not be appended: {e}"
                ));
            }
        };
        if !self.durability_mode.waits_for_durability() {
            return AbortRecordOutcome::NotConfirmed(format!(
                "durability mode {:?} does not wait for fsync",
                self.durability_mode
            ));
        }
        match (epoch, self.group_commit.as_ref()) {
            (Some(epoch), Some(gc)) => match gc.wait_for_flush(epoch) {
                Ok(()) => AbortRecordOutcome::Durable,
                Err(e) => AbortRecordOutcome::NotConfirmed(format!(
                    "the wait for the abort record failed: {e}"
                )),
            },
            // No coordinator: `commit()` fell back to an inline flush.
            _ => AbortRecordOutcome::Durable,
        }
    }

    /// Append an operation synchronously (waits for durability).
    ///
    /// This flushes immediately and waits for fsync.
    pub fn append_sync(&self, operation: WalOperation) -> Result<LSN> {
        let (lsn, handle) = self.settle_append_timeout(self.wal.append_with_handle(operation))?;

        // Drain and flush immediately for sync mode. The drain runs under the
        // bounded segment writer lock, so a timeout drains nothing
        // (Issue #3804).
        self.coordinator
            .flush_drained(WriterSite::AppendSync, true, || self.wal.drain_all())?;

        // Wait for durability, with a deadlock-detection timeout (Issue #3802).
        // If the flushing side dies, the unbounded wait would park forever;
        // the timeout bounds it. Aligned with the group-commit acquire timeout
        // stance: deadlock detection, not an SLA.
        handle
            .wait_timeout(std::time::Duration::from_millis(DEFAULT_ACQUIRE_TIMEOUT_MS))
            .map_err(|e| {
                Error::Storage(StorageError::WalError {
                    reason: format!("WAL flush failed: {e}"),
                })
            })?;

        Ok(lsn)
    }

    /// Append a batch of operations efficiently.
    ///
    /// This method provides significant performance improvements for high-throughput
    /// workloads by batching multiple operations into fewer I/O operations.
    ///
    /// # Performance Benefits
    ///
    /// Compared to calling `append()` multiple times:
    /// - Single atomic LSN allocation for all operations (vs N atomic operations)
    /// - Better CPU cache locality during serialization
    /// - Reduced stripe buffer contention
    ///
    /// # Durability Behavior
    ///
    /// The durability semantics follow the configured `DurabilityMode`:
    /// - **Synchronous**: All operations are flushed and synced before returning
    /// - **Async**: Operations are buffered and flushed by background thread (eventual consistency)
    /// - **GroupCommit**: Operations are buffered and flushed by background thread (caller must wait on epoch)
    /// - **AsyncBatched**: Same as GroupCommit (operations buffered, background flush)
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
    /// # Example
    ///
    /// ```ignore
    /// use aletheiadb::storage::wal::{WalOperation, ConcurrentWalSystem};
    ///
    /// let ops = vec![
    ///     WalOperation::CreateNode { /* ... */ },
    ///     WalOperation::CreateEdge { /* ... */ },
    ///     WalOperation::UpdateNode { /* ... */ },
    /// ];
    ///
    /// // Efficient batch append
    /// let lsns = wal.append_batch(ops)?;
    /// assert_eq!(lsns.len(), 3);
    ///
    /// // For GroupCommit mode, commit and wait
    /// if let Some(epoch) = wal.commit()? {
    ///     wal.group_commit_coordinator().unwrap().wait_for_flush(epoch)?;
    /// }
    /// ```
    pub fn append_batch(&self, operations: Vec<WalOperation>) -> Result<Vec<LSN>> {
        // Handle empty batch early
        if operations.is_empty() {
            return Ok(Vec::new());
        }

        // Use the underlying WAL's batch append for async modes
        match self.durability_mode {
            DurabilityMode::Synchronous => {
                // For synchronous mode, append batch then flush all
                let (lsns, handles) =
                    self.settle_append_timeout(self.wal.append_batch_with_handles(operations))?;

                // Drain and flush immediately for sync mode, under the
                // bounded writer lock (Issue #3804).
                self.coordinator
                    .flush_drained(WriterSite::AppendBatch, true, || self.wal.drain_all())
                    .map_err(|e| {
                        Error::Storage(StorageError::WalError {
                            reason: format!("Failed to flush batch after drain: {e}"),
                        })
                    })?;

                // Wait for all handles to ensure durability.
                // Note: Since flush coordinator preserves LSN order, waiting for the last one
                // technically implies all previous ones are done, but waiting for all is safer
                // against future changes and handles errors correctly.
                // Bounded by a deadlock-detection timeout (Issue #3802).
                if let Some(last_handle) = handles.into_iter().last() {
                    last_handle
                        .wait_timeout(std::time::Duration::from_millis(DEFAULT_ACQUIRE_TIMEOUT_MS))
                        .map_err(|e| {
                            Error::Storage(StorageError::WalError {
                                reason: format!("WAL flush failed: {e}"),
                            })
                        })?;
                }

                Ok(lsns)
            }
            DurabilityMode::Async { .. }
            | DurabilityMode::GroupCommit { .. }
            | DurabilityMode::AsyncBatched { .. } => {
                // For async modes, just batch append (background thread handles flush)
                self.settle_append_timeout(self.wal.append_batch(operations))
            }
        }
    }

    /// Force a flush of all pending entries.
    ///
    /// Waits at most `acquire_timeout_ms` for the segment writer lock
    /// (Issue #3804). On a timeout no entry is drained, so a later flush can
    /// still write them. The durability status of the pending entries is then
    /// UNKNOWN. An empty flush also waits for the lock, so it returns only
    /// after any write and fsync that holds the lock. Every drainer drains
    /// under that lock, so this includes entries the background flusher
    /// drained: when `flush()` returns `Ok`, every entry appended before the
    /// call has been written.
    ///
    /// In GroupCommit mode, the entries it drains belong to an epoch. A failed
    /// write fails that epoch (Issue #3908).
    pub fn flush(&self) -> Result<FlushStats> {
        let should_sync = !matches!(self.durability_mode, DurabilityMode::Async { .. });
        let mut opened = None;
        let result = self
            .coordinator
            .flush_drained(WriterSite::Flush, should_sync, || {
                self.drain_ring_and_open_epoch(&mut opened)
            });
        self.deliver_drain_outcome(opened, &result);
        result
    }

    /// [`flush`](Self::flush), then make sure that the written entries are on
    /// disk, in every durability mode.
    ///
    /// In the async modes `flush` can leave entries in the page cache: the
    /// background flusher wrote them, or `flush` itself did not sync. A crash of
    /// the machine loses such entries.
    ///
    /// # Errors
    ///
    /// Returns the error of the write or of the sync.
    pub(crate) fn flush_durable(&self) -> Result<()> {
        self.flush()?;
        self.coordinator.sync_all_segments()
    }

    /// Drain the ring and open the group-commit epoch for the entries, in
    /// one step under the membership lock (Issue #3908).
    ///
    /// Run it with the segment writer lock held. Lock order: `writer`, then
    /// `commit_membership`. The commit path never takes `writer` while it
    /// holds the membership lock. The write and fsync stay outside the
    /// membership lock. `opened` stays `None` when nothing was drained.
    fn drain_ring_and_open_epoch(
        &self,
        opened: &mut Option<Result<Option<u64>>>,
    ) -> Vec<super::ring_buffer::PendingEntry> {
        let _membership = self
            .commit_membership
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entries = self.wal.drain_all();
        if !entries.is_empty() {
            *opened = Some(self.epochs.open());
        }
        entries
    }

    /// Give the outcome of a foreground drain to the epoch it opened
    /// (Issue #3908).
    ///
    /// A failed write then fails every transaction in that epoch. If the epoch
    /// did not open, the failure moves to the next epoch that opens. A refused
    /// `finish_flush` goes to the flusher, which retries it.
    fn deliver_drain_outcome<T>(&self, opened: Option<Result<Option<u64>>>, result: &Result<T>) {
        let outcome = match result {
            Ok(_) => Ok(()),
            Err(e) => Err(Error::other(e.to_string())),
        };
        match opened {
            Some(Ok(Some(epoch))) => {
                if let Some((err, _depth)) = self.epochs.finish(epoch, outcome) {
                    self.note_foreground_epoch_error("finish the group-commit epoch", &err);
                    // Wake the flusher. It retries the queued epoch.
                    self.flush_notifier.notify();
                }
            }
            Some(Err(err)) => {
                self.note_foreground_epoch_error("open the group-commit epoch", &err);
                self.epochs.carry(&outcome);
            }
            Some(Ok(None)) | None => {}
        }
    }

    fn note_foreground_epoch_error(&self, what: &str, err: &Error) {
        self.flush_cycle_errors.fetch_add(1, Ordering::Relaxed);
        log_flush_error(&format!(
            "WAL foreground drain could not {what}: {err}; the flusher retries"
        ));
    }

    /// Commit with the configured durability mode.
    ///
    /// # Usage
    ///
    /// **Important**: All `append_async()` calls for a transaction MUST complete
    /// before calling `commit()`. The typical pattern is:
    ///
    /// ```ignore
    /// wal.append_async(op1)?;
    /// wal.append_async(op2)?;
    /// let epoch = wal.commit()?;  // Register for durability
    /// if let Some(epoch) = epoch {
    ///     wal.group_commit_coordinator().unwrap().wait_for_flush(epoch)?;
    /// }
    /// ```
    ///
    /// # Returns
    ///
    /// Returns an epoch number for GroupCommit/AsyncBatched modes that the
    /// caller should wait on using `group_commit_coordinator().wait_for_flush(epoch)`.
    ///
    /// For other modes, returns `None`:
    /// - Synchronous: Data is already durable when this returns
    /// - Async: No waiting needed (fire-and-forget)
    ///
    /// # Race Condition Handling (Issue #3805)
    ///
    /// In GroupCommit mode, there WAS a race between:
    /// 1. The flush thread draining entries
    /// 2. Transactions calling `register_transaction()`
    ///
    /// A caller appended its frames to the ring buffer strictly BEFORE calling
    /// this method, so a flush cycle could drain those frames into an earlier
    /// epoch than the one the caller then registered into. On the SUCCESS path
    /// that is harmless: the drained epoch advances (possibly with no
    /// registered members), the caller's own epoch completes behind it, and by
    /// the time `wait_for_flush` returns the frames really are on disk —
    /// entries must be in the ring buffer before this method is called, and a
    /// later epoch cannot complete before an earlier one (`flushed_epoch`
    /// advances only over a contiguous run).
    ///
    /// CLOSED (Issue #3805): the write-transaction path no longer calls
    /// `append_batch_async` and `commit()` separately. It uses
    /// [`Self::append_batch_and_commit`], which holds the membership lock
    /// across the append→register pair, while the background flusher holds
    /// the same lock across its drain→`start_flush` pair. A flush cycle can no
    /// longer land inside the append→register window, so a failing flush's
    /// dropped entries are always attributed to the epoch their transaction
    /// registered into. Calling `append_*` and `commit()` separately re-opens
    /// the window: the old KNOWN GAP (a failing flush inside the window
    /// recorded against the draining epoch, not the registering transaction's
    /// epoch, so `wait_for_flush` could return `Ok` for frames that never
    /// reached disk) applies to THAT usage, not to `append_batch_and_commit`.
    ///
    /// `FlushCoordinator::get_max_flushed_lsn` cannot be used to detect this
    /// after the fact: it is a telemetry approximation, not a durability
    /// watermark. It is advanced by `fetch_max` BEFORE the fsync and is not
    /// rolled back when that fsync fails and the segment is truncated, and
    /// because LSNs are allocated before their entries are placed into a
    /// stripe, a drained batch may skip a lower LSN still in flight — so the
    /// value is monotonic but neither durability-gated nor contiguous.
    pub fn commit(&self) -> Result<Option<u64>> {
        match self.durability_mode {
            DurabilityMode::Synchronous => {
                // Drain and flush immediately with fsync, under the bounded
                // writer lock (Issue #3804).
                self.coordinator
                    .flush_drained(WriterSite::Commit, true, || self.wal.drain_all())?;
                Ok(None)
            }
            DurabilityMode::Async { .. } => {
                // Just let background thread handle it
                Ok(None)
            }
            DurabilityMode::GroupCommit { .. } | DurabilityMode::AsyncBatched { .. } => {
                // Register with coordinator and return epoch to wait for
                if let Some(ref gc) = self.group_commit {
                    let (epoch, should_trigger) = gc.register_transaction()?;

                    // If batch is full, signal flush thread to wake up immediately
                    if should_trigger {
                        self.flush_notifier.notify();
                    }

                    Ok(Some(epoch))
                } else {
                    // Fallback to sync if no coordinator (shouldn't happen)
                    self.coordinator
                        .flush_drained(WriterSite::Commit, true, || self.wal.drain_all())?;
                    Ok(None)
                }
            }
        }
    }

    /// Get the group commit coordinator for waiting on epochs.
    ///
    /// Returns `None` for modes that don't use group commit.
    pub fn group_commit_coordinator(&self) -> Option<&Arc<GroupCommitCoordinator>> {
        self.group_commit.as_ref()
    }

    /// Get the current (next to be allocated) LSN.
    pub fn current_lsn(&self) -> LSN {
        self.wal.current_lsn()
    }

    /// Set the next LSN to allocate.
    ///
    /// **Warning**: Recovery-only (Issue #3420). Call this during startup —
    /// before any write is accepted — to seed the allocator past every LSN
    /// already durable on disk (WAL segments and/or index manifest). Calling
    /// it during normal operation will cause duplicate LSNs.
    ///
    /// Hardened after review (PR #3428): `pub(crate)` so external users
    /// cannot corrupt allocator state, a no-op when it would move the
    /// allocator BACKWARDS (the underlying allocator uses `fetch_max`
    /// semantics), and a debug assertion that no appends have happened yet.
    pub(crate) fn set_next_lsn(&self, lsn: LSN) {
        debug_assert_eq!(
            self.total_appends(),
            0,
            "set_next_lsn is recovery-only and must run before any append"
        );
        self.wal.set_next_lsn(lsn);
    }

    /// Move the next LSN to allocate past `lsn - 1` on a promoted replica.
    ///
    /// Unlike [`Self::set_next_lsn`], this can run after an append: a
    /// bootstrap from a snapshot logs the snapshot's constraint declarations
    /// in the same process (Issue #4059). It never moves the allocator
    /// backwards, so it cannot cause a duplicate LSN. The caller must make sure
    /// that no append runs at the same time.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn raise_next_lsn(&self, lsn: LSN) {
        self.wal.set_next_lsn(lsn);
    }

    /// Get total entries appended.
    pub fn total_appends(&self) -> u64 {
        self.wal.total_appends()
    }

    /// How many times an append found its stripe full and napped before it
    /// retried (a backpressure work counter).
    pub fn backpressure_naps(&self) -> u64 {
        self.wal.backpressure_naps()
    }

    /// The minimum LSN still available to the replication feed (Issue
    /// #3355): `None` when no segment carries metadata AND nothing has been
    /// truncated this process lifetime (a fresh/empty WAL dir), in which
    /// case every LSN is still "available". Truncation-aware: once
    /// `truncate_to_lsn` has removed every sealed segment, this reports the
    /// truncation watermark + 1 rather than `None` (see
    /// [`FlushCoordinator::get_replication_min_lsn`]).
    ///
    /// Used by the replication feed to detect when a requested resume LSN
    /// has fallen behind retention/truncation (`truncate_to_lsn`) and must
    /// report `ResyncRequired` instead of silently skipping a gap.
    pub(crate) fn min_available_lsn(&self) -> Option<LSN> {
        self.coordinator.get_replication_min_lsn()
    }

    /// Best-known maximum LSN actually written to disk (Issue #3355): see
    /// [`FlushCoordinator::get_max_flushed_lsn`]. Used by the replication
    /// feed to report `primary_flushed_lsn` for lag observability.
    pub(crate) fn max_flushed_lsn(&self) -> Option<LSN> {
        self.coordinator.get_max_flushed_lsn()
    }

    /// Whether recorded holes cover each LSN in `[start, end)` (Issue #3897).
    /// See [`ConcurrentWal::lsn_gap_is_settled`].
    pub(crate) fn lsn_gap_is_settled(&self, start: LSN, end: LSN) -> bool {
        self.wal.lsn_gap_is_settled(start, end)
    }

    /// Remove recorded LSN holes that end at or below `lsn` (Issue #3897).
    pub(crate) fn forget_lsn_holes_below(&self, lsn: LSN) {
        self.wal.forget_lsn_holes_below(lsn);
    }

    /// Remove all recorded LSN holes, also from disk (Issue #3897).
    pub(crate) fn clear_lsn_holes(&self) {
        self.wal.clear_lsn_holes();
    }

    /// Seal the LSN hole ledger at the current allocator seed (Issue #3897).
    /// See [`ConcurrentWal::seal_lsn_holes`].
    pub(crate) fn seal_lsn_holes(&self) {
        self.wal.seal_lsn_holes();
    }

    /// Get total entries flushed to disk.
    pub fn total_flushed(&self) -> u64 {
        self.coordinator.total_entries_flushed()
    }

    /// Get the durability mode.
    pub fn durability_mode(&self) -> DurabilityMode {
        self.durability_mode
    }

    /// Get the number of consecutive flush errors.
    ///
    /// This can be used for health monitoring. A value > 0 indicates
    /// that the last flush(es) failed. A value >= 3 indicates a critical
    /// condition where data durability may be compromised.
    ///
    /// The counter resets to 0 after a successful flush.
    pub fn consecutive_flush_errors(&self) -> u64 {
        self.consecutive_flush_errors.load(Ordering::Relaxed)
    }

    /// Completed background-flusher loop iterations (Issue #3798).
    ///
    /// Strictly increasing while the flush thread is alive and scheduling; a
    /// value that stops advancing is the observable signal that the flusher
    /// died or wedged, and therefore that writers will soon block on full ring
    /// buffers. Always `0` for durability modes that run no flush thread
    /// (e.g. [`DurabilityMode::Synchronous`]).
    pub fn flush_heartbeat(&self) -> u64 {
        self.flush_heartbeat.load(Ordering::Relaxed)
    }

    /// Non-poison flush-cycle errors the background flusher survived
    /// (Issue #3798).
    ///
    /// Unlike [`Self::consecutive_flush_errors`] this never resets: it counts,
    /// over the process lifetime, how many times a cycle was skipped instead
    /// of taking down the flush thread.
    pub fn flush_cycle_errors(&self) -> u64 {
        self.flush_cycle_errors.load(Ordering::Relaxed)
    }

    /// Foreground writer-lock acquisitions that timed out (Issue #3804).
    ///
    /// Non-zero means a holder kept the segment writer lock longer than
    /// `acquire_timeout_ms`, for example in an fsync on a hung volume.
    pub fn writer_acquire_timeouts(&self) -> u64 {
        self.coordinator.writer_acquire_timeouts()
    }

    /// Test only: the flush coordinator, for the fsync stall hook.
    #[cfg(test)]
    pub(crate) fn coordinator_for_test(&self) -> &FlushCoordinator {
        &self.coordinator
    }

    /// Override the heartbeat staleness threshold (micros; `0` = use the
    /// computed one). Test-only, so liveness assertions need not wait seconds.
    #[cfg(test)]
    pub(crate) fn set_health_staleness_override_micros(&self, micros: u64) {
        self.health_staleness_override_micros
            .store(micros, Ordering::Relaxed);
    }

    /// Whether the background flusher's heartbeat has gone stale
    /// (Issue #3798).
    ///
    /// Two deliberate non-alarms:
    ///
    /// - **No flush thread** (e.g. [`DurabilityMode::Synchronous`]): there is
    ///   no heartbeat that *could* advance, because the write path flushes
    ///   inline. Such a WAL is never stale.
    /// - **Startup**: `last_beat_micros` is seeded at construction time, so a
    ///   system that has not completed its first cycle yet still gets a full
    ///   staleness window of grace instead of tripping instantly.
    ///
    /// Both ends of the comparison come from [`monotonic_micros`], so a clock
    /// step or a suspend/resume can neither invent staleness nor hide it.
    fn heartbeat_stale(&self) -> bool {
        if self.flush_thread.is_none() {
            return false;
        }

        let threshold_micros = match self
            .health_staleness_override_micros
            .load(Ordering::Relaxed)
        {
            0 => heartbeat_staleness_threshold(self.flush_interval).as_micros() as u64,
            overridden => overridden,
        };

        let last_beat = self.last_beat_micros.load(Ordering::Relaxed);
        monotonic_micros().saturating_sub(last_beat) > threshold_micros
    }

    /// Check if the WAL is healthy.
    ///
    /// Returns `true` when the last flush succeeded **and** the background
    /// flusher is still publishing its heartbeat. A frozen heartbeat
    /// (Issue #3798) is reported as unhealthy even though no flush has
    /// errored: a flusher that died or wedged raises no error at all, it just
    /// stops draining, and the first visible symptom would otherwise be
    /// writers blocking on full ring buffers.
    pub fn is_healthy(&self) -> bool {
        self.consecutive_flush_errors() == 0 && !self.heartbeat_stale()
    }

    /// Get the WAL directory path.
    pub fn wal_dir(&self) -> &std::path::Path {
        self.coordinator.wal_dir()
    }

    /// The bound on blocking appends currently in force, in milliseconds
    /// (`0` = unbounded, Issue #3798).
    ///
    /// Exposed so an operator -- or a configuration test -- can confirm which
    /// value actually reached the WAL rather than inferring it from the config
    /// that was handed in.
    pub fn max_append_block_ms(&self) -> u64 {
        self.wal.config().max_append_block_ms
    }

    /// Whether this WAL is encrypted at rest (a WAL cipher is configured).
    ///
    /// Used by the index key-rotation cross-layer guard (Issue #488): an
    /// index-only key rotation to a new MEK must refuse while any *other* layer
    /// (WAL/checkpoint/cold) is still encrypted under the current MEK, because
    /// switching the key provider afterward would render those un-rotated files
    /// undecryptable. Never exposes the cipher or any key material.
    #[must_use]
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn is_encrypted(&self) -> bool {
        self.wal_keyring.load().is_some()
    }

    /// The WAL DEK keyring, if this WAL is encrypted (Issues #3617, #3616).
    ///
    /// Exposed so the full-MEK rotation driver can advance the WAL DEK generation
    /// before force-rolling the active segment. Returns a clone of the shared
    /// keyring handle (a cheap `Arc` clone that shares the same inner
    /// generations), so a caller's `add_generation` is observed by every holder.
    /// Never returns key material directly — only the redacting-`Debug` handle.
    #[must_use]
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn wal_keyring(&self) -> Option<crate::encryption::wal_encryption::WalKeyring> {
        self.wal_keyring.load_full().map(|k| (*k).clone())
    }

    /// Install a WAL DEK keyring at runtime, flipping a live plaintext WAL to
    /// encrypted (Issue #3616 PR2). This is the structural seam the plaintext →
    /// encrypted enable engine drives.
    ///
    /// # Transition
    ///
    /// Only the `None` → `Some` transition is supported here. Installing when a
    /// keyring is already present is **rejected** with a structured error (never
    /// a silent replace, so no data is lost): rotation (`Some` → `Some'`) is the
    /// job of the keyring's own [`add_generation`], not this seam.
    ///
    /// # Crash-consistency / concurrency
    ///
    /// You cannot append encrypted (v18) frames into an already-open plaintext
    /// (v13) segment, so the install runs as the `advance` closure inside the
    /// existing seal→reopen hand-off ([`Self::seal_active_segment_for_rotation`]):
    /// it drains + fsyncs in-flight ring-buffer entries into the current plaintext
    /// segment, seals it, stores the keyring into the shared presence cell, then
    /// opens a fresh segment which is now written in the encrypted keyversioned
    /// format. Because the store happens **between** seal and reopen while holding
    /// the coordinator `writer` mutex, no `flush()` can interleave: every segment's
    /// header and frames use one consistent keyring state, and every acknowledged
    /// append is preserved across the flip.
    ///
    /// The store closure obeys the same lock-order contract as a rotation
    /// `advance`: it only mutates the in-memory presence cell and must not acquire
    /// any lock ordered after `wal` (no cold flush, no `historical`,
    /// no `current_timestamp`).
    ///
    /// [`add_generation`]: crate::encryption::wal_encryption::WalKeyring::add_generation
    // PR2 (#3616) ships this structural install seam; its production consumer is
    // the plaintext → encrypted enable engine (#3616 PR3), which drives it from
    // `enable_encryption` and the startup `install_pending_enable_wal_keyring` hook.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn install_wal_keyring(
        &self,
        keyring: crate::encryption::wal_encryption::WalKeyring,
    ) -> Result<()> {
        // Serialize the ENTIRE install — presence check, seal, store, reopen —
        // under a dedicated leaf mutex. Without it, the presence check below runs
        // outside the coordinator `writer` mutex while the store happens inside the
        // seal→reopen hand-off, so two concurrent installers could both observe
        // `None`, both pass the check, and both run seal→store→reopen — the second
        // silently replacing the first keyring and producing an undecryptable
        // segment. Holding this guard for the whole body makes a second concurrent
        // installer block here, then observe `Some`, and take the rejection path.
        let _install_guard = self.install_lock.lock().unwrap_or_else(|e| e.into_inner());

        // Reject a double-install: presence is a one-way None → Some transition.
        // Checked (under the install lock) before the seal so an already-encrypted
        // WAL is never re-rolled.
        if self.wal_keyring.load().is_some() {
            // A DISTINGUISHABLE precondition variant (not a generic `WalError`) so
            // the enable engine's `map_wal_install_err` maps ONLY this to
            // FAILED_PRECONDITION and leaves genuine WAL I/O / seal faults as
            // INTERNAL (Issue #3616 PR3). MCP classifies it as FAILED_PRECONDITION.
            return Err(Error::Storage(StorageError::WalKeyringAlreadyInstalled {
                reason: "a WAL keyring is already installed; runtime install only \
                         supports the plaintext → encrypted (None → Some) transition \
                         (key rotation is a separate operation)"
                    .to_string(),
            }));
        }

        let cell = Arc::clone(&self.wal_keyring);
        let new_keyring = Arc::new(keyring);
        // Store into the shared cell strictly between sealing the plaintext
        // segment and opening the fresh (now encrypted) one, under the writer
        // mutex — the atomic hand-off point.
        self.seal_active_segment_for_rotation(move || {
            cell.store(Some(new_keyring));
        })
    }

    /// Uninstall the WAL DEK keyring at runtime, flipping a live encrypted WAL
    /// back to plaintext (Issue #3616 PR4). This is the structural seam the
    /// encrypted → plaintext DISABLE engine drives — the exact inverse of
    /// [`Self::install_wal_keyring`].
    ///
    /// # Transition
    ///
    /// Only the `Some` → `None` transition is supported here. Uninstalling when
    /// NO keyring is present is **rejected** with a structured error (never a
    /// silent no-op or a spurious segment roll): a caller cannot disable
    /// encryption on an already-plaintext WAL.
    ///
    /// # Crash-consistency / concurrency
    ///
    /// Symmetric to install: you cannot append plaintext (v13) frames into an
    /// already-open encrypted (v18) segment, so the uninstall runs as the
    /// `advance` closure inside the same seal→reopen hand-off
    /// ([`Self::seal_active_segment_for_rotation`]): it drains + fsyncs in-flight
    /// ring-buffer entries into the current encrypted segment, seals it, stores
    /// `None` into the shared presence cell, then opens a fresh segment which is
    /// now written in the plaintext string-label format. Because the store
    /// happens **between** seal and reopen while holding the coordinator `writer`
    /// mutex, no `flush()` can interleave: every segment's header and frames use
    /// one consistent keyring state, and every acknowledged append is preserved
    /// across the flip.
    ///
    /// # Read capability after uninstall
    ///
    /// Dropping the keyring removes read-decrypt capability from the live cell,
    /// so [`Self::read_from`] (which snapshots the cell) can no longer decode the
    /// pre-uninstall encrypted segments still on disk. This is expected and
    /// mirrors the enable engine's inverse concern (its retired plaintext
    /// segments must be *deleted* for security): the DISABLE driver captures a
    /// plaintext index snapshot of all pre-uninstall state, then RETIRES those
    /// encrypted segments, so a reopen reconstructs from the plaintext snapshot
    /// and replays only the fresh plaintext segment. The retire is a separate
    /// driver step (mirroring [`install_wal_keyring`]'s retire being separate),
    /// not part of this seam.
    ///
    /// The store closure obeys the same lock-order contract as a rotation
    /// `advance`: it only mutates the in-memory presence cell and must not
    /// acquire any lock ordered after `wal`.
    ///
    /// [`install_wal_keyring`]: Self::install_wal_keyring
    // PR4 (#3616) ships this structural uninstall seam; its production consumer is
    // the encrypted → plaintext disable engine (#3616 PR4), which drives it from
    // `disable_encryption` and the startup disable-resume hook.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn uninstall_wal_keyring(&self) -> Result<()> {
        // Serialize the ENTIRE uninstall — presence check, seal, store, reopen —
        // under the same dedicated leaf mutex install uses. Without it, two
        // concurrent uninstallers could both observe `Some`, both pass the check,
        // and both run seal→store→reopen — the second sealing an already-plaintext
        // segment spuriously. Holding this guard for the whole body makes a second
        // concurrent uninstaller block here, then observe `None`, and take the
        // rejection path. It also serializes install against uninstall (both take
        // this same leaf), so the presence transition is never torn.
        let _install_guard = self.install_lock.lock().unwrap_or_else(|e| e.into_inner());

        // Reject when there is nothing to uninstall: presence must be `Some` for
        // this one-way Some → None transition. Checked (under the install lock)
        // before the seal so an already-plaintext WAL is never re-rolled.
        if self.wal_keyring.load().is_none() {
            // A DISTINGUISHABLE precondition variant (not a generic `WalError`) so
            // the disable engine maps ONLY this to FAILED_PRECONDITION and leaves
            // genuine WAL I/O / seal faults as INTERNAL (Issue #3616 PR4). MCP
            // classifies it as FAILED_PRECONDITION.
            return Err(Error::Storage(StorageError::WalKeyringNotInstalled {
                reason: "no WAL keyring is installed; runtime uninstall only supports the \
                         encrypted → plaintext (Some → None) transition (a plaintext WAL is \
                         already un-encrypted)"
                    .to_string(),
            }));
        }

        let cell = Arc::clone(&self.wal_keyring);
        // Store `None` into the shared cell strictly between sealing the encrypted
        // segment and opening the fresh (now plaintext) one, under the writer
        // mutex — the atomic hand-off point, the exact inverse of install.
        self.seal_active_segment_for_rotation(move || {
            cell.store(None);
        })
    }

    /// Whether every on-disk WAL segment is stamped with `key_version` — the
    /// rotation driver's "old generation fully retired" signal (Issue #3617).
    /// See [`FlushCoordinator::all_segments_use_key_version`].
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn all_segments_use_key_version(&self, key_version: u32) -> bool {
        self.coordinator.all_segments_use_key_version(key_version)
    }

    /// Retire (delete) every sealed old-generation WAL segment, keeping only
    /// segments stamped `keep_key_version` and the active segment (Issue #3617).
    /// See [`FlushCoordinator::retire_old_generation_segments`].
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn retire_old_generation_segments(&self, keep_key_version: u32) -> Result<usize> {
        self.coordinator
            .retire_old_generation_segments(keep_key_version)
    }

    /// Force-roll the active WAL segment for a full-MEK key rotation (Issue
    /// #3617): drain and durably flush every in-flight ring-buffer entry into
    /// the CURRENT (old-generation) segment, then atomically seal it, run
    /// `advance` (which flips the WAL keyring to the new generation), and open a
    /// fresh segment stamped with — and encrypting under — the new generation.
    ///
    /// # Quiesce / correctness
    ///
    /// Appends land in the lock-free ring buffer BEFORE any flush. One bounded
    /// acquisition of the segment writer lock covers the drain, the flush (with
    /// fsync) into the old segment, the seal, `advance`, and the reopen
    /// (Issue #3804). Every flush also holds this lock while it reads the write
    /// cipher and writes the segment header — so the (segment header
    /// generation, frame-encrypting generation) pair is always consistent and a
    /// batch can never straddle two generations. Any append racing the roll is
    /// picked up by the next flush and written to the segment that is current
    /// then. `advance` runs while holding only the segment writer lock, so it
    /// must not acquire any lock ordered after `wal` (no cold flush inside it).
    ///
    /// # Errors
    ///
    /// Fails when the segment writer lock is not free within
    /// `acquire_timeout_ms`. Then nothing is drained and `advance` does not run.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn seal_active_segment_for_rotation<F: FnOnce()>(&self, advance: F) -> Result<()> {
        // One bounded acquisition of the segment writer lock (Issue #3804):
        // 1. drain + flush all pending entries into the old segment, with
        //    fsync, so nothing acknowledged is left only in the ring buffer;
        // 2. seal old + flip keyring + open new.
        // On a timeout nothing is drained and `advance` does not run.
        //
        // A seal or reopen failure fails the epoch. Entries that reached disk
        // may then report an error. This is safe: no lost entry is reported
        // as durable (Issue #3908).
        let mut opened = None;
        let result = self
            .coordinator
            .rotate_drained(|| self.drain_ring_and_open_epoch(&mut opened), advance);
        self.deliver_drain_outcome(opened, &result);
        result
    }

    /// Read WAL entries from disk, starting from the specified LSN.
    ///
    /// This reads all segment files in the WAL directory and returns entries
    /// with LSN >= start_lsn. Used for recovery.
    ///
    /// Honors the configured crash-torn-tail recovery policy (Issue #3433): by
    /// default an undecodable trailing entry in the final segment stops replay
    /// there (keeping the intact prefix); with `tolerate_torn_tail = false` any
    /// parse failure hard-errors.
    pub fn read_from(&self, start_lsn: LSN) -> Result<Vec<super::WalEntry>> {
        // Thread the configured WAL cipher (if any) into the reader: encrypted
        // segments cannot be decoded without it, so an encryption-at-rest
        // database replaying its WAL tail after a crash must decrypt here.
        // Passing `None` (no encryption) preserves plaintext behavior exactly.
        // Snapshot the shared presence cell for the duration of the read. Holding
        // the guard keeps the loaded keyring alive while the reader borrows it.
        let keyring_guard = self.wal_keyring.load();
        crate::storage::wal::segment_reader::read_entries_from_dir_with_keyring(
            self.wal_dir(),
            start_lsn,
            keyring_guard.as_ref().map(|k| k.as_ref()),
            self.tolerate_torn_tail,
        )
    }

    /// Read the entries that `keep` accepts, from the first LSN on.
    ///
    /// Same recovery policy as [`read_from`](Self::read_from). `keep` sees
    /// each entry one time, in file order, and the refused entries are released
    /// segment by segment. Startup calls this once, before the first write: it
    /// also takes over the segments of earlier processes.
    pub(crate) fn read_kept(
        &self,
        keep: impl FnMut(&super::WalEntry) -> bool,
    ) -> Result<Vec<super::WalEntry>> {
        let keyring_guard = self.wal_keyring.load();
        crate::storage::wal::segment_reader::read_kept_entries_from_dir(
            self.wal_dir(),
            keyring_guard.as_ref().map(|k| k.as_ref()),
            self.tolerate_torn_tail,
            keep,
            |id, entries| self.coordinator.adopt_segment(id, entries),
        )
    }

    /// The manifest LSN that decides which segments the log can delete.
    pub(crate) fn snapshot_lsn(&self) -> &Arc<super::retention::SnapshotLsn> {
        self.coordinator.snapshot_lsn()
    }

    /// Let the log delete each sealed segment past `segments_to_retain`.
    ///
    /// For a database in a temporary directory, which nothing opens again.
    pub(crate) fn never_recovered(&self) {
        self.snapshot_lsn().set(LSN(u64::MAX));
    }

    /// Shutdown the WAL system gracefully.
    ///
    /// This signals the background thread to stop, waits for it to finish,
    /// and performs a final flush of all pending entries.
    pub fn shutdown(&mut self) {
        // Gracefully shutdown the WAL.
        // This stops accepting new writes, lets in-flight batches finish while
        // they make progress, closes the ring buffers (unblocking any parked
        // appenders via the `Closed` path), and waits for the rest with a
        // bounded deadline (Issue #3801).
        match self.wal.shutdown_graceful() {
            super::concurrent::ShutdownOutcome::Completed => {}
            super::concurrent::ShutdownOutcome::TimedOut { active_batches } => {
                // Buffers are closed; the timed-out appenders will exit via
                // `Closed`. Log and continue — stalling shutdown forever is
                // the bug #3801 fixes.
                super::log_wal_diagnostic(&format!(
                    "WAL shutdown timed out with {active_batches} appenders still \
                     in flight; buffers are closed, they will exit via the \
                     Closed path"
                ));
            }
        }

        // Signal shutdown
        self.shutdown_signal.store(true, Ordering::Relaxed);

        // Wake up flush thread so it can see the shutdown signal
        self.flush_notifier.notify();

        // Wait for flush thread to finish
        if let Some(handle) = self.flush_thread.take() {
            let _ = handle.join();
        } else if matches!(self.durability_mode, DurabilityMode::Synchronous) {
            // No flush thread: write what a timed-out caller left in the ring
            // buffer (Issue #3804). The wait is bounded by `acquire_timeout_ms`.
            if let Err(e) = self.flush() {
                super::log_wal_diagnostic(&format!(
                    "WAL shutdown could not flush buffered entries: {e}"
                ));
            }
        }
    }
}

impl Drop for ConcurrentWalSystem {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests;
