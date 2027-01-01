//! Moves old history versions from memory to the cold tier on disk (ADR-0089).
//!
//! There are two ways to run a flush:
//!
//! - the background worker, which [`HistoricalConfig`] controls
//! - [`AletheiaDB::flush_history`] and [`AletheiaDB::flush_history_with`]
//!
//! Both do the same steps. A flush does not change what a read
//! returns: point-in-time reads, histories and traversals find a version in
//! either tier. The head of each node and edge stays in memory, so current-state
//! reads do not change at all.
//!
//! # Locks
//!
//! `pass_lock` comes before every lock in the write-path order. A flush takes
//! `historical` for reading to choose and to copy versions, and for writing only
//! to remove one batch. No lock of the write path is held during a disk write,
//! except the segment writer lock while the WAL syncs.
//!
//! # Crash safety
//!
//! A version leaves memory only after the cold tier has committed it. Before
//! that, the WAL is synced, so the cold tier never holds a version that the WAL
//! lost. A crash between the two steps leaves the version in both tiers, and the
//! copy in memory wins.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, MutexGuard, RwLock};

use crate::api::transaction::write::InFlightLsns;
use crate::config::HistoricalConfig;
use crate::core::error::{Error, Result, StorageError};
use crate::core::temporal::{Timestamp, time};
use crate::db::AletheiaDB;
use crate::storage::historical::{FlushRules, HistoricalStorage};
use crate::storage::migration::{MigrationPass, MigrationPolicy, MigrationService};
use crate::storage::tiered_storage::TieredStorage;
use crate::storage::wal::concurrent_system::ConcurrentWalSystem;

/// How long a flush waits for the commits that were running when it chose its
/// versions.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Which versions [`AletheiaDB::flush_history_with`] moves to disk.
///
/// With no limit set, every version that can move does. A version moves only if
/// it passes every limit that is set.
///
/// ```
/// use aletheiadb::HistoryFlushOptions;
/// use std::time::Duration;
///
/// // Keep the last day and the ten newest versions of everything in memory.
/// let options = HistoryFlushOptions::new()
///     .older_than(Duration::from_secs(24 * 60 * 60))
///     .keep_per_entity(10);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct HistoryFlushOptions {
    /// Move only versions that were recorded at least this long ago. This is
    /// the transaction time, not the valid time: history that was imported a
    /// minute ago is one minute old.
    pub older_than: Option<Duration>,
    /// Keep this many of the newest versions of each node and edge in memory.
    /// The current version counts and always stays, so 0 and 1 are the same.
    pub keep_per_entity: Option<usize>,
}

impl HistoryFlushOptions {
    /// Options with no limit.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set [`older_than`](Self::older_than).
    #[must_use]
    pub fn older_than(mut self, age: Duration) -> Self {
        self.older_than = Some(age);
        self
    }

    /// Set [`keep_per_entity`](Self::keep_per_entity).
    #[must_use]
    pub fn keep_per_entity(mut self, versions: usize) -> Self {
        self.keep_per_entity = Some(versions);
        self
    }

    fn rules(self, now: Timestamp) -> FlushRules {
        if self == Self::default() {
            return FlushRules::ALL;
        }
        FlushRules {
            recorded_until: self.older_than.map(|age| before(now, age)),
            max_per_entity: self.keep_per_entity.map(|keep| keep.max(1)),
            max_bytes: None,
            require_both: true,
        }
    }
}

/// What one history flush did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct HistoryFlushReport {
    /// Node versions that left memory.
    pub node_versions_moved: usize,
    /// Edge versions that left memory.
    pub edge_versions_moved: usize,
    /// Estimated size in memory of the versions that left it. Text that they
    /// share with other versions stays in memory.
    pub bytes_moved: u64,
    /// Versions still in memory after the flush, with the current version of
    /// each node and edge.
    pub versions_in_memory: usize,
    /// How long the flush took.
    pub duration: Duration,
}

impl HistoryFlushReport {
    /// Node and edge versions that left memory.
    #[must_use]
    pub fn versions_moved(&self) -> usize {
        self.node_versions_moved + self.edge_versions_moved
    }
}

