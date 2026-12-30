//! Background persistence worker.
//!
//! This module manages the background thread responsible for automatic index persistence.
//! It implements the persistence loop, policy checking, and crash safety mechanisms.
//!
//! # Responsibilities
//!
//! - **Policy Enforcement**: Monitors mutation counts and time elapsed for each index type.
//! - **Automatic Triggering**: Executes persistence operations when thresholds are met.
//! - **Graceful Shutdown**: Saves all indexes one last time on shutdown, unless
//!   the files on disk are up to date or the database closes with
//!   `PersistenceConfig::persist_on_shutdown` off.
//! - **Crash Safety**: Isolates persistence failures from the main application thread.
//!
//! # Architecture
//!
//! ```text
//! ┌──────────────────────┐
//! │  PersistenceTracker  │◄───────┐
//! │ (Mutation Counters)  │        │ Checks
//! └──────────────────────┘        │ Counters
//!                                 │
//! ┌──────────────────────┐   ┌────┴────────────┐
//! │   Main Thread        │   │ Background      │
//! │ (Writes/Mutations)   │   │ Persistence     │
//! └──────────────────────┘   │ Worker Thread   │
//!                            └────┬────────────┘
//!                                 │
//!                                 │ Triggers
//!                                 │ Save
//!                                 ▼
//!                        ┌──────────────────────┐
//!                        │ Operations Module    │
//!                        │ (persist_*_index)    │
//!                        └──────────────────────┘
//! ```
//!
//! # Persistence Loop
//!
//! The worker thread runs in a loop with a 1-second sleep interval. In each iteration:
//! 1. Checks for shutdown signal.
//! 2. Evaluates policies for each index type (vector, graph, temporal, strings).
//! 3. If a threshold is met (mutations or time), triggers persistence for that index.
//!    An index that has nothing new since its last save is skipped.
//! 4. Logs any errors but continues running (unless it panics).
//!
//! A save copies the graph and the history under their locks, and then converts
//! and writes the copy with no lock held. So a commit waits for the copy only.
//!
//! # Crash Safety
//!
//! The entire worker loop is wrapped in `std::panic::catch_unwind`. If the persistence
//! logic panics (e.g., due to a bug or memory corruption):
//! 1. The panic is caught and logged to stderr.
//! 2. The `stopped_flag` is set to `true`.
//! 3. The main application continues running, but automatic persistence stops.
//! 4. Users are warned via stderr that persistence has failed.
//!
//! This ensures that a bug in the persistence layer doesn't crash the database.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::RwLock;

use crate::api::transaction::write::InFlightLsns;
use crate::core::commit_clock::CommitClock;
use crate::index::temporal::TemporalIndexes;
use crate::storage::current::CurrentStorage;
use crate::storage::historical::HistoricalStorage;
use crate::storage::index_persistence::IndexPersistenceManager;
use crate::storage::wal::concurrent_system::ConcurrentWalSystem;

use super::formats::{
    GraphIndexManifestEntry, IndexManifest, PersistencePolicies, StringInternerManifestEntry,
    TemporalAdjacencyIndexManifestEntry,
};
use super::operations::{
    copy_state, persist_all_indexes_at_lsn, persist_graph_index_from_snapshot,
    persist_string_interner, persist_temporal_adjacency_index,
    persist_temporal_index_from_snapshot, persist_vector_indexes,
};
use super::tracker::{IndexPart, PersistenceTracker};

