//! Background replica applier (Issue #3355, Slice B).
//!
//! [`ReplicaApplierHandle`] owns a [`ReplicationSource`] and drives the
//! fetch → apply-complete-frames → publish-progress → periodic-persist loop
//! on a dedicated background thread, following this repo's background-thread
//! idiom (`FlushThread`, `src/storage/wal/flush_coordinator.rs`): an
//! `Arc<AtomicBool>` shutdown flag + `JoinHandle` + `Drop` that stops and
//! joins the thread.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::db::ReplicaProgressStats;
use crate::storage::wal::WalEntry;

use super::apply::{ReplicaStorageHandles, apply_replica_batch};
use super::feed::{FetchOutcome, LsnRange};
use super::source::ReplicationSource;

const STATE_CONNECTING: u8 = 0;
const STATE_STREAMING: u8 = 1;
const STATE_RESYNC_REQUIRED: u8 = 2;
const STATE_STOPPED: u8 = 3;

fn state_str(state: u8) -> &'static str {
    match state {
        STATE_STREAMING => "streaming",
        STATE_RESYNC_REQUIRED => "resync_required",
        STATE_STOPPED => "stopped",
        _ => "connecting",
    }
}

/// Options controlling a replica applier's polling/persistence cadence.
///
/// Re-exported at `crate::db::replication::ReplicationOptions` (the public
/// surface); kept here too since the applier is the thing that actually reads
/// it.
#[derive(Debug, Clone)]
pub struct ReplicationOptions {
    /// How long to wait between fetch attempts when there is nothing new (or
    /// after a fetch error / resync-required state).
    pub poll_interval: Duration,
    /// Maximum WAL entries requested per `fetch_entries` call.
    pub batch_max_entries: usize,
    /// Persist indexes after at least this much wall-clock time has elapsed
    /// since the last persist, provided at least one entry was applied.
    /// `None` disables the time-based trigger (count-based persistence via
    /// `persist_every_entries` still applies).
    pub persist_every: Option<Duration>,
    /// Persist indexes after at least this many WAL entries have been applied
    /// since the last persist. `0` disables the count-based trigger.
    pub persist_every_entries: u64,
}

impl Default for ReplicationOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(50),
            batch_max_entries: 500,
            persist_every: Some(Duration::from_secs(5)),
            persist_every_entries: 500,
        }
    }
}

/// Shared, atomics-based replica progress/lag state.
///
/// Cheap to read frequently (all-atomic except the rare `last_error` string),
/// so `stats()` and `replication_progress()` can poll it without contending
/// with the applier thread.
pub(crate) struct ReplicaProgress {
    state: AtomicU8,
    last_applied_lsn: AtomicU64,
    /// `0` sentinel means "not yet observed" (LSNs start at 1).
    primary_flushed_lsn: AtomicU64,
    /// `i64::MIN` sentinel means "not yet observed".
    last_applied_wallclock_micros: AtomicI64,
    /// `i64::MIN` sentinel means "not yet observed".
    last_primary_wallclock_micros: AtomicI64,
    last_error: Mutex<Option<String>>,
    /// Last index-persist failure. Stored apart from `last_error`.
    /// A good fetch clears `last_error` every poll and would hide it.
    last_persist_error: Mutex<Option<String>>,
}

impl ReplicaProgress {
    fn new(start_lsn: u64) -> Self {
        Self {
            state: AtomicU8::new(STATE_CONNECTING),
            last_applied_lsn: AtomicU64::new(start_lsn.saturating_sub(1)),
            primary_flushed_lsn: AtomicU64::new(0),
            last_applied_wallclock_micros: AtomicI64::new(i64::MIN),
            last_primary_wallclock_micros: AtomicI64::new(i64::MIN),
            last_error: Mutex::new(None),
            last_persist_error: Mutex::new(None),
        }
    }

    pub(crate) fn last_applied_lsn(&self) -> u64 {
        self.last_applied_lsn.load(Ordering::Acquire)
    }

    fn set_error(&self, message: String) {
        if let Ok(mut guard) = self.last_error.lock() {
            *guard = Some(message);
        }
    }