/// Totals of the background and the manual history flushes since the database
/// was opened. See [`AletheiaDB::history_flush_stats`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct HistoryFlushStats {
    /// `true` while the background worker runs.
    pub automatic: bool,
    /// Flushes that ended without an error.
    pub flushes: u64,
    /// Versions that left memory.
    pub versions_moved: u64,
    /// Estimated size in memory of those versions.
    pub bytes_moved: u64,
    /// Flushes that ended with an error. The versions they did not move are
    /// still in memory, and the next flush tries again.
    pub failures: u64,
    /// The error of the newest flush. `None` if that flush did not fail.
    pub last_error: Option<String>,
}

/// `now` minus `age`.
fn before(now: Timestamp, age: Duration) -> Timestamp {
    let age = i64::try_from(age.as_micros()).unwrap_or(i64::MAX);
    Timestamp::from(now.wallclock().saturating_sub(age).max(0))
}

/// The rules of the background worker. One is enough to move a version.
fn automatic_rules(config: &HistoricalConfig, now: Timestamp) -> FlushRules {
    FlushRules {
        recorded_until: Some(before(now, config.migration_age_threshold)),
        max_per_entity: Some(config.max_hot_versions),
        max_bytes: config.max_hot_history_bytes,
        require_both: false,
    }
}

#[derive(Debug, Default)]
struct Totals {
    flushes: AtomicU64,
    versions_moved: AtomicU64,
    bytes_moved: AtomicU64,
    failures: AtomicU64,
    last_error: Mutex<Option<String>>,
}

/// Runs history flushes for one database.
pub(crate) struct HistoryFlusher {
    historical: Arc<RwLock<HistoricalStorage>>,
    wal: Arc<ConcurrentWalSystem>,
    in_flight: Arc<InFlightLsns>,
    batch_size: usize,
    settle_timeout: Duration,
    /// One flush at a time, and none while the cold tier changes its keys.
    pass_lock: Mutex<()>,
    totals: Totals,
}

impl HistoryFlusher {
    fn new(db: &AletheiaDB, config: &HistoricalConfig) -> Self {
        Self {
            historical: Arc::clone(&db.historical),
            wal: Arc::clone(&db.wal),
            in_flight: Arc::clone(&db.in_flight),
            batch_size: config.flush_batch_size.max(1),
            settle_timeout: SETTLE_TIMEOUT,
            pass_lock: Mutex::new(()),
            totals: Totals::default(),
        }
    }

    /// Move the versions that `rules` select. `stop` ends the flush after the
    /// running batch.
    fn run(&self, rules: &FlushRules, stop: impl Fn() -> bool) -> Result<HistoryFlushReport> {
        let result = {
            let _pass = self.pass_lock.lock();
            self.run_locked(rules, stop)
        };
        match &result {
            Ok(report) => {
                let moved = report.versions_moved() as u64;
                self.totals.flushes.fetch_add(1, Ordering::Relaxed);
                self.totals
                    .versions_moved
                    .fetch_add(moved, Ordering::Relaxed);
                self.totals
                    .bytes_moved
                    .fetch_add(report.bytes_moved, Ordering::Relaxed);
                *self.totals.last_error.lock() = None;
            }
            Err(error) => {
                self.totals.failures.fetch_add(1, Ordering::Relaxed);
                *self.totals.last_error.lock() = Some(error.to_string());
            }
        }
        result
    }

    fn run_locked(
        &self,
        rules: &FlushRules,
        stop: impl Fn() -> bool,
    ) -> Result<HistoryFlushReport> {
        let start = Instant::now();
        self.in_flight.check_not_diverged("flush history")?;
        let (tiered, candidates) = {
            let historical = self.historical.read();
            let tiered = historical
                .tiered_storage_arc()
                .ok_or_else(cold_storage_is_off)?;
            (tiered, historical.plan_flush(rules))
        };
        let mut report = HistoryFlushReport::default();
        if !candidates.is_empty() {
            self.settle_commits()?;
            for batch in candidates.chunks(self.batch_size) {
                if stop() {
                    break;
                }
                self.move_batch(&tiered, batch, &mut report)?;
                // Between batches, so that a long flush leaves few files to read.
                tiered.cold_storage().maintain(&|| !stop())?;
            }
        }
        let mut historical = self.historical.write();
        historical.shrink_hot_tier();
        report.versions_in_memory = historical.hot_version_count();
        drop(historical);
        report.duration = start.elapsed();
        Ok(report)
    }