/// Update the manifest file to reflect persisted index state.
///
/// **CRITICAL**: This function must be called after any index persistence operation
/// during background persistence. Without this, the manifest becomes stale/missing,
/// causing recovery failures after crashes (e.g., string interner ID mismatches).
///
/// # Parameters
///
/// * `snapshot_lsn` - The LSN captured BEFORE persistence started. This is critical
///   for crash recovery: the manifest must record a conservative LSN that is guaranteed
///   to be consistent with the persisted data. If we used the current LSN (after
///   persistence), concurrent writes could cause the manifest to reference a state
///   ahead of what's on disk, leading to data loss during WAL replay.
///
/// * `node_count`, `edge_count` - The exact counts of nodes/edges that were persisted.
///   These should be captured at the same time as the snapshot LSN to ensure consistency.
///
/// # Background
///
/// Issue #1011: Before this fix, the manifest was ONLY saved during clean shutdown
/// via `persist_all_indexes`. This caused a critical bug:
/// 1. Background worker saves indexes (graph.idx, temporal.idx, interner.idx)
/// 2. Manifest is NOT updated (remains stale or doesn't exist)
/// 3. Process crashes or is killed via Ctrl+C
/// 4. On restart: indexes exist but manifest is missing
/// 5. Recovery loads interner but temporal data references missing string IDs
///
/// This function ensures the manifest stays in sync with persisted index files,
/// enabling successful recovery even without clean shutdown.
///
/// # Error Handling
///
/// Errors are logged but swallowed to prevent killing the background persistence thread.
/// Manifest save failures are non-fatal since:
/// - Index files are still valid (can be loaded with best-effort recovery)
/// - Next persistence cycle will retry manifest save
/// - WAL provides durability for data
pub(crate) fn update_manifest(
    manager: &Arc<IndexPersistenceManager>,
    historical: &Arc<RwLock<HistoricalStorage>>,
    tracker: &Arc<PersistenceTracker>,
    node_count: u64,
    edge_count: u64,
    string_count: u64,
) {
    // CRITICAL: Use the safe manifest LSN from tracker, which is the minimum
    // LSN of all persisted components. This prevents the manifest from
    // claiming consistency up to an LSN that some components haven't reached yet.
    let safe_lsn = tracker.get_safe_manifest_lsn();
    let mut manifest = IndexManifest::new(safe_lsn);

    // Add string interner entry (always present if any data exists)
    if string_count > 0 {
        manifest.string_interner = Some(StringInternerManifestEntry {
            interner_file: "strings/interner.idx".to_string(),
            string_count,
        });
    }

    // Add graph index entry if we have nodes/edges
    if node_count > 0 || edge_count > 0 {
        manifest.graph_index = Some(GraphIndexManifestEntry {
            adjacency_file: "graph/adjacency.idx".to_string(),
            node_count,
            edge_count,
        });
    }

    // Add temporal adjacency index entry if configured
    let hist_read = historical.read();
    if let Some(adj_index) = hist_read.get_temporal_adjacency_index() {
        let total_entries: usize = adj_index
            .outgoing
            .iter()
            .map(|entry| entry.value().len())
            .sum();
        let node_count = adj_index.outgoing.len();

        if total_entries > 0 {
            manifest.temporal_adjacency_index = Some(TemporalAdjacencyIndexManifestEntry {
                adjacency_file: "temporal_adjacency/adjacency.idx".to_string(),
                entry_count: total_entries as u64,
                node_count: node_count as u64,
            });
        }
    }
    drop(hist_read);

    // Save manifest (swallow errors to avoid killing background thread)
    // Note: Using eprintln! for consistency with other error handling in this module.
    // The `tracing` crate is optional and behind feature flags, while this module
    // consistently uses eprintln! for direct stderr logging.
    if let Err(e) = manager.save_manifest(&manifest) {
        eprintln!("Background persistence: Failed to save manifest: {e}");
    }
}

/// Classify a background-persist failure as *deterministic* (cannot succeed on
/// retry until the process restarts with a raised cap) vs *transient* (I/O, or a
/// feature-gap that self-heals when the offending entity is edited; a later
/// attempt may succeed).
///
/// This matches a **structured** signal — a typed
/// [`StorageError::CapacityExceeded`](crate::core::error::StorageError::CapacityExceeded)
/// (configurable interner cap) — rather than scraping Display text, so a future
/// reword of an error message can never silently reintroduce the infinite-retry
/// hang. The persist pipeline preserves that variant to the worker via
/// [`IndexPersistenceError::into_persist_storage_error`](crate::storage::index_persistence::error::IndexPersistenceError::into_persist_storage_error).
///
/// Only genuine capacity/intern-exhaustion is deterministic. Notably the
/// Array/SparseVector "not yet supported for persistence" case is TRANSIENT: it
/// self-heals the moment the offending node/edge is updated or deleted, so it
/// must NOT permanently suspend the whole index (a `{:?}`/reword-proof structural
/// distinction, not a message-substring one). Pure I/O / disk failures are
/// likewise transient.
pub(crate) fn is_deterministic_persist_failure(e: &crate::core::error::Error) -> bool {
    matches!(
        e,
        crate::core::error::Error::Storage(
            crate::core::error::StorageError::CapacityExceeded { .. }
        )
    )
}

