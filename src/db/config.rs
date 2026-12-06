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
use crate::storage::historical::HistoricalStorage;
use crate::storage::wal::DurabilityMode;
use crate::storage::wal::concurrent_system::{ConcurrentWalSystem, ConcurrentWalSystemConfig};
use parking_lot::RwLock;
use std::sync::{Arc, Mutex};
use std::time::Instant;

mod startup;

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
    /// intentionally low DoS bound for the common single-DB deployment, even below
    /// the default seed).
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
///   requested cap, so a single DB can still set a deliberately low DoS bound.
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
fn wire_temporal_indexes(db: &AletheiaDB) {
    let mut hist = db.historical.write();
    hist.set_temporal_indexes(Arc::clone(&db.temporal_indexes));
    // Populate both indexes from the versions already in historical storage
    // (loaded from index persistence + WAL replay). Without this, point-in-time
    // reads and AS OF traversals silently miss those versions. The adjacency
    // rebuild keeps entries of an index loaded from disk for versions that are
    // only in the cold tier.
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
        db._tempdir = Some(tempdir);
        Ok(db)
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
    /// # Errors
    ///
    /// Returns an error if `path` is not writable, WAL initialization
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
        db._tempdir = Some(tempdir);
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
        Self::open_unified(config).record_error_metric()
    }

    /// Runs the startup phases of [`Self::with_unified_config`] in order.
    ///
    /// Do not change the order. Each phase uses state from the phases before
    /// it. See `startup` for the reason at each step.
    fn open_unified(mut config: AletheiaDBConfig) -> Result<Self> {
        // The interner cap applies before WAL decode or index load interns a
        // string. A cap of 0 is an error. Process-global: a later open can
        // raise the cap, never lower it (Issue #3724).
        apply_interner_cap(validate_interner_cap(
            config.persistence.max_interned_strings,
        )?);
        let data_root = startup::data_root(&config);

        // Encryption: the durable authority wins, then a pending disable or
        // enable sets the at-rest ciphers (Issue #3616).
        startup::apply_encryption_authority(&mut config)?;
        // The crypto profile sees the final encryption settings, after the
        // durable authority applied, and before anything uses a key (ADR-0073).
        config.crypto_profile.check_config(&config).into_result()?;
        let resume = startup::resolve_resume_ciphers(&mut config)?;
        let keys = startup::AtRestKeys::build(&config)?;

        let (wal, entries) = startup::open_wal(&config, &keys)?;
        let persistence = startup::PersistenceParts::build(&config, &resume, &keys);
        let replication_token = startup::resolve_replication_token(&config.replication)?;
        let registries = startup::Registries::open(&config, &data_root)?;
        let mut db = startup::assemble(&config, wal, &persistence, &keys, registries, &data_root);
        let manager = persistence.manager.as_ref();

        // Hold the adjacency worker during replay. Else it can compact a
        // half-replayed index (Issue #3850). Settle on this thread with no
        // other lock held. An early return drops the hold.
        let recovery_hold = db.current.hold_adjacency_maintenance();
        #[cfg(not(target_arch = "wasm32"))]
        db.resume_key_work_before_load(&config, manager)?;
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
        db.open_cold_tier(&config, &keys, &resume, manager)?;
        db.finish_subject_keyring_rotation(&config, manager)?;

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

            // This construction path never configures a WAL cipher.
            let wal_system_config = wal_system_config_from(wal_config, None, None);

            let wal = Arc::new(ConcurrentWalSystem::new(wal_system_config)?);

            // Issue #3420: seed the LSN allocator from existing WAL segments
            // before any write is accepted (see with_unified_config for details).
            // This construction path never configures a WAL cipher, matching
            // its (pre-existing) cipher-less read path.
            seed_lsn_allocator_from_segments(&wal, None)?;

            let db = AletheiaDB {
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
                crypto_profile: crate::crypto_profile::CryptoProfile::Default,
                constraint_registry: Arc::new(crate::core::constraint::ConstraintRegistry::new()),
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
                limit_counters: Arc::new(crate::query::limits::LimitCounters::default()),
                #[cfg(not(target_arch = "wasm32"))]
                replication: Arc::new(std::sync::Mutex::new(None)),
                #[cfg(not(target_arch = "wasm32"))]
                startup_manifest_lsn: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                #[cfg(not(target_arch = "wasm32"))]
                replication_server: None,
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
mod ephemeral_tests {
    use super::*;

    /// Shared deadline for the interner-cap tests that re-spawn the whole test
    /// binary as a child process to run one `#[ignore]` helper in isolation.
    ///
    /// These tests were originally hard-coded to a 30s deadline. That is fine on
    /// Linux/macOS, but on the `windows-latest` CI cell the entire test binary
    /// takes ~560s to run and process spawn + large debug-binary load under
    /// heavy parallel load routinely blows past 30s, so the parent's poll loop
    /// panics with "helper did not complete" — a false timeout, not a real hang
    /// (ubuntu/macOS pass the same tests in the same run).
    ///
    /// So: keep the POSIX default at 30s (unchanged behavior), but give Windows
    /// a generous 180s. 180s is still comfortably inside the observed ~560s
    /// whole-binary runtime, so a genuine hang in a single helper is still
    /// detected well before the suite would otherwise finish. An env override
    /// (`ALETHEIADB_SUBPROCESS_TEST_TIMEOUT_SECS`) wins on any platform, for CI
    /// tuning or local debugging.
    fn subprocess_test_timeout() -> std::time::Duration {
        subprocess_test_timeout_from(std::env::var("ALETHEIADB_SUBPROCESS_TEST_TIMEOUT_SECS").ok())
    }

    /// Resolve the subprocess-test deadline from an explicit override value.
    /// Pure (no env access) so it is unit-testable without mutating process-global state.
    /// A missing, malformed, or zero override falls back to the platform default
    /// (Windows CI spawns a large debug binary under heavy parallel load, so ~30s is too tight there;
    /// the whole test binary has been observed to take ~560s on Windows).
    fn subprocess_test_timeout_from(override_secs: Option<String>) -> std::time::Duration {
        if let Some(v) = override_secs
            && let Ok(secs) = v.parse::<u64>()
            && secs > 0
        {
            return std::time::Duration::from_secs(secs);
        }
        #[cfg(windows)]
        {
            std::time::Duration::from_secs(180)
        }
        #[cfg(not(windows))]
        {
            std::time::Duration::from_secs(30)
        }
    }

    /// The subprocess-test deadline resolution is a pure function of the override
    /// value, so it is exercised without touching any process-global env var: an
    /// explicit override is honored exactly, a malformed or zero override falls
    /// back to the platform default, and the default has a sane per-platform floor.
    #[test]
    fn subprocess_test_timeout_resolves_override_and_defaults() {
        use std::time::Duration;

        // Explicit override is honored exactly, on any platform.
        assert_eq!(
            subprocess_test_timeout_from(Some("7".to_string())),
            Duration::from_secs(7)
        );
        // Malformed and zero overrides fall back to the platform default.
        assert!(
            subprocess_test_timeout_from(Some("not-a-number".to_string()))
                >= Duration::from_secs(30)
        );
        assert!(subprocess_test_timeout_from(Some("0".to_string())) >= Duration::from_secs(30));
        // Default (no override) has a sane platform floor.
        let default = subprocess_test_timeout_from(None);
        assert!(default >= Duration::from_secs(30));
        #[cfg(windows)]
        assert_eq!(default, Duration::from_secs(180)); // pin the Windows margin
    }

    /// Configurable interner cap bounds (finding 2): `0` is rejected (it would
    /// brick all writes/open), and any value at/above `u32::MAX` is clamped to
    /// `u32::MAX` (ids are `AtomicU32`, so a higher cap is unreachable). Pure,
    /// deterministic — does NOT touch the process-global interner, so it cannot
    /// race concurrent tests.
    #[test]
    fn validate_interner_cap_rejects_zero_and_clamps_above_u32_max() {
        // Zero is refused with a clear, actionable error.
        let err = validate_interner_cap(0).expect_err("cap of 0 must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("max_interned_strings"),
            "error must name the config field, got: {msg}"
        );

        // Ordinary values pass through unchanged.
        assert_eq!(validate_interner_cap(1).unwrap(), 1);
        assert_eq!(validate_interner_cap(10_000_000).unwrap(), 10_000_000);
        assert_eq!(
            validate_interner_cap(u32::MAX as usize).unwrap(),
            u32::MAX as usize
        );

        // Anything above u32::MAX is clamped down (unreachable otherwise).
        assert_eq!(
            validate_interner_cap(u32::MAX as usize + 1).unwrap(),
            u32::MAX as usize
        );
        assert_eq!(
            validate_interner_cap(usize::MAX).unwrap(),
            u32::MAX as usize
        );
    }

    /// Issue #3746: unit table for the `refuse_pre_v13_wal_tail` predicate that
    /// the open() path runs over the computed replay window. An empty window
    /// (drained dir) opens; a pre-v13 entry (`segment_version < 13`) is refused
    /// with the typed `PreV13WalTailRequiresMigration` variant; a v13 entry (the
    /// first string-label version) and an in-memory-constructed entry
    /// (`segment_version: None`, never decoded from disk) both pass. Constructs
    /// minimal `WalEntry` values with `segment_version` set explicitly — the same
    /// field the segment reader stamps on decode.
    #[test]
    fn refuse_pre_v13_wal_tail_table() {
        use crate::storage::wal::{LSN, WalEntry, WalOperation};

        fn entry_with_version(seg: Option<u8>) -> WalEntry {
            let mut e = WalEntry::new(
                LSN(1),
                WalOperation::Checkpoint {
                    lsn: LSN(1),
                    timestamp: time::now(),
                },
            );
            e.segment_version = seg;
            e
        }

        // Empty replay window (drained / cleanly-checkpointed dir) -> Ok.
        assert!(refuse_pre_v13_wal_tail(&[]).is_ok());

        // A pre-v13 (0.1.x) entry in the window -> refused with the TYPED variant.
        let err = refuse_pre_v13_wal_tail(&[entry_with_version(Some(1))])
            .expect_err("a pre-v13 (segment_version=1) tail must be refused");
        assert!(
            matches!(
                err,
                crate::core::error::Error::Storage(
                    StorageError::PreV13WalTailRequiresMigration { .. }
                )
            ),
            "refusal must be the typed PreV13WalTailRequiresMigration variant; got: {err:?}"
        );

        // v13 (WAL_VERSION_STRING_LABELS, first string-label version) -> Ok.
        assert!(refuse_pre_v13_wal_tail(&[entry_with_version(Some(13))]).is_ok());

        // In-memory-constructed entry (no on-disk decode version) -> Ok.
        assert!(refuse_pre_v13_wal_tail(&[entry_with_version(None)]).is_ok());
    }

    /// `with_unified_config` rejects a zero interner cap up front (before it
    /// touches the process-global interner) rather than bricking the DB. This is
    /// race-free: the error is returned before any `set_max_capacity`.
    #[test]
    fn with_unified_config_rejects_zero_interner_cap() {
        use crate::config::AletheiaDBConfig;
        use crate::storage::index_persistence::PersistenceConfig;

        let config = AletheiaDBConfig::builder()
            .persistence(PersistenceConfig {
                max_interned_strings: 0,
                ..Default::default()
            })
            .build();
        let err = match AletheiaDB::with_unified_config(config) {
            Ok(_) => panic!("a zero interner cap must fail open(), not brick the DB"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("max_interned_strings"),
            "error must name the config field, got: {err}"
        );
    }

    /// Precedence (finding 10): on the `open()`/`with_unified_config` path the
    /// config field authoritatively sets the interner cap — it OVERRIDES the
    /// `ALETHEIADB_MAX_INTERNED_STRINGS` env seed (which only ever seeds the
    /// `GLOBAL_INTERNER` LazyLock for embedded users who never open a DB).
    ///
    /// Runs in a SUBPROCESS with the env var injected by the parent, so the seed
    /// is present from process start and the process-global mutation is isolated.
    #[test]
    fn config_interner_cap_overrides_env_on_open_via_subprocess() {
        use std::process::Command;
        use std::time::{Duration, Instant};

        let exe = std::env::current_exe().expect("failed to locate current test binary");
        let mut child = Command::new(exe)
            .env("ALETHEIADB_MAX_INTERNED_STRINGS", "12345")
            .args([
                "--ignored",
                "--exact",
                "db::config::ephemeral_tests::config_interner_cap_overrides_env_helper",
            ])
            .spawn()
            .expect("failed to spawn subprocess for config-vs-env precedence test");

        let timeout = subprocess_test_timeout();
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    assert!(status.success(), "config-vs-env precedence helper failed");
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!(
                            "config-vs-env precedence helper did not complete within {timeout:?}"
                        );
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("failed while polling subprocess: {e}"),
            }
        }
    }

    #[test]
    #[ignore]
    fn config_interner_cap_overrides_env_helper() {
        use crate::config::{AletheiaDBConfig, WalConfigBuilder};
        use crate::storage::index_persistence::PersistenceConfig;
        use tempfile::tempdir;

        // First access initializes the LazyLock interner from the injected env
        // seed (12345). This is the embedded/`new()`-only precedence.
        assert_eq!(
            crate::core::GLOBAL_INTERNER.max_capacity(),
            12345,
            "the env var must seed the interner before any DB is opened"
        );

        // Open a DB with an explicit, DIFFERENT config cap: the config field wins.
        // Use an isolated tempdir WAL so the fully-default WAL dir (a shared,
        // cwd-relative path) can't collide with stale data from another run.
        let scratch = tempdir().unwrap();
        let config = AletheiaDBConfig::builder()
            .wal(
                WalConfigBuilder::new()
                    .wal_dir(scratch.path().join("wal"))
                    .build(),
            )
            .persistence(PersistenceConfig {
                max_interned_strings: 777_000,
                ..Default::default()
            })
            .build();
        let _db = AletheiaDB::with_unified_config(config).expect("open must succeed");
        assert_eq!(
            crate::core::GLOBAL_INTERNER.max_capacity(),
            777_000,
            "the config field must override the env seed on the open() path"
        );
    }

    #[test]
    fn new_uses_a_unique_tempdir_per_call() {
        let db1 = AletheiaDB::new().expect("new should succeed");
        let db2 = AletheiaDB::new().expect("new should succeed");
        let dir1 = db1
            ._tempdir
            .as_ref()
            .expect("new should attach a tempdir")
            .path()
            .to_path_buf();
        let dir2 = db2
            ._tempdir
            .as_ref()
            .expect("new should attach a tempdir")
            .path()
            .to_path_buf();
        assert_ne!(dir1, dir2, "each new() must own a distinct tempdir");
        assert!(
            dir1.exists(),
            "tempdir must exist while the database is alive"
        );
        assert!(dir2.exists());
    }

    #[test]
    fn new_does_not_write_into_cwd() {
        let cwd = std::env::current_dir().expect("cwd");
        let db = AletheiaDB::new().expect("new should succeed");
        let wal_dir = db._tempdir.as_ref().expect("tempdir attached").path();
        assert!(
            !wal_dir.starts_with(&cwd) || wal_dir.starts_with(std::env::temp_dir()),
            "tempdir should live under the system temp root, not the cwd"
        );
    }

    #[test]
    fn tempdir_is_removed_when_db_drops() {
        let path = {
            let db = AletheiaDB::new().expect("new should succeed");
            db._tempdir.as_ref().unwrap().path().to_path_buf()
        };
        assert!(!path.exists(), "tempdir should be cleaned up on drop");
    }

    #[test]
    #[serial_test::serial]
    fn open_from_env_with_unset_var_is_ephemeral() {
        // SAFETY: env access is single-threaded inside this serial test.
        // remove_var is unsafe under Rust edition 2024.
        unsafe {
            std::env::remove_var(crate::config::DATA_DIR_ENV);
            std::env::remove_var(crate::config::CONFIG_ENV);
        }
        let db = AletheiaDB::open_from_env().expect("open_from_env should fall back to new()");
        assert!(
            db._tempdir.is_some(),
            "unset env must yield a tempdir-backed db"
        );
    }

    #[cfg(feature = "config-toml")]
    #[test]
    #[serial_test::serial]
    fn open_from_env_prefers_config_over_data_dir() {
        let scratch = tempfile::tempdir().expect("scratch tempdir");
        let config_path = scratch.path().join("config.toml");
        let toml_data_dir = scratch.path().join("toml-data");
        let env_data_dir = scratch.path().join("env-data");

        // Minimal valid TOML pointing the WAL inside `toml-data/wal`.
        // Use a TOML literal string (single quotes) so Windows backslashes
        // in the path don't trigger basic-string escape processing.
        std::fs::write(
            &config_path,
            format!(
                "[wal]\nwal_dir = '{}'\n",
                toml_data_dir.join("wal").display()
            ),
        )
        .unwrap();

        // SAFETY: serial test, single-threaded env access; required by edition 2024.
        unsafe {
            std::env::set_var(crate::config::CONFIG_ENV, &config_path);
            std::env::set_var(crate::config::DATA_DIR_ENV, &env_data_dir);
        }

        let db = AletheiaDB::open_from_env().expect("config TOML should load");
        assert!(
            db._tempdir.is_none(),
            "TOML-backed db is durable, not tempdir"
        );
        assert!(
            toml_data_dir.join("wal").exists(),
            "TOML's wal_dir must win over DATA_DIR"
        );
        assert!(
            !env_data_dir.exists(),
            "DATA_DIR should be ignored when CONFIG is set"
        );

        // SAFETY: see above.
        unsafe {
            std::env::remove_var(crate::config::CONFIG_ENV);
            std::env::remove_var(crate::config::DATA_DIR_ENV);
        }
    }

    /// Covers config.rs line 435: the WAL+persistence incremental-replay path that
    /// runs `db.edge_id_gen.ensure_at_least(max_eid + 1)` when the incremental WAL
    /// (between the last snapshot LSN and the current WAL head) contains an edge.
    ///
    /// Achieving this requires a snapshot taken *before* the edge is written, while
    /// ensuring the normal background thread does not re-snapshot on shutdown (which
    /// would swallow the edge into the snapshot and leave the incremental WAL empty).
    /// We do this by manually calling `persist_all_indexes`, then stopping the
    /// background thread before creating the edge.
    #[test]
    fn wal_persistence_incremental_wal_edge_covers_edge_id_gen() {
        use crate::config::{AletheiaDBConfig, WalConfigBuilder};
        use crate::storage::index_persistence::PersistenceConfig;
        use crate::storage::index_persistence::operations::persist_all_indexes;
        use crate::storage::wal::DurabilityMode;
        use crate::{PropertyMapBuilder, WriteOps};
        use tempfile::tempdir;

        let scratch = tempdir().unwrap();
        let db_path = scratch.path().to_path_buf();

        let make_config = || {
            AletheiaDBConfig::builder()
                .wal(
                    WalConfigBuilder::new()
                        .wal_dir(db_path.join("wal"))
                        .durability_mode(DurabilityMode::Synchronous)
                        .build(),
                )
                .persistence(PersistenceConfig {
                    enabled: true,
                    data_dir: db_path.join("indexes"),
                    load_on_startup: true,
                    ..Default::default()
                })
                .build()
        };

        let (n1, n2) = {
            let mut db = AletheiaDB::with_unified_config(make_config()).unwrap();
            db.unique_constraint("P", "k").enable().unwrap();
            let n1 = db
                .create_node("P", PropertyMapBuilder::new().insert("k", "a").build())
                .unwrap();
            let n2 = db
                .create_node("P", PropertyMapBuilder::new().insert("k", "b").build())
                .unwrap();

            // Snapshot now so startup sees safe_lsn = current WAL head.
            // Use .expect() rather than if-let so LLVM does not generate uncovered
            // else-branches that inflate the Codecov patch-missing count.
            let tracker = db
                .persistence_tracker
                .as_ref()
                .expect("persistence configured");
            let manager = db
                .persistence_manager
                .as_ref()
                .expect("persistence configured");
            let _ = persist_all_indexes(
                &db.current,
                &db.historical,
                &db.temporal_indexes,
                &db.wal,
                manager,
                tracker,
            );

            // Stop the background thread before it can re-snapshot on its own.
            tracker.signal_shutdown();
            let handle = db
                .persistence_thread_handle
                .take()
                .expect("background thread running");
            let _ = handle.join();

            // persist_all_indexes records safe_lsn = wal.current_lsn(), the
            // NEXT-to-allocate LSN (call it L).  The edge below receives LSN=L
            // — the exact Issue #3419 boundary.  Startup replays from the
            // manifest LSN INCLUSIVE, so the very first post-persist write is
            // recovered without burning a throwaway LSN (the old workaround
            // that this test now guards against regressing).
            db.write(|tx| tx.create_edge(n1, n2, "R", PropertyMapBuilder::new().build()))
                .unwrap();
            (n1, n2)
        };
        let _ = (n1, n2);

        // Session 2: startup loads snapshot (n1+n2 only, no edge) then replays
        // incremental WAL from LSN L INCLUSIVE (the edge, Issue #3419) →
        // max_edge_id = Some(_) → the edge_id_gen bump fires.
        {
            let db = AletheiaDB::with_unified_config(make_config()).unwrap();
            assert_eq!(
                db.edge_count(),
                1,
                "edge must be recovered from incremental WAL"
            );
            db.create_node("P", PropertyMapBuilder::new().insert("k", "a").build())
                .expect_err("constraint must survive WAL+persistence restart");
        }
    }

    /// Prod-upgrade regression (configurable interner cap): a durable database
    /// opened under a LOW `max_interned_strings`, populated, and then REOPENED
    /// under a HIGHER cap must (a) load its existing data cleanly FROM DISK, (b)
    /// intern past the old cap, and (c) hit no migration/format error.
    ///
    /// The string interner is a process-global singleton and this test lowers
    /// its cap, so it runs in a SUBPROCESS to isolate the mutation from other
    /// tests running concurrently (mirrors the interning.rs mutant-kill pattern).
    ///
    /// Cold-load fidelity (finding 7): sessions 1 and 2 share one process, so the
    /// helper CLEARS + re-warms the process-global interner between them —
    /// reproducing a fresh-process cold start where the interner holds only the
    /// warmed common strings and every other string MUST be repopulated from the
    /// on-disk interner file. Without the clear, session 1's residual in-memory
    /// strings would mask a broken disk→interner load. The helper asserts the
    /// interner is genuinely empty of session-1 data BEFORE reopen and repopulated
    /// FROM DISK after, and crosses ~1000 strings so the load path is real.
    #[test]
    fn interner_cap_reopen_with_higher_cap_via_subprocess() {
        use std::process::Command;
        use std::time::{Duration, Instant};

        let exe = std::env::current_exe().expect("failed to locate current test binary");
        let mut child = Command::new(exe)
            .args([
                "--ignored",
                "--exact",
                "db::config::ephemeral_tests::interner_cap_reopen_with_higher_cap_helper",
            ])
            .spawn()
            .expect("failed to spawn subprocess for interner-cap reopen test");

        let timeout = subprocess_test_timeout();
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    assert!(status.success(), "interner-cap reopen helper failed");
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("interner-cap reopen helper did not complete within {timeout:?}");
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("failed while polling subprocess: {e}"),
            }
        }
    }

    #[test]
    #[ignore]
    fn interner_cap_reopen_with_higher_cap_helper() {
        use crate::PropertyMapBuilder;
        use crate::config::{AletheiaDBConfig, WalConfigBuilder};
        use crate::storage::index_persistence::PersistenceConfig;
        use crate::storage::wal::DurabilityMode;
        use tempfile::tempdir;

        let scratch = tempdir().unwrap();
        let db_path = scratch.path().to_path_buf();

        let make_config = |cap: usize| {
            AletheiaDBConfig::builder()
                .wal(
                    WalConfigBuilder::new()
                        .wal_dir(db_path.join("wal"))
                        .durability_mode(DurabilityMode::Synchronous)
                        .build(),
                )
                .persistence(PersistenceConfig {
                    enabled: true,
                    data_dir: db_path.join("indexes"),
                    load_on_startup: true,
                    max_interned_strings: cap,
                    ..Default::default()
                })
                .build()
        };

        // Session 1: LOW cap (3000). Intern ~1000 distinct labels + ~1000 distinct
        // property VALUES (interned at persist time) — a real load-path workload,
        // still comfortably under the cap — then persist and close.
        const N: usize = 1000;
        let probe_label = "LowCapLabel_500";
        let created = {
            let db = AletheiaDB::with_unified_config(make_config(3000)).unwrap();
            assert_eq!(crate::core::GLOBAL_INTERNER.max_capacity(), 3000);

            let mut ids = Vec::new();
            for i in 0..N {
                let label = format!("LowCapLabel_{i}");
                let id = db
                    .create_node(
                        &label,
                        PropertyMapBuilder::new()
                            .insert("k", format!("v{i}"))
                            .build(),
                    )
                    .unwrap();
                ids.push(id);
            }
            db.persist_indexes().unwrap();
            ids.len()
        };
        assert_eq!(created, N);

        // Between sessions: reproduce a FRESH-PROCESS cold start. Dropping the
        // session-1 db does not clear the process-global interner, so clear it and
        // re-warm only the common strings — exactly the state a brand-new process's
        // LazyLock interner would hold. Now session-1's labels/values live ONLY on
        // disk; if the disk→interner load is broken, session 2 cannot resolve them.
        crate::core::GLOBAL_INTERNER.clear();
        crate::core::GLOBAL_INTERNER.warm_common_strings();
        assert!(
            crate::core::GLOBAL_INTERNER.get_id(probe_label).is_none(),
            "precondition: after clear+warm the interner must NOT hold session-1 data \
             (proving the reopen genuinely cold-loads from disk)"
        );

        // Session 2: HIGHER cap (10_000). Existing data must load clean FROM DISK
        // and interning must proceed past the old cap without any format error.
        {
            let db = AletheiaDB::with_unified_config(make_config(10_000)).unwrap();
            assert_eq!(crate::core::GLOBAL_INTERNER.max_capacity(), 10_000);
            assert_eq!(
                db.node_count(),
                created,
                "existing nodes must reload cleanly from disk after cap raise"
            );
            // The disk interner file repopulated the (previously cleared) interner:
            // a session-1 label we did NOT recreate now resolves again.
            assert!(
                crate::core::GLOBAL_INTERNER.get_id(probe_label).is_some(),
                "the on-disk interner file must repopulate the cold interner on reopen"
            );

            // Intern well past the old cap: 500 more distinct labels succeed.
            for i in 0..500 {
                let label = format!("HighCapLabel_{i}");
                db.create_node(
                    &label,
                    PropertyMapBuilder::new()
                        .insert("k", format!("w{i}"))
                        .build(),
                )
                .expect("interning must proceed past the old cap under the raised limit");
            }
            assert_eq!(db.node_count(), created + 500);
        }
    }

    /// Pure-decision coverage for the process-global interner-cap policy
    /// (Issue #3724). Exhaustively pins every arm of `decide_interner_cap` without
    /// touching the process-global interner, so these run in-process safely.
    #[test]
    fn decide_interner_cap_covers_all_arms() {
        // First open in the process establishes the baseline, even LOWER than the
        // (default 10M) seed — preserves the single-DB "low DoS bound" case.
        assert_eq!(
            decide_interner_cap(false, 10_000_000, 3_000),
            InternerCapDecision::Established(3_000),
        );
        assert_eq!(
            decide_interner_cap(false, 10_000_000, 50_000_000),
            InternerCapDecision::Established(50_000_000),
        );

        // A later open requesting MORE headroom raises the shared cap.
        assert_eq!(
            decide_interner_cap(true, 5_000, 8_000),
            InternerCapDecision::Raised(8_000),
        );

        // A later open requesting a LOWER cap keeps the higher effective cap (the
        // footgun fix) — this is the arm that emits the loud warning.
        assert_eq!(
            decide_interner_cap(true, 5_000, 2_000),
            InternerCapDecision::KeptHigher {
                requested: 2_000,
                effective: 5_000,
            },
        );

        // A later open requesting exactly the effective cap changes nothing.
        assert_eq!(
            decide_interner_cap(true, 5_000, 5_000),
            InternerCapDecision::Unchanged(5_000),
        );
    }

    /// Multi-DB-in-one-process regression (Issue #3724): opening a SECOND database
    /// with a LOWER `max_interned_strings` must NOT lower the process-global
    /// interner cap and break writes on the already-open first database. Under the
    /// pre-fix last-open-wins behavior the second open would drop the shared cap to
    /// its lower value; the max-of-all-opens high-water mark keeps the higher cap.
    ///
    /// The string interner is a process-global singleton and this test drives its
    /// cap through multiple opens, so it runs in a SUBPROCESS to isolate the
    /// mutation from other tests running concurrently (mirrors the interning.rs
    /// mutant-kill / reopen-cap subprocess pattern).
    #[test]
    fn interner_cap_multidb_high_water_mark_via_subprocess() {
        use std::process::Command;
        use std::time::{Duration, Instant};

        let exe = std::env::current_exe().expect("failed to locate current test binary");
        let mut child = Command::new(exe)
            .args([
                "--ignored",
                "--exact",
                "db::config::ephemeral_tests::interner_cap_multidb_high_water_mark_helper",
            ])
            .spawn()
            .expect("failed to spawn subprocess for multi-DB interner-cap test");

        let timeout = subprocess_test_timeout();
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    assert!(status.success(), "multi-DB interner-cap helper failed");
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("multi-DB interner-cap helper did not complete within {timeout:?}");
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("failed while polling subprocess: {e}"),
            }
        }
    }

    #[test]
    #[ignore]
    fn interner_cap_multidb_high_water_mark_helper() {
        use crate::config::{AletheiaDBConfig, WalConfigBuilder};
        use crate::storage::index_persistence::PersistenceConfig;
        use tempfile::tempdir;

        // Each database gets its own isolated tempdir WAL so the fully-default WAL
        // dir can't collide across the four opens in this one process.
        let make_config = |cap: usize| {
            let scratch = tempdir().expect("scratch tempdir");
            let dir = scratch.path().to_path_buf();
            let config = AletheiaDBConfig::builder()
                .wal(WalConfigBuilder::new().wal_dir(dir.join("wal")).build())
                .persistence(PersistenceConfig {
                    max_interned_strings: cap,
                    ..Default::default()
                })
                .build();
            // Return the tempdir guard too so it outlives the open.
            (config, scratch)
        };

        let interner = &*crate::core::GLOBAL_INTERNER;

        // DB-A: the FIRST open establishes the baseline at exactly its cap (5000),
        // regardless of the 10M LazyLock seed.
        let (cfg_a, _g_a) = make_config(5_000);
        let _db_a = AletheiaDB::with_unified_config(cfg_a).expect("open A");
        assert_eq!(
            interner.max_capacity(),
            5_000,
            "the first open must establish the baseline cap exactly"
        );

        // DB-B: a SECOND open with a LOWER cap (2000) must NOT lower the shared cap.
        // Pre-fix (last-open-wins) this assertion fails — the cap would drop to 2000
        // and DB-A could start refusing writes.
        let (cfg_b, _g_b) = make_config(2_000);
        let _db_b = AletheiaDB::with_unified_config(cfg_b).expect("open B");
        assert_eq!(
            interner.max_capacity(),
            5_000,
            "a later, LOWER cap must NOT shrink the process-global interner cap \
             (Issue #3724): DB-A's write headroom must be preserved"
        );

        // DB-C: a later open with a HIGHER cap (8000) legitimately raises the cap.
        let (cfg_c, _g_c) = make_config(8_000);
        let _db_c = AletheiaDB::with_unified_config(cfg_c).expect("open C");
        assert_eq!(
            interner.max_capacity(),
            8_000,
            "a later, HIGHER cap must raise the shared cap (add headroom)"
        );

        // DB-D: a later open with the SAME cap as the current effective one is a
        // no-op and must not perturb the cap.
        let (cfg_d, _g_d) = make_config(8_000);
        let _db_d = AletheiaDB::with_unified_config(cfg_d).expect("open D");
        assert_eq!(
            interner.max_capacity(),
            8_000,
            "an equal later cap must leave the shared cap unchanged"
        );
    }

    /// Concurrent-opens regression (Issue #3724): many databases opened
    /// simultaneously, each with a different `max_interned_strings`, must
    /// deterministically converge the process-global cap to the MAX of all
    /// requested caps. This exercises `INTERNER_CAP_LOCK` serializing the
    /// establish/raise read-modify-write across the two atomics; without the lock
    /// a lost update could leave the effective cap below the true maximum.
    ///
    /// Process-global mutation → run in a SUBPROCESS for isolation.
    #[test]
    fn interner_cap_concurrent_opens_converge_to_max_via_subprocess() {
        use std::process::Command;
        use std::time::{Duration, Instant};

        let exe = std::env::current_exe().expect("failed to locate current test binary");
        let mut child = Command::new(exe)
            .args([
                "--ignored",
                "--exact",
                "db::config::ephemeral_tests::interner_cap_concurrent_opens_converge_to_max_helper",
            ])
            .spawn()
            .expect("failed to spawn subprocess for concurrent-opens interner-cap test");

        let timeout = subprocess_test_timeout();
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    assert!(
                        status.success(),
                        "concurrent-opens interner-cap helper failed"
                    );
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!(
                            "concurrent-opens interner-cap helper did not complete within {timeout:?}"
                        );
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("failed while polling subprocess: {e}"),
            }
        }
    }

    #[test]
    #[ignore]
    fn interner_cap_concurrent_opens_converge_to_max_helper() {
        use crate::config::{AletheiaDBConfig, WalConfigBuilder};
        use crate::storage::index_persistence::PersistenceConfig;
        use std::sync::{Arc, Barrier, Mutex};
        use tempfile::tempdir;

        // Mixed caps; the max (9_000) appears twice so a lost update on any raise
        // is observable. Whichever thread wins the establish race, the high-water
        // mark must still climb to the maximum.
        let caps = [4_000usize, 9_000, 2_000, 7_000, 5_000, 9_000, 1_000, 6_000];
        let expected_max = *caps.iter().max().unwrap();

        // Barrier maximizes the chance of a real race on the establish/raise RMW.
        let barrier = Arc::new(Barrier::new(caps.len()));
        // Hold every opened DB + its tempdir alive until after the assertion, so
        // all databases are genuinely open simultaneously.
        let kept: Mutex<Vec<(AletheiaDB, tempfile::TempDir)>> = Mutex::new(Vec::new());

        std::thread::scope(|s| {
            for &cap in &caps {
                let barrier = Arc::clone(&barrier);
                let kept = &kept;
                s.spawn(move || {
                    let scratch = tempdir().expect("scratch tempdir");
                    let config = AletheiaDBConfig::builder()
                        .wal(
                            WalConfigBuilder::new()
                                .wal_dir(scratch.path().join("wal"))
                                .build(),
                        )
                        .persistence(PersistenceConfig {
                            max_interned_strings: cap,
                            ..Default::default()
                        })
                        .build();
                    barrier.wait();
                    let db = AletheiaDB::with_unified_config(config).expect("concurrent open");
                    kept.lock().expect("kept mutex").push((db, scratch));
                });
            }
        });

        assert_eq!(
            crate::core::GLOBAL_INTERNER.max_capacity(),
            expected_max,
            "concurrent opens must converge the shared interner cap to the MAX of \
             all requested caps ({expected_max})"
        );
        drop(kept);
    }

    /// WAL-only recovery (no index persistence) bumps edge_id_gen past the
    /// highest edge ID seen in the WAL.  This exercises the
    /// `if persistence_manager.is_none()` branch at config.rs lines ~468-472:
    ///
    /// ```text
    /// if let Some(max_eid) = max_edge_id {
    ///     db.edge_id_gen.ensure_at_least(max_eid + 1);
    /// }
    /// ```
    #[test]
    fn wal_only_recovery_bumps_edge_id_gen() {
        use crate::WriteOps;
        use crate::config::{AletheiaDBConfig, WalConfigBuilder};
        use crate::storage::index_persistence::PersistenceConfig;
        use crate::storage::wal::DurabilityMode;
        use tempfile::tempdir;

        let scratch = tempdir().unwrap();
        let wal_dir = scratch.path().join("wal");

        let make_config = || {
            AletheiaDBConfig::builder()
                .wal(
                    WalConfigBuilder::new()
                        .wal_dir(wal_dir.clone())
                        .durability_mode(DurabilityMode::Synchronous)
                        .build(),
                )
                .persistence(PersistenceConfig {
                    enabled: false,
                    ..PersistenceConfig::default()
                })
                .build()
        };

        // Session 1: create two nodes and an edge; remember the edge ID.
        let recorded_edge_id = {
            let db = AletheiaDB::with_unified_config(make_config()).unwrap();
            let n1 = db
                .create_node("N", crate::PropertyMapBuilder::new().build())
                .unwrap();
            let n2 = db
                .create_node("N", crate::PropertyMapBuilder::new().build())
                .unwrap();
            let eid = db
                .write(|tx| tx.create_edge(n1, n2, "E", crate::PropertyMapBuilder::new().build()))
                .unwrap();
            eid.as_u64()
        };

        // Session 2: WAL-only replay — no persistence manager → enters the
        // `persistence_manager.is_none()` branch → max_edge_id is Some(_) →
        // edge_id_gen.ensure_at_least fires → new edge ID must be > recorded one.
        {
            let db = AletheiaDB::with_unified_config(make_config()).unwrap();
            assert_eq!(db.edge_count(), 1, "edge must be recovered from WAL replay");

            let n1 = db
                .create_node("N", crate::PropertyMapBuilder::new().build())
                .unwrap();
            let n2 = db
                .create_node("N", crate::PropertyMapBuilder::new().build())
                .unwrap();
            let new_eid = db
                .write(|tx| tx.create_edge(n1, n2, "E2", crate::PropertyMapBuilder::new().build()))
                .unwrap();
            assert!(
                new_eid.as_u64() > recorded_edge_id,
                "edge_id_gen must be bumped past the WAL-replayed max edge ID \
                 (got {}, expected > {})",
                new_eid.as_u64(),
                recorded_edge_id,
            );
        }
    }

    /// Issue #3387: the startup HLC seed must fold restored CLOSED
    /// transaction-time ends into the max, not just tx starts -- a closure
    /// stamped by a since-cold-migrated superseding version can exceed
    /// every restored tx start.
    #[test]
    fn bootstrap_timestamp_folds_closed_tx_ends() {
        use crate::core::GLOBAL_INTERNER;
        use crate::core::hlc::HybridTimestamp;
        use crate::core::id::{EdgeId, NodeId, VersionId};
        use crate::core::property::PropertyMapBuilder;
        use crate::storage::historical::HistoricalStorage;
        use parking_lot::RwLock;

        let current = CurrentStorage::new();
        let historical = RwLock::new(HistoricalStorage::new());

        let now = crate::core::temporal::time::now().wallclock();
        let node_start = HybridTimestamp::new(now + 3_600_000_000, 0).unwrap(); // now + 1h
        let node_end = HybridTimestamp::new(now + 7_200_000_000, 3).unwrap(); // now + 2h
        let edge_start = HybridTimestamp::new(now + 1_800_000_000, 0).unwrap();
        let edge_end = HybridTimestamp::new(now + 10_800_000_000, 5).unwrap(); // now + 3h (max)

        {
            let mut hist = historical.write();
            let label = GLOBAL_INTERNER.intern("BootstrapFold").unwrap();
            let node_id = NodeId::new(1).unwrap();
            let node_vid = VersionId::new(1).unwrap();
            hist.add_node_version(
                node_id,
                node_vid,
                node_start,
                node_start,
                label,
                PropertyMapBuilder::new().build(),
                false,
            )
            .unwrap();
            hist.close_node_version_transaction_time(node_vid, node_end)
                .unwrap();

            let edge_label = GLOBAL_INTERNER.intern("BOOTSTRAP_FOLD").unwrap();
            let edge_id = EdgeId::new(1).unwrap();
            let edge_vid = VersionId::new(2).unwrap();
            hist.add_edge_version(
                edge_id,
                edge_vid,
                edge_start,
                edge_start,
                edge_label,
                NodeId::new(1).unwrap(),
                NodeId::new(2).unwrap(),
                PropertyMapBuilder::new().build(),
                false,
            )
            .unwrap();
            hist.close_edge_version_transaction_time(edge_vid, edge_end)
                .unwrap();
        }

        let seed = bootstrap_timestamp(&current, &historical);
        assert_eq!(
            seed, edge_end,
            "seed must be the max over restored tx starts AND closed tx ends \
             (here the edge's closed end, incl. its logical component)"
        );
    }
}