    fn clear_error(&self) {
        if let Ok(mut guard) = self.last_error.lock() {
            *guard = None;
        }
    }

    /// Snapshot for `DatabaseStats.replication.replica` / `replication_progress()`.
    pub(crate) fn snapshot(&self) -> ReplicaProgressStats {
        let state = self.state.load(Ordering::Acquire);
        let last_applied_lsn = self.last_applied_lsn.load(Ordering::Acquire);
        let primary_flushed_raw = self.primary_flushed_lsn.load(Ordering::Acquire);
        let primary_flushed_lsn = (primary_flushed_raw > 0).then_some(primary_flushed_raw);
        let entries_behind = primary_flushed_lsn.map(|p| p.saturating_sub(last_applied_lsn));

        let lag_ms = match entries_behind {
            Some(n) if n > 0 => {
                let last_ts = self.last_applied_wallclock_micros.load(Ordering::Acquire);
                let primary_ts = self.last_primary_wallclock_micros.load(Ordering::Acquire);
                if last_ts > i64::MIN && primary_ts > i64::MIN {
                    Some((primary_ts.saturating_sub(last_ts)).max(0) as u64 / 1000)
                } else {
                    Some(0)
                }
            }
            _ => Some(0),
        };

        let last_error = self
            .last_error
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| self.last_persist_error.lock().ok().and_then(|g| g.clone()));

        ReplicaProgressStats {
            state: state_str(state).to_string(),
            last_applied_lsn,
            primary_flushed_lsn,
            entries_behind,
            lag_ms,
            last_error,
        }
    }
}

/// Handle to a running background replica applier thread.
///
/// Dropping it stops and joins the thread (mirrors `FlushThread`). Promotion
/// (`AletheiaDB::promote_to_primary`) takes the handle out of the database's
/// slot and drops it explicitly so it can read `last_applied_lsn()` first.
pub(crate) struct ReplicaApplierHandle {
    pub(crate) progress: Arc<ReplicaProgress>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ReplicaApplierHandle {
    /// Spawn the background applier thread, resuming from `start_lsn`
    /// (inclusive -- the first `fetch_entries` call requests exactly this
    /// LSN).
    pub(crate) fn spawn(
        handles: ReplicaStorageHandles,
        mut source: Box<dyn ReplicationSource>,
        opts: ReplicationOptions,
        start_lsn: u64,
    ) -> Self {
        let start_lsn = start_lsn.max(1);
        let progress = Arc::new(ReplicaProgress::new(start_lsn));
        let shutdown = Arc::new(AtomicBool::new(false));

        let progress_for_thread = Arc::clone(&progress);
        let shutdown_for_thread = Arc::clone(&shutdown);

        let thread_handle = thread::spawn(move || {
            run_applier_loop(
                &handles,
                source.as_mut(),
                &opts,
                &progress_for_thread,
                &shutdown_for_thread,
            );
        });

        Self {
            progress,
            shutdown,
            handle: Some(thread_handle),
        }
    }

    /// A live snapshot of this applier's progress.
    pub(crate) fn progress_snapshot(&self) -> ReplicaProgressStats {
        self.progress.snapshot()
    }
}

impl Drop for ReplicaApplierHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Retry delay after a failed persist when `persist_every` is unset.
const PERSIST_RETRY_FALLBACK: Duration = Duration::from_secs(5);
/// Longest retry delay after a failed persist.
const PERSIST_RETRY_MAX: Duration = Duration::from_secs(60);

/// When the next periodic index persist is due.
struct PersistSchedule {
    since_entries: u64,
    last_at: Instant,
    /// After a failure: no new attempt before this time.
    retry_not_before: Option<Instant>,
}

impl PersistSchedule {
    fn new(now: Instant) -> Self {
        Self {
            since_entries: 0,
            last_at: now,
            retry_not_before: None,
        }
    }

    fn is_due(&self, opts: &ReplicationOptions, now: Instant) -> bool {
        if self.since_entries == 0 || self.retry_not_before.is_some_and(|t| now < t) {
            return false;
        }
        let by_count =
            opts.persist_every_entries > 0 && self.since_entries >= opts.persist_every_entries;
        let by_time = opts
            .persist_every
            .is_some_and(|d| now.saturating_duration_since(self.last_at) >= d);
        by_count || by_time
    }

