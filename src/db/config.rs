//! Database configuration and initialization.
//!
//! Provides AletheiaDB initialization methods, including AletheiaDB::new() and AletheiaDB::with_unified_config().
use crate::api::transaction::TxVisibilityManager;
use crate::config::AletheiaDBConfig;
use crate::core::commit_clock::CommitClock;
use crate::core::error::{Result, ResultExt, StorageError};
use crate::core::id::{IdGenerator, TxIdGenerator};
use crate::core::temporal::time;
use crate::core::version::AnchorConfig;
use crate::db::AletheiaDB;
use crate::index::temporal::TemporalIndexes;
use crate::query::planner::Statistics;
use crate::storage::current::CurrentStorage;
use crate::storage::dir_lock::DirLock;
use crate::storage::historical::HistoricalStorage;
use crate::storage::wal::DurabilityMode;
use crate::storage::wal::concurrent_system::{ConcurrentWalSystem, ConcurrentWalSystemConfig};
use parking_lot::RwLock;
use std::sync::{Arc, Mutex};
use std::time::Instant;

mod startup;

#[cfg(not(target_arch = "wasm32"))]
pub(in crate::db) use startup::lock_dirs;

/// Validate and clamp a configured `persistence.max_interned_strings` value
/// before it drives the process-global interner cap (configurable interner cap).
///
/// - `0` is **rejected** with a clear error: a zero cap would refuse every
///   string intern, bricking all writes and `open()` itself. It must never be
///   pushed into `GLOBAL_INTERNER.set_max_capacity`.
/// - Any value at or above `u32::MAX` is **clamped** to `u32::MAX`: interner ids
///   are `AtomicU32`, so a higher cap is unreachable and would only mislead.
fn validate_interner_cap(configured: usize) -> Result<usize> {
    if configured == 0 {
        return Err(crate::core::error::Error::FailedPrecondition(
            "persistence.max_interned_strings must be at least 1; a cap of 0 would reject all \
             string interning and make every write (and open) fail"
                .to_string(),
        ));
    }
    Ok(configured.min(u32::MAX as usize))
}

/// Refuse to replay a WAL tail written by a **pre-v13** (0.1.x) segment
/// (Issue #3746).
///
/// Pre-v13 WAL segments encode node/edge labels as raw process-local
/// [`InternedString`](crate::core::interning::InternedString) ids rather than the
/// label string itself. On startup this process rebuilds `GLOBAL_INTERNER` in a
/// different order than the 0.1.x writer, so replaying such a tail resolves those
/// ids to the WRONG strings — silently corrupting the labels of every entity
/// recovered from the tail (verified in `tests/compat_0_1_1_datadir.rs`). The
/// original string was never written to disk, so it cannot be recovered at replay
/// time; the only safe response is to refuse.
///
/// This scans ONLY the entries that will actually be replayed (the replay
/// window: `lsn >= start_lsn`, after the drain). A cleanly-checkpointed /
/// WAL-drained directory has an empty window and is never refused, and a
/// CURRENT-version (v13+) tail carries string labels and is never refused. An
/// entry with `segment_version == None` is in-memory-constructed (not decoded
/// from disk) and is likewise not refused.
fn refuse_pre_v13_wal_tail(replay_entries: &[crate::storage::wal::WalEntry]) -> Result<()> {
    let pre_v13 = replay_entries.iter().find_map(|entry| {
        entry
            .segment_version
            .filter(|&v| !crate::storage::wal::segment_reader::carries_string_labels(v))
    });
    if let Some(version) = pre_v13 {
        return Err(StorageError::PreV13WalTailRequiresMigration {
            reason: format!(
                "this data directory has an unreplayed pre-v13 (0.1.x) WAL tail (segment \
                 format version {version} < v13): those segments store node/edge labels as raw \
                 process-local interner ids, and replaying them under this build's rebuilt \
                 interner would silently corrupt every recovered label. The label strings were \
                 never written to disk, so they cannot be recovered here. Drain the WAL on the \
                 old version first — call `persist_indexes()` (checkpoint) and shut down \
                 gracefully so the tail is captured in the index snapshot as strings — then \
                 upgrade. See docs/guides/migration-0.1-to-0.2.md."
            ),
        }
        .into());
    }
    Ok(())
}