/// Per-index background-persist suspension latch (configurable interner cap fix).
///
/// On a **deterministic** persist failure (string-interner capacity exhausted,
/// or a value that cannot be interned) the affected index is SUSPENDED: no
/// further background attempts are made until the process restarts. This
/// replaces the pre-fix infinite 1-second retry that pegged a CPU and spammed
/// stderr forever on a capacity exhaustion — retrying is futile because raising
/// the cap requires a restart. Suspension is per-index, so a deterministic
/// failure on one index never silences the others. **Transient** (I/O) failures
/// do not suspend and stay on the normal cadence.
#[derive(Default)]
pub(crate) struct PersistSuspension {
    /// Once `true`, this index makes no further background-persist attempts.
    suspended: AtomicBool,
    /// Number of real persist attempts made (a suspended index makes none).
    /// Observability / test hook: after a deterministic failure this reaches
    /// exactly 1 and then stops.
    attempts: AtomicU64,
    /// Number of actionable "suspended" log lines emitted. Guaranteed to be at
    /// most 1 (emitted only on the transition into the suspended state). Test
    /// hook so a test can assert the log fires exactly once without capturing
    /// stderr.
    log_emits: AtomicU64,
}

impl PersistSuspension {
    /// Whether this index is suspended (no further attempts until restart).
    pub(crate) fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::Acquire)
    }

    /// Total real persist attempts made for this index (observability / test
    /// hook: after a deterministic failure this reaches exactly 1 and stops).
    #[cfg(test)]
    pub(crate) fn attempts(&self) -> u64 {
        self.attempts.load(Ordering::Acquire)
    }

    /// Number of actionable suspend-transition log lines emitted (0 or 1).
    #[cfg(test)]
    pub(crate) fn log_emits(&self) -> u64 {
        self.log_emits.load(Ordering::Acquire)
    }

    /// Run one persist attempt for `index_label` unless the index is suspended.
    ///
    /// Returns `Some(true)` on success, `Some(false)` on a handled failure, and
    /// `None` when skipped because the index was already suspended. A
    /// deterministic failure latches the suspension and logs (once); a transient
    /// failure logs on the normal cadence and leaves the index attemptable.
    pub(crate) fn attempt<T, F>(&self, index_label: &str, f: F) -> Option<bool>
    where
        F: FnOnce() -> crate::core::error::Result<T>,
    {
        if self.is_suspended() {
            return None;
        }
        self.attempts.fetch_add(1, Ordering::AcqRel);
        match f() {
            Ok(_) => Some(true),
            Err(e) => {
                let message = e.to_string();
                if is_deterministic_persist_failure(&e) {
                    // Latch suspension and log EXACTLY ONCE, on the transition.
                    if !self.suspended.swap(true, Ordering::AcqRel) {
                        self.log_emits.fetch_add(1, Ordering::AcqRel);
                        eprintln!(
                            "Background persistence SUSPENDED for {index_label}: {message}. The \
                             string interner is at capacity (limit is configured by \
                             `persistence.max_interned_strings`). NO DATA HAS BEEN LOST — the WAL \
                             is the source of truth; only the on-disk index snapshot is now stale. \
                             Raise `persistence.max_interned_strings` and RESTART to resume \
                             background index persistence."
                        );
                    }
                    Some(false)
                } else {
                    // Transient (I/O): keep the normal 1s cadence, no suspension.
                    eprintln!("Background persistence: Failed to persist {index_label}: {message}");
                    Some(false)
                }
            }
        }
    }
}

/// Whether a worker cycle writes the manifest (Issue #3799): only after an
/// index was persisted, and never while the divergence fence is set.
fn should_update_manifest(any_index_persisted: bool, fenced: bool) -> bool {
    any_index_persisted && !fenced
}

