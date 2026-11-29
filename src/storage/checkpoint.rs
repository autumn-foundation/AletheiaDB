//! Checkpoint system with full state snapshot via index persistence.
//!
//! Zstd compression levels range from [`MIN_ZSTD_LEVEL`] (fastest) to
//! [`MAX_ZSTD_LEVEL`] (best ratio). Default is [`DEFAULT_ZSTD_LEVEL`].
//!
//! This module integrates the checkpoint system with index persistence to enable:
//! - Full state snapshots (not just metadata)
//! - Fast recovery by loading indexes from disk instead of replaying WAL
//! - LSN consistency between WAL, checkpoints, and persisted indexes
//!
//! # Architecture
//!
//! ```text
//! Checkpoint Creation:
//!   CurrentStorage ──┬── IndexPersistenceManager.save_graph()
//!   HistoricalStorage ├── IndexPersistenceManager.save_temporal()
//!   StringInterner ───┴── IndexPersistenceManager.save_strings()
//!                        │
//!                        └── Manifest (with LSN)
//!
//! Recovery:
//!   Manifest (LSN) ──────► Determine WAL replay start
//!   IndexPersistenceManager ──► Load full state
//!   WAL.read_from(manifest.lsn + 1) ──► Apply incremental changes
//! ```
//!
//! # Usage
//!
//! ```ignore
//! use aletheiadb::storage::checkpoint::{CheckpointManager, CheckpointConfig};
//!
//! // Create checkpoint manager
//! let config = CheckpointConfig::default().data_dir("data/mydb");
//! let mut manager = CheckpointManager::new(config)?;
//!
//! // Create checkpoint (persists full state)
//! manager.create_checkpoint(current_lsn, &current, &historical)?;
//!
//! // Recover from checkpoint
//! let (current, historical, lsn) = manager.recover(&wal)?;
//! ```

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::GLOBAL_INTERNER;
use crate::core::error::{Result, StorageError};
use crate::core::graph::{Edge, Node};
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::interning::InternedString;
use crate::core::version::VersionData;
use crate::index::adjacency_maintenance::AdjacencyMaintenanceConfig;
use crate::storage::current::CurrentStorage;
use crate::storage::historical::HistoricalStorage;
use crate::storage::index_persistence::{
    IndexPersistenceError, IndexPersistenceManager, MANIFEST_VERSION, TEMPORAL_MAGIC,
    formats::{
        GraphIndexData, GraphIndexManifestEntry, IndexManifest, StringInternerManifestEntry,
        TemporalIndexData, TemporalIndexManifestEntry,
    },
    graph::restore_property_map,
};
use crate::storage::redb_cold_storage::RedbColdStorage;
use crate::storage::wal::LSN;
use crate::storage::wal::concurrent_system::ConcurrentWalSystem;

/// Minimum valid zstd compression level.
pub const MIN_ZSTD_LEVEL: i32 = 1;
/// Maximum valid zstd compression level.
pub const MAX_ZSTD_LEVEL: i32 = 22;
/// Default zstd compression level (balances speed and ratio).
pub const DEFAULT_ZSTD_LEVEL: i32 = 3;

/// Convert IndexPersistenceError to our Result type.
fn persistence_err(e: IndexPersistenceError) -> crate::core::error::Error {
    StorageError::CheckpointError {
        reason: e.to_string(),
    }
    .into()
}

/// Reconstruct the full property state of the version PRECEDING `version`,
/// using only versions captured in the checkpoint snapshot (Issue #3387).
///
/// Used to materialize sparse vector deltas at checkpoint-extract time:
/// walks `prev_version` links back to the nearest anchor, then re-applies
/// the intervening deltas oldest-first. Fails (rather than persisting a
/// silently-lossy entry) if the chain leaves the snapshot (e.g. the base
/// was cold-migrated) or carries no anchor.
fn reconstruct_node_base_properties(
    by_id: &std::collections::HashMap<VersionId, Arc<crate::core::version::NodeVersion>>,
    version: &crate::core::version::NodeVersion,
) -> Result<crate::core::property::PropertyMap> {
    let chain_err = |reason: String| StorageError::CheckpointError { reason };

    let mut chain: Vec<&Arc<crate::core::version::NodeVersion>> = Vec::new();
    let mut cur = version.prev_version;
    while let Some(vid) = cur {
        if chain.len() >= crate::storage::historical::MAX_RECONSTRUCTION_DEPTH {
            return Err(chain_err(format!(
                "Version chain for node {} exceeds max reconstruction depth \
                 while materializing sparse vector deltas",
                version.node_id
            ))
            .into());
        }
        let v = by_id.get(&vid).ok_or_else(|| {
            chain_err(format!(
                "Cannot materialize sparse vector delta for node version {}: \
                 base version {} is not in the checkpoint snapshot (cold-migrated?)",
                version.id, vid
            ))
        })?;
        chain.push(v);
        if v.is_anchor() {
            break;
        }
        cur = v.prev_version;
    }

    let anchor_props = match chain.last().map(|v| &v.data) {
        Some(VersionData::Anchor { properties, .. }) => properties.clone(),
        _ => {
            return Err(chain_err(format!(
                "Cannot materialize sparse vector delta for node version {}: \
                 no anchor found in its version chain",
                version.id
            ))
            .into());
        }
    };

    // Re-apply the deltas between the anchor and `version` oldest-first.
    let mut props = anchor_props;
    for v in chain.iter().rev().skip(1) {
        if let VersionData::Delta { delta } = &v.data {
            delta.apply_in_place(&mut props);
        }
    }
    Ok(props)
}

/// Edge mirror of [`reconstruct_node_base_properties`].
fn reconstruct_edge_base_properties(
    by_id: &std::collections::HashMap<VersionId, Arc<crate::core::version::EdgeVersion>>,
    version: &crate::core::version::EdgeVersion,
) -> Result<crate::core::property::PropertyMap> {
    let chain_err = |reason: String| StorageError::CheckpointError { reason };

    let mut chain: Vec<&Arc<crate::core::version::EdgeVersion>> = Vec::new();
    let mut cur = version.prev_version;
    while let Some(vid) = cur {
        if chain.len() >= crate::storage::historical::MAX_RECONSTRUCTION_DEPTH {
            return Err(chain_err(format!(
                "Version chain for edge {} exceeds max reconstruction depth \
                 while materializing sparse vector deltas",
                version.edge_id
            ))
            .into());
        }
        let v = by_id.get(&vid).ok_or_else(|| {
            chain_err(format!(
                "Cannot materialize sparse vector delta for edge version {}: \
                 base version {} is not in the checkpoint snapshot (cold-migrated?)",
                version.id, vid
            ))
        })?;
        chain.push(v);
        if v.is_anchor() {
            break;
        }
        cur = v.prev_version;
    }

    let anchor_props = match chain.last().map(|v| &v.data) {
        Some(VersionData::Anchor { properties, .. }) => properties.clone(),
        _ => {
            return Err(chain_err(format!(
                "Cannot materialize sparse vector delta for edge version {}: \
                 no anchor found in its version chain",
                version.id
            ))
            .into());
        }
    };

    let mut props = anchor_props;
    for v in chain.iter().rev().skip(1) {
        if let VersionData::Delta { delta } = &v.data {
            delta.apply_in_place(&mut props);
        }
    }
    Ok(props)
}

/// Configuration for checkpoint behavior.
#[derive(Debug, Clone)]
pub struct CheckpointConfig {
    /// Base data directory for persistence
    pub data_dir: PathBuf,
    /// Minimum time between checkpoints
    pub checkpoint_interval: Duration,
    /// Minimum WAL entries before checkpoint
    pub min_wal_entries: u64,
    /// Whether to compress persisted indexes
    pub enable_compression: bool,
    /// Compression level (0-22, default 3)
    pub compression_level: i32,
}

impl Default for CheckpointConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("data"),
            checkpoint_interval: Duration::from_secs(300), // 5 minutes
            min_wal_entries: 1000,
            enable_compression: true,
            compression_level: DEFAULT_ZSTD_LEVEL,
        }
    }
}

impl CheckpointConfig {
    /// Create configuration with a specific data directory.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use aletheiadb::storage::checkpoint::CheckpointConfig;
    /// let config = CheckpointConfig::with_data_dir("my_data/mydb");
    /// assert_eq!(config.data_dir.to_str().unwrap(), "my_data/mydb");
    /// ```
    pub fn with_data_dir(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            ..Default::default()
        }
    }
}

/// Result of a recovery operation with cold storage support.
///
/// This struct provides detailed information about the recovery process,
/// including which data sources were used and how many WAL entries were replayed.
pub struct RecoveryResult {
    /// Recovered current storage.
    pub current: CurrentStorage,
    /// Recovered historical storage.
    pub historical: HistoricalStorage,
    /// Final LSN after WAL replay.
    pub final_lsn: LSN,
    /// Checkpoint LSN that was loaded (if checkpoint existed).
    pub checkpoint_lsn: Option<LSN>,
    /// Cold storage flushed LSN (if cold storage existed).
    pub flushed_lsn: Option<LSN>,
    /// Effective LSN used as the recovery point (max of checkpoint and flushed).
    pub effective_lsn: LSN,
    /// Number of WAL entries that were replayed.
    pub wal_entries_replayed: u64,
}

impl RecoveryResult {
    /// Check if cold storage data was used during recovery.
    pub fn used_cold_storage(&self) -> bool {
        match (self.checkpoint_lsn, self.flushed_lsn) {
            (Some(checkpoint), Some(flushed)) => flushed.0 > checkpoint.0,
            (None, Some(_)) => true,
            _ => false,
        }
    }

    /// Check if any checkpoint data was loaded.
    pub fn used_checkpoint(&self) -> bool {
        self.checkpoint_lsn.is_some()
    }

    /// Get the number of WAL entries that were skipped due to cold storage.
    pub fn wal_entries_skipped_from_cold(&self) -> u64 {
        match (self.checkpoint_lsn, self.flushed_lsn) {
            (Some(checkpoint), Some(flushed)) if flushed.0 > checkpoint.0 => {
                flushed.0 - checkpoint.0
            }
            (None, Some(flushed)) => flushed.0,
            _ => 0,
        }
    }
}

/// Manages checkpoints with full state persistence via index persistence.
///
/// This is the main coordinator between checkpoints and index persistence,
/// enabling fast recovery by loading indexes from disk instead of replaying WAL.
pub struct CheckpointManager {
    /// Configuration for checkpoint behavior
    config: CheckpointConfig,
    /// Index persistence manager for disk I/O
    persistence_manager: IndexPersistenceManager,
    /// Last checkpoint time
    last_checkpoint_time: SystemTime,
    /// Last checkpoint LSN
    last_checkpoint_lsn: LSN,
}