/// Refuse a pre-v13 (0.1.x) WAL **unique-constraint declaration** (Issue #3746,
/// Finding A).
///
/// [`apply_constraint_declarations`](crate::storage::recovery::apply_constraint_declarations)
/// folds `DeclareUniqueConstraint` / `DropUniqueConstraint` ops out of the FULL
/// WAL history — including entries BELOW the index-snapshot LSN that the
/// differential node/edge replay drains away, so those are NOT covered by
/// [`refuse_pre_v13_wal_tail`] (which scans only the post-drain replay window).
/// On pre-v13 segments a constraint op encodes its label/property as raw
/// process-local interner ids, exactly the drift that corrupts node/edge labels;
/// a pre-v13 constraint declaration below a drained window would otherwise apply
/// a MIS-RESOLVED label/property on an otherwise-successful open.
///
/// This scans ONLY constraint-declaration ops, so it is scoped and safe: a
/// cleanly-checkpointed fixture (no constraint ops) still opens, and pre-v13
/// node/edge entries below the window are handled by the differential-replay
/// guard rather than refused here. Run BEFORE `apply_constraint_declarations`
/// (fail-fast: no throwaway interning on a to-be-refused open). The WAL-only
/// branch does not need this scan — it replays from LSN 0, so its
/// `refuse_pre_v13_wal_tail` already spans the whole history, constraint ops
/// included.
fn refuse_pre_v13_constraint_declarations(entries: &[crate::storage::wal::WalEntry]) -> Result<()> {
    use crate::storage::wal::WalOperation;
    let pre_v13 = entries.iter().find_map(|entry| {
        let is_constraint_decl = matches!(
            entry.operation,
            WalOperation::DeclareUniqueConstraint { .. }
                | WalOperation::DropUniqueConstraint { .. }
        );
        entry.segment_version.filter(|&v| {
            is_constraint_decl && !crate::storage::wal::segment_reader::carries_string_labels(v)
        })
    });
    if let Some(version) = pre_v13 {
        return Err(StorageError::PreV13WalTailRequiresMigration {
            reason: format!(
                "this data directory has a pre-v13 (0.1.x) WAL unique-constraint declaration \
                 (segment format version {version} < v13): those segments store the constraint's \
                 label/property as raw process-local interner ids, and applying them under this \
                 build's rebuilt interner would resolve them to the WRONG label/property. Drain \
                 the WAL on the old version first — call `persist_indexes()` (checkpoint) and \
                 shut down gracefully — then upgrade. See docs/guides/migration-0.1-to-0.2.md."
            ),
        }
        .into());
    }
    Ok(())
}

/// The outcome of reconciling a newly-opened database's requested interner cap
/// against the process-global cap already in effect (Issue #3724).
///
/// The string interner is a single process-wide static, so there is exactly one
/// effective cap shared by every `AletheiaDB` opened in the process. This enum is
/// the pure decision of the "max-of-all-opens high-water mark" policy; see
/// [`decide_interner_cap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InternerCapDecision {
    /// The first open in the process establishes the baseline cap (honoring an
    /// intentionally low bound for the common single-DB deployment).
    Established(usize),
    /// A later open requested MORE headroom than the current effective cap; the
    /// shared cap is raised to it. Legitimate and silent.
    Raised(usize),
    /// A later open requested a LOWER cap than the current effective cap. The lower
    /// value is NOT applied — lowering the shared cap could refuse writes on an
    /// already-open database that may already hold more strings than `requested`.
    /// The higher `effective` cap is kept and a loud warning is emitted.
    KeptHigher { requested: usize, effective: usize },
    /// A later open requested exactly the current effective cap; nothing changes.
    Unchanged(usize),
}

/// Decide how a newly-opened database's `requested` interner cap reconciles with
/// the process-global cap already in effect, under the "max-of-all-opens
/// high-water mark" policy (Issue #3724).
///
/// Pure and side-effect-free so it can be unit-tested exhaustively without
/// touching the process-global interner:
///
/// - The **first** open (`established == false`) establishes the baseline = its
///   requested cap, so a single DB can still set a deliberately low bound.
/// - Every **subsequent** open may only ever ADD headroom: the effective cap
///   becomes `max(current, requested)` and is never lowered. A subsequently-opened
///   lower cap therefore can no longer refuse writes on an already-open database.
fn decide_interner_cap(established: bool, current: usize, requested: usize) -> InternerCapDecision {
    if !established {
        return InternerCapDecision::Established(requested);
    }
    match requested.cmp(&current) {
        std::cmp::Ordering::Greater => InternerCapDecision::Raised(requested),
        std::cmp::Ordering::Less => InternerCapDecision::KeptHigher {
            requested,
            effective: current,
        },
        std::cmp::Ordering::Equal => InternerCapDecision::Unchanged(current),
    }
}

/// Whether any database open in this process has already established the shared
/// interner cap. Guards the first-open-establishes vs subsequent-raise-only arms
/// of [`decide_interner_cap`].
static INTERNER_CAP_ESTABLISHED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Serializes concurrent `open()`s racing to establish/raise the process-global
/// interner cap, so the first-open-establishes / raise-only decision is atomic
/// with respect to the read-then-write of `GLOBAL_INTERNER.max_capacity()`.
static INTERNER_CAP_LOCK: Mutex<()> = Mutex::new(());

/// Apply a validated `requested` interner cap to the process-global interner under
/// the "max-of-all-opens high-water mark" policy (Issue #3724).
///
/// A later open may only ever raise the shared cap, never lower it, so a
/// subsequently-opened lower cap cannot break writes on an already-open database.
/// When a lower request is clamped up (not honored), a loud warning is emitted.
///
/// The high-water-mark invariant is enforced **only** on this open seam. The
/// `pub(crate)` [`StringInterner::set_max_capacity`] primitive still stores
/// exactly what it is given (a handful of in-crate/test callers rely on lowering
/// it directly); production databases all funnel their cap through here.
fn apply_interner_cap(requested: usize) {
    // Poisoning only happens if a prior holder panicked; the guarded region is a
    // couple of atomic ops with no panic path, so recover the guard either way.
    let _guard = INTERNER_CAP_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let interner = &*crate::core::GLOBAL_INTERNER;
    let established = INTERNER_CAP_ESTABLISHED.swap(true, std::sync::atomic::Ordering::AcqRel);
    let decision = decide_interner_cap(established, interner.max_capacity(), requested);
    match decision {
        InternerCapDecision::Established(cap) | InternerCapDecision::Raised(cap) => {
            interner.set_max_capacity(cap);
        }
        InternerCapDecision::Unchanged(_) => {}
        InternerCapDecision::KeptHigher {
            requested,
            effective,
        } => {
            warn_interner_cap_kept_higher(requested, effective);
        }
    }
}