/// Log a failed shutdown persist. Return the message. Return `None` on success.
///
/// A failure here means the next start replays the WAL instead of loading
/// the index files.
fn report_shutdown_persist(result: crate::core::error::Result<()>) -> Option<String> {
    let e = result.err()?;
    let message = format!(
        "Background persistence: final persist at shutdown failed: {e}. \
         The next start must replay the WAL. This is slower."
    );
    crate::storage::wal::log_wal_diagnostic(&message);
    Some(message)
}

/// What the background worker saves, and when.
struct BackgroundSaver {
    current: Arc<CurrentStorage>,
    historical: Arc<RwLock<HistoricalStorage>>,
    temporal_indexes: Arc<TemporalIndexes>,
    wal: Arc<ConcurrentWalSystem>,
    manager: Arc<IndexPersistenceManager>,
    tracker: Arc<PersistenceTracker>,
    policies: PersistencePolicies,
    in_flight: Arc<InFlightLsns>,
    clock: Arc<CommitClock>,
    /// A deterministic failure (e.g. the string interner at capacity) suspends
    /// the background saves of that part until restart, instead of retrying
    /// every cycle forever (configurable interner cap fix).
    suspensions: Suspensions,
}

/// One [`PersistSuspension`] for each part.
#[derive(Default)]
struct Suspensions {
    vector: PersistSuspension,
    graph: PersistSuspension,
    temporal: PersistSuspension,
    strings: PersistSuspension,
}

impl BackgroundSaver {
    /// The number of changes and the seconds after which `part` is saved.
    fn limits(&self, part: IndexPart) -> (u64, u64) {
        let p = &self.policies;
        let (changes, seconds) = match part {
            IndexPart::Vector => (p.vector.mutation_threshold, p.vector.time_interval_secs),
            IndexPart::Graph => (p.graph.mutation_threshold, p.graph.time_interval_secs),
            IndexPart::Temporal => (p.temporal.version_threshold, p.temporal.time_interval_secs),
            IndexPart::Strings => (
                p.strings.new_strings_threshold,
                p.strings.time_interval_secs,
            ),
        };
        (u64::from(changes), u64::from(seconds))
    }

    /// Whether the files on disk already have `part` as it is at `watermark`.
    fn is_saved(&self, part: IndexPart, watermark: u64) -> bool {
        self.tracker.is_saved(part, watermark)
            && (part != IndexPart::Temporal || {
                let history = self.historical.read();
                self.tracker.saved_versions_are(
                    history.get_node_versions().len(),
                    history.get_edge_versions().len(),
                )
            })
    }

    /// Whether the policy asks for a save of `part`, and it has something new.
    fn is_due(&self, part: IndexPart, suspension: &PersistSuspension, watermark: u64) -> bool {
        let (changes, seconds) = self.limits(part);
        if suspension.is_suspended()
            || (self.tracker.unsaved_mutations(part) < changes
                && self.tracker.seconds_since_save(part) < seconds)
        {
            return false;
        }
        if self.is_saved(part, watermark) {
            self.tracker.touch(part);
            return false;
        }
        true
    }