#[cfg(test)]
mod wal_stall_bound_plumbing_tests {
    //! Issue #3798 review round: both stall bounds must be reachable from an
    //! `AletheiaDB` configuration.
    //!
    //! The bounds ship with a documented `0 = restore the legacy unbounded
    //! behavior` escape hatch. An escape hatch no `AletheiaDB::open` /
    //! `with_unified_config` / TOML user can reach is not an escape hatch, so
    //! these tests pin the whole path: `WalConfig` -> `ConcurrentWalSystemConfig`
    //! -> the live WAL system and its group-commit coordinator.

    use super::*;
    use crate::config::WalConfigBuilder;

    #[test]
    fn wal_config_carries_both_stall_bounds_into_the_wal_system_config() {
        let wal = WalConfigBuilder::new()
            .max_append_block_ms(1_234)
            .acquire_timeout_ms(5_678)
            .build();

        let system_config = wal_system_config_from(wal, None, None);

        assert_eq!(
            system_config.max_append_block_ms, 1_234,
            "the append bound must survive the translation into the WAL system config"
        );
        assert_eq!(
            system_config.acquire_timeout_ms, 5_678,
            "the acquisition bound must survive the translation into the WAL system config"
        );
    }

    #[test]
    fn zero_is_preserved_as_the_documented_unbounded_escape_hatch() {
        let wal = WalConfigBuilder::new()
            .max_append_block_ms(0)
            .acquire_timeout_ms(0)
            .build();

        let system_config = wal_system_config_from(wal, None, None);

        assert_eq!(system_config.max_append_block_ms, 0);
        assert_eq!(system_config.acquire_timeout_ms, 0);
    }

    /// End to end: the values a user sets must be the values the running WAL
    /// and its coordinator actually enforce.
    #[test]
    fn configured_bounds_reach_the_live_wal_and_coordinator() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = AletheiaDBConfig::builder()
            .wal(
                WalConfigBuilder::new()
                    .wal_dir(dir.path().join("wal"))
                    .durability_mode(DurabilityMode::GroupCommit {
                        max_batch_size: 8,
                        max_delay_ms: 5,
                    })
                    .max_append_block_ms(4_321)
                    .acquire_timeout_ms(9_876)
                    .build(),
            )
            .build();

        let db = AletheiaDB::with_unified_config(config).expect("database construction");

        assert_eq!(
            db.wal.max_append_block_ms(),
            4_321,
            "the configured append bound never reached the WAL"
        );
        let coordinator = db
            .wal
            .group_commit_coordinator()
            .expect("GroupCommit mode builds a coordinator");
        assert_eq!(
            coordinator.acquire_timeout_ms(),
            9_876,
            "the configured acquisition bound never reached the group-commit coordinator \
             (it was discarded by `GroupCommitCoordinator::new`)"
        );
    }
}