/// Emit the loud, one-line warning for the case where a later open requested a
/// LOWER interner cap than the process-global cap already in effect and the lower
/// value was therefore not applied (Issue #3724).
///
/// Uses `tracing` when the `observability` feature is compiled and falls back to
/// `eprintln!` (the persistence layer's best-effort-stderr convention) otherwise,
/// so the warning is loud in every build configuration, including
/// `--no-default-features`.
fn warn_interner_cap_kept_higher(requested: usize, effective: usize) {
    #[cfg(feature = "observability")]
    tracing::warn!(
        requested,
        effective,
        "persistence.max_interned_strings is lower than the process-global \
         string-interner cap already in effect; the interner is shared across all \
         databases opened in this process, so the lower cap is NOT applied \
         (keeping the higher effective cap) to avoid refusing writes on an \
         already-open database. See Issue #3724."
    );
    #[cfg(not(feature = "observability"))]
    eprintln!(
        "WARNING: persistence.max_interned_strings={requested} is lower than the \
         process-global string-interner cap already in effect ({effective}); the \
         interner is shared across all databases opened in this process, so the \
         lower cap is NOT applied (keeping {effective}) to avoid refusing writes on \
         an already-open database. See Issue #3724."
    );
}

fn bootstrap_timestamp(
    current: &CurrentStorage,
    historical: &RwLock<HistoricalStorage>,
) -> crate::core::temporal::Timestamp {
    let mut max_timestamp = time::now();

    for node in current.iter_nodes() {
        if let Some(commit_ts) = node.metadata.commit_timestamp
            && commit_ts > max_timestamp
        {
            max_timestamp = commit_ts;
        }
    }

    for edge in current.iter_edges() {
        if let Some(commit_ts) = edge.metadata.commit_timestamp
            && commit_ts > max_timestamp
        {
            max_timestamp = commit_ts;
        }
    }

    let historical = historical.read();
    for node_version in historical.get_node_versions().values() {
        let tx_time = node_version.temporal.transaction_time();
        if tx_time.start() > max_timestamp {
            max_timestamp = tx_time.start();
        }
        // Issue #3387: restored versions carry CLOSED tx ends too. A closure
        // stamped by a superseding version that was since cold-migrated may
        // exceed every restored tx start; fold it in so the HLC seed stays
        // monotonic under clock skew.
        if !tx_time.is_current() && tx_time.end() > max_timestamp {
            max_timestamp = tx_time.end();
        }
    }

    for edge_version in historical.get_edge_versions().values() {
        let tx_time = edge_version.temporal.transaction_time();
        if tx_time.start() > max_timestamp {
            max_timestamp = tx_time.start();
        }
        if !tx_time.is_current() && tx_time.end() > max_timestamp {
            max_timestamp = tx_time.end();
        }
    }

    max_timestamp
}

pub(crate) fn seed_startup_current_timestamp(db: &AletheiaDB) -> Result<()> {
    let startup_timestamp = bootstrap_timestamp(&db.current, &db.historical);
    db.current_timestamp.reset_to(startup_timestamp)?;
    Ok(())
}

/// Seed the WAL LSN allocator from durable state at startup (Issue #3420).
///
/// Scans the WAL directory for the maximum LSN present in existing segments
/// and moves the allocator to `max + 1` (never backwards). Must run after WAL
/// construction and **before any write is accepted**; otherwise a restarted
/// process starts allocating at LSN 1 again, producing duplicate LSNs across
/// segments and writes that land below the index manifest LSN — which the
/// next startup's differential replay then silently skips.
///
/// Seeding policy lives here (in the database startup path), not inside the
/// WAL constructor, so WAL-crate users keep full control over allocator state.
fn seed_lsn_allocator_from_segments(
    wal: &ConcurrentWalSystem,
    cipher: Option<&Arc<dyn crate::encryption::cipher::Cipher>>,
) -> Result<()> {
    let max_lsn = crate::storage::wal::segment_reader::max_lsn_in_dir(wal.wal_dir(), cipher)?;
    seed_lsn_allocator_from_max(wal, max_lsn);
    Ok(())
}

/// Move the allocator to `max_lsn + 1` (never backwards), given a max LSN that
/// the caller has already determined (Issue #3429).
///
/// Split out of [`seed_lsn_allocator_from_segments`] so the startup path can
/// seed from the max LSN of the single full WAL read it performs, instead of
/// scanning the segment directory a second time purely to compute it. See
/// [`seed_lsn_allocator_from_segments`] for the seeding-policy rationale.
fn seed_lsn_allocator_from_max(
    wal: &ConcurrentWalSystem,
    max_lsn: Option<crate::storage::wal::LSN>,
) {
    if let Some(max_lsn) = max_lsn {
        let next = crate::storage::wal::LSN(max_lsn.0.saturating_add(1));
        if next > wal.current_lsn() {
            wal.set_next_lsn(next);
        }
    }
}