    /// Save each part that its policy asks for, and then the manifest.
    ///
    /// `copied` runs after the locks are released and before the conversion.
    /// Tests use it to write in that window.
    fn save_due(&self, copied: &dyn Fn()) {
        let (manager, tracker) = (&self.manager, &self.tracker);
        let _saves = manager.lock_saves();
        // CRITICAL: Read the LSN BEFORE anything is copied. This ensures the
        // manifest records a conservative LSN, preventing data loss during
        // recovery if concurrent writes happen during persistence. A commit
        // that is durable but not applied yet is in no index file, so the LSN
        // must not pass it.
        let watermark = match self.in_flight.applied_watermark(&self.clock, &self.wal) {
            Ok(lsn) => lsn,
            Err(e) => return crate::storage::wal::log_wal_diagnostic(&e.to_string()),
        };
        let lsn = tracker.lsn_to_record(watermark);
        let Suspensions {
            vector,
            graph,
            temporal,
            strings,
        } = &self.suspensions;
        let mut saved = false;

        let incremental = manager.incremental();
        let wanted = (
            self.is_due(IndexPart::Graph, graph, watermark),
            self.is_due(IndexPart::Temporal, temporal, watermark),
        );
        // The manifest gets the lowest LSN of the parts, and the log keeps all
        // that is above it. So a part that costs nothing to save must not wait
        // for its own policy.
        let vectors_are_free =
            (wanted.0 || wanted.1) && self.current.list_vector_indexes().is_empty();
        if vectors_are_free || self.is_due(IndexPart::Vector, vector, watermark) {
            saved |= vector.attempt("vector indexes", || {
                persist_vector_indexes(&self.current, manager, Some(tracker), lsn)
            }) == Some(true);
        }

        if wanted.0 || wanted.1 {
            let copy = match copy_state(
                &self.current,
                &self.historical,
                Some(tracker),
                lsn,
                wanted,
                incremental.as_deref(),
                || self.in_flight.check_not_diverged("persist indexes"),
            ) {
                Ok(copy) => copy,
                // A commit failed during this cycle. No manifest either.
                Err(e) => return crate::storage::wal::log_wal_diagnostic(&e.to_string()),
            };
            copied();
            if let (Some(changes), Some(incremental)) = (copy.changes, &incremental) {
                // One save writes both parts, so one latch is enough.
                saved |= graph.attempt("changed records", || {
                    incremental.save(&changes, Some(tracker), lsn)
                }) == Some(true);
            }
            if let Some(copy) = copy.graph {
                saved |= graph.attempt("graph index", || {
                    persist_graph_index_from_snapshot(&copy, manager, Some(tracker), lsn)
                }) == Some(true);
            }
            if let Some(copy) = copy.history {
                saved |= temporal.attempt("temporal index", || {
                    persist_temporal_adjacency_index(&self.historical, manager)?;
                    persist_temporal_index_from_snapshot(
                        &copy,
                        &self.historical,
                        manager,
                        Some(tracker),
                        lsn,
                    )
                }) == Some(true);
            }
        }

        // Each save above wrote the string table too, so this one is small.
        if saved || self.is_due(IndexPart::Strings, strings, watermark) {
            saved |= strings.attempt("string interner", || {
                persist_string_interner(manager, tracker, lsn)
            }) == Some(true);
        }

        // CRITICAL FIX (Issue #1011): Update manifest after any index persistence
        // This ensures manifest stays in sync with index files on disk, preventing
        // recovery failures after crashes (e.g., string ID mismatches in temporal data).
        // Without this, manifest is only saved on clean shutdown, which never happens
        // when the process is killed via Ctrl+C or crashes.
        //
        // We use the safe LSN from tracker (min of component LSNs) to ensuring
        // the manifest doesn't jump ahead of lagging components.
        // Issue #3799: no manifest if the fence was set during the cycle.
        if should_update_manifest(saved, self.in_flight.diverged_lsn().is_some())
            && manager.allows_partial_saves()
        {
            update_manifest(
                manager,
                &self.historical,
                tracker,
                tracker.get_last_persisted_node_count(),
                tracker.get_last_persisted_edge_count(),
                tracker.get_last_persisted_string_count(),
            );
        }
    }

    /// The last save, when the database closes.
    ///
    /// Returns `false` when the files on disk were up to date.
    fn save_all_at_shutdown(&self) -> bool {
        let _saves = self.manager.lock_saves();
        // A transaction can outlive the database handle, so a commit can be in
        // flight here too.
        let watermark = self.in_flight.applied_watermark(&self.clock, &self.wal);
        if let Ok(watermark) = watermark
            && IndexPart::ALL
                .into_iter()
                .all(|part| self.is_saved(part, watermark))
            && self.manager.manifest_lsn_on_disk() == Some(watermark)
        {
            return false;
        }
        let failed = report_shutdown_persist(watermark.and_then(|watermark| {
            persist_all_indexes_at_lsn(
                &self.current,
                &self.historical,
                &self.temporal_indexes,
                &self.manager,
                &self.tracker,
                self.tracker.lsn_to_record(watermark),
            )
        }));
        if failed.is_none()
            && let Some(incremental) = self.manager.incremental()
        {
            // A process can be too short for the merge of a cycle.
            incremental.merge(&|| true);
        }
        true
    }
}