impl CheckpointManager {
    /// Create a new checkpoint manager.
    ///
    /// # The Spark
    /// Without checkpoints, recovering a database from a crash would require replaying
    /// the entire Write-Ahead Log (WAL) from the beginning of time. This manager
    /// coordinates the periodic flushing of in-memory indexes (like [`crate::index::vector::sharded::ShardedVectorIndex`])
    /// to disk. This ensures that the recovery process only needs to replay recent
    /// operations.
    ///
    /// # The Details
    /// Instantiating this manager validates the configuration and initializes the
    /// underlying [`crate::storage::index_persistence::IndexPersistenceManager`].
    /// It verifies that the `data_dir` is accessible and ensures the compression
    /// settings are valid for zstd.
    ///
    /// # Errors
    /// Returns a [`StorageError::CheckpointError`] if:
    /// - The data directory cannot be created.
    /// - `enable_compression` is true but `compression_level` is not in the valid zstd range (1-22).
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use aletheiadb::storage::checkpoint::{CheckpointManager, CheckpointConfig};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let config = CheckpointConfig::default();
    /// let manager = CheckpointManager::new(config)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(config: CheckpointConfig) -> Result<Self> {
        Self::with_cipher(config, None)
    }

    /// Create a new checkpoint manager whose persisted index files are
    /// encrypted at rest with the given index cipher (Issue #481).
    ///
    /// The cipher is threaded into the underlying
    /// [`IndexPersistenceManager`], so checkpoints **compose** with
    /// encryption: `create_checkpoint` writes the graph/temporal/interner/
    /// manifest snapshot encrypted, and `recover` reads them back encrypted.
    /// Passing `cipher == None` is identical to [`CheckpointManager::new`]
    /// (plaintext, back-compatible).
    ///
    /// This is the fix for the silent-plaintext / broken-restore hazard where a
    /// checkpoint manager without a cipher would (a) write checkpoint index
    /// files in cleartext even in an encryption-enabled database and (b) fail
    /// closed when reading `AEIX`-headed files written by the encrypted persist
    /// path.
    ///
    /// # Errors
    /// Returns a [`StorageError::CheckpointError`] if the compression level is
    /// invalid, or a persistence error if the data directory cannot be created.
    pub fn with_cipher(
        config: CheckpointConfig,
        cipher: Option<Arc<dyn crate::encryption::cipher::Cipher>>,
    ) -> Result<Self> {
        // Validate compression level (zstd supports 1-22)
        if config.enable_compression
            && !(MIN_ZSTD_LEVEL..=MAX_ZSTD_LEVEL).contains(&config.compression_level)
        {
            return Err(StorageError::CheckpointError {
                reason: format!(
                    "Invalid compression level {}: must be 1-22 for zstd",
                    config.compression_level
                ),
            }
            .into());
        }

        let persistence_manager = IndexPersistenceManager::with_cipher(&config.data_dir, cipher);
        persistence_manager
            .ensure_directories()
            .map_err(persistence_err)?;

        Ok(Self {
            config,
            persistence_manager,
            last_checkpoint_time: UNIX_EPOCH,
            last_checkpoint_lsn: LSN::initial(),
        })
    }

    /// Check if a checkpoint should be created.
    ///
    /// # The Spark
    /// Creating a checkpoint is an expensive I/O operation. If we checkpoint too often,
    /// we degrade system performance. If we checkpoint too rarely, recovery times
    /// become unacceptably long. This function evaluates heuristics to decide the
    /// optimal moment to pause and flush the state.
    ///
    /// # The Details
    /// This uses a hybrid threshold approach. It returns `true` if *either*:
    /// 1. The time elapsed since the last checkpoint exceeds the configured `checkpoint_interval`.
    /// 2. The number of new entries appended to the WAL (calculated via the `current_lsn`
    ///    minus the last checkpoint's [`LSN`]) exceeds `min_wal_entries`.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use aletheiadb::storage::checkpoint::{CheckpointManager, CheckpointConfig};
    /// # use aletheiadb::storage::wal::LSN;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let config = CheckpointConfig::default();
    /// let manager = CheckpointManager::new(config)?;
    ///
    /// // Initially, should checkpoint because the manager hasn't recorded any checkpoints yet,
    /// // and the elapsed time effectively exceeds the interval.
    /// assert_eq!(manager.should_checkpoint(LSN(10)), true);
    /// # Ok(())
    /// # }
    /// ```
    pub fn should_checkpoint(&self, current_lsn: LSN) -> bool {
        // Check time threshold
        let time_elapsed = SystemTime::now()
            .duration_since(self.last_checkpoint_time)
            .unwrap_or(Duration::MAX);

        if time_elapsed >= self.config.checkpoint_interval {
            return true;
        }

        // Check LSN threshold
        let lsn_diff = current_lsn.0.saturating_sub(self.last_checkpoint_lsn.0);
        lsn_diff >= self.config.min_wal_entries
    }

    /// Create a checkpoint with full state persistence.
    ///
    /// This persists:
    /// - String interner (all interned strings)
    /// - Graph index (all nodes and edges with properties)
    /// - Temporal index (all version chains)
    /// - Manifest (LSN and metadata)
    ///
    /// # Locking contract (Issue #3425)
    ///
    /// `historical` is taken as a bare `&HistoricalStorage`, but a consistent
    /// (and data-race-free) snapshot requires the **caller to hold the
    /// `historical` `RwLock` read guard** for the whole duration of this call —
    /// exactly as [`crate::db::AletheiaDB::backup`] does. Holding that read guard
    /// is what makes the snapshot mutually exclusive with the commit path's
    /// `historical.write()` guard, which (as of #3425) is now held across
    /// `commit_timestamp` finalization. Without it, a snapshot can race the
    /// finalize step and capture a committed node/edge whose `commit_timestamp`
    /// is still `None`. Callers that already hold the guard by construction (e.g.
    /// via `historical.read()`) satisfy this contract; do not call this method
    /// with an unlocked `historical`.
    ///
    /// # Arguments
    ///
    /// * `lsn` - Current LSN for consistency tracking
    /// * `current` - Current storage to persist
    /// * `historical` - Historical storage to persist (caller must hold its read guard)
    ///
    /// # Errors
    ///
    /// Returns an error if persistence fails.
    pub fn create_checkpoint(
        &mut self,
        lsn: LSN,
        current: &CurrentStorage,
        historical: &HistoricalStorage,
    ) -> Result<CheckpointStats> {
        let start_time = std::time::Instant::now();
        let mut bytes_written = 0u64;

        // 0. Create MVCC snapshots for isolation
        // This prevents fuzzy checkpointing (mixed state from different LSNs)
        let (current_snapshot, historical_snapshot) = {
            // Synchronize with concurrent writes to ensure consistency
            let _lock = current.snapshot_lock.write();
            let c = current.create_snapshot(lsn);
            let h = historical.create_snapshot(lsn);
            (c, h)
        };

        // 1. Extract graph + temporal data from the snapshots FIRST.
        //
        // Issue #3490: extraction interns string property VALUES (a
        // `PropertyValue::String` holds a plain `Arc<str>`, interned into
        // GLOBAL_INTERNER only at persist time via `persist_property_value`),
        // so it can mint NEW interner ids. The string interner file must
        // therefore be saved AFTER extraction, or it would omit those ids and
        // the load-time remap (#3490) would flag the persisted references as
        // unmappable. This mirrors the `persist_graph_index` ordering
        // ("Persist string interner AFTER graph conversion").
        let graph_data = self.extract_graph_data_from_snapshot(&current_snapshot)?;
        let temporal_data = self.extract_temporal_data_from_snapshot(&historical_snapshot)?;

        // 2. Save string interner (now complete — covers every id referenced
        // by the extracted graph/temporal data).
        self.persistence_manager
            .save_string_interner()
            .map_err(persistence_err)?;
        bytes_written += std::fs::metadata(self.persistence_manager.interner_path())
            .map(|m| m.len())
            .unwrap_or(0);

        // 3. Save graph index (current state) from snapshot
        let graph_path = self.persistence_manager.graph_path().join("adjacency.idx");
        // Encrypt checkpoint index files at rest when a cipher is configured
        // (Issue #481): a checkpoint in an encryption-enabled DB must not write
        // cleartext, and `recover` must read these files back encrypted.
        let keyring = self.persistence_manager.keyring();
        if self.config.enable_compression {
            crate::storage::index_persistence::graph::save_graph_index_compressed_with_keyring(
                &graph_data,
                &graph_path,
                self.config.compression_level,
                keyring.as_ref(),
            )
            .map_err(persistence_err)?;
        } else {
            crate::storage::index_persistence::graph::save_graph_index_with_keyring(
                &graph_data,
                &graph_path,
                keyring.as_ref(),
            )
            .map_err(persistence_err)?;
        }
        bytes_written += std::fs::metadata(&graph_path).map(|m| m.len()).unwrap_or(0);

        // 4. Save temporal index (historical versions) from snapshot
        let temporal_path = self
            .persistence_manager
            .temporal_path()
            .join("versions.idx");
        crate::storage::index_persistence::temporal::save_temporal_index_with_keyring(
            &temporal_data,
            &temporal_path,
            keyring.as_ref(),
        )
        .map_err(persistence_err)?;
        bytes_written += std::fs::metadata(&temporal_path)
            .map(|m| m.len())
            .unwrap_or(0);

        // 5. Build and save manifest
        let mut manifest = IndexManifest::new(lsn.0);

        // Add graph index entry
        manifest.graph_index = Some(GraphIndexManifestEntry {
            adjacency_file: "graph/adjacency.idx".to_string(),
            node_count: graph_data.node_count,
            edge_count: graph_data.edge_count,
        });

        // Add temporal index entry
        manifest.temporal_index = Some(TemporalIndexManifestEntry {
            node_versions_file: "temporal/versions.idx".to_string(),
            edge_versions_file: "temporal/versions.idx".to_string(),
            version_count: (temporal_data.node_versions.len() + temporal_data.edge_versions.len())
                as u64,
        });

        // Add string interner entry
        let string_count = GLOBAL_INTERNER.len() as u64;
        manifest.string_interner = Some(StringInternerManifestEntry {
            interner_file: "strings/interner.idx".to_string(),
            string_count,
        });

        self.persistence_manager
            .save_manifest(&manifest)
            .map_err(persistence_err)?;
        bytes_written += std::fs::metadata(self.persistence_manager.manifest_path())
            .map(|m| m.len())
            .unwrap_or(0);

        // Update tracking
        self.last_checkpoint_time = SystemTime::now();
        self.last_checkpoint_lsn = lsn;

        Ok(CheckpointStats {
            duration: start_time.elapsed(),
            bytes_written,
            lsn,
            node_count: graph_data.node_count as usize,
            edge_count: graph_data.edge_count as usize,
            version_count: temporal_data.node_versions.len() + temporal_data.edge_versions.len(),
        })
    }

    /// Recover database state from persisted indexes and WAL.
    ///
    /// Recovery process:
    /// 1. Check if persisted indexes exist
    /// 2. If yes: Load indexes from disk, then replay WAL from manifest LSN + 1
    /// 3. If no: Start with empty storage, replay entire WAL
    ///
    /// # Arguments
    ///
    /// * `wal` - WAL system for replaying entries after checkpoint
    ///
    /// # Returns
    ///
    /// Tuple of (CurrentStorage, HistoricalStorage, final_lsn)
    ///
    /// # Errors
    ///
    /// Returns an error if loading or WAL replay fails.
    pub fn recover(
        &mut self,
        wal: &ConcurrentWalSystem,
    ) -> Result<(CurrentStorage, HistoricalStorage, LSN)> {
        // Check if persisted indexes exist
        if !self.persistence_manager.indexes_exist() {
            // No persisted state - use legacy recovery (WAL replay from start)
            return self.recover_from_wal_only(wal);
        }

        // Load manifest and strings.
        // Issue #3490: obtain the file-id -> live-id remap and apply it to the
        // loaded graph/temporal data before resolving any persisted interner id.
        // The interner is a process-global singleton (and WAL bootstrap may have
        // populated it), so persisted ids are file-space and would otherwise
        // resolve to the wrong strings — silent corruption on this PUBLIC
        // recovery path (used by examples/recovery/*).
        let (manifest, remap) = self
            .persistence_manager
            .load_manifest_and_strings_with_remap()
            .map_err(persistence_err)?;
        let checkpoint_lsn = LSN(manifest.lsn);

        // Validate checkpoint LSN is consistent with WAL
        // The checkpoint LSN should not exceed the WAL's current LSN
        let wal_current_lsn = wal.current_lsn();
        if checkpoint_lsn.0 > wal_current_lsn.0 {
            return Err(StorageError::CheckpointError {
                reason: format!(
                    "Checkpoint LSN {} is ahead of WAL current LSN {}, \
                     checkpoint may be from a different WAL or corrupted",
                    checkpoint_lsn.0, wal_current_lsn.0
                ),
            }
            .into());
        }

        // Load graph index
        let current = self.load_current_storage(&manifest, &remap)?;

        // Load temporal index
        let (historical, historical_max_version_id) =
            self.load_historical_storage(&manifest, &remap)?;

        // Ensure version ID generator accounts for historical versions
        // The current storage's generator was initialized from the count of restored entities,
        // but historical storage may have higher version IDs that we need to account for
        if historical_max_version_id > 0 {
            use crate::core::id::MAX_VALID_ID;

            // Use saturating_add to prevent overflow, then validate against MAX_VALID_ID
            let next_version_id = historical_max_version_id.saturating_add(1);
            if next_version_id > MAX_VALID_ID {
                return Err(StorageError::CheckpointError {
                    reason: format!(
                        "Historical max version ID {} would overflow MAX_VALID_ID on recovery",
                        historical_max_version_id
                    ),
                }
                .into());
            }
            current.ensure_version_id_generator_at_least(next_version_id);
        }

        // Replay WAL entries after checkpoint LSN.
        //
        // ⚠️ Transaction-framing invariant (Issue #3413): this EXCLUSIVE
        // `.next()` convention starts replay one LSN PAST `checkpoint_lsn`. If
        // `checkpoint_lsn` ever pointed at the last op of a committed
        // `[BeginTx .. CommitTx]` band, `.next()` would begin replay mid-band
        // (at the `CommitTx`, with its `BeginTx` skipped) — which
        // `resolve_transaction_frames` only tolerates as a benign no-op because
        // its buffered ops are also below the boundary. This whole `recover*`
        // path is currently test-only and unwired (production replays from an
        // INCLUSIVE `manifest.lsn`, always a band start; see `db::config` and
        // the resolver's load-bearing-invariant doc). Before wiring any of these
        // to production, ensure the start LSN lands on a transaction-frame
        // boundary, not mid-band.
        let start_lsn = checkpoint_lsn.next();
        let (current, historical, final_lsn) =
            self.replay_wal(wal, current, historical, start_lsn)?;

        // Update tracking
        self.last_checkpoint_lsn = checkpoint_lsn;

        Ok((current, historical, final_lsn))
    }

    /// Check if persisted indexes exist.
    pub fn has_persisted_state(&self) -> bool {
        self.persistence_manager.indexes_exist()
    }

    /// Get the LSN from the persisted manifest.
    ///
    /// Returns None if no manifest exists.
    pub fn get_persisted_lsn(&self) -> Option<LSN> {
        if !self.persistence_manager.indexes_exist() {
            return None;
        }

        self.persistence_manager
            .load_manifest_and_strings()
            .ok()
            .map(|m| LSN(m.lsn))
    }

    /// Recover from checkpoint with cold storage support.
    ///
    /// This method extends the standard recovery process to account for data
    /// that has been flushed to cold storage. When cold storage has a higher
    /// `flushed_lsn` than the checkpoint, WAL replay can start from the
    /// cold storage's LSN instead of the checkpoint LSN, skipping entries
    /// that are already safely persisted to cold storage.
    ///
    /// # Recovery Flow
    ///
    /// 1. Open cold storage → get `flushed_lsn`
    /// 2. Load checkpoint state
    /// 3. Replay WAL from `max(checkpoint_lsn, flushed_lsn) + 1`
    /// 4. Rebuild hot tier (warm cache starts empty)
    ///
    /// # Key Invariant
    ///
    /// `WAL_truncation_lsn <= cold_storage.get_flushed_lsn()` (always)
    ///
    /// # Arguments
    ///
    /// * `wal` - The concurrent WAL system for replay
    /// * `cold_storage` - Optional cold storage for LSN tracking
    ///
    /// # Returns
    ///
    /// A tuple of (CurrentStorage, HistoricalStorage, final_lsn, recovery_info).
    ///
    /// # Errors
    ///
    /// Returns an error if loading or WAL replay fails.
    pub fn recover_with_cold_storage(
        &mut self,
        wal: &ConcurrentWalSystem,
        cold_storage: Option<&Arc<RedbColdStorage>>,
    ) -> Result<RecoveryResult> {
        // Get flushed_lsn from cold storage if available
        let flushed_lsn = cold_storage.and_then(|cs| cs.get_flushed_lsn().ok().flatten());

        // Check if persisted indexes exist
        if !self.persistence_manager.indexes_exist() {
            // No persisted state - determine replay start from cold storage or beginning
            return self.recover_from_wal_with_cold_storage(wal, flushed_lsn);
        }

        // Load manifest and strings (Issue #3490: remap-aware, as in `recover`).
        let (manifest, remap) = self
            .persistence_manager
            .load_manifest_and_strings_with_remap()
            .map_err(persistence_err)?;
        let checkpoint_lsn = LSN(manifest.lsn);

        // Validate checkpoint LSN is consistent with WAL
        let wal_current_lsn = wal.current_lsn();
        if checkpoint_lsn.0 > wal_current_lsn.0 {
            return Err(StorageError::CheckpointError {
                reason: format!(
                    "Checkpoint LSN {} is ahead of WAL current LSN {}, \
                     checkpoint may be from a different WAL or corrupted",
                    checkpoint_lsn.0, wal_current_lsn.0
                ),
            }
            .into());
        }

        // Load graph index
        let current = self.load_current_storage(&manifest, &remap)?;

        // Load temporal index
        let (historical, historical_max_version_id) =
            self.load_historical_storage(&manifest, &remap)?;

        // Ensure version ID generator accounts for historical versions
        if historical_max_version_id > 0 {
            use crate::core::id::MAX_VALID_ID;

            let next_version_id = historical_max_version_id.saturating_add(1);
            if next_version_id > MAX_VALID_ID {
                return Err(StorageError::CheckpointError {
                    reason: format!(
                        "Historical max version ID {} would overflow MAX_VALID_ID on recovery",
                        historical_max_version_id
                    ),
                }
                .into());
            }
            current.ensure_version_id_generator_at_least(next_version_id);
        }

        // Determine the effective recovery point
        // Use the higher of checkpoint_lsn or flushed_lsn
        let effective_lsn = match flushed_lsn {
            Some(flushed) if flushed.0 > checkpoint_lsn.0 => {
                // Cold storage has more recent data than checkpoint
                // Validate consistency: flushed_lsn should not exceed WAL current LSN
                if flushed.0 > wal_current_lsn.0 {
                    return Err(StorageError::CheckpointError {
                        reason: format!(
                            "Cold storage flushed_lsn {} is ahead of WAL current LSN {}, \
                             data inconsistency detected",
                            flushed.0, wal_current_lsn.0
                        ),
                    }
                    .into());
                }
                flushed
            }
            _ => checkpoint_lsn,
        };

        // Replay WAL entries after effective LSN
        let start_lsn = effective_lsn.next();
        let (current, historical, final_lsn) =
            self.replay_wal(wal, current, historical, start_lsn)?;

        // Update tracking
        self.last_checkpoint_lsn = checkpoint_lsn;

        Ok(RecoveryResult {
            current,
            historical,
            final_lsn,
            checkpoint_lsn: Some(checkpoint_lsn),
            flushed_lsn,
            effective_lsn,
            wal_entries_replayed: final_lsn.0.saturating_sub(start_lsn.0),
        })
    }

    /// Recover from WAL only, with optional cold storage LSN.
    ///
    /// This is used when no checkpoint exists but cold storage may have data.
    fn recover_from_wal_with_cold_storage(
        &self,
        wal: &ConcurrentWalSystem,
        flushed_lsn: Option<LSN>,
    ) -> Result<RecoveryResult> {
        // Create empty storage
        let current = CurrentStorage::new();
        let historical = HistoricalStorage::new();

        // Determine start LSN
        let start_lsn = match flushed_lsn {
            Some(lsn) => lsn.next(),
            None => LSN::initial(),
        };
        let effective_lsn = flushed_lsn.unwrap_or(LSN::initial());

        // Replay WAL from start
        let (current, historical, final_lsn) =
            self.replay_wal(wal, current, historical, start_lsn)?;

        Ok(RecoveryResult {
            current,
            historical,
            final_lsn,
            checkpoint_lsn: None,
            flushed_lsn,
            effective_lsn,
            wal_entries_replayed: final_lsn.0.saturating_sub(start_lsn.0),
        })
    }

    // ========================================================================
    // Private Helper Methods
    // ========================================================================

    /// Extract graph data from CurrentStorage snapshot for persistence.
    ///
    /// Delegates to the canonical free function in the index-persistence layer
    /// so the extraction logic lives in one place.
    fn extract_graph_data_from_snapshot(
        &self,
        snapshot: &crate::storage::snapshot::CurrentStorageSnapshot,
    ) -> Result<GraphIndexData> {
        crate::storage::index_persistence::graph::extract_graph_data_from_snapshot(snapshot)
            .map_err(persistence_err)
    }

    /// Extract graph data from CurrentStorage for persistence (legacy method).
    ///
    /// This is kept for backwards compatibility with existing tests.
    /// New code should use extract_graph_data_from_snapshot for snapshot isolation.
    #[allow(dead_code)]
    fn extract_graph_data(&self, current: &CurrentStorage) -> Result<GraphIndexData> {
        let snapshot = current.create_snapshot(LSN(0));
        self.extract_graph_data_from_snapshot(&snapshot)
    }

    /// Extract temporal data from HistoricalStorage snapshot for persistence.
    ///
    /// Uses MVCC snapshot for isolation, preventing fuzzy checkpointing.
    fn extract_temporal_data_from_snapshot(
        &self,
        snapshot: &crate::storage::snapshot::HistoricalStorageSnapshot,
    ) -> Result<TemporalIndexData> {
        use crate::storage::index_persistence::formats::{
            EdgeAnchorEntry, NodeAnchorEntry, PersistedVersionType,
        };
        use crate::storage::index_persistence::temporal::{
            convert_edge_version, convert_node_version, materialize_version_data_for_persistence,
            needs_sparse_vector_materialization,
        };

        let mut node_versions = Vec::with_capacity(snapshot.node_version_count());
        let mut node_anchors = Vec::with_capacity(snapshot.node_version_count());
        let mut edge_versions = Vec::with_capacity(snapshot.edge_version_count());
        let mut edge_anchors = Vec::with_capacity(snapshot.edge_version_count());

        // Sparse vector deltas cannot be persisted as-is (Issue #3387
        // availability fix): materialize them against the base state
        // reconstructed WITHIN the snapshot, in the persisted copy only.
        // The common case (no sparse deltas) pays only this detection scan.
        let node_by_id: std::collections::HashMap<
            VersionId,
            Arc<crate::core::version::NodeVersion>,
        > = if snapshot
            .iter_node_versions()
            .any(|v| needs_sparse_vector_materialization(&v.data))
        {
            snapshot.iter_node_versions().map(|v| (v.id, v)).collect()
        } else {
            std::collections::HashMap::new()
        };
        let edge_by_id: std::collections::HashMap<
            VersionId,
            Arc<crate::core::version::EdgeVersion>,
        > = if snapshot
            .iter_edge_versions()
            .any(|v| needs_sparse_vector_materialization(&v.data))
        {
            snapshot.iter_edge_versions().map(|v| (v.id, v)).collect()
        } else {
            std::collections::HashMap::new()
        };

        // Extract node versions from snapshot (isolated from concurrent
        // writes). Entry conversion is delegated to the canonical
        // `convert_node_version` so the checkpoint path persists exactly the
        // same shape as the index-persistence save path, including the
        // Issue #3387 tx-time closures and version chain links.
        for version_arc in snapshot.iter_node_versions() {
            let version = &*version_arc;
            let entry = if needs_sparse_vector_materialization(&version.data) {
                let base = reconstruct_node_base_properties(&node_by_id, version)?;
                let mut persisted = version.clone();
                persisted.data = materialize_version_data_for_persistence(&version.data, &base)
                    .map_err(persistence_err)?;
                convert_node_version(&persisted).map_err(persistence_err)?
            } else {
                convert_node_version(version).map_err(persistence_err)?
            };
            if matches!(entry.version_type, PersistedVersionType::Anchor) {
                node_anchors.push(NodeAnchorEntry {
                    node_id: entry.node_id,
                    anchor_tx_time: entry.tx_time,
                    full_state: entry.properties.clone(),
                    vector_snapshot_id: entry.vector_snapshot_id,
                });
            }
            node_versions.push(entry);
        }

        // Extract edge versions from snapshot (isolated from concurrent writes)
        for version_arc in snapshot.iter_edge_versions() {
            let version = &*version_arc;
            let entry = if needs_sparse_vector_materialization(&version.data) {
                let base = reconstruct_edge_base_properties(&edge_by_id, version)?;
                let mut persisted = version.clone();
                persisted.data = materialize_version_data_for_persistence(&version.data, &base)
                    .map_err(persistence_err)?;
                convert_edge_version(&persisted).map_err(persistence_err)?
            } else {
                convert_edge_version(version).map_err(persistence_err)?
            };
            if matches!(entry.version_type, PersistedVersionType::Anchor) {
                edge_anchors.push(EdgeAnchorEntry {
                    edge_id: entry.edge_id,
                    anchor_tx_time: entry.tx_time,
                    full_state: entry.properties.clone(),
                });
            }
            edge_versions.push(entry);
        }

        Ok(TemporalIndexData {
            magic: TEMPORAL_MAGIC,
            version: MANIFEST_VERSION,
            node_versions,
            node_anchors,
            edge_versions,
            edge_anchors,
        })
    }

    /// Extract temporal data from HistoricalStorage for persistence (legacy method).
    ///
    /// This is kept for backwards compatibility with existing tests.
    /// New code should use extract_temporal_data_from_snapshot for snapshot isolation.
    #[allow(dead_code)]
    fn extract_temporal_data(&self, historical: &HistoricalStorage) -> Result<TemporalIndexData> {
        let snapshot = historical.create_snapshot(LSN(0));
        self.extract_temporal_data_from_snapshot(&snapshot)
    }

    /// Load CurrentStorage from persisted graph index.
    ///
    /// Issue #3490: `remap` translates persisted file-space interner ids
    /// (labels, property keys, string values) to live ids before the raw
    /// resolution sites below (`InternedString::from_raw`, `restore_property_map`)
    /// touch them; an identity remap is a no-op.
    fn load_current_storage(
        &self,
        manifest: &IndexManifest,
        remap: &crate::storage::index_persistence::strings::InternerRemap,
    ) -> Result<CurrentStorage> {
        let current = CurrentStorage::new();

        if let Some(ref graph_entry) = manifest.graph_index {
            let graph_path = self
                .persistence_manager
                .indexes_path()
                .join(&graph_entry.adjacency_file);
            // Decrypt the persisted graph index with the configured index
            // cipher (Issue #481), then translate persisted file-space interner
            // ids to live ids (Issue #3490) before the raw resolution sites
            // below touch them; an identity remap is a no-op.
            let mut graph_data =
                crate::storage::index_persistence::graph::load_graph_index_with_keyring(
                    &graph_path,
                    self.persistence_manager.keyring().as_ref(),
                )
                .map_err(persistence_err)?;
            remap.remap_graph_index_data(&mut graph_data);

            // Track maximum version ID to initialize generator
            let mut max_version_id: u64 = 0;

            // Restore nodes
            for persisted_node in &graph_data.nodes {
                let node_id = NodeId::new(persisted_node.id)?;
                let label = InternedString::from_raw(persisted_node.label_idx);
                let properties =
                    restore_property_map(&persisted_node.properties).map_err(persistence_err)?;
                let version_id = VersionId::new(persisted_node.version_id)?;
                max_version_id = max_version_id.max(persisted_node.version_id);

                let node = Node::new(node_id, label, properties, version_id);
                current.insert_node_direct(node, crate::core::temporal::time::now())?;
            }

            // Restore edges
            for persisted_edge in &graph_data.edges {
                let edge_id = EdgeId::new(persisted_edge.id)?;
                let source = NodeId::new(persisted_edge.source_id)?;
                let target = NodeId::new(persisted_edge.target_id)?;
                let label = InternedString::from_raw(persisted_edge.label_idx);
                let properties =
                    restore_property_map(&persisted_edge.properties).map_err(persistence_err)?;
                let version_id = VersionId::new(persisted_edge.version_id)?;
                max_version_id = max_version_id.max(persisted_edge.version_id);

                let edge = Edge::new(edge_id, label, source, target, properties, version_id);
                current.insert_edge_direct(edge)?;
            }

            // Initialize version ID generator to continue from max version ID
            current.init_version_id_generator(max_version_id + 1);

            // Initialize ID generators to continue from max IDs
            if let Some(max_node_id) = graph_data.nodes.iter().map(|n| n.id).max() {
                current.init_node_id_generator(max_node_id + 1);
            }
            if let Some(max_edge_id) = graph_data.edges.iter().map(|e| e.id).max() {
                current.init_edge_id_generator(max_edge_id + 1);
            }
        }

        Ok(current)
    }

    /// Load HistoricalStorage from persisted temporal index.
    ///
    /// Returns the loaded HistoricalStorage and the maximum version ID found,
    /// which is needed to properly initialize the version ID generator.
    fn load_historical_storage(
        &self,
        manifest: &IndexManifest,
        remap: &crate::storage::index_persistence::strings::InternerRemap,
    ) -> Result<(HistoricalStorage, u64)> {
        let mut historical = HistoricalStorage::new();
        let mut max_version_id: u64 = 0;

        if let Some(ref temporal_entry) = manifest.temporal_index {
            let temporal_path = self
                .persistence_manager
                .indexes_path()
                .join(&temporal_entry.node_versions_file);
            // Decrypt the persisted temporal index with the configured index
            // cipher (Issue #481), then (Issue #3490) translate persisted
            // file-space interner ids (version labels, property keys, string
            // values, delta removed_keys, anchor full_state) to live ids before
            // `restore_into_historical_storage` resolves them; an identity remap
            // is a no-op.
            let mut temporal_data =
                crate::storage::index_persistence::temporal::load_temporal_index_with_keyring(
                    &temporal_path,
                    self.persistence_manager.keyring().as_ref(),
                )
                .map_err(persistence_err)?;
            remap.remap_temporal_index_data(&mut temporal_data);

            max_version_id = temporal_data
                .node_versions
                .iter()
                .map(|e| e.version_id)
                .chain(temporal_data.edge_versions.iter().map(|e| e.version_id))
                .max()
                .unwrap_or(0);

            // Restore via the canonical index-persistence path (Issue #3387):
            // it restores the persisted tx-time closures and version chain
            // links and finalizes version heads via `rebuild_version_chains`,
            // so a restore-only recovery (no WAL replay) serves the same full
            // bi-temporal reads as before the checkpoint.
            crate::storage::index_persistence::temporal::restore_into_historical_storage(
                &temporal_data,
                &mut historical,
            )
            .map_err(persistence_err)?;
        }

        Ok((historical, max_version_id))
    }

    /// Recover from WAL only (no persisted state).
    fn recover_from_wal_only(
        &mut self,
        wal: &ConcurrentWalSystem,
    ) -> Result<(CurrentStorage, HistoricalStorage, LSN)> {
        // Create fresh storage
        let current = CurrentStorage::new();
        let historical = HistoricalStorage::new();

        // Replay entire WAL
        self.replay_wal(wal, current, historical, LSN::initial())
    }

    /// Replay WAL entries starting from a given LSN.
    fn replay_wal(
        &self,
        wal: &ConcurrentWalSystem,
        current: CurrentStorage,
        mut historical: HistoricalStorage,
        start_lsn: LSN,
    ) -> Result<(CurrentStorage, HistoricalStorage, LSN)> {
        // Capture initial version ID before replay
        let initial_version_id = current.get_version_id_generator_current();

        // Issue #3850: hold background adjacency compaction during replay.
        let replay_hold = current.hold_adjacency_maintenance();
        let (final_lsn, max_node_id, max_edge_id, next_version_id) =
            crate::storage::recovery::replay_wal_into_storage(
                wal,
                &current,
                &mut historical,
                start_lsn,
                initial_version_id,
            )?;
        current.settle_adjacency(&AdjacencyMaintenanceConfig::default());
        drop(replay_hold);

        // Update ID generators to account for replayed entities
        if let Some(max_node_id) = max_node_id {
            current.init_node_id_generator(max_node_id + 1);
        }
        if let Some(max_edge_id) = max_edge_id {
            current.init_edge_id_generator(max_edge_id + 1);
        }
        // Ensure version ID generator is updated
        current.ensure_version_id_generator_at_least(next_version_id);

        Ok((current, historical, final_lsn))
    }
}