/// Extract the effective flush interval from a durability mode, falling back to a default.
fn flush_interval_from_durability(mode: DurabilityMode, default_ms: u64) -> u64 {
    match mode {
        DurabilityMode::Async { flush_interval_ms } => flush_interval_ms,
        DurabilityMode::GroupCommit { max_delay_ms, .. } => max_delay_ms,
        DurabilityMode::AsyncBatched { max_delay_ms, .. } => max_delay_ms,
        _ => default_ms,
    }
}

/// Translate a user-facing [`crate::config::WalConfig`] into the WAL system's
/// own config.
///
/// One function for both construction paths (`with_unified_config` and
/// `with_full_config`) and no `..Default::default()` spread: every field is
/// named, so a knob added to `ConcurrentWalSystemConfig` cannot silently keep
/// its default here — which is exactly how the #3798 bounds ended up
/// unreachable from any `AletheiaDB` entry point.
fn wal_system_config_from(
    wal: crate::config::WalConfig,
    wal_cipher: Option<Arc<dyn crate::encryption::cipher::Cipher>>,
    wal_key_version: Option<u32>,
) -> ConcurrentWalSystemConfig {
    let durability_mode = wal.durability_mode;
    ConcurrentWalSystemConfig {
        wal_dir: wal.wal_dir,
        num_stripes: wal.num_stripes,
        stripe_capacity: wal.stripe_capacity,
        segment_size: wal.segment_size,
        segments_to_retain: wal.segments_to_retain,
        flush_interval_ms: flush_interval_from_durability(durability_mode, wal.flush_interval_ms),
        durability_mode,
        write_buffer_size: wal.write_buffer_size,
        wal_cipher,
        wal_key_version,
        tolerate_torn_tail: wal.tolerate_torn_tail,
        // Issue #3798: both stall bounds, reachable from TOML and from the
        // builder (`0` on either restores the legacy unbounded behavior).
        max_append_block_ms: wal.max_append_block_ms,
        acquire_timeout_ms: wal.acquire_timeout_ms,
    }
}

/// Wire temporal indexes into historical storage in a single write-lock acquisition.
pub(crate) fn wire_temporal_indexes(db: &AletheiaDB) {
    let mut hist = db.historical.write();
    hist.set_temporal_indexes(Arc::clone(&db.temporal_indexes));
    // Populate both indexes from the versions already in historical storage
    // (loaded from index persistence + WAL replay). Without this, point-in-time
    // reads and AS OF traversals silently miss those versions. The adjacency
    // rebuild keeps the entries, from an index loaded from disk, of versions that
    // are only in the cold tier.
    hist.rebuild_temporal_index_from_versions();
    hist.rebuild_temporal_adjacency_from_versions();
}

/// Reconcile the namespace registry with the entities actually present after a
/// load (Issue #3349, PR2). Every namespace that holds at least one node or edge
/// in the rebuilt membership index is ensured-registered, so a scoped read
/// naming it validates (rather than returning `NOT_FOUND`) after a load path
/// that populates entities without the `namespaces.json` sidecar — notably
/// `.albk` restore, whose payload carries the ride-along namespace on each
/// entity but not the registry sidecar.
///
/// Idempotent and off the hot path: on a durable reopen (sidecar already loaded)
/// every name is already registered, so this is a cheap no-op scan. A per-name
/// persist failure never bricks startup — the entity data is already loaded and
/// the membership index is authoritative for isolation.
///
/// v1 caveat: an *empty* explicitly-created namespace (registered but holding no
/// entities) is not carried across `.albk` restore, because the registry sidecar
/// is not part of the backup payload; folding the registry into the payload is a
/// deliberate follow-up (`// TODO(#3349)`).
fn reconcile_namespace_registry(db: &AletheiaDB) {
    for ns in db.current.populated_namespaces() {
        if let Err(_e) = db.namespaces.ensure_registered(&ns) {
            #[cfg(feature = "observability")]
            tracing::warn!(
                namespace = %ns,
                error = %_e,
                "failed to auto-register namespace during load reconciliation"
            );
        }
    }
}