    /// Make every version that is in memory now durable in the WAL.
    ///
    /// # Errors
    ///
    /// Returns an error if the WAL cannot sync, or if a commit failed after its
    /// writes were applied. The cold tier must not get the writes of such a
    /// commit.
    fn settle_commits(&self) -> Result<()> {
        let frontier = self.wal.current_lsn().0;
        self.wal.flush_durable()?;
        let deadline = Instant::now() + self.settle_timeout;
        while self.in_flight.min().is_some_and(|lsn| lsn < frontier) {
            if Instant::now() >= deadline {
                return Err(StorageError::WalError {
                    reason: "cannot flush history: a commit did not end in time; \
                             no version was moved"
                        .to_string(),
                }
                .into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.in_flight.check_not_diverged("flush history")
    }

    fn move_batch(
        &self,
        tiered: &TieredStorage,
        batch: &[crate::storage::historical::FlushCandidate],
        report: &mut HistoryFlushReport,
    ) -> Result<()> {
        let (nodes, edges) = self.historical.read().copy_for_flush(batch);
        if nodes.is_empty() && edges.is_empty() {
            return Ok(());
        }
        tiered.cold_storage().store_batch(&nodes, &edges)?;
        let (moved_nodes, moved_edges, bytes) =
            self.historical.write().finish_flush(&nodes, &edges);
        report.node_versions_moved += moved_nodes;
        report.edge_versions_moved += moved_edges;
        report.bytes_moved += bytes;
        Ok(())
    }
}

fn cold_storage_is_off() -> Error {
    Error::FailedPrecondition(
        "cannot flush history: cold storage is off. Set `historical.enable_cold_storage` and \
         `historical.cold_storage_path` in the configuration and open the database again"
            .to_string(),
    )
}

/// The flusher of a database, and its background worker if it has one.
pub(crate) struct HistoryFlush {
    flusher: Arc<HistoryFlusher>,
    worker: Option<MigrationService>,
}

impl HistoryFlush {
    /// Stop the background worker. A running batch ends first.
    pub(crate) fn stop_worker(&self) {
        if let Some(worker) = &self.worker {
            worker.stop();
        }
    }
}

impl AletheiaDB {
    /// Move old versions of nodes and edges from memory to disk now.
    ///
    /// This moves every version except the current version of each node and edge.
    /// Reads give the same results as before. A read of a moved version is
    /// slower: it reads the disk, or a small cache in memory.
    ///
    /// Use it after a bulk import. The background worker goes by the time a
    /// version was recorded, so to the worker all of the imported history is new.
    /// Call [`persist_indexes`](Self::persist_indexes) after it, or close the
    /// database, so that the next open does not load the moved versions into
    /// memory again.
    ///
    /// To choose which versions move, use
    /// [`flush_history_with`](Self::flush_history_with). To let the database do it
    /// in the background, see [`HistoricalConfig`].
    ///
    /// Other threads can read and write during a flush.
    ///
    /// # Errors
    ///
    /// - [`Error::FailedPrecondition`] if cold storage is off, or if a failed
    ///   commit left its writes in memory (reopen the database)
    /// - an I/O error of the WAL or the cold tier. The versions that were not
    ///   moved are still in memory, so no history is lost.
    ///
    /// # Example
    ///
    /// ```
    /// # use aletheiadb::{AletheiaDB, WriteOps, PropertyMapBuilder};
    /// # use aletheiadb::config::durable_config_for_data_dir;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let dir = tempfile::tempdir()?;
    /// let mut config = durable_config_for_data_dir(dir.path());
    /// config.historical.enable_cold_storage_in(dir.path());
    /// let db = AletheiaDB::with_unified_config(config)?;
    ///
    /// let file = db.create_node("File", PropertyMapBuilder::new().insert("rev", 1).build())?;
    /// for rev in 2..=100 {
    ///     let properties = PropertyMapBuilder::new().insert("rev", rev).build();
    ///     db.write(|tx| tx.update_node(file, properties))?;
    /// }
    ///
    /// let report = db.flush_history()?;
    /// assert_eq!(report.versions_in_memory, 1);
    /// assert_eq!(db.get_node_history(file)?.versions.len(), 100);
    /// # Ok(())
    /// # }
    /// ```
    pub fn flush_history(&self) -> Result<HistoryFlushReport> {
        self.flush_history_with(&HistoryFlushOptions::default())
    }

    /// [`flush_history`](Self::flush_history) for the versions that `options`
    /// select.
    ///
    /// # Errors
    ///
    /// The same as [`flush_history`](Self::flush_history).
    pub fn flush_history_with(&self, options: &HistoryFlushOptions) -> Result<HistoryFlushReport> {
        let flush = self
            .history_flush
            .as_ref()
            .ok_or_else(cold_storage_is_off)?;
        flush.flusher.run(&options.rules(time::now()), || false)
    }

    /// Totals of the history flushes since this database was opened, or `None`
    /// if cold storage is off.
    #[must_use]
    pub fn history_flush_stats(&self) -> Option<HistoryFlushStats> {
        let flush = self.history_flush.as_ref()?;
        let totals = &flush.flusher.totals;
        Some(HistoryFlushStats {
            automatic: flush
                .worker
                .as_ref()
                .is_some_and(MigrationService::is_running),
            flushes: totals.flushes.load(Ordering::Relaxed),
            versions_moved: totals.versions_moved.load(Ordering::Relaxed),
            bytes_moved: totals.bytes_moved.load(Ordering::Relaxed),
            failures: totals.failures.load(Ordering::Relaxed),
            last_error: totals.last_error.lock().clone(),
        })
    }

    /// Create the flusher, and start its worker if the configuration asks for
    /// one. Call it as the last step of the open: the worker must not see
    /// history that is still loading.
    pub(crate) fn start_history_flush(&mut self, config: &HistoricalConfig) {
        let Some(tiered) = self.historical.read().tiered_storage_arc() else {
            return;
        };
        let flusher = Arc::new(HistoryFlusher::new(self, config));
        let worker = config.auto_flush.then(|| {
            // The pass applies the other settings: see `automatic_rules`.
            let policy = MigrationPolicy {
                run_interval: config.flush_interval,
                ..MigrationPolicy::default()
            };
            let (flusher, config) = (Arc::clone(&flusher), config.clone());
            let pass: MigrationPass = Arc::new(move |running: &AtomicBool| {
                let rules = automatic_rules(&config, time::now());
                let stopped = || !running.load(Ordering::SeqCst);
                if let Err(_error) = flusher.run(&rules, stopped) {
                    #[cfg(feature = "observability")]
                    tracing::warn!(error = %_error, "automatic history flush failed; will retry");
                }
            });
            let service = MigrationService::over(tiered.cold_storage_arc(), policy).with_pass(pass);
            service.start();
            service
        });
        self.history_flush = Some(HistoryFlush { flusher, worker });
    }

    /// Hold off history flushes while the cold tier changes its keys.
    pub(crate) fn pause_history_flush(&self) -> Option<MutexGuard<'_, ()>> {
        self.history_flush
            .as_ref()
            .map(|flush| flush.flusher.pass_lock.lock())
    }

    /// Stop the worker and close the cold tier file, as the end of the process
    /// does. For [`Self::simulate_crash`].
    pub(crate) fn close_cold_tier_for_crash_test(&self) {
        if let Some(flush) = &self.history_flush {
            flush.stop_worker();
        }
        self.historical.write().detach_tiered_storage();
    }
}

#[cfg(test)]
mod tests;