/// Statistics from a checkpoint operation.
#[derive(Debug, Clone)]
pub struct CheckpointStats {
    /// Time taken for checkpoint creation
    pub duration: Duration,
    /// Total bytes written to disk
    pub bytes_written: u64,
    /// LSN at checkpoint time
    pub lsn: LSN,
    /// Number of nodes persisted
    pub node_count: usize,
    /// Number of edges persisted
    pub edge_count: usize,
    /// Number of versions persisted
    pub version_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GLOBAL_INTERNER;
    use crate::PropertyMapBuilder;
    use crate::core::id::NodeId;
    use crate::core::temporal::{BiTemporalInterval, time};
    use crate::storage::wal::WalOperation;
    use crate::storage::wal::concurrent_system::ConcurrentWalSystemConfig;
    use tempfile::TempDir;

    // ========================================================================
    // TDD Tests: Checkpoint-Index Persistence Integration
    // ========================================================================

    /// Test basic checkpoint creation and stats.
    #[test]
    fn test_checkpoint_creation_basic() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig::with_data_dir(temp_dir.path());
        let mut manager = CheckpointManager::new(config)?;

        let current = CurrentStorage::new();
        let historical = HistoricalStorage::new();

        let stats = manager.create_checkpoint(LSN(100), &current, &historical)?;