/// Spawn a background thread for automatic index persistence.
///
/// This thread periodically checks persistence policies and triggers index saves when:
/// - Mutation thresholds are exceeded
/// - Time intervals have elapsed
/// - Special events occur (e.g., graph adjacency rebuild)
///
/// # Crash Safety
///
/// The thread is wrapped in `catch_unwind` to prevent silent failures. If a panic occurs:
/// - The panic is logged to stderr
/// - The `stopped_flag` is set to true
/// - The database continues running but future persistence attempts will fail with warnings
///
/// This prevents data corruption while alerting users to the failure.
/// Wait up to `interval`, returning early once `tracker` is shut down.
///
/// [`stop_background_persistence_thread`] unparks the worker after it
/// signals shutdown, so closing a database does not wait out the rest of a
/// one-second sleep. Spurious wakeups just park again until the deadline.
fn park_until_shutdown_or(tracker: &PersistenceTracker, interval: std::time::Duration) {
    let deadline = std::time::Instant::now() + interval;
    while !tracker.is_shutdown() {
        let now = std::time::Instant::now();
        if now >= deadline {
            return;
        }
        std::thread::park_timeout(deadline - now);
    }
}

/// Wake a background persistence worker whose tracker has been told to shut
/// down, and wait for it to exit.
pub(crate) fn stop_background_persistence_thread(handle: std::thread::JoinHandle<()>) {
    handle.thread().unpark();
    // The worker catches its own panics and reports them; a join error
    // carries nothing more to act on here.
    let _ = handle.join();
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_background_persistence_thread(
    current: Arc<CurrentStorage>,
    historical: Arc<RwLock<HistoricalStorage>>,
    temporal_indexes: Arc<TemporalIndexes>,
    wal: Arc<ConcurrentWalSystem>,
    manager: Arc<IndexPersistenceManager>,
    tracker: Arc<PersistenceTracker>,
    policies: PersistencePolicies,
    stopped_flag: Arc<AtomicBool>,
    in_flight: Arc<InFlightLsns>,
    clock: Arc<CommitClock>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let saver = BackgroundSaver {
            current,
            historical,
            temporal_indexes,
            wal,
            manager,
            tracker,
            policies,
            in_flight,
            clock,
            suspensions: Default::default(),
        };
        // Wrap entire thread in panic handler to prevent silent failures
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (tracker, in_flight) = (&saver.tracker, &saver.in_flight);
            // Check policies every second
            let check_interval = std::time::Duration::from_secs(1);

            while !tracker.is_shutdown() {
                park_until_shutdown_or(tracker, check_interval);

                // Skip if shutdown signaled
                if tracker.is_shutdown() {
                    break;
                }

                // Issue #3799: no snapshot while a failed commit's writes are
                // in memory. `persist_indexes` reports the reason.
                if in_flight.diverged_lsn().is_some() {
                    continue;
                }

                saver.save_due(&|| {});
                if let Some(incremental) = saver.manager.incremental() {
                    incremental.merge(&|| !tracker.is_shutdown());
                }
            }

            // The database closed with `persist_on_shutdown` off. The WAL
            // holds every commit the index files lack.
            if tracker.skips_final_persist() {
                return;
            }

            // Final persist on shutdown, unless the divergence fence is set
            // (Issue #3799): then recovery rebuilds from the last good
            // snapshot and the WAL.
            if let Err(e) = in_flight.check_not_diverged("persist indexes at shutdown") {
                crate::storage::wal::log_wal_diagnostic(&e.to_string());
                return;
            }
            saver.save_all_at_shutdown();
        }));

        // Set stopped flag and log regardless of normal exit or panic
        stopped_flag.store(true, Ordering::Release);

        match result {
            Ok(()) => {
                // Normal exit (only happens when shutdown is signaled)
            }
            Err(e) => {
                eprintln!("CRITICAL: Background persistence thread panicked: {e:?}");
                eprintln!(
                    "Database will continue running but NO FURTHER INDEX PERSISTENCE will occur."
                );
                eprintln!("You MUST restart the database to restore automatic persistence.");
            }
        }
    })
}

#[cfg(test)]
mod tests;