    /// Apply the result of a persist attempt at `applied_lsn`.
    ///
    /// On success, reset the schedule and clear the error. On failure, keep
    /// the counts, wait, log the error, and store it in `progress`.
    fn settle(
        &mut self,
        result: crate::core::error::Result<()>,
        applied_lsn: u64,
        opts: &ReplicationOptions,
        progress: &ReplicaProgress,
        now: Instant,
    ) {
        match result {
            Ok(()) => {
                self.since_entries = 0;
                self.last_at = now;
                self.retry_not_before = None;
                if let Ok(mut g) = progress.last_persist_error.lock() {
                    *g = None;
                }
            }
            Err(e) => {
                let message = format!("index persist failed at LSN {applied_lsn}: {e}; will retry");
                crate::storage::wal::log_wal_diagnostic(&format!("Replica: {message}"));
                if let Ok(mut g) = progress.last_persist_error.lock() {
                    *g = Some(message);
                }
                let delay = opts
                    .persist_every
                    .unwrap_or(PERSIST_RETRY_FALLBACK)
                    .min(PERSIST_RETRY_MAX)
                    .max(opts.poll_interval);
                self.retry_not_before = Some(now + delay);
            }
        }
    }
}

fn run_applier_loop(
    handles: &ReplicaStorageHandles,
    source: &mut dyn ReplicationSource,
    opts: &ReplicationOptions,
    progress: &Arc<ReplicaProgress>,
    shutdown: &Arc<AtomicBool>,
) {
    let mut persist = PersistSchedule::new(Instant::now());
    // Fetched-but-not-yet-applied entries, accumulated ACROSS polls: see
    // `apply_replica_batch`'s doc comment for why a transport that returns
    // small batches per call requires this (otherwise a multi-op
    // transaction's commit band longer than one fetch could stall forever).
    let mut pending: Vec<WalEntry> = Vec::new();
    // The next LSN to request: one past the last entry received. With
    // skipped LSN ranges (Issue #3897), `pending.len()` no longer tells it.
    let mut next_lsn = progress.last_applied_lsn().saturating_add(1);

    while !shutdown.load(Ordering::Acquire) {
        // Request only the entries not already buffered in `pending`.
        let from_lsn = next_lsn;

        match source.fetch_entries(from_lsn, opts.batch_max_entries) {
            Ok(FetchOutcome::Entries {
                entries,
                skipped,
                primary_flushed_lsn,
                primary_wallclock_micros,
            }) => {
                progress
                    .primary_flushed_lsn
                    .store(primary_flushed_lsn, Ordering::Release);
                progress
                    .last_primary_wallclock_micros
                    .store(primary_wallclock_micros, Ordering::Release);
                progress.state.store(STATE_STREAMING, Ordering::Release);
                progress.clear_error();

                // Trust boundary: a conforming source (the in-process feed /
                // TCP server) already guarantees a batch starting at exactly
                // `from_lsn` that is dense except for its declared skips, but
                // `ReplicationSource` is a trait -- verify anyway so a buggy
                // source can never make this replica silently skip an
                // undeclared LSN or tear a frame. A non-conforming batch is
                // dropped whole (re-requested next poll).
                match batch_continuity_error(&entries, &skipped, from_lsn) {
                    Some(msg) => progress.set_error(msg),
                    None => {
                        if let Some(last) = entries.last() {
                            next_lsn = last.lsn.0.saturating_add(1);
                        }
                        pending.extend(entries);
                    }
                }

                if !pending.is_empty() {
                    match apply_replica_batch(handles, &mut pending) {
                        Ok(Some(applied)) => {
                            progress
                                .last_applied_lsn
                                .store(applied.lsn, Ordering::Release);
                            progress
                                .last_applied_wallclock_micros
                                .store(applied.wallclock_micros, Ordering::Release);
                            persist.since_entries = persist
                                .since_entries
                                .saturating_add(applied.entries_applied);
                        }
                        Ok(None) => {
                            // No complete frame yet even across everything
                            // buffered so far; keep accumulating on the next
                            // poll(s) until the completing CommitTx arrives.
                        }
                        Err(e) => {
                            progress.set_error(format!("apply failed: {e}"));
                        }
                    }
                }
            }
            Ok(FetchOutcome::ResyncRequired { min_available_lsn }) => {
                progress
                    .state
                    .store(STATE_RESYNC_REQUIRED, Ordering::Release);
                progress.set_error(format!(
                    "resync required: requested LSN {from_lsn} is below the primary's \
                     minimum available LSN ({min_available_lsn}); this replica must be \
                     re-bootstrapped from a fresh snapshot"
                ));
                // Deliberately idle: never skip ahead. The thread stays alive
                // so an operator can observe the state; only a fresh
                // `bootstrap_replica`/`start_replication` call recovers.
            }
            Err(e) => {
                progress.state.store(STATE_CONNECTING, Ordering::Release);
                progress.set_error(format!("fetch failed: {e}"));
            }
        }

        // Periodic durability: persist indexes stamped with `applied_lsn` (a
        // PRIMARY-space coordinate, distinct from this replica's own local
        // WAL LSN space, which the applier never appends to) so a restarted
        // replica resumes from here instead of re-streaming from scratch.
        if let Some((manager, tracker)) = handles.persistence.as_ref()
            && persist.is_due(opts, Instant::now())
        {
            let applied_lsn = progress.last_applied_lsn();
            let result = crate::storage::index_persistence::operations::persist_all_indexes_at_lsn(
                &handles.current,
                &handles.historical,
                &handles.temporal_indexes,
                manager,
                tracker,
                applied_lsn,
            );
            persist.settle(result, applied_lsn, opts, progress, Instant::now());
        }

        park_for(shutdown, opts.poll_interval);
    }

    progress.state.store(STATE_STOPPED, Ordering::Release);
}

/// `None` if `entries` is a dense LSN run starting exactly at `expected_lsn`,
/// with only the gaps that `skipped` declares (an empty batch is trivially
/// conforming); otherwise a description of the first violation. Each skip
/// must be non-empty, in order, and end at an entry of the batch
/// (Issue #3897). See the call site for why this is enforced.
pub(crate) fn batch_continuity_error(
    entries: &[WalEntry],
    skipped: &[LsnRange],
    expected_lsn: u64,
) -> Option<String> {
    let mut expected = expected_lsn;
    let mut skips = skipped.iter().peekable();
    for entry in entries {
        if let Some(skip) = skips.next_if(|s| s.start == expected) {
            if skip.end <= skip.start || entry.lsn.0 != skip.end {
                return Some(format!(
                    "replication source returned a bad skip [{}, {}) before LSN {}; \
                     dropping batch and re-requesting",
                    skip.start, skip.end, entry.lsn.0
                ));
            }
            expected = skip.end;
        }
        if entry.lsn.0 != expected {
            return Some(format!(
                "replication source returned a non-contiguous batch: expected LSN \
                 {expected}, got {}; dropping batch and re-requesting",
                entry.lsn.0
            ));
        }
        expected = expected.wrapping_add(1);
    }
    if let Some(skip) = skips.next() {
        return Some(format!(
            "replication source returned a skip [{}, {}) that ends at no entry of the \
             batch; dropping batch and re-requesting",
            skip.start, skip.end
        ));
    }
    None
}

/// Sleep for up to `dur`, checking `shutdown` in small increments so a
/// shutdown request is picked up promptly rather than after the full
/// interval.
fn park_for(shutdown: &AtomicBool, dur: Duration) {
    let step = Duration::from_millis(10).min(dur.max(Duration::from_millis(1)));
    let mut waited = Duration::ZERO;
    while waited < dur && !shutdown.load(Ordering::Acquire) {
        thread::sleep(step);
        waited += step;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::{Error, StorageError};
    use crate::core::hlc::HybridTimestamp;
    use crate::storage::wal::{LSN, WalOperation};

    fn opts() -> ReplicationOptions {
        ReplicationOptions {
            poll_interval: Duration::from_millis(50),
            persist_every: Some(Duration::from_secs(5)),
            persist_every_entries: 10,
            ..ReplicationOptions::default()
        }
    }

    fn disk_full() -> Error {
        Error::Storage(StorageError::PersistenceError("disk full".to_string()))
    }

    #[test]
    fn failed_persist_keeps_counts_and_backs_off() {
        let (opts, progress, t0) = (opts(), ReplicaProgress::new(1), Instant::now());
        let mut s = PersistSchedule::new(t0);
        s.since_entries = 12;
        assert!(s.is_due(&opts, t0));

        s.settle(Err(disk_full()), 12, &opts, &progress, t0);

        assert_eq!(s.since_entries, 12, "pending count must survive a failure");
        assert!(!s.is_due(&opts, t0), "must back off after a failure");
        assert!(
            s.is_due(&opts, t0 + Duration::from_secs(6)),
            "must retry after the back-off"
        );
    }

    #[test]
    fn failed_persist_is_visible_and_survives_fetch_clear() {
        let (opts, progress, t0) = (opts(), ReplicaProgress::new(1), Instant::now());
        let mut s = PersistSchedule::new(t0);
        s.since_entries = 12;

        s.settle(Err(disk_full()), 42, &opts, &progress, t0);
        progress.clear_error(); // a good fetch does this every poll

        let err = progress.snapshot().last_error.expect("error must show");
        assert!(
            err.contains("disk full") && err.contains("42"),
            "got: {err}"
        );
    }

    #[test]
    fn retry_delay_uses_fallback_cap_and_poll_floor() {
        let (progress, t0) = (ReplicaProgress::new(1), Instant::now());
        let mut s = PersistSchedule::new(t0);

        let none = ReplicationOptions {
            persist_every: None,
            ..opts()
        };
        s.settle(Err(disk_full()), 1, &none, &progress, t0);
        assert_eq!(s.retry_not_before, Some(t0 + PERSIST_RETRY_FALLBACK));

        let long = ReplicationOptions {
            persist_every: Some(Duration::from_secs(3600)),
            ..opts()
        };
        s.settle(Err(disk_full()), 1, &long, &progress, t0);
        assert_eq!(s.retry_not_before, Some(t0 + PERSIST_RETRY_MAX));

        let slow_poll = ReplicationOptions {
            persist_every: Some(Duration::from_millis(10)),
            poll_interval: Duration::from_millis(200),
            ..opts()
        };
        s.settle(Err(disk_full()), 1, &slow_poll, &progress, t0);
        assert_eq!(s.retry_not_before, Some(t0 + Duration::from_millis(200)));
    }

    #[test]
    fn is_due_boundaries() {
        let (opts, t0) = (opts(), Instant::now());
        let mut s = PersistSchedule::new(t0);
        assert!(!s.is_due(&opts, t0 + Duration::from_secs(60)), "no entries");

        s.since_entries = 1;
        assert!(!s.is_due(&opts, t0 + Duration::from_millis(4999)));
        assert!(s.is_due(&opts, t0 + Duration::from_secs(5)));

        s.retry_not_before = Some(t0 + Duration::from_secs(10));
        assert!(!s.is_due(&opts, t0 + Duration::from_millis(9999)));
        assert!(s.is_due(&opts, t0 + Duration::from_secs(10)));
    }

    #[test]
    fn zero_entry_threshold_disables_count_trigger() {
        let (t0, mut s) = (Instant::now(), PersistSchedule::new(Instant::now()));
        let o = ReplicationOptions {
            persist_every: None,
            persist_every_entries: 0,
            ..opts()
        };
        s.since_entries = u64::MAX;
        assert!(!s.is_due(&o, t0 + Duration::from_secs(3600)));
    }

    #[test]
    fn repeated_failure_moves_retry_forward_and_fetch_error_wins() {
        let (opts, progress, t0) = (opts(), ReplicaProgress::new(1), Instant::now());
        let mut s = PersistSchedule::new(t0);
        s.since_entries = 12;
        s.settle(Err(disk_full()), 12, &opts, &progress, t0);
        let t1 = t0 + Duration::from_secs(6);
        s.settle(Err(disk_full()), 12, &opts, &progress, t1);
        assert_eq!(s.retry_not_before, Some(t1 + Duration::from_secs(5)));

        progress.set_error("fetch failed: down".to_string());
        let err = progress.snapshot().last_error.expect("error must show");
        assert!(err.contains("fetch failed"), "got: {err}");
    }

    #[test]
    fn successful_persist_resets_schedule_and_clears_error() {
        let (opts, progress, t0) = (opts(), ReplicaProgress::new(1), Instant::now());
        let mut s = PersistSchedule::new(t0);
        s.since_entries = 12;
        s.settle(Err(disk_full()), 12, &opts, &progress, t0);

        let t1 = t0 + Duration::from_secs(6);
        s.settle(Ok(()), 12, &opts, &progress, t1);

        assert_eq!(s.since_entries, 0);
        assert_eq!(s.last_at, t1);
        assert!(s.retry_not_before.is_none());
        assert!(progress.snapshot().last_error.is_none());
    }

    fn entry(lsn: u64) -> WalEntry {
        WalEntry {
            lsn: LSN(lsn),
            timestamp: HybridTimestamp::new_unchecked(1, 0),
            operation: WalOperation::BeginTx { tx_id: 1 },
            checksum: 0,
            framed: true,
            segment_version: None,
        }
    }

    fn skip(start: u64, end: u64) -> LsnRange {
        LsnRange { start, end }
    }

    /// Review finding #1 (Issue #3355): the applier must reject any batch
    /// that is not a dense run starting exactly at the requested LSN, so a
    /// non-conforming source can never make it skip or tear.
    #[test]
    fn conforming_batches_pass() {
        assert!(batch_continuity_error(&[], &[], 5).is_none());
        assert!(batch_continuity_error(&[entry(5)], &[], 5).is_none());
        assert!(batch_continuity_error(&[entry(5), entry(6), entry(7)], &[], 5).is_none());
    }

    #[test]
    fn head_mismatch_is_rejected() {
        let err = batch_continuity_error(&[entry(6)], &[], 5).expect("must reject");
        assert!(err.contains("expected LSN 5"), "got: {err}");
    }

    #[test]
    fn interior_gap_is_rejected() {
        let err = batch_continuity_error(&[entry(5), entry(7)], &[], 5).expect("must reject");
        assert!(err.contains("expected LSN 6"), "got: {err}");
    }

    /// Issue #3897: a gap that the source declares as skipped is accepted.
    #[test]
    fn declared_skips_pass() {
        assert!(batch_continuity_error(&[entry(5), entry(7)], &[skip(6, 7)], 5).is_none());
        assert!(batch_continuity_error(&[entry(8), entry(9)], &[skip(5, 8)], 5).is_none());
        assert!(
            batch_continuity_error(
                &[entry(5), entry(7), entry(10)],
                &[skip(6, 7), skip(8, 10)],
                5
            )
            .is_none()
        );
    }

    /// A skip must end at an entry. A trailing skip could cover LSNs that a
    /// restarted primary hands out again.
    #[test]
    fn skip_after_the_last_entry_is_rejected() {
        let err = batch_continuity_error(&[entry(5)], &[skip(6, 8)], 5).expect("must reject");
        assert!(err.contains("skip"), "got: {err}");
        let err = batch_continuity_error(&[], &[skip(5, 8)], 5).expect("must reject");
        assert!(err.contains("skip"), "got: {err}");
    }

    /// A skip that does not match the gap, an empty skip, or skips out of
    /// order are rejected.
    #[test]
    fn malformed_skips_are_rejected() {
        // Skip too short for the gap.
        assert!(batch_continuity_error(&[entry(5), entry(8)], &[skip(6, 7)], 5).is_some());
        // Skip over an LSN that the batch holds.
        assert!(batch_continuity_error(&[entry(5), entry(6)], &[skip(5, 6)], 5).is_some());
        // Empty and inverted skips.
        assert!(batch_continuity_error(&[entry(5), entry(6)], &[skip(6, 6)], 5).is_some());
        assert!(batch_continuity_error(&[entry(5), entry(6)], &[skip(7, 6)], 5).is_some());
        // Out of order.
        assert!(
            batch_continuity_error(
                &[entry(5), entry(7), entry(10)],
                &[skip(8, 10), skip(6, 7)],
                5
            )
            .is_some()
        );
    }
}