        assert_eq!(stats.lsn, LSN(100));
        assert_eq!(stats.node_count, 0);
        assert_eq!(stats.edge_count, 0);
        assert!(stats.bytes_written > 0); // At least manifest should be written

        Ok(())
    }

    /// Test checkpoint persists nodes and edges.
    #[test]
    fn test_checkpoint_persists_graph_data() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig::with_data_dir(temp_dir.path());
        let mut manager = CheckpointManager::new(config)?;

        let current = CurrentStorage::new();

        // Create some nodes
        for i in 1..=10 {
            let props = PropertyMapBuilder::new()
                .insert("name", format!("Node{}", i))
                .build();
            let node_id = NodeId::new(i)?;
            let label = GLOBAL_INTERNER
                .intern("Person")
                .map_err(|e| StorageError::WalError {
                    reason: e.to_string(),
                })?;
            let version_id = VersionId::new(i)?;
            let node = Node::new(node_id, label, props, version_id);
            current.insert_node_direct(node, time::now())?;
        }

        let historical = HistoricalStorage::new();
        let stats = manager.create_checkpoint(LSN(50), &current, &historical)?;

        assert_eq!(stats.node_count, 10);

        // Verify files were created
        assert!(manager.persistence_manager.manifest_path().exists());
        assert!(manager.persistence_manager.interner_path().exists());
        assert!(
            manager
                .persistence_manager
                .graph_path()
                .join("adjacency.idx")
                .exists()
        );

        Ok(())
    }

    /// Test checkpoint recovery loads persisted state.
    #[test]
    fn test_checkpoint_recovery_loads_state() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        // Create WAL first so we have a valid LSN for the checkpoint
        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Phase 1: Create checkpoint with data
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();

            // Create 5 nodes
            for i in 1..=5 {
                let props = PropertyMapBuilder::new()
                    .insert("name", format!("Node{}", i))
                    .build();
                let node_id = NodeId::new(i)?;
                let label =
                    GLOBAL_INTERNER
                        .intern("Document")
                        .map_err(|e| StorageError::WalError {
                            reason: e.to_string(),
                        })?;
                let version_id = VersionId::new(i)?;
                let node = Node::new(node_id, label, props, version_id);
                current.insert_node_direct(node, time::now())?;
            }

            let historical = HistoricalStorage::new();
            // Use LSN(0) which is valid for an empty WAL
            manager.create_checkpoint(LSN(0), &current, &historical)?;
        }

        // Phase 2: Recover from checkpoint using the same WAL
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let (recovered_current, _recovered_historical, lsn) = manager.recover(&wal)?;

            // Verify state was restored
            assert_eq!(recovered_current.node_count(), 5);
            assert_eq!(lsn, LSN::initial()); // Empty WAL

            // Verify node data
            for i in 1..=5 {
                let node = recovered_current.get_node(NodeId::new(i)?)?;
                let name = node.get_property("name").unwrap().as_str().unwrap();
                assert_eq!(name, format!("Node{}", i));
            }
        }

        Ok(())
    }

    /// Issue #481 (P0.2): a checkpoint created with an index cipher must write
    /// its index files ENCRYPTED on disk and restore from them correctly, and a
    /// cipher-less manager must fail closed (never silently read the ciphertext
    /// as plaintext) against those encrypted files.
    #[test]
    fn test_checkpoint_encrypted_roundtrip() -> Result<()> {
        use crate::encryption::cipher::{Aes256GcmCipher, Cipher};
        use zeroize::Zeroizing;

        fn cipher(seed: u8) -> Arc<dyn Cipher> {
            let mut key = Zeroizing::new([0u8; 32]);
            key[0] = seed;
            key[7] = seed.wrapping_add(3);
            Arc::new(Aes256GcmCipher::new(&key))
        }
        fn has_enc_header(path: &std::path::Path) -> bool {
            std::fs::read(path)
                .map(|b| b.len() >= 4 && &b[..4] == b"AEIX")
                .unwrap_or(false)
        }

        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        let key = cipher(0x51);

        // Phase 1: create an encrypted checkpoint with a few nodes.
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::with_cipher(config, Some(Arc::clone(&key)))?;

            let current = CurrentStorage::new();
            for i in 1..=5 {
                let props = PropertyMapBuilder::new()
                    .insert("name", format!("Secret{}", i))
                    .build();
                let label =
                    GLOBAL_INTERNER
                        .intern("Classified")
                        .map_err(|e| StorageError::WalError {
                            reason: e.to_string(),
                        })?;
                let node = Node::new(NodeId::new(i)?, label, props, VersionId::new(i)?);
                current.insert_node_direct(node, time::now())?;
            }
            let historical = HistoricalStorage::new();
            manager.create_checkpoint(LSN(0), &current, &historical)?;

            // Checkpoint index files must be encrypted on disk.
            let adjacency = manager
                .persistence_manager
                .graph_path()
                .join("adjacency.idx");
            assert!(
                has_enc_header(&adjacency),
                "checkpoint graph adjacency.idx must carry the AEIX header (encrypted)"
            );
            assert!(
                has_enc_header(&manager.persistence_manager.manifest_path()),
                "checkpoint manifest.idx must be encrypted"
            );
            assert!(
                has_enc_header(&manager.persistence_manager.interner_path()),
                "checkpoint interner.idx must be encrypted"
            );
        }

        // Phase 2: recover WITH the cipher -> data survives.
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::with_cipher(config, Some(Arc::clone(&key)))?;
            let (recovered, _hist, _lsn) = manager.recover(&wal)?;
            assert_eq!(recovered.node_count(), 5);
            for i in 1..=5 {
                let node = recovered.get_node(NodeId::new(i)?)?;
                assert_eq!(
                    node.get_property("name").unwrap().as_str().unwrap(),
                    format!("Secret{}", i)
                );
            }
        }

        // Phase 3: recover WITHOUT a cipher against encrypted files -> fail
        // closed (structured error), never surface the ciphertext as plaintext.
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;
            let result = manager.recover(&wal);
            assert!(
                result.is_err(),
                "cipher-less recover of an encrypted checkpoint must fail closed"
            );
        }

        Ok(())
    }

    /// Test recovery with WAL replay after checkpoint.
    ///
    /// This test verifies that:
    /// 1. Nodes from the checkpoint are restored
    /// 2. WAL entries after the checkpoint LSN are replayed
    #[test]
    fn test_checkpoint_recovery_with_wal_replay() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        // Create WAL first to have a proper LSN sequence
        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Phase 1: Add initial nodes to WAL (to establish LSN sequence)
        for i in 1..=3 {
            let props = PropertyMapBuilder::new()
                .insert("name", format!("Initial{}", i))
                .build();
            wal.append(WalOperation::CreateNode {
                node_id: NodeId::new(i)?,
                label: GLOBAL_INTERNER.intern("Person").unwrap(),
                properties: props,
                valid_from: time::now(),
                provenance: None,
            })?;
        }
        wal.flush()?;

        // Create checkpoint at last written WAL LSN
        // current_lsn() returns the *next* LSN to be allocated, so subtract 1
        let checkpoint_lsn = LSN(wal.current_lsn().0.saturating_sub(1));
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();

            // Create 3 nodes directly (matching what was logged to WAL)
            for i in 1..=3 {
                let props = PropertyMapBuilder::new()
                    .insert("name", format!("Initial{}", i))
                    .build();
                let node_id = NodeId::new(i)?;
                let label =
                    GLOBAL_INTERNER
                        .intern("Person")
                        .map_err(|e| StorageError::WalError {
                            reason: e.to_string(),
                        })?;
                let version_id = VersionId::new(i)?;
                let node = Node::new(node_id, label, props, version_id);
                current.insert_node_direct(node, time::now())?;
            }

            let historical = HistoricalStorage::new();
            manager.create_checkpoint(checkpoint_lsn, &current, &historical)?;
        }

        // Phase 2: Add more WAL entries after checkpoint
        for i in 4..=5 {
            let props = PropertyMapBuilder::new()
                .insert("name", format!("WalNode{}", i))
                .build();
            wal.append(WalOperation::CreateNode {
                node_id: NodeId::new(i)?,
                label: GLOBAL_INTERNER.intern("Person").unwrap(),
                properties: props,
                valid_from: time::now(),
                provenance: None,
            })?;
        }
        wal.flush()?;

        // Phase 3: Recover (should load checkpoint + replay WAL)
        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        let (recovered_current, _recovered_historical, _lsn) = manager.recover(&wal)?;

        // Should have 3 from checkpoint + 2 from WAL = 5 total
        assert_eq!(recovered_current.node_count(), 5);

        // Verify checkpoint nodes
        for i in 1..=3 {
            let node = recovered_current.get_node(NodeId::new(i)?)?;
            let name = node.get_property("name").unwrap().as_str().unwrap();
            assert_eq!(name, format!("Initial{}", i));
        }

        // Verify WAL-replayed nodes
        for i in 4..=5 {
            let node = recovered_current.get_node(NodeId::new(i)?)?;
            let name = node.get_property("name").unwrap().as_str().unwrap();
            assert_eq!(name, format!("WalNode{}", i));
        }

        Ok(())
    }

    /// Test LSN consistency between checkpoint and manifest.
    #[test]
    fn test_lsn_consistency() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig::with_data_dir(temp_dir.path());
        let mut manager = CheckpointManager::new(config)?;

        let current = CurrentStorage::new();
        let historical = HistoricalStorage::new();

        // Create checkpoint at LSN 42
        manager.create_checkpoint(LSN(42), &current, &historical)?;

        // Verify persisted LSN
        let persisted_lsn = manager.get_persisted_lsn();
        assert_eq!(persisted_lsn, Some(LSN(42)));

        Ok(())
    }

    /// Test should_checkpoint logic.
    #[test]
    fn test_should_checkpoint_logic() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig {
            data_dir: temp_dir.path().to_path_buf(),
            checkpoint_interval: Duration::from_secs(3600), // 1 hour
            min_wal_entries: 100,
            ..Default::default()
        };
        let mut manager = CheckpointManager::new(config)?;

        // Should checkpoint initially (never checkpointed)
        assert!(manager.should_checkpoint(LSN(1)));

        // Simulate a checkpoint
        manager.last_checkpoint_time = SystemTime::now();
        manager.last_checkpoint_lsn = LSN(50);

        // Should NOT checkpoint (not enough time or entries)
        assert!(!manager.should_checkpoint(LSN(60)));

        // Should checkpoint when LSN threshold exceeded
        assert!(manager.should_checkpoint(LSN(200)));

        Ok(())
    }

    /// Test recovery without persisted state (fresh start).
    #[test]
    fn test_recovery_without_persisted_state() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        // Create WAL with some entries (no checkpoint)
        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        for i in 1..=3 {
            let props = PropertyMapBuilder::new().insert("value", i as i64).build();
            wal.append(WalOperation::CreateNode {
                node_id: NodeId::new(i)?,
                label: GLOBAL_INTERNER.intern("Test").unwrap(),
                properties: props,
                valid_from: time::now(),
                provenance: None,
            })?;
        }
        wal.flush()?;

        // Recover (should replay full WAL)
        let (recovered_current, _recovered_historical, _lsn) = manager.recover(&wal)?;

        assert_eq!(recovered_current.node_count(), 3);

        Ok(())
    }

    /// Test checkpoint with compression enabled.
    #[test]
    fn test_checkpoint_with_compression() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig {
            data_dir: temp_dir.path().to_path_buf(),
            enable_compression: true,
            compression_level: 3,
            ..Default::default()
        };
        let mut manager = CheckpointManager::new(config)?;

        let current = CurrentStorage::new();

        // Create nodes with larger properties to benefit from compression
        for i in 1..=100 {
            let props = PropertyMapBuilder::new()
                .insert("name", format!("Node{} with some longer text for compression", i))
                .insert("description", "This is a longer description that should compress well when repeated across many nodes")
                .build();
            let node_id = NodeId::new(i)?;
            let label = GLOBAL_INTERNER
                .intern("Document")
                .map_err(|e| StorageError::WalError {
                    reason: e.to_string(),
                })?;
            let version_id = VersionId::new(i)?;
            let node = Node::new(node_id, label, props, version_id);
            current.insert_node_direct(node, time::now())?;
        }

        let historical = HistoricalStorage::new();
        let stats = manager.create_checkpoint(LSN(100), &current, &historical)?;

        assert_eq!(stats.node_count, 100);
        assert!(stats.bytes_written > 0);

        Ok(())
    }

    /// Test has_persisted_state check.
    #[test]
    fn test_has_persisted_state() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig::with_data_dir(temp_dir.path());
        let mut manager = CheckpointManager::new(config)?;

        // Initially no persisted state
        assert!(!manager.has_persisted_state());

        // Create checkpoint
        let current = CurrentStorage::new();
        let historical = HistoricalStorage::new();
        manager.create_checkpoint(LSN(1), &current, &historical)?;

        // Now has persisted state
        assert!(manager.has_persisted_state());

        Ok(())
    }

    /// Test checkpoint preserves node properties correctly.
    #[test]
    fn test_checkpoint_preserves_properties() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        // Phase 1: Create checkpoint with various property types
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();

            let props = PropertyMapBuilder::new()
                .insert("string_prop", "hello")
                .insert("int_prop", 42i64)
                .insert("float_prop", 3.15f64)
                .insert("bool_prop", true)
                .build();

            let node_id = NodeId::new(1)?;
            let label = GLOBAL_INTERNER
                .intern("TestNode")
                .map_err(|e| StorageError::WalError {
                    reason: e.to_string(),
                })?;
            let version_id = VersionId::new(1)?;
            let node = Node::new(node_id, label, props, version_id);
            current.insert_node_direct(node, time::now())?;

            let historical = HistoricalStorage::new();
            manager.create_checkpoint(LSN(1), &current, &historical)?;
        }

        // Phase 2: Recover and verify properties
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
            let wal = ConcurrentWalSystem::new(wal_config)?;

            let (recovered_current, _recovered_historical, _lsn) = manager.recover(&wal)?;

            let node = recovered_current.get_node(NodeId::new(1)?)?;

            assert_eq!(
                node.get_property("string_prop").unwrap().as_str().unwrap(),
                "hello"
            );
            assert_eq!(node.get_property("int_prop").unwrap().as_int().unwrap(), 42);
            assert!(
                (node.get_property("float_prop").unwrap().as_float().unwrap() - 3.15).abs() < 0.001
            );
            assert!(node.get_property("bool_prop").unwrap().as_bool().unwrap());
        }

        Ok(())
    }

    // ========================================================================
    // Additional Coverage Tests
    // ========================================================================

    /// Test invalid compression level returns error.
    #[test]
    fn test_invalid_compression_level_error() {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig {
            data_dir: temp_dir.path().to_path_buf(),
            enable_compression: true,
            compression_level: 0, // Invalid - must be 1-22
            ..Default::default()
        };
        let result = CheckpointManager::new(config);
        assert!(result.is_err());
        match result {
            Err(e) => assert!(e.to_string().contains("Invalid compression level")),
            Ok(_) => panic!("Expected error"),
        }

        // Test compression level too high
        let config2 = CheckpointConfig {
            data_dir: temp_dir.path().to_path_buf(),
            enable_compression: true,
            compression_level: 25, // Invalid - must be 1-22
            ..Default::default()
        };
        let result2 = CheckpointManager::new(config2);
        assert!(result2.is_err());
    }

    /// Test that compression level is not validated when compression is disabled.
    #[test]
    fn test_compression_disabled_ignores_level() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig {
            data_dir: temp_dir.path().to_path_buf(),
            enable_compression: false,
            compression_level: 0, // Invalid, but should be ignored
            ..Default::default()
        };
        let _manager = CheckpointManager::new(config)?;
        Ok(())
    }

    /// Test checkpoint without compression (uncompressed path).
    #[test]
    fn test_checkpoint_without_compression() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        // Phase 1: Create checkpoint without compression
        {
            let config = CheckpointConfig {
                data_dir: data_dir.clone(),
                enable_compression: false,
                compression_level: 1, // Won't be used
                ..Default::default()
            };
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();

            for i in 1..=5 {
                let props = PropertyMapBuilder::new()
                    .insert("name", format!("Node{}", i))
                    .build();
                let node_id = NodeId::new(i)?;
                let label =
                    GLOBAL_INTERNER
                        .intern("Uncompressed")
                        .map_err(|e| StorageError::WalError {
                            reason: e.to_string(),
                        })?;
                let version_id = VersionId::new(i)?;
                let node = Node::new(node_id, label, props, version_id);
                current.insert_node_direct(node, time::now())?;
            }

            let historical = HistoricalStorage::new();
            let stats = manager.create_checkpoint(LSN(0), &current, &historical)?;
            assert_eq!(stats.node_count, 5);
        }

        // Phase 2: Recover and verify
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
            let wal = ConcurrentWalSystem::new(wal_config)?;

            let (recovered_current, _recovered_historical, _lsn) = manager.recover(&wal)?;
            assert_eq!(recovered_current.node_count(), 5);
        }

        Ok(())
    }

    /// Test checkpoint with edges.
    #[test]
    fn test_checkpoint_with_edges() -> Result<()> {
        use crate::core::graph::Edge;
        use crate::core::id::EdgeId;

        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        // Phase 1: Create checkpoint with nodes and edges
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();

            // Create nodes
            for i in 1..=3 {
                let props = PropertyMapBuilder::new()
                    .insert("name", format!("Person{}", i))
                    .build();
                let node_id = NodeId::new(i)?;
                let label =
                    GLOBAL_INTERNER
                        .intern("Person")
                        .map_err(|e| StorageError::WalError {
                            reason: e.to_string(),
                        })?;
                let version_id = VersionId::new(i)?;
                let node = Node::new(node_id, label, props, version_id);
                current.insert_node_direct(node, time::now())?;
            }

            // Create edges
            let edge_label =
                GLOBAL_INTERNER
                    .intern("KNOWS")
                    .map_err(|e| StorageError::WalError {
                        reason: e.to_string(),
                    })?;

            let edge1 = Edge::new(
                EdgeId::new(1)?,
                edge_label,
                NodeId::new(1)?,
                NodeId::new(2)?,
                PropertyMapBuilder::new().insert("since", 2020i64).build(),
                VersionId::new(4)?,
            );
            let edge2 = Edge::new(
                EdgeId::new(2)?,
                edge_label,
                NodeId::new(2)?,
                NodeId::new(3)?,
                PropertyMapBuilder::new().insert("since", 2021i64).build(),
                VersionId::new(5)?,
            );

            current.insert_edge_direct(edge1)?;
            current.insert_edge_direct(edge2)?;

            let historical = HistoricalStorage::new();
            let stats = manager.create_checkpoint(LSN(0), &current, &historical)?;
            assert_eq!(stats.node_count, 3);
            assert_eq!(stats.edge_count, 2);
        }

        // Phase 2: Recover and verify edges
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
            let wal = ConcurrentWalSystem::new(wal_config)?;

            let (recovered_current, _recovered_historical, _lsn) = manager.recover(&wal)?;

            assert_eq!(recovered_current.node_count(), 3);
            assert_eq!(recovered_current.edge_count(), 2);

            // Verify edge data
            let edge1 = recovered_current.get_edge(EdgeId::new(1)?)?;
            assert_eq!(edge1.source.as_u64(), 1);
            assert_eq!(edge1.target.as_u64(), 2);
            assert_eq!(edge1.get_property("since").unwrap().as_int().unwrap(), 2020);

            let edge2 = recovered_current.get_edge(EdgeId::new(2)?)?;
            assert_eq!(edge2.source.as_u64(), 2);
            assert_eq!(edge2.target.as_u64(), 3);
        }

        Ok(())
    }

    /// Test checkpoint LSN ahead of WAL returns error.
    #[test]
    fn test_checkpoint_lsn_ahead_of_wal_error() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        // Create a checkpoint with a high LSN
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();
            let historical = HistoricalStorage::new();

            // Create checkpoint with LSN 1000
            manager.create_checkpoint(LSN(1000), &current, &historical)?;
        }

        // Try to recover with an empty WAL (current LSN = 0)
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
            let wal = ConcurrentWalSystem::new(wal_config)?;

            let result = manager.recover(&wal);
            assert!(result.is_err());
            match result {
                Err(e) => {
                    let err_str = e.to_string();
                    assert!(err_str.contains("Checkpoint LSN"));
                    assert!(err_str.contains("ahead of WAL"));
                }
                Ok(_) => panic!("Expected error"),
            }
        }

        Ok(())
    }

    /// Test WAL replay with CreateEdge operation.
    #[test]
    fn test_wal_replay_create_edge() -> Result<()> {
        use crate::core::id::EdgeId;

        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Create nodes first
        for i in 1..=2 {
            wal.append(WalOperation::CreateNode {
                node_id: NodeId::new(i)?,
                label: GLOBAL_INTERNER.intern("Person").unwrap(),
                properties: PropertyMapBuilder::new()
                    .insert("name", format!("Person{}", i))
                    .build(),
                valid_from: time::now(),
                provenance: None,
            })?;
        }

        // Create edge
        wal.append(WalOperation::CreateEdge {
            edge_id: EdgeId::new(1)?,
            source: NodeId::new(1)?,
            target: NodeId::new(2)?,
            label: GLOBAL_INTERNER.intern("KNOWS").unwrap(),
            properties: PropertyMapBuilder::new().insert("since", 2023i64).build(),
            valid_from: time::now(),
            provenance: None,
        })?;
        wal.flush()?;

        // Recover (no persisted state - full WAL replay)
        let (recovered_current, recovered_historical, _lsn) = manager.recover(&wal)?;

        assert_eq!(recovered_current.node_count(), 2);
        assert_eq!(recovered_current.edge_count(), 1);

        let edge = recovered_current.get_edge(EdgeId::new(1)?)?;
        assert_eq!(edge.source.as_u64(), 1);
        assert_eq!(edge.target.as_u64(), 2);

        // Verify historical storage also has the edge version
        assert_eq!(recovered_historical.get_edge_versions().len(), 1);

        Ok(())
    }

    /// Test WAL replay with UpdateNode operation.
    #[test]
    fn test_wal_replay_update_node() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        let node_id = NodeId::new(1)?;

        // Create node
        wal.append(WalOperation::CreateNode {
            node_id,
            label: GLOBAL_INTERNER.intern("Person").unwrap(),
            properties: PropertyMapBuilder::new()
                .insert("name", "Alice")
                .insert("age", 30i64)
                .build(),
            valid_from: time::now(),
            provenance: None,
        })?;

        // Update node
        wal.append(WalOperation::UpdateNode {
            node_id,
            version_id: VersionId::new(2)?,
            label: GLOBAL_INTERNER.intern("Person").unwrap(),
            properties: PropertyMapBuilder::new()
                .insert("name", "Alice")
                .insert("age", 31i64)
                .build(),
            valid_from: time::now(),
            provenance: None,
        })?;
        wal.flush()?;

        // Recover
        let (recovered_current, recovered_historical, _lsn) = manager.recover(&wal)?;

        assert_eq!(recovered_current.node_count(), 1);

        let node = recovered_current.get_node(node_id)?;
        assert_eq!(node.get_property("age").unwrap().as_int().unwrap(), 31);

        // Verify historical has versions (create + update + the update's
        // structural carry-forward of the superseded valid-time prefix).
        assert_eq!(recovered_historical.get_node_versions().len(), 3);

        Ok(())
    }

    /// Test WAL replay with UpdateEdge operation.
    #[test]
    fn test_wal_replay_update_edge() -> Result<()> {
        use crate::core::id::EdgeId;

        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Create nodes first
        for i in 1..=2 {
            wal.append(WalOperation::CreateNode {
                node_id: NodeId::new(i)?,
                label: GLOBAL_INTERNER.intern("Person").unwrap(),
                properties: PropertyMapBuilder::new().build(),
                valid_from: time::now(),
                provenance: None,
            })?;
        }

        let edge_id = EdgeId::new(1)?;

        // Create edge
        wal.append(WalOperation::CreateEdge {
            edge_id,
            source: NodeId::new(1)?,
            target: NodeId::new(2)?,
            label: GLOBAL_INTERNER.intern("KNOWS").unwrap(),
            properties: PropertyMapBuilder::new().insert("strength", 5i64).build(),
            valid_from: time::now(),
            provenance: None,
        })?;

        // Update edge
        wal.append(WalOperation::UpdateEdge {
            edge_id,
            version_id: VersionId::new(4)?,
            label: GLOBAL_INTERNER.intern("KNOWS").unwrap(),
            properties: PropertyMapBuilder::new().insert("strength", 10i64).build(),
            valid_from: time::now(),
            provenance: None,
        })?;
        wal.flush()?;

        // Recover
        let (recovered_current, recovered_historical, _lsn) = manager.recover(&wal)?;

        assert_eq!(recovered_current.edge_count(), 1);

        let edge = recovered_current.get_edge(edge_id)?;
        assert_eq!(edge.get_property("strength").unwrap().as_int().unwrap(), 10);

        // Verify historical has edge versions (create + update + carry-forward)
        assert_eq!(recovered_historical.get_edge_versions().len(), 3);

        Ok(())
    }

    /// Test WAL replay with DeleteNode operation.
    #[test]
    fn test_wal_replay_delete_node() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        let node_id = NodeId::new(1)?;

        // Create node
        wal.append(WalOperation::CreateNode {
            node_id,
            label: GLOBAL_INTERNER.intern("ToDelete").unwrap(),
            properties: PropertyMapBuilder::new().insert("temp", true).build(),
            valid_from: time::now(),
            provenance: None,
        })?;

        // Delete node
        wal.append(WalOperation::DeleteNode {
            node_id,
            valid_from: time::now(),
            version_id: None,
            provenance: None,
        })?;
        wal.flush()?;

        // Recover
        let (recovered_current, recovered_historical, _lsn) = manager.recover(&wal)?;

        // Node should be deleted from current
        assert_eq!(recovered_current.node_count(), 0);

        // But historical should have versions (create + tombstone)
        assert_eq!(recovered_historical.get_node_versions().len(), 2);

        Ok(())
    }

    /// Test WAL replay with DeleteEdge operation.
    #[test]
    fn test_wal_replay_delete_edge() -> Result<()> {
        use crate::core::id::EdgeId;

        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Create nodes
        for i in 1..=2 {
            wal.append(WalOperation::CreateNode {
                node_id: NodeId::new(i)?,
                label: GLOBAL_INTERNER.intern("Person").unwrap(),
                properties: PropertyMapBuilder::new().build(),
                valid_from: time::now(),
                provenance: None,
            })?;
        }

        let edge_id = EdgeId::new(1)?;

        // Create edge
        wal.append(WalOperation::CreateEdge {
            edge_id,
            source: NodeId::new(1)?,
            target: NodeId::new(2)?,
            label: GLOBAL_INTERNER.intern("TEMP_EDGE").unwrap(),
            properties: PropertyMapBuilder::new().build(),
            valid_from: time::now(),
            provenance: None,
        })?;

        // Delete edge
        wal.append(WalOperation::DeleteEdge {
            edge_id,
            valid_from: time::now(),
            version_id: None,
            provenance: None,
        })?;
        wal.flush()?;

        // Recover
        let (recovered_current, recovered_historical, _lsn) = manager.recover(&wal)?;

        // Edge should be deleted from current
        assert_eq!(recovered_current.edge_count(), 0);
        // Nodes should still exist
        assert_eq!(recovered_current.node_count(), 2);

        // Historical should have edge versions (create + tombstone)
        assert_eq!(recovered_historical.get_edge_versions().len(), 2);

        Ok(())
    }

    /// Test WAL replay with Checkpoint marker (should be ignored).
    #[test]
    fn test_wal_replay_checkpoint_marker() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Create a node
        wal.append(WalOperation::CreateNode {
            node_id: NodeId::new(1)?,
            label: GLOBAL_INTERNER.intern("Test").unwrap(),
            properties: PropertyMapBuilder::new().build(),
            valid_from: time::now(),
            provenance: None,
        })?;

        // Add checkpoint marker
        wal.append(WalOperation::Checkpoint {
            lsn: LSN(1),
            timestamp: time::now(),
        })?;

        // Create another node
        wal.append(WalOperation::CreateNode {
            node_id: NodeId::new(2)?,
            label: GLOBAL_INTERNER.intern("Test").unwrap(),
            properties: PropertyMapBuilder::new().build(),
            valid_from: time::now(),
            provenance: None,
        })?;
        wal.flush()?;

        // Recover - checkpoint marker should be ignored
        let (recovered_current, _recovered_historical, _lsn) = manager.recover(&wal)?;

        // Both nodes should exist
        assert_eq!(recovered_current.node_count(), 2);

        Ok(())
    }

    /// Test checkpoint with temporal data including node versions.
    #[test]
    fn test_checkpoint_with_temporal_node_versions() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        // Phase 1: Create checkpoint with historical node versions
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();
            let mut historical = HistoricalStorage::new();

            // Create a node in current storage
            let node_id = NodeId::new(1)?;
            let label = GLOBAL_INTERNER
                .intern("Document")
                .map_err(|e| StorageError::WalError {
                    reason: e.to_string(),
                })?;

            let props = PropertyMapBuilder::new()
                .insert("title", "Version 2")
                .build();
            let version_id = VersionId::new(2)?;
            let node = Node::new(node_id, label, props, version_id);
            current.insert_node_direct(node, time::now())?;

            // Add historical version (anchor)
            let anchor_props = PropertyMapBuilder::new()
                .insert("title", "Version 1")
                .build();
            let now = time::now();
            historical.add_node_version(
                node_id,
                VersionId::new(1)?,
                now,
                now,
                label,
                anchor_props,
                false, // not a tombstone
            )?;

            let stats = manager.create_checkpoint(LSN(0), &current, &historical)?;
            assert_eq!(stats.node_count, 1);
            assert!(stats.version_count >= 1);
        }

        // Phase 2: Recover and verify temporal data
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
            let wal = ConcurrentWalSystem::new(wal_config)?;

            let (recovered_current, recovered_historical, _lsn) = manager.recover(&wal)?;

            assert_eq!(recovered_current.node_count(), 1);
            assert_eq!(recovered_historical.get_node_versions().len(), 1);
        }

        Ok(())
    }

    /// Test checkpoint with temporal data including edge versions.
    #[test]
    fn test_checkpoint_with_temporal_edge_versions() -> Result<()> {
        use crate::core::graph::Edge;
        use crate::core::id::EdgeId;

        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        // Phase 1: Create checkpoint with historical edge versions
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();
            let mut historical = HistoricalStorage::new();

            // Create nodes
            let person_label =
                GLOBAL_INTERNER
                    .intern("Person")
                    .map_err(|e| StorageError::WalError {
                        reason: e.to_string(),
                    })?;
            for i in 1..=2 {
                let node = Node::new(
                    NodeId::new(i)?,
                    person_label,
                    PropertyMapBuilder::new().build(),
                    VersionId::new(i)?,
                );
                current.insert_node_direct(node, time::now())?;
            }

            // Create edge in current storage
            let edge_label =
                GLOBAL_INTERNER
                    .intern("KNOWS")
                    .map_err(|e| StorageError::WalError {
                        reason: e.to_string(),
                    })?;
            let edge = Edge::new(
                EdgeId::new(1)?,
                edge_label,
                NodeId::new(1)?,
                NodeId::new(2)?,
                PropertyMapBuilder::new().insert("strength", 10i64).build(),
                VersionId::new(4)?,
            );
            current.insert_edge_direct(edge)?;

            // Add historical edge version (anchor)
            let now = time::now();
            historical.add_edge_version(
                EdgeId::new(1)?,
                VersionId::new(3)?,
                now,
                now,
                edge_label,
                NodeId::new(1)?,
                NodeId::new(2)?,
                PropertyMapBuilder::new().insert("strength", 5i64).build(),
                false, // not a tombstone
            )?;

            let stats = manager.create_checkpoint(LSN(0), &current, &historical)?;
            assert_eq!(stats.edge_count, 1);
            assert_eq!(stats.version_count, 1);
        }

        // Phase 2: Recover and verify temporal edge data
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
            let wal = ConcurrentWalSystem::new(wal_config)?;

            let (recovered_current, recovered_historical, _lsn) = manager.recover(&wal)?;

            assert_eq!(recovered_current.edge_count(), 1);
            assert_eq!(recovered_historical.get_edge_versions().len(), 1);
        }

        Ok(())
    }

    /// Test get_persisted_lsn returns None when no persisted state exists.
    #[test]
    fn test_get_persisted_lsn_none() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig::with_data_dir(temp_dir.path());
        let manager = CheckpointManager::new(config)?;

        assert!(manager.get_persisted_lsn().is_none());
        Ok(())
    }

    /// Test CheckpointConfig default values.
    #[test]
    fn test_checkpoint_config_default() {
        let config = CheckpointConfig::default();

        assert_eq!(config.data_dir, PathBuf::from("data"));
        assert_eq!(config.checkpoint_interval, Duration::from_secs(300));
        assert_eq!(config.min_wal_entries, 1000);
        assert!(config.enable_compression);
        assert_eq!(config.compression_level, 3);
    }

    /// Test checkpoint updates last_checkpoint_time and last_checkpoint_lsn.
    #[test]
    fn test_checkpoint_updates_tracking() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig::with_data_dir(temp_dir.path());
        let mut manager = CheckpointManager::new(config)?;

        // Initially, last checkpoint time is UNIX_EPOCH
        assert_eq!(manager.last_checkpoint_lsn, LSN::initial());

        let current = CurrentStorage::new();
        let historical = HistoricalStorage::new();

        manager.create_checkpoint(LSN(42), &current, &historical)?;

        // After checkpoint, tracking should be updated
        assert_eq!(manager.last_checkpoint_lsn, LSN(42));
        assert!(manager.last_checkpoint_time > UNIX_EPOCH);

        Ok(())
    }

    /// Test should_checkpoint with time threshold.
    #[test]
    fn test_should_checkpoint_time_threshold() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig {
            data_dir: temp_dir.path().to_path_buf(),
            checkpoint_interval: Duration::from_millis(1), // Very short
            min_wal_entries: 1_000_000,                    // Very high
            ..Default::default()
        };
        let mut manager = CheckpointManager::new(config)?;

        // Set last checkpoint time to now
        manager.last_checkpoint_time = SystemTime::now();
        manager.last_checkpoint_lsn = LSN(100);

        // Wait a bit for time to elapse
        std::thread::sleep(Duration::from_millis(5));

        // Should checkpoint due to time threshold
        assert!(manager.should_checkpoint(LSN(101)));

        Ok(())
    }

    /// Test temporal data with closed valid time (valid_to is set).
    #[test]
    fn test_checkpoint_with_closed_valid_time() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();
            let mut historical = HistoricalStorage::new();

            let node_id = NodeId::new(1)?;
            let label =
                GLOBAL_INTERNER
                    .intern("ClosedNode")
                    .map_err(|e| StorageError::WalError {
                        reason: e.to_string(),
                    })?;

            // Current state (node is deleted, so not in current)
            // Add historical version with bi-temporal timestamps
            let now = time::now();

            historical.add_node_version(
                node_id,
                VersionId::new(1)?,
                now, // valid_from
                now, // tx_time
                label,
                PropertyMapBuilder::new().insert("deleted", true).build(),
                false, // not a tombstone
            )?;

            let stats = manager.create_checkpoint(LSN(0), &current, &historical)?;
            assert_eq!(stats.version_count, 1);
        }

        // Recover and verify
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
            let wal = ConcurrentWalSystem::new(wal_config)?;

            let (_recovered_current, recovered_historical, _lsn) = manager.recover(&wal)?;

            // Should have the version with closed valid time
            assert_eq!(recovered_historical.get_node_versions().len(), 1);
        }

        Ok(())
    }

    /// Test ID generators are properly initialized after recovery with max IDs.
    #[test]
    fn test_recovery_id_generator_initialization() -> Result<()> {
        use crate::core::graph::Edge;
        use crate::core::id::EdgeId;

        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        // Create checkpoint with high IDs
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();

            let label = GLOBAL_INTERNER
                .intern("Test")
                .map_err(|e| StorageError::WalError {
                    reason: e.to_string(),
                })?;

            // Use high node ID
            let node = Node::new(
                NodeId::new(100)?,
                label,
                PropertyMapBuilder::new().build(),
                VersionId::new(1)?,
            );
            current.insert_node_direct(node, time::now())?;

            // Use high edge ID
            let edge = Edge::new(
                EdgeId::new(200)?,
                label,
                NodeId::new(100)?,
                NodeId::new(100)?,
                PropertyMapBuilder::new().build(),
                VersionId::new(2)?,
            );
            current.insert_edge_direct(edge)?;

            let historical = HistoricalStorage::new();
            manager.create_checkpoint(LSN(0), &current, &historical)?;
        }

        // Recover and verify ID generators by creating new entities
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
            let wal = ConcurrentWalSystem::new(wal_config)?;

            let (recovered_current, _recovered_historical, _lsn) = manager.recover(&wal)?;

            // Create new node - ID should be > 100
            let new_node_id =
                recovered_current.create_node("NewNode", PropertyMapBuilder::new().build())?;
            assert!(new_node_id.as_u64() > 100);

            // Create new edge - ID should be > 200
            let new_edge_id = recovered_current.create_edge(
                NodeId::new(100)?,
                new_node_id,
                "NEW_EDGE",
                PropertyMapBuilder::new().build(),
            )?;
            assert!(new_edge_id.as_u64() > 200);
        }

        Ok(())
    }

    /// Test WAL replay updates ID generators when replaying entries with higher IDs.
    #[test]
    fn test_wal_replay_updates_id_generators() -> Result<()> {
        use crate::core::id::EdgeId;

        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        // Create checkpoint with low IDs
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();
            let label = GLOBAL_INTERNER
                .intern("Test")
                .map_err(|e| StorageError::WalError {
                    reason: e.to_string(),
                })?;

            let node = Node::new(
                NodeId::new(1)?,
                label,
                PropertyMapBuilder::new().build(),
                VersionId::new(1)?,
            );
            current.insert_node_direct(node, time::now())?;

            let historical = HistoricalStorage::new();
            manager.create_checkpoint(LSN(0), &current, &historical)?;
        }

        // Add WAL entries with higher IDs
        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Add entry with high node ID
        wal.append(WalOperation::CreateNode {
            node_id: NodeId::new(500)?,
            label: GLOBAL_INTERNER.intern("HighId").unwrap(),
            properties: PropertyMapBuilder::new().build(),
            valid_from: time::now(),
            provenance: None,
        })?;

        // Add entry with high edge ID
        wal.append(WalOperation::CreateEdge {
            edge_id: EdgeId::new(600)?,
            source: NodeId::new(1)?,
            target: NodeId::new(500)?,
            label: GLOBAL_INTERNER.intern("HighEdge").unwrap(),
            properties: PropertyMapBuilder::new().build(),
            valid_from: time::now(),
            provenance: None,
        })?;
        wal.flush()?;

        // Recover
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let (recovered_current, _recovered_historical, _lsn) = manager.recover(&wal)?;

            // Create new node - ID should be > 500
            let new_node_id =
                recovered_current.create_node("NewNode", PropertyMapBuilder::new().build())?;
            assert!(new_node_id.as_u64() > 500);

            // Create new edge - ID should be > 600
            let new_edge_id = recovered_current.create_edge(
                NodeId::new(1)?,
                new_node_id,
                "NEW_EDGE",
                PropertyMapBuilder::new().build(),
            )?;
            assert!(new_edge_id.as_u64() > 600);
        }

        Ok(())
    }

    /// Test CheckpointStats fields.
    #[test]
    fn test_checkpoint_stats_fields() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let config = CheckpointConfig::with_data_dir(temp_dir.path());
        let mut manager = CheckpointManager::new(config)?;

        let current = CurrentStorage::new();
        let historical = HistoricalStorage::new();

        let stats = manager.create_checkpoint(LSN(99), &current, &historical)?;

        // Verify stats structure
        assert_eq!(stats.lsn, LSN(99));
        assert_eq!(stats.node_count, 0);
        assert_eq!(stats.edge_count, 0);
        assert_eq!(stats.version_count, 0);
        assert!(stats.duration.as_nanos() > 0); // Should have taken some time
        assert!(stats.bytes_written > 0); // At least manifest

        Ok(())
    }

    /// Test recovery with historical versions that have higher version IDs than current storage.
    #[test]
    fn test_recovery_historical_version_id_tracking() -> Result<()> {
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        // Create checkpoint where historical has higher version IDs
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();
            let mut historical = HistoricalStorage::new();

            let node_id = NodeId::new(1)?;
            let label =
                GLOBAL_INTERNER
                    .intern("Versioned")
                    .map_err(|e| StorageError::WalError {
                        reason: e.to_string(),
                    })?;

            // Current node has version 1
            let node = Node::new(
                node_id,
                label,
                PropertyMapBuilder::new().insert("v", 1i64).build(),
                VersionId::new(1)?,
            );
            current.insert_node_direct(node, time::now())?;

            // Historical has version 100 (higher than current)
            let now = time::now();
            historical.add_node_version(
                node_id,
                VersionId::new(100)?,
                now,
                now,
                label,
                PropertyMapBuilder::new().insert("v", 100i64).build(),
                false, // not a tombstone
            )?;

            manager.create_checkpoint(LSN(0), &current, &historical)?;
        }

        // Recover and verify version ID generator accounts for historical
        // by creating a new node and checking the version is > 100
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
            let wal = ConcurrentWalSystem::new(wal_config)?;

            let (recovered_current, _recovered_historical, _lsn) = manager.recover(&wal)?;

            // Creating a new node should use version ID > 100
            // We verify this indirectly by checking the node count increased
            let _new_node_id =
                recovered_current.create_node("NewNode", PropertyMapBuilder::new().build())?;
            assert_eq!(recovered_current.node_count(), 2);
        }

        Ok(())
    }

    /// Test persistence_err helper function.
    #[test]
    fn test_persistence_err_conversion() {
        use crate::storage::index_persistence::IndexPersistenceError;
        use std::path::PathBuf;

        let orig_err = IndexPersistenceError::InvalidMagic {
            path: PathBuf::from("/test/path"),
            expected: [0x12, 0x34, 0x56, 0x78],
            got: [0xAB, 0xCD, 0xEF, 0x00],
        };

        let converted = persistence_err(orig_err);
        let err_string = converted.to_string();

        assert!(err_string.contains("Invalid magic bytes"));
    }

    // ========================================================================
    // Cold Storage Recovery Tests (Issue 7: Redb + WAL replay)
    // ========================================================================

    #[test]
    fn test_recovery_with_no_cold_storage() -> Result<()> {
        // Full WAL replay when no cold storage is available
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        // Recovery without cold storage should work
        let result = manager.recover_with_cold_storage(&wal, None)?;

        // Should have empty storage with no checkpoint
        assert_eq!(result.current.node_count(), 0);
        assert!(result.checkpoint_lsn.is_none());
        assert!(result.flushed_lsn.is_none());
        assert!(!result.used_cold_storage());
        assert!(!result.used_checkpoint());

        Ok(())
    }

    #[test]
    fn test_recovery_with_checkpoint_no_cold_storage() -> Result<()> {
        // Standard checkpoint-based recovery without cold storage
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Write WAL entries to advance LSN to 100+
        // In a real scenario, WAL entries would be written before checkpoint
        for i in 1..=100 {
            let op = WalOperation::CreateNode {
                node_id: NodeId::new(i)?,
                label: GLOBAL_INTERNER.intern(format!("Node{}", i)).unwrap(),
                properties: PropertyMapBuilder::new().build(),
                valid_from: time::now(),
                provenance: None,
            };
            wal.append_async(op)?;
        }
        wal.flush()?;

        // Create checkpoint with some data
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();
            for i in 1..=5 {
                let props = PropertyMapBuilder::new()
                    .insert("name", format!("Node{}", i))
                    .build();
                let node_id = NodeId::new(i)?;
                let label = GLOBAL_INTERNER.intern("Person").unwrap();
                let version_id = VersionId::new(i)?;
                let node = Node::new(node_id, label, props, version_id);
                current.insert_node_direct(node, time::now())?;
            }

            let historical = HistoricalStorage::new();
            manager.create_checkpoint(LSN(100), &current, &historical)?;
        }

        // Recover without cold storage
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let result = manager.recover_with_cold_storage(&wal, None)?;

            assert_eq!(result.current.node_count(), 5);
            assert_eq!(result.checkpoint_lsn, Some(LSN(100)));
            assert!(result.flushed_lsn.is_none());
            assert!(!result.used_cold_storage());
            assert!(result.used_checkpoint());
        }

        Ok(())
    }

    #[test]
    fn test_recovery_loads_cold_storage_first() -> Result<()> {
        use crate::storage::redb_cold_storage::{RedbColdStorage, RedbConfig};

        // Cold storage with flushed_lsn should be checked before WAL replay
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");
        let cold_dir = temp_dir.path().join("cold");

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Create cold storage with a flushed_lsn
        let cold_storage = Arc::new(RedbColdStorage::new(
            cold_dir.join("cold.redb"),
            RedbConfig::new(),
        )?);

        // Store some data with LSN tracking
        let node = crate::core::version::NodeVersion::new_anchor(
            VersionId::new(1)?,
            NodeId::new(1)?,
            BiTemporalInterval::current(time::now()),
            GLOBAL_INTERNER.intern("Test").unwrap(),
            PropertyMapBuilder::new().build(),
        );
        cold_storage.store_batch_with_lsn(&[node], &[], LSN(50))?;

        // Verify flushed_lsn is set
        assert_eq!(cold_storage.get_flushed_lsn()?, Some(LSN(50)));

        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        // Recovery should see the flushed_lsn
        let result = manager.recover_with_cold_storage(&wal, Some(&cold_storage))?;

        // Should have detected cold storage
        assert_eq!(result.flushed_lsn, Some(LSN(50)));
        assert!(result.used_cold_storage());

        Ok(())
    }

    #[test]
    fn test_recovery_replays_wal_from_flushed_lsn() -> Result<()> {
        use crate::storage::redb_cold_storage::{RedbColdStorage, RedbConfig};

        // When cold storage has higher flushed_lsn than checkpoint,
        // WAL replay should start from flushed_lsn + 1
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");
        let cold_dir = temp_dir.path().join("cold");

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Write WAL entries to advance LSN to 100+ (to match cold storage flushed_lsn)
        for i in 1..=100 {
            let op = WalOperation::CreateNode {
                node_id: NodeId::new(i)?,
                label: GLOBAL_INTERNER.intern(format!("Node{}", i)).unwrap(),
                properties: PropertyMapBuilder::new().build(),
                valid_from: time::now(),
                provenance: None,
            };
            wal.append_async(op)?;
        }
        wal.flush()?;

        // Create checkpoint at LSN 50
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let current = CurrentStorage::new();
            let historical = HistoricalStorage::new();
            manager.create_checkpoint(LSN(50), &current, &historical)?;
        }

        // Create cold storage with flushed_lsn at 100 (higher than checkpoint)
        let cold_storage = Arc::new(RedbColdStorage::new(
            cold_dir.join("cold.redb"),
            RedbConfig::new(),
        )?);

        let node = crate::core::version::NodeVersion::new_anchor(
            VersionId::new(1)?,
            NodeId::new(1)?,
            BiTemporalInterval::current(time::now()),
            GLOBAL_INTERNER.intern("Test").unwrap(),
            PropertyMapBuilder::new().build(),
        );
        cold_storage.store_batch_with_lsn(&[node], &[], LSN(100))?;

        // Recover with cold storage
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;

            let result = manager.recover_with_cold_storage(&wal, Some(&cold_storage))?;

            // Should use flushed_lsn as effective recovery point
            assert_eq!(result.checkpoint_lsn, Some(LSN(50)));
            assert_eq!(result.flushed_lsn, Some(LSN(100)));
            assert_eq!(result.effective_lsn, LSN(100));
            assert!(result.used_cold_storage());

            // WAL entries between checkpoint and flushed_lsn should be skipped
            assert_eq!(result.wal_entries_skipped_from_cold(), 50);
        }

        Ok(())
    }

    #[test]
    fn test_recovery_with_no_wal_segments() -> Result<()> {
        use crate::storage::redb_cold_storage::{RedbColdStorage, RedbConfig};

        // Recovery with just cold storage data and no WAL
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");
        let cold_dir = temp_dir.path().join("cold");

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Create cold storage with some data
        let cold_storage = Arc::new(RedbColdStorage::new(
            cold_dir.join("cold.redb"),
            RedbConfig::new(),
        )?);

        let node = crate::core::version::NodeVersion::new_anchor(
            VersionId::new(1)?,
            NodeId::new(1)?,
            BiTemporalInterval::current(time::now()),
            GLOBAL_INTERNER.intern("Test").unwrap(),
            PropertyMapBuilder::new().build(),
        );
        cold_storage.store_batch_with_lsn(&[node], &[], LSN(75))?;

        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        let result = manager.recover_with_cold_storage(&wal, Some(&cold_storage))?;

        // Should have no WAL entries replayed
        assert_eq!(result.wal_entries_replayed, 0);
        assert_eq!(result.effective_lsn, LSN(75));

        Ok(())
    }

    #[test]
    fn test_recovery_validates_lsn_consistency() -> Result<()> {
        use crate::storage::redb_cold_storage::{RedbColdStorage, RedbConfig};

        // flushed_lsn ahead of WAL should be detected as inconsistency
        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");
        let cold_dir = temp_dir.path().join("cold");

        let wal_config = ConcurrentWalSystemConfig::new(&wal_dir);
        let wal = ConcurrentWalSystem::new(wal_config)?;

        // Write WAL entries to advance LSN to 50
        for i in 1..=50 {
            let op = WalOperation::CreateNode {
                node_id: NodeId::new(i)?,
                label: GLOBAL_INTERNER.intern(format!("Node{}", i)).unwrap(),
                properties: PropertyMapBuilder::new().build(),
                valid_from: time::now(),
                provenance: None,
            };
            wal.append_async(op)?;
        }
        wal.flush()?;
        // WAL is now at LSN 50

        // Create checkpoint at LSN 10 (valid, < WAL current LSN)
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;
            let current = CurrentStorage::new();
            let historical = HistoricalStorage::new();
            manager.create_checkpoint(LSN(10), &current, &historical)?;
        }

        // Create cold storage with flushed_lsn = 1000 (way ahead of WAL)
        let cold_storage = Arc::new(RedbColdStorage::new(
            cold_dir.join("cold.redb"),
            RedbConfig::new(),
        )?);

        let node = crate::core::version::NodeVersion::new_anchor(
            VersionId::new(1)?,
            NodeId::new(1)?,
            BiTemporalInterval::current(time::now()),
            GLOBAL_INTERNER.intern("Test").unwrap(),
            PropertyMapBuilder::new().build(),
        );
        cold_storage.store_batch_with_lsn(&[node], &[], LSN(1000))?;

        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;

        let result = manager.recover_with_cold_storage(&wal, Some(&cold_storage));

        // Should detect inconsistency
        assert!(result.is_err());
        let err = result.err().expect("Expected error").to_string();
        assert!(
            err.contains("flushed_lsn") || err.contains("inconsistency"),
            "Error should mention LSN inconsistency: {}",
            err
        );

        Ok(())
    }

    #[test]
    fn test_recovery_result_helpers() {
        // Test RecoveryResult helper methods

        // Case 1: No cold storage, no checkpoint
        let result = RecoveryResult {
            current: CurrentStorage::new(),
            historical: HistoricalStorage::new(),
            final_lsn: LSN(0),
            checkpoint_lsn: None,
            flushed_lsn: None,
            effective_lsn: LSN(0),
            wal_entries_replayed: 0,
        };
        assert!(!result.used_cold_storage());
        assert!(!result.used_checkpoint());
        assert_eq!(result.wal_entries_skipped_from_cold(), 0);

        // Case 2: Checkpoint only
        let result = RecoveryResult {
            current: CurrentStorage::new(),
            historical: HistoricalStorage::new(),
            final_lsn: LSN(50),
            checkpoint_lsn: Some(LSN(50)),
            flushed_lsn: None,
            effective_lsn: LSN(50),
            wal_entries_replayed: 0,
        };
        assert!(!result.used_cold_storage());
        assert!(result.used_checkpoint());
        assert_eq!(result.wal_entries_skipped_from_cold(), 0);

        // Case 3: Cold storage ahead of checkpoint
        let result = RecoveryResult {
            current: CurrentStorage::new(),
            historical: HistoricalStorage::new(),
            final_lsn: LSN(100),
            checkpoint_lsn: Some(LSN(50)),
            flushed_lsn: Some(LSN(100)),
            effective_lsn: LSN(100),
            wal_entries_replayed: 0,
        };
        assert!(result.used_cold_storage());
        assert!(result.used_checkpoint());
        assert_eq!(result.wal_entries_skipped_from_cold(), 50);

        // Case 4: Cold storage only (no checkpoint)
        let result = RecoveryResult {
            current: CurrentStorage::new(),
            historical: HistoricalStorage::new(),
            final_lsn: LSN(75),
            checkpoint_lsn: None,
            flushed_lsn: Some(LSN(75)),
            effective_lsn: LSN(75),
            wal_entries_replayed: 0,
        };
        assert!(result.used_cold_storage());
        assert!(!result.used_checkpoint());
        assert_eq!(result.wal_entries_skipped_from_cold(), 75);
    }

    /// Issue #3387 mixed-matrix cell: a LEGACY (pre-#3387, `version == 2`)
    /// temporal blob restored by the current binary, followed by a WAL
    /// replay tail that updates a checkpointed node. The legacy restore
    /// leaves tx intervals open (heuristic rebuild), and the replayed update
    /// must close the restored head's tx time and chain onto it correctly.
    #[test]
    fn test_recover_legacy_v2_checkpoint_with_wal_replay_tail() -> Result<()> {
        use crate::core::id::VersionId;
        use crate::storage::index_persistence::formats::PersistedVersionType;
        use crate::storage::index_persistence::formats::legacy_v2::{
            NodeVersionEntryV2, TemporalIndexDataV2,
        };
        use crate::storage::index_persistence::graph::persist_property_map;

        let temp_dir = TempDir::new().unwrap();
        let wal_dir = temp_dir.path().join("wal");
        let data_dir = temp_dir.path().join("data");

        let wal = ConcurrentWalSystem::new(ConcurrentWalSystemConfig::new(&wal_dir))?;
        let node_id = NodeId::new(1)?;
        let label = GLOBAL_INTERNER.intern("LegacyTail").unwrap();

        wal.append(WalOperation::CreateNode {
            node_id,
            label,
            properties: PropertyMapBuilder::new().insert("name", "Alice").build(),
            valid_from: time::now(),
            provenance: None,
        })?;
        wal.flush()?;

        // Checkpoint the replayed state, then REWRITE the temporal blob in
        // the byte-exact pre-#3387 (version == 2) layout, built from the
        // actual checkpointed version.
        let checkpoint_lsn = LSN(wal.current_lsn().0.saturating_sub(1));
        let (v1_id, v1_props, v1_valid, v1_tx);
        {
            let config = CheckpointConfig::with_data_dir(&data_dir);
            let mut manager = CheckpointManager::new(config)?;
            let (current, historical, _final) = manager.recover(&wal)?;
            manager.create_checkpoint(checkpoint_lsn, &current, &historical)?;

            let head_id = historical
                .get_current_node_version(node_id)
                .expect("head version");
            let head = historical.get_node_version(head_id).unwrap();
            v1_id = head.id;
            v1_valid = head.temporal.valid_time().start();
            v1_tx = head.temporal.transaction_time().start();
            let VersionData::Anchor { properties, .. } = &head.data else {
                panic!("create version must be an anchor");
            };
            v1_props = properties.clone();

            let legacy = TemporalIndexDataV2 {
                magic: TEMPORAL_MAGIC,
                version: 2,
                node_versions: vec![NodeVersionEntryV2 {
                    version_id: v1_id.as_u64(),
                    node_id: node_id.as_u64(),
                    label_idx: label.as_u32(),
                    valid_from: v1_valid.wallclock(),
                    valid_from_logical: v1_valid.logical(),
                    valid_to: None,
                    valid_to_logical: None,
                    tx_time: v1_tx.wallclock(),
                    tx_time_logical: v1_tx.logical(),
                    version_type: PersistedVersionType::Anchor,
                    properties: persist_property_map(&v1_props).map_err(persistence_err)?,
                    vector_snapshot_id: None,
                    provenance: None,
                }],
                node_anchors: vec![],
                edge_versions: vec![],
                edge_anchors: vec![],
            };
            let temporal_path = manager
                .persistence_manager
                .temporal_path()
                .join("versions.idx");
            crate::storage::index_persistence::common::save_encoded_with_crc(
                &legacy,
                &temporal_path,
            )
            .map_err(persistence_err)?;
        }

        // The update lands in the WAL AFTER the (now legacy-format) checkpoint.
        wal.append(WalOperation::UpdateNode {
            node_id,
            version_id: VersionId::new(50)?,
            label,
            properties: PropertyMapBuilder::new().insert("name", "Alice2").build(),
            valid_from: time::now(),
            provenance: None,
        })?;
        wal.flush()?;

        // Recovery: legacy-blob restore (heuristic chain rebuild, open tx)
        // + replay of the update tail on top of it.
        let config = CheckpointConfig::with_data_dir(&data_dir);
        let mut manager = CheckpointManager::new(config)?;
        let (current, historical, _final) = manager.recover(&wal)?;

        let node = current.get_node(node_id)?;
        assert_eq!(
            node.get_property("name").and_then(|v| v.as_str()),
            Some("Alice2"),
            "replay tail must apply on top of the legacy-restored state"
        );

        let history = historical.get_node_history(node_id)?;
        assert_eq!(
            history.version_count(),
            2,
            "legacy-restored create + replayed update"
        );
        let v1 = &history.versions[0];
        let v2 = &history.versions[1];
        assert_eq!(v1.version_id, v1_id);
        assert!(
            !v1.temporal.transaction_time().is_current(),
            "replayed update must close the legacy-restored head's tx time"
        );
        assert_eq!(
            v1.temporal.transaction_time().end(),
            v2.temporal.transaction_time().start(),
            "closure must land exactly at the superseding tx start"
        );

        // AS OF SYSTEM_TIME at the original commit still sees Alice.
        let at_create = historical.get_node_at_time(node_id, v1_valid, v1_tx)?;
        assert_eq!(
            at_create.get_property("name").and_then(|v| v.as_str()),
            Some("Alice")
        );

        Ok(())
    }

    // ------------------------------------------------------------------
    // Issue #3387: snapshot base-reconstruction walker error branches
    // ------------------------------------------------------------------

    fn walker_node(
        vid: u64,
        prev: Option<u64>,
        anchor: bool,
    ) -> Arc<crate::core::version::NodeVersion> {
        use crate::core::version::{NodeVersion, PropertyDelta};
        let label = GLOBAL_INTERNER.intern("WalkerNode").unwrap();
        let mut v = if anchor {
            NodeVersion::new_anchor(
                VersionId::new(vid).unwrap(),
                NodeId::new(1).unwrap(),
                BiTemporalInterval::current((1000 + vid as i64).into()),
                label,
                PropertyMapBuilder::new().insert("k", "v").build(),
            )
        } else {
            let mut delta_version = NodeVersion::new_anchor(
                VersionId::new(vid).unwrap(),
                NodeId::new(1).unwrap(),
                BiTemporalInterval::current((1000 + vid as i64).into()),
                label,
                PropertyMapBuilder::new().build(),
            );
            delta_version.data = VersionData::Delta {
                delta: PropertyDelta::new(),
            };
            delta_version
        };
        v.prev_version = prev.map(|p| VersionId::new(p).unwrap());
        Arc::new(v)
    }

    fn walker_edge(
        vid: u64,
        prev: Option<u64>,
        anchor: bool,
    ) -> Arc<crate::core::version::EdgeVersion> {
        use crate::core::version::{EdgeVersion, PropertyDelta};
        let label = GLOBAL_INTERNER.intern("WALKER_EDGE").unwrap();
        let mut v = EdgeVersion::new_anchor(
            VersionId::new(vid).unwrap(),
            EdgeId::new(1).unwrap(),
            BiTemporalInterval::current((1000 + vid as i64).into()),
            label,
            NodeId::new(1).unwrap(),
            NodeId::new(2).unwrap(),
            PropertyMapBuilder::new().insert("k", "v").build(),
        );
        if !anchor {
            v.data = VersionData::Delta {
                delta: PropertyDelta::new(),
            };
        }
        v.prev_version = prev.map(|p| VersionId::new(p).unwrap());
        Arc::new(v)
    }

    /// A base version missing from the snapshot map (cold-migrated) must
    /// fail loudly, not persist a silently-lossy entry.
    #[test]
    fn test_reconstruct_node_base_fails_when_base_left_snapshot() {
        let mut by_id = std::collections::HashMap::new();
        // delta version 3 with prev = 2, but 2 is absent from the map
        let v3 = walker_node(3, Some(2), false);
        by_id.insert(v3.id, Arc::clone(&v3));

        let err = reconstruct_node_base_properties(&by_id, &v3).unwrap_err();
        assert!(
            err.to_string().contains("not in the checkpoint snapshot"),
            "unexpected error: {err}"
        );
    }

    /// Edge mirror of the missing-base error branch.
    #[test]
    fn test_reconstruct_edge_base_fails_when_base_left_snapshot() {
        let mut by_id = std::collections::HashMap::new();
        let v3 = walker_edge(3, Some(2), false);
        by_id.insert(v3.id, Arc::clone(&v3));

        let err = reconstruct_edge_base_properties(&by_id, &v3).unwrap_err();
        assert!(
            err.to_string().contains("not in the checkpoint snapshot"),
            "unexpected error: {err}"
        );
    }

    /// A chain that terminates without an anchor (corrupt links) must fail.
    #[test]
    fn test_reconstruct_node_base_fails_without_anchor() {
        let mut by_id = std::collections::HashMap::new();
        // v2 is a delta whose prev is None: chain ends anchor-less.
        let v2 = walker_node(2, None, false);
        let v3 = walker_node(3, Some(2), false);
        by_id.insert(v2.id, Arc::clone(&v2));
        by_id.insert(v3.id, Arc::clone(&v3));

        let err = reconstruct_node_base_properties(&by_id, &v3).unwrap_err();
        assert!(
            err.to_string().contains("no anchor found"),
            "unexpected error: {err}"
        );
    }

    /// Edge mirror of the anchor-less chain error branch.
    #[test]
    fn test_reconstruct_edge_base_fails_without_anchor() {
        let mut by_id = std::collections::HashMap::new();
        let v2 = walker_edge(2, None, false);
        let v3 = walker_edge(3, Some(2), false);
        by_id.insert(v2.id, Arc::clone(&v2));
        by_id.insert(v3.id, Arc::clone(&v3));

        let err = reconstruct_edge_base_properties(&by_id, &v3).unwrap_err();
        assert!(
            err.to_string().contains("no anchor found"),
            "unexpected error: {err}"
        );
    }

    /// A chain longer than MAX_RECONSTRUCTION_DEPTH must be cut off (cycle /
    /// corruption guard), not walked forever.
    #[test]
    fn test_reconstruct_node_base_fails_beyond_max_depth() {
        use crate::storage::historical::MAX_RECONSTRUCTION_DEPTH;
        let mut by_id = std::collections::HashMap::new();
        let n = MAX_RECONSTRUCTION_DEPTH as u64 + 2;
        // delta chain v2 <- v3 <- ... <- v(n+1), no anchor within depth
        for vid in 2..=(n + 1) {
            let prev = if vid == 2 { None } else { Some(vid - 1) };
            let v = walker_node(vid, prev, false);
            by_id.insert(v.id, v);
        }
        let head = by_id.get(&VersionId::new(n + 1).unwrap()).cloned().unwrap();

        let err = reconstruct_node_base_properties(&by_id, &head).unwrap_err();
        assert!(
            err.to_string().contains("max reconstruction depth"),
            "unexpected error: {err}"
        );
    }

    /// Edge mirror of the depth-cap error branch.
    #[test]
    fn test_reconstruct_edge_base_fails_beyond_max_depth() {
        use crate::storage::historical::MAX_RECONSTRUCTION_DEPTH;
        let mut by_id = std::collections::HashMap::new();
        let n = MAX_RECONSTRUCTION_DEPTH as u64 + 2;
        for vid in 2..=(n + 1) {
            let prev = if vid == 2 { None } else { Some(vid - 1) };
            let v = walker_edge(vid, prev, false);
            by_id.insert(v.id, v);
        }
        let head = by_id.get(&VersionId::new(n + 1).unwrap()).cloned().unwrap();

        let err = reconstruct_edge_base_properties(&by_id, &head).unwrap_err();
        assert!(
            err.to_string().contains("max reconstruction depth"),
            "unexpected error: {err}"
        );
    }

    /// Happy path through the multi-hop walker: anchor -> delta -> delta,
    /// base state for the head is anchor + intermediate delta applied.
    #[test]
    fn test_reconstruct_node_base_applies_intermediate_deltas() {
        use crate::core::version::PropertyDelta;

        let mut by_id = std::collections::HashMap::new();
        let v1 = walker_node(1, None, true); // anchor: k=v
        // v2: delta changing k -> v2
        let mut delta = PropertyDelta::new();
        delta.changed.insert(
            GLOBAL_INTERNER.intern("k").unwrap(),
            crate::core::property::PropertyValue::String(std::sync::Arc::from("v2")),
        );
        let mut v2_inner = (*walker_node(2, Some(1), false)).clone();
        v2_inner.data = VersionData::Delta { delta };
        let v2 = Arc::new(v2_inner);
        let v3 = walker_node(3, Some(2), false);
        by_id.insert(v1.id, v1);
        by_id.insert(v2.id, v2);
        by_id.insert(v3.id, Arc::clone(&v3));

        let base = reconstruct_node_base_properties(&by_id, &v3).unwrap();
        assert_eq!(
            base.get("k").and_then(|v| v.as_str()),
            Some("v2"),
            "base for v3 must include v2's delta applied on the anchor"
        );
    }
}