impl AletheiaDB {
    /// Create a new **ephemeral** in-memory database.
    ///
    /// The WAL is backed by a freshly created temporary directory that is
    /// removed automatically when the returned [`AletheiaDB`] is dropped. No
    /// state survives the process; nothing is loaded from prior runs.
    ///
    /// This is the right constructor for tests, scratch sessions, and quick
    /// experiments. For durable storage that persists across restarts, use
    /// [`Self::open`] — the one-line durable counterpart to this
    /// constructor. Power users needing full control can call
    /// [`Self::with_unified_config`] with a config built from
    /// [`crate::config::durable_config_for_data_dir`], or
    /// [`Self::open_from_env`] to honor the `ALETHEIADB_DATA_DIR`
    /// environment variable.
    ///
    /// # Errors
    ///
    /// Returns an error if the temporary directory cannot be created or WAL
    /// initialization fails inside it.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn new() -> Result<Self> {
        let tempdir = tempfile::Builder::new()
            .prefix("aletheiadb-")
            .tempdir()
            .map_err(crate::core::error::Error::Io)?;
        let wal_config = crate::config::WalConfigBuilder::new()
            .wal_dir(tempdir.path().join("wal"))
            .build();
        let mut db = Self::with_full_config(AnchorConfig::default(), wal_config)?;
        db.own_tempdir(tempdir);
        Ok(db)
    }

    /// Makes this database own the temporary directory that it lives in.
    pub(crate) fn own_tempdir(&mut self, tempdir: tempfile::TempDir) {
        self.wal.never_recovered();
        self._tempdir = Some(tempdir);
    }

    /// Open a database honouring the `ALETHEIADB_CONFIG` and `ALETHEIADB_DATA_DIR`
    /// environment variables.
    ///
    /// Precedence (first match wins):
    ///
    /// 1. `ALETHEIADB_CONFIG=/path/to/config.toml` — load the full
    ///    [`AletheiaDBConfig`] from TOML. Requires the `config-toml` feature
    ///    (enabled by default); without that feature this returns an error
    ///    when the variable is set.
    /// 2. `ALETHEIADB_DATA_DIR=/path` — open a durable database rooted at
    ///    that path via [`Self::open`].
    /// 3. Neither set — fall back to [`Self::new`] (ephemeral, tempdir-backed).
    ///
    /// This is the entry point every exposed binary (HTTP server, MCP server,
    /// CLI, Python SDK) calls so the persistence story is consistent.
    ///
    /// # Errors
    ///
    /// Returns an error if the TOML file cannot be read or parsed, if WAL
    /// initialization fails, or if index loading fails.
    ///
    /// Durability entry point; absent on the wasm32 ephemeral profile (use
    /// [`Self::new`]).
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn open_from_env() -> Result<Self> {
        if let Some(path) = crate::config::config_path_from_env() {
            return Self::open_from_toml_path(&path);
        }
        if let Some(path) = crate::config::data_dir_from_env() {
            return Self::open(path);
        }
        Self::new()
    }

    /// Open (or create) a **durable** database rooted at `path`.
    ///
    /// This is the one-line entry point for embedding a durable AletheiaDB:
    /// it creates the directory tree at `path` if absent, and opens an
    /// existing one otherwise, replaying any prior state so calls are
    /// idempotent across process restarts. Internally it is exactly
    /// [`Self::with_unified_config`] with a config built by
    /// [`crate::config::durable_config_for_data_dir`] — WAL + index
    /// persistence with `load_on_startup`, group-commit durability — so
    /// behavior stays in one canonical place and does not fork config
    /// defaults. For an ephemeral, tempdir-backed database, use
    /// [`Self::new`] instead.
    ///
    /// AletheiaDB is single-writer. While one handle has `path` open, a second
    /// open of it, from this process or another one, is refused. To share one
    /// database between processes, run the daemon (`docs/guides/daemon-mode.md`).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::DatabaseLocked`] if another handle has `path`
    /// open, and an error if `path` is not writable, WAL initialization
    /// fails, or index loading fails. Never falls back to an ephemeral
    /// database on failure.
    ///
    /// # Example
    ///
    /// ```rust
    /// use aletheiadb::{AletheiaDB, PropertyMapBuilder};
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    ///
    /// let node_id = {
    ///     let db = AletheiaDB::open(dir.path())?;
    ///     db.create_node(
    ///         "Person",
    ///         PropertyMapBuilder::new().insert("name", "Alice").build(),
    ///     )?
    ///     // `db` drops here, persisting final state.
    /// };
    ///
    /// // Reopening the same path replays the prior state.
    /// let db = AletheiaDB::open(dir.path())?;
    /// let node = db.get_node(node_id)?;
    /// assert_eq!(
    ///     node.properties.get("name").and_then(|v| v.as_str()),
    ///     Some("Alice")
    /// );
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Durability entry point; absent on the wasm32 ephemeral profile (use
    /// [`Self::new`]).
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::with_unified_config(crate::config::durable_config_for_data_dir(
            path.as_ref().to_path_buf(),
        ))
    }

    /// Load a TOML config and open the database with it. Used by
    /// [`Self::open_from_env`] when `ALETHEIADB_CONFIG` is set.
    #[cfg(feature = "config-toml")]
    fn open_from_toml_path(path: &std::path::Path) -> Result<Self> {
        let config = AletheiaDBConfig::from_toml_file(path).map_err(|e| {
            crate::core::error::Error::Other(format!(
                "failed to load TOML config from {}: {e}",
                path.display()
            ))
        })?;
        Self::with_unified_config(config)
    }

    #[cfg(all(not(feature = "config-toml"), not(target_arch = "wasm32")))]
    fn open_from_toml_path(_path: &std::path::Path) -> Result<Self> {
        Err(crate::core::error::Error::Other(format!(
            "{} is set but the `config-toml` feature is not enabled in this build",
            crate::config::CONFIG_ENV,
        )))
    }

    /// Create a new ephemeral database with custom anchor configuration.
    ///
    /// Like [`Self::new`], the WAL lives in a temporary directory that is
    /// removed when the database is dropped. (It used to be the relative
    /// `aletheiadb/wal` of [`WalConfig::default`](crate::config::WalConfig),
    /// shared by every caller in the same working directory.)
    ///
    /// # Errors
    ///
    /// Returns an error if the temporary directory cannot be created or WAL
    /// initialization fails inside it.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn with_config(config: AnchorConfig) -> Result<Self> {
        let tempdir = tempfile::Builder::new()
            .prefix("aletheiadb-")
            .tempdir()
            .map_err(crate::core::error::Error::Io)?;
        let wal_config = crate::config::WalConfigBuilder::new()
            .wal_dir(tempdir.path().join("wal"))
            .build();
        let mut db = Self::with_full_config(config, wal_config)?;
        db.own_tempdir(tempdir);
        Ok(db)
    }

    /// Create a new database with custom WAL configuration.
    ///
    /// This allows configuring the durability mode and other WAL settings.
    ///
    /// # Errors
    ///
    /// Returns an error if WAL initialization fails (e.g., cannot create WAL directory).
    ///
    /// # Example
    ///
    /// ```ignore
    /// use aletheiadb::{AletheiaDB, WalConfigBuilder, DurabilityMode};
    ///
    /// // High-throughput ACID mode with group commit
    /// let wal_config = WalConfigBuilder::new()
    ///     .durability_mode(DurabilityMode::group_commit(10, 200))
    ///     .build();
    /// let db = AletheiaDB::with_wal_config(wal_config)?;
    ///
    /// // Bulk loading mode with async durability
    /// let wal_config = WalConfigBuilder::new()
    ///     .durability_mode(DurabilityMode::async_mode(100))
    ///     .build();
    /// let db = AletheiaDB::with_wal_config(wal_config)?;
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn with_wal_config(wal_config: crate::config::WalConfig) -> Result<Self> {
        Self::with_full_config(AnchorConfig::default(), wal_config)
    }

    /// Create a new database with unified configuration.
    ///
    /// This method accepts a [`AletheiaDBConfig`] which consolidates all configuration
    /// settings for the database, including WAL, historical storage, and vector indexes.
    ///
    /// # Errors
    ///
    /// Returns an error if WAL initialization fails (e.g., cannot create WAL directory).
    ///
    /// # Example
    ///
    /// ```ignore
    /// use aletheiadb::{AletheiaDB, config::AletheiaDBConfig, config::WalConfigBuilder};
    ///
    /// let config = AletheiaDBConfig::builder()
    ///     .wal(WalConfigBuilder::new()
    ///         .with_validated(32, 2048, 64 * 1024, 64 * 1024 * 1024, 10, 10).unwrap()
    ///         .build())
    ///     .build();
    ///
    /// let db = AletheiaDB::with_unified_config(config)?;
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn with_unified_config(config: AletheiaDBConfig) -> Result<Self> {
        Self::open_unified(config, None).record_error_metric()
    }

    /// [`Self::with_unified_config`] for a caller that already holds the claim
    /// on the directories of `config`.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn with_unified_config_locked(
        config: AletheiaDBConfig,
        dir_lock: Arc<DirLock>,
    ) -> Result<Self> {
        Self::open_unified(config, Some(dir_lock)).record_error_metric()
    }

    /// Runs the startup phases of [`Self::with_unified_config`] in order.
    ///
    /// Do not change the order. Each phase uses state from the phases before
    /// it. See `startup` for the reason at each step.
    ///
    /// `dir_lock` is the claim of a caller that already wrote to the
    /// directories (a restore). Without one, open takes its own.
    fn open_unified(mut config: AletheiaDBConfig, dir_lock: Option<Arc<DirLock>>) -> Result<Self> {
        // The interner cap applies before WAL decode or index load interns a
        // string. A cap of 0 is an error. Process-global: a later open can
        // raise the cap, never lower it (Issue #3724).
        apply_interner_cap(validate_interner_cap(
            config.persistence.max_interned_strings,
        )?);
        config.historical.validate()?;
        let data_root = startup::data_root(&config);

        // The claim comes before the first read: the steps below read state
        // that another live handle can change (Issue #4030).
        let dir_lock = match dir_lock {
            Some(lock) => lock,
            None => startup::lock_dirs(&config)?,
        };

        // Encryption: the durable authority wins, then a pending disable or
        // enable sets the at-rest ciphers (Issue #3616).
        startup::apply_encryption_authority(&mut config)?;
        startup::resolve_key_derivation(&mut config)?;
        config.encryption.algorithm = config
            .crypto_profile
            .resolve_encryption_algorithm(config.encryption.algorithm);
        // The crypto profile sees the final encryption settings, after the
        // durable authority applied, and before anything uses a key (ADR-0073).
        config.crypto_profile.check_config(&config).into_result()?;
        let resume = startup::resolve_resume_ciphers(&mut config)?;
        let keys = startup::AtRestKeys::build(&mut config)?;

        let persistence = startup::PersistenceParts::build(&config, &resume, &keys);
        let (wal, entries) = startup::open_wal(&config, &resume, &keys, &persistence, &dir_lock)?;
        let replication_token = startup::resolve_replication_token(&config.replication)?;
        let registries = startup::Registries::open(&config, &data_root)?;
        let mut db = startup::assemble(
            &config,
            wal,
            &persistence,
            &keys,
            registries,
            &data_root,
            dir_lock,
        );
        let manager = persistence.manager.as_ref();
        #[cfg(not(target_arch = "wasm32"))]
        let rotating_to = manager
            .map(|manager| crate::db::rotation::pending_rotation_target(manager))
            .transpose()?
            .flatten();

        // Hold the adjacency worker during replay. Else it can compact a
        // half-replayed index (Issue #3850). Settle on this thread with no
        // other lock held. An early return drops the hold.
        let recovery_hold = db.current.hold_adjacency_maintenance();
        #[cfg(not(target_arch = "wasm32"))]
        {
            db.resume_key_work_before_load(&config, manager)?;
            // Before the restore: the replay can need versions that are on disk.
            db.attach_cold_tier(&config, &keys, &resume, manager)?;
        }
        db.restore_state(&config, &persistence, entries)?;
        db.current.settle_adjacency(&config.adjacency);
        drop(recovery_hold);

        #[cfg(not(target_arch = "wasm32"))]
        {
            db.finish_resumed_wal_rotation(&config, manager)?;
            db.start_persistence_worker(&config, &persistence, &resume);
        }
        wire_temporal_indexes(&db);
        reconcile_namespace_registry(&db);
        #[cfg(not(target_arch = "wasm32"))]
        db.finish_cold_tier(&config, manager)?;
        db.finish_subject_keyring_rotation(&config, manager)?;
        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(manager), Some(source)) = (manager, rotating_to) {
            db.adopt_key_if_rotated(manager, source)?;
        }

        seed_startup_current_timestamp(&db)?;
        db.open_provenance_chain(&config.chain, &data_root)?;
        db.load_post_recovery_state();
        // Issue #3897: the allocator is seeded now. Trust the recorded LSN
        // holes from before this start that are below the seed, so the feed
        // can skip them before the first new write.
        db.wal.seal_lsn_holes();
        #[cfg(not(target_arch = "wasm32"))]
        db.start_replication_transport(
            &config.replication,
            replication_token,
            config.crypto_profile,
        )?;
        #[cfg(target_arch = "wasm32")]
        let _ = replication_token;
        #[cfg(not(target_arch = "wasm32"))]
        db.start_history_flush(&config.historical);
        Ok(db)
    }

    /// Create a new database with both anchor and WAL configuration.
    ///
    /// This maintains backward compatibility with the old API.
    /// For new code, prefer using [`with_unified_config`](Self::with_unified_config).
    ///
    /// Entries already in the WAL directory are replayed, so reopening the
    /// same directory recovers its state. Index persistence is off on this
    /// path, so recovery always replays the whole WAL.
    ///
    /// Background adjacency maintenance (Issue #3810) uses the default policy
    /// here, since this signature carries no place to configure it; use
    /// [`with_unified_config`](Self::with_unified_config) with
    /// [`AdjacencyMaintenanceConfig::disabled`](crate::index::adjacency_maintenance::AdjacencyMaintenanceConfig::disabled)
    /// to opt out.
    ///
    /// # Errors
    ///
    /// Returns an error if WAL initialization fails (e.g., cannot create WAL directory).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn with_full_config(
        anchor_config: AnchorConfig,
        wal_config: crate::config::WalConfig,
    ) -> Result<Self> {
        let result = (|| {
            let durability_mode = wal_config.durability_mode;
            let dir_lock = DirLock::acquire(&[&wal_config.wal_dir])?;

            // This construction path never configures a WAL cipher.
            let wal_system_config = wal_system_config_from(wal_config, None, None);

            let wal = Arc::new(ConcurrentWalSystem::new(wal_system_config)?);
            wal.hold_dir_lock(Arc::clone(&dir_lock));

            // Issue #3420: seed the LSN allocator from existing WAL segments
            // before any write is accepted (see with_unified_config for details).
            // This construction path never configures a WAL cipher, matching
            // its (pre-existing) cipher-less read path.
            seed_lsn_allocator_from_segments(&wal, None)?;

            let db = AletheiaDB {
                property_index_ddl: parking_lot::Mutex::new(()),
                current: Arc::new(CurrentStorage::new()),
                role: crate::db::replication_role::new_role_cell(),
                historical: Arc::new(RwLock::new(HistoricalStorage::with_config(anchor_config))),
                temporal_indexes: Arc::new(TemporalIndexes::new()),
                wal,
                in_flight: Arc::new(crate::api::transaction::write::InFlightLsns::new()),
                current_timestamp: Arc::new(CommitClock::new(time::now())),
                commit_clock_observed_at: Arc::new(Mutex::new(Instant::now())),
                tx_id_gen: Arc::new(TxIdGenerator::new()),
                visibility_manager: Arc::new(TxVisibilityManager::new()),
                read_handles: std::sync::OnceLock::new(),
                node_id_gen: Arc::new(IdGenerator::new()),
                edge_id_gen: Arc::new(IdGenerator::new()),
                version_id_gen: Arc::new(IdGenerator::new()),
                default_durability: durability_mode,
                stats: Arc::new(Statistics::new()),
                persistence_config: crate::storage::index_persistence::PersistenceConfig::default(),
                temporal_tiers: crate::index::vector::temporal::SnapshotTierConfig::default(),
                persistence_manager: None,
                persistence_tracker: None,
                persistence_thread_stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                persistence_thread_handle: None,
                encryption_manager: None,
                encryption_config: None,
                // Ephemeral (in-memory) DB: no encryption config and cannot be
                // enabled; default algorithm (Issue #3616 PR3).
                configured_encryption_algorithm: crate::encryption::factory::Algorithm::default(),
                key_derivation: crate::encryption::KeyDerivationAlgorithm::default(),
                crypto_profile: crate::crypto_profile::CryptoProfile::Default,
                constraint_registry: Arc::new(crate::core::constraint::ConstraintRegistry::new()),
                write_admission: std::sync::OnceLock::new(),
                // `with_full_config` has no index-persistence data dir; schema
                // constraints are in-memory only (ephemeral `new()` path).
                schema_constraint_path: None,
                // Ephemeral: crypto-shred keyring is in-memory only (no path).
                #[cfg(feature = "audit-export")]
                crypto_shred: Arc::new(crate::db::crypto_shred::CryptoShredState::open(None)?),
                lineage: Arc::new(crate::core::lineage::LineageStore::new()),
                changefeed: Arc::new(
                    crate::core::changefeed_subscription::ChangefeedBroadcaster::new(),
                ),
                // Ephemeral (no index persistence): in-memory-only registry.
                snapshots: Arc::new(crate::db::snapshot::SnapshotRegistry::in_memory()),
                // Ephemeral namespace registry (Issue #3349): in-memory only.
                namespaces: Arc::new(crate::db::namespace::NamespaceRegistry::in_memory()),
                // Ephemeral trust-policy registry (Issue #3382): in-memory only.
                #[cfg(feature = "semantic-reasoning")]
                trust_policies: Arc::new(
                    crate::experimental::reasoning::trust_propagation::TrustRegistry::in_memory(),
                ),
                // Knowledge half-life cohort-stats cache (Issue #3377, Fix-B):
                // in-memory, recomputable, off the write path. Gated to
                // `semantic-temporal`.
                #[cfg(feature = "semantic-temporal")]
                half_life_cache: Arc::new(
                    crate::experimental::temporal::half_life::CohortStatsCache::new(),
                ),
                // Ephemeral drift-monitor registry (Issue #3367): in-memory only.
                #[cfg(feature = "semantic-temporal")]
                drift_monitors: Arc::new(
                    crate::experimental::temporal::drift_alarm::DriftMonitorRegistry::in_memory(),
                ),
                chain: None,
                // Engine-lane per-query resource limits (Issue #3368): no
                // unified config in scope on this legacy construction path
                // (used by the ephemeral `AletheiaDB::new()`), so use the
                // engine default (enabled, generous ceilings — a no-op for
                // any query small enough to appear in a test suite).
                query_limits: crate::query::limits::EngineQueryLimitsConfig::default(),
                query_parallelism: crate::config::QueryParallelism::default(),
                limit_counters: Arc::new(crate::query::limits::LimitCounters::default()),
                #[cfg(not(target_arch = "wasm32"))]
                replication: Arc::new(std::sync::Mutex::new(None)),
                #[cfg(not(target_arch = "wasm32"))]
                startup_manifest_lsn: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                #[cfg(not(target_arch = "wasm32"))]
                replication_server: None,
                // No configuration for cold storage on this path.
                #[cfg(not(target_arch = "wasm32"))]
                history_flush: None,
                remove_dir_on_close: crate::db::close_dir::RemoveDirOnClose::default(),
                dir_lock,
                _tempdir: None,
            };
            // Recover what the WAL directory already holds, as the unified
            // open does for a WAL-only config. Without this, reopening a
            // directory through this constructor started empty, handed out
            // ids the WAL had already used, and the next recovering open
            // dropped the acknowledged writes that reused them.
            let entries = db.wal.read_from(crate::storage::wal::LSN::initial())?;
            if !entries.is_empty() {
                let recovery_hold = db.current.hold_adjacency_maintenance();
                db.replay_startup_entries(entries)?;
                db.current.settle_adjacency(
                    &crate::index::adjacency_maintenance::AdjacencyMaintenanceConfig::default(),
                );
                drop(recovery_hold);
            }
            seed_startup_current_timestamp(&db)?;
            wire_temporal_indexes(&db);
            reconcile_namespace_registry(&db);

            Ok(db)
        })();
        result.record_error_metric()
    }

    /// Release the directory claim and run no `Drop`, as a killed process does.
    ///
    /// For crash tests in one process: `std::mem::forget` alone keeps the
    /// claim (Issue #4030), so the reopen after the "crash" would be refused.
    #[doc(hidden)]
    pub fn simulate_crash(self) {
        self.release_dir_lock_for_crash_test();
        std::mem::forget(self);
    }

    /// The first half of [`Self::simulate_crash`], for a crash test whose
    /// handle is in an `Arc`. The caller must leak the handle after it.
    ///
    /// It also closes the cold tier file, which has its own lock.
    #[doc(hidden)]
    pub fn release_dir_lock_for_crash_test(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        self.close_cold_tier_for_crash_test();
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(manager) = &self.persistence_manager {
            manager.close_for_crash_test();
        }
        self.dir_lock.release();
    }

    /// Get the default durability mode for this database.
    pub fn default_durability(&self) -> DurabilityMode {
        self.default_durability
    }

    /// Returns `true` if encryption at rest is enabled.
    pub fn is_encryption_enabled(&self) -> bool {
        self.encryption_manager.is_some()
    }

    /// Get a reference to the encryption manager, if encryption is enabled.
    pub fn encryption_manager(&self) -> Option<&Arc<crate::encryption::EncryptionManager>> {
        self.encryption_manager.as_ref()
    }
}

#[cfg(test)]
mod ephemeral_tests;

#[cfg(test)]
mod wal_stall_bound_plumbing_tests;
