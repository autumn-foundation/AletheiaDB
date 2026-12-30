//! Startup phases of [`AletheiaDB::with_unified_config`] (Issue #3885).
//!
//! Each function here is one phase. `with_unified_config` calls them in a
//! fixed order. Do not change the order. A phase uses state from earlier
//! phases. The order also sets which error open returns first.

use super::{
    refuse_pre_v13_constraint_declarations, refuse_pre_v13_wal_tail, seed_lsn_allocator_from_max,
    wal_system_config_from,
};
use crate::api::transaction::TxVisibilityManager;
use crate::config::{AletheiaDBConfig, HistoricalConfig, ReplicationConfig};
use crate::core::commit_clock::CommitClock;
use crate::core::constraint::ConstraintRegistry;
use crate::core::error::{Result, StorageError};
use crate::core::id::{IdGenerator, TxIdGenerator};
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::temporal::time;
use crate::db::AletheiaDB;
use crate::encryption::EncryptionManager;
use crate::encryption::cipher::Cipher;
use crate::encryption::config::EncryptionConfig;
use crate::encryption::factory::Algorithm;
use crate::index::temporal::{TemporalIndexConfig, TemporalIndexes};
use crate::query::planner::Statistics;
use crate::storage::current::CurrentStorage;
use crate::storage::dir_lock::DirLock;
use crate::storage::historical::HistoricalStorage;
use crate::storage::index_persistence::IndexPersistenceManager;
use crate::storage::index_persistence::tracker::PersistenceTracker;
#[cfg(not(target_arch = "wasm32"))]
use crate::storage::index_persistence::worker::spawn_background_persistence_thread;
#[cfg(not(target_arch = "wasm32"))]
use crate::storage::redb_cold_storage::{RedbColdStorage, RedbConfig};
#[cfg(not(target_arch = "wasm32"))]
use crate::storage::tiered_storage::{TieredStorage, TieredStorageConfig};
use crate::storage::wal::concurrent_system::ConcurrentWalSystem;
use crate::storage::wal::{LSN, WalEntry, WalOperation};
use parking_lot::RwLock;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Ciphers that finish an interrupted encryption enable or disable.
///
/// Both are `None` on the common path. A ledger is an enable ledger or a
/// disable ledger, never both.
#[derive(Default)]
pub(super) struct ResumeCiphers {
    /// Enable DEKs from a pending enable ledger (Issue #3616 PR3).
    #[cfg(not(target_arch = "wasm32"))]
    enable: Option<crate::db::rotation::EnableResumeCiphers>,
    /// Decrypt DEKs from a pending disable ledger (Issue #3616 PR4).
    #[cfg(not(target_arch = "wasm32"))]
    disable: Option<crate::db::rotation::DisableResumeCiphers>,
}

/// Encryption keys for the at-rest layers.
pub(super) struct AtRestKeys {
    /// The encryption manager, when encryption is on.
    manager: Option<Arc<EncryptionManager>>,
    /// The encryption config kept for key rotation (Issue #488). Never the key.
    stored_config: Option<EncryptionConfig>,
    /// The WAL cipher, when encryption is on.
    wal_cipher: Option<Arc<dyn Cipher>>,
    /// The key version read from disk (Issue #488), when encryption and
    /// persistence are on.
    provisioned_key_version: Option<u32>,
}

/// Index persistence parts. Both are `Some` only when persistence is on.
pub(super) struct PersistenceParts {
    /// Reads and writes the index snapshot.
    pub(super) manager: Option<Arc<IndexPersistenceManager>>,
    /// Tracks what the last snapshot holds.
    tracker: Option<Arc<PersistenceTracker>>,
}

/// Registries that load a durable sidecar at open.
pub(super) struct Registries {
    snapshots: Arc<crate::db::snapshot::SnapshotRegistry>,
    namespaces: Arc<crate::db::namespace::NamespaceRegistry>,
    #[cfg(feature = "audit-export")]
    crypto_shred: Arc<crate::db::crypto_shred::CryptoShredState>,
    #[cfg(feature = "semantic-reasoning")]
    trust_policies: Arc<crate::experimental::reasoning::trust_propagation::TrustRegistry>,
    #[cfg(feature = "semantic-temporal")]
    drift_monitors: Arc<crate::experimental::temporal::drift_alarm::DriftMonitorRegistry>,
}

/// Returns the data root: the parent of the WAL dir, else `.`.
///
/// The provenance chain, crypto-shred keyring, and schema-constraint sidecar
/// live here.
pub(super) fn data_root(config: &AletheiaDBConfig) -> PathBuf {
    config
        .wal
        .wal_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Claims every directory a database with `config` writes to (Issue #4030):
/// the WAL directory and, with index persistence on, the persistence
/// directory.
pub(in crate::db) fn lock_dirs(config: &AletheiaDBConfig) -> Result<Arc<DirLock>> {
    let wal_dir = config.wal.wal_dir.as_path();
    if config.persistence.enabled {
        DirLock::acquire(&[wal_dir, &config.persistence.data_dir])
    } else {
        DirLock::acquire(&[wal_dir])
    }
}

/// Applies the durable encryption-state authority to `config` (Issue #3616).
///
/// `{persistence.data_dir}/encryption.state` wins over the TOML/env config:
/// - absent: no change.
/// - enabled: encryption on, with the recorded key source and pinned algorithm.
/// - disabled: encryption off.
/// - corrupt, or enabled with no key source: error (fail closed, never a
///   plaintext fallback).
///
/// If the state and the config differ, open logs a warning that names both.
pub(super) fn apply_encryption_authority(config: &mut AletheiaDBConfig) -> Result<()> {
    use crate::db::encryption_state as state;
    if !config.persistence.enabled {
        return Ok(());
    }
    let Some(authority) = state::read_encryption_state(&config.persistence.data_dir)? else {
        return Ok(());
    };
    if authority.enabled != config.encryption.enabled {
        state::log_authority_warning(&format!(
            "encryption-state authority at {} records enabled={}, OVERRIDING the \
             loaded config (encryption.enabled={}). The durable authority wins; \
             opening with enabled={}.",
            state::encryption_state_path(&config.persistence.data_dir).display(),
            authority.enabled,
            config.encryption.enabled,
            authority.enabled,
        ));
    }
    if !authority.enabled {
        config.encryption.enabled = false;
        return Ok(());
    }
    // A missing or unreadable key then fails `EncryptionManager::from_config`,
    // so open() refuses. It does not fall back to plaintext.
    let key_source = authority
        .key_source
        .ok_or_else(|| -> crate::core::error::Error {
            crate::core::error::StorageError::InconsistentState {
                reason: "encryption-state authority is enabled but resolved no key source"
                    .to_string(),
            }
            .into()
        })?;
    config.encryption.enabled = true;
    config.encryption.key_provider = key_source;
    // PR3: reopen under the exact AEAD the data was written with. A legacy
    // `version=1` authority pins nothing, so the config algorithm stays.
    if let Some(pinned) = authority.algorithm {
        config.encryption.algorithm = pinned;
    }
    // Before the key version is read: a leftover ledger names an older one.
    #[cfg(not(target_arch = "wasm32"))]
    crate::db::rotation::remove_finished_ledger(&config.persistence.data_dir)?;
    Ok(())
}

/// Resolves the KDF the database derives its keys with (ADR-0073 Phase 3).
///
/// Runs after the encryption authority applies and before any key is
/// derived. A durable database reads `key_derivation.state` (see
/// `crate::db::key_derivation_state`); a new encrypted database under `cnsa2`
/// records HKDF-SHA384 there. A database without index persistence has
/// nowhere to record a KDF, so it keeps HKDF-SHA256.
pub(super) fn resolve_key_derivation(config: &mut AletheiaDBConfig) -> Result<()> {
    #[cfg(not(target_arch = "wasm32"))]
    let kdf = if config.persistence.enabled {
        crate::db::key_derivation_state::resolve_key_derivation(
            &config.persistence.data_dir,
            &config.wal.wal_dir,
            config.crypto_profile,
            config.encryption.enabled,
        )?
    } else {
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256
    };
    // The ephemeral wasm profile has no durable state, so nothing to match.
    #[cfg(target_arch = "wasm32")]
    let kdf = crate::encryption::KeyDerivationAlgorithm::for_profile(config.crypto_profile);
    config.encryption.key_derivation = kdf;
    Ok(())
}

/// Resolves the ciphers for an interrupted enable or disable (Issue #3616).
///
/// Resolve disable first (PR4). A pending disable ledger turns encryption
/// off, so open builds each layer as plaintext. An encrypted layer would
/// encrypt the unwrapped bytes again. The decrypt ciphers serve only the
/// resume read passes. Then resolve enable (PR3). Open builds the index
/// manager and cold store with the enable DEKs, so they can read the wrapped
/// bytes.
pub(super) fn resolve_resume_ciphers(config: &mut AletheiaDBConfig) -> Result<ResumeCiphers> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let disable = if config.persistence.enabled && config.encryption.enabled {
            crate::db::rotation::disable_resume_ciphers(
                &config.persistence.data_dir,
                config.encryption.algorithm,
                config.encryption.key_derivation,
            )?
        } else {
            None
        };
        if disable.is_some() {
            config.encryption.enabled = false;
        }
        let enable = if config.persistence.enabled && !config.encryption.enabled {
            crate::db::rotation::enable_resume_ciphers(
                &config.persistence.data_dir,
                config.encryption.algorithm,
                config.encryption.key_derivation,
            )?
        } else {
            None
        };
        Ok(ResumeCiphers { enable, disable })
    }
    // The ephemeral wasm profile has no durable state to resume.
    #[cfg(target_arch = "wasm32")]
    {
        let _ = config;
        Ok(ResumeCiphers::default())
    }
}

/// Where the index files are, when index persistence is on.
#[cfg(not(target_arch = "wasm32"))]
fn indexes_dir(config: &AletheiaDBConfig) -> Option<PathBuf> {
    config
        .persistence
        .enabled
        .then(|| config.persistence.data_dir.join("indexes"))
}

/// The algorithm that the files of `config` were written with, when the
/// configured one is `Auto` (Issue #4272).
fn algorithm_for_files(
    config: &AletheiaDBConfig,
    wal_cipher: &dyn Fn(Algorithm) -> Arc<dyn Cipher>,
) -> Algorithm {
    #[cfg(not(target_arch = "wasm32"))]
    return crate::db::encryption_probe::choose_algorithm(
        config.encryption.algorithm,
        &config.wal.wal_dir,
        indexes_dir(config).as_deref(),
        wal_cipher,
    );
    // The ephemeral wasm profile has no files.
    #[cfg(target_arch = "wasm32")]
    {
        let _ = wal_cipher;
        config.encryption.algorithm
    }
}

impl AtRestKeys {
    /// Builds the encryption manager and the at-rest key settings.
    ///
    /// The key version comes from durable state (index `AEIX` headers, WAL
    /// segment headers, a pending rotation ledger) before the WAL is built, so
    /// that all keyrings start at the same version (Issue #488).
    ///
    /// This also puts a concrete algorithm in `config` in place of `Auto`, and
    /// refuses a key that cannot read the files (Issue #4272).
    pub(super) fn build(config: &mut AletheiaDBConfig) -> Result<Self> {
        let manager = if config.encryption.enabled {
            let mut algorithm = config.encryption.algorithm;
            let manager =
                EncryptionManager::from_config_choosing(&config.encryption, |wal_cipher| {
                    algorithm = algorithm_for_files(config, wal_cipher);
                    algorithm
                })
                .map_err(|e| -> crate::core::error::Error {
                    StorageError::KeyProvider(e.to_string()).into()
                })?;
            config.encryption.algorithm = algorithm;
            Some(Arc::new(manager))
        } else {
            None
        };
        let stored_config = config.encryption.enabled.then(|| config.encryption.clone());
        let wal_cipher = manager.as_ref().map(|mgr| Arc::clone(mgr.wal_cipher()));

        #[cfg(not(target_arch = "wasm32"))]
        let provisioned_key_version =
            if let (Some(manager), Some(indexes_dir)) = (&manager, indexes_dir(config)) {
                let key_version = crate::db::rotation::resolve_provisioned_key_version(
                    &indexes_dir,
                    &config.wal.wal_dir,
                    &config.persistence.data_dir,
                )?;
                crate::db::encryption_probe::check_key(
                    &config.wal.wal_dir,
                    &indexes_dir,
                    key_version,
                    manager.wal_cipher(),
                    manager.index_cipher(),
                )?;
                Some(key_version)
            } else {
                None
            };
        // The ephemeral wasm profile has no durable key-version state.
        #[cfg(target_arch = "wasm32")]
        let provisioned_key_version: Option<u32> = None;

        Ok(Self {
            manager,
            stored_config,
            wal_cipher,
            provisioned_key_version,
        })
    }
}

/// The WAL entries that startup needs, sorted by LSN.
pub(super) struct StartupEntries {
    /// Every entry at or after `complete_from`, and every constraint
    /// declaration before it.
    entries: Vec<WalEntry>,
    /// The first LSN with no entry left out.
    complete_from: LSN,
}

/// Whether the entry declares or drops a unique constraint. The snapshot does
/// not hold these, so startup folds them from the whole log (Issue #3429).
fn is_constraint_declaration(entry: &WalEntry) -> bool {
    matches!(
        entry.operation,
        WalOperation::DeclareUniqueConstraint { .. } | WalOperation::DropUniqueConstraint { .. }
    )
}

/// The unique constraints that this node had as a replica, and the DDL that it
/// ran after that as a writable database (Issue #4160).
struct ReplicatedSet {
    pairs: Vec<(InternedString, InternedString)>,
    /// Local constraint records that are later than the recorded set.
    later_ddl: Vec<WalEntry>,
}

impl ReplicatedSet {
    /// Reads the recorded set. `None` if this directory was never a replica,
    /// or was promoted since. `entries` must hold every constraint declaration
    /// of the local WAL.
    fn load(manager: &IndexPersistenceManager, entries: &[WalEntry]) -> Result<Option<Self>> {
        let Some(set) = manager.load_replicated_constraints().map_err(|e| {
            StorageError::PersistenceError(format!(
                "cannot read the unique constraints that this replica received, in {}: {e}. \
                 Bootstrap the replica again. To open it without those constraints, delete the \
                 file; the node then accepts duplicates if you promote it.",
                manager.replicated_constraints_path().display()
            ))
        })?
        else {
            return Ok(None);
        };
        let pairs = set
            .declared
            .iter()
            .map(|d| {
                Ok((
                    GLOBAL_INTERNER.intern(&d.label)?,
                    GLOBAL_INTERNER.intern(&d.property)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let later_ddl = entries
            .iter()
            .filter(|e| e.lsn.0 >= set.local_lsn && is_constraint_declaration(e))
            .cloned()
            .collect();
        Ok(Some(Self { pairs, later_ddl }))
    }

    fn apply(&self, registry: &ConstraintRegistry) {
        registry.restore_replicated_set(&self.pairs);
        crate::storage::recovery::apply_constraint_declarations(&self.later_ddl, registry);
    }
}

/// The LSN below which the index snapshot replaces the WAL entries.
///
/// `LSN::initial()` means that startup keeps the whole log. That is so with no
/// snapshot to load, and with encryption: a pending key change can remove WAL
/// segments before the snapshot loads, so the log cannot be read a second time.
fn snapshot_floor(
    config: &AletheiaDBConfig,
    resume: &ResumeCiphers,
    persistence: &PersistenceParts,
) -> LSN {
    #[cfg(not(target_arch = "wasm32"))]
    let resuming = resume.enable.is_some() || resume.disable.is_some();
    #[cfg(target_arch = "wasm32")]
    let resuming = {
        let _ = resume;
        false
    };
    if config.encryption.enabled || resuming || !config.persistence.load_on_startup {
        return LSN::initial();
    }
    persistence
        .manager
        .as_ref()
        .and_then(|manager| manager.manifest_lsn_on_disk())
        .map_or(LSN::initial(), LSN)
}

/// Opens the WAL, reads it once, and seeds the LSN allocator.
///
/// Returns the WAL and the entries that startup needs. The startup passes use
/// this one read (Issue #3429). An entry below the snapshot LSN is decoded,
/// checked and released, not held while the snapshot loads: after a bulk load
/// the log can be larger than the graph. Pending key generations go into the keyring
/// before the read, so a half-rotated, half-enabled, or half-disabled WAL
/// decrypts (Issues #3617 PR2, #3616 PR3/PR4).
pub(super) fn open_wal(
    config: &AletheiaDBConfig,
    resume: &ResumeCiphers,
    keys: &AtRestKeys,
    persistence: &PersistenceParts,
    dir_lock: &Arc<DirLock>,
) -> Result<(Arc<ConcurrentWalSystem>, StartupEntries)> {
    let wal_system_config = wal_system_config_from(
        config.wal.clone(),
        keys.wal_cipher.clone(),
        keys.provisioned_key_version,
    );
    let wal = Arc::new(ConcurrentWalSystem::new(wal_system_config)?);
    wal.hold_dir_lock(Arc::clone(dir_lock));

    #[cfg(not(target_arch = "wasm32"))]
    if config.encryption.enabled && config.persistence.enabled {
        crate::db::rotation::install_pending_wal_generations(
            &wal,
            &config.encryption,
            &config.persistence.data_dir,
        )?;
    } else if config.persistence.enabled {
        // The authority is not flipped yet, so the WAL can already hold
        // encrypted segments. Each call is a no-op with no matching ledger.
        crate::db::rotation::install_pending_enable_wal_keyring(
            &wal,
            &config.encryption,
            &config.persistence.data_dir,
        )?;
        crate::db::rotation::install_pending_disable_wal_keyring(
            &wal,
            &config.encryption,
            &config.persistence.data_dir,
        )?;
    }

    let complete_from = snapshot_floor(config, resume, persistence);
    let mut max_read_lsn = None;
    let entries = wal.read_kept(|entry| {
        max_read_lsn = max_read_lsn.max(Some(entry.lsn));
        entry.lsn >= complete_from || is_constraint_declaration(entry)
    })?;

    // Issue #3420: seed the allocator past every durable LSN before any write.
    // The max LSN of the read includes the entries that it released. With a
    // cipher, also scan the directory (#3430). The scan knows one key only, so
    // during a key rotation it can miss the segments that the read decrypts.
    let max_lsn = if keys.wal_cipher.is_some() {
        crate::storage::wal::segment_reader::max_lsn_in_dir(
            wal.wal_dir(),
            keys.wal_cipher.as_ref(),
        )?
        .max(max_read_lsn)
    } else {
        max_read_lsn
    };
    seed_lsn_allocator_from_max(&wal, max_lsn);
    if let Some(manager) = &persistence.manager {
        manager.shrink_after_saves(wal.flush_coordinator());
    }
    Ok((
        wal,
        StartupEntries {
            entries,
            complete_from,
        },
    ))
}

impl PersistenceParts {
    /// Builds the index persistence manager and tracker.
    ///
    /// The index cipher is the enable-resume index DEK when an enable is
    /// pending (PR3), else the encryption manager's index cipher (Issue #481).
    /// The keyring starts at the provisioned key version (Issue #488).
    pub(super) fn build(
        config: &AletheiaDBConfig,
        resume: &ResumeCiphers,
        keys: &AtRestKeys,
    ) -> Self {
        if !config.persistence.enabled {
            return Self {
                manager: None,
                tracker: None,
            };
        }
        let manager_cipher = || keys.manager.as_ref().map(|m| Arc::clone(m.index_cipher()));
        #[cfg(not(target_arch = "wasm32"))]
        let index_cipher = resume
            .enable
            .as_ref()
            .map(|e| Arc::clone(&e.index))
            .or_else(manager_cipher);
        #[cfg(target_arch = "wasm32")]
        let index_cipher = {
            let _ = resume;
            manager_cipher()
        };
        let data_dir = &config.persistence.data_dir;
        let manager = match keys.provisioned_key_version {
            Some(v) => IndexPersistenceManager::with_cipher_versioned(data_dir, index_cipher, v),
            None => IndexPersistenceManager::with_cipher(data_dir, index_cipher),
        };
        Self {
            manager: Some(Arc::new(manager)),
            tracker: Some(Arc::new(PersistenceTracker::new())),
        }
    }
}

/// Resolves the replication auth token (Issue #3355, Slice C).
///
/// When a replication address is set, the token must resolve now, before the
/// registries open and before the snapshot load or replay. There is no
/// anonymous fallback.
pub(super) fn resolve_replication_token(config: &ReplicationConfig) -> Result<Option<String>> {
    if config.listen_addr.is_none() && config.primary_addr.is_none() {
        return Ok(None);
    }
    config
        .resolve_token()
        .map(Some)
        .map_err(|e| crate::core::error::Error::Other(format!("replication config error: {e}")))
}

impl Registries {
    /// Opens the sidecar registries, in this order: snapshots (#3370),
    /// namespaces (#3349), crypto-shred keyring (#3359), trust policies
    /// (#3382), drift monitors (#3367).
    ///
    /// Each is durable when index persistence is on, else in memory only.
    pub(super) fn open(config: &AletheiaDBConfig, data_root: &Path) -> Result<Self> {
        let snapshots = Arc::new(crate::db::snapshot::SnapshotRegistry::open(
            crate::db::snapshot::registry_path_for(&config.persistence),
        )?);
        let namespaces = Arc::new(crate::db::namespace::NamespaceRegistry::open(
            crate::db::namespace::registry_path_for(&config.persistence),
        )?);
        #[cfg(feature = "audit-export")]
        let crypto_shred = {
            let path = config
                .persistence
                .enabled
                .then(|| data_root.join(crate::db::crypto_shred::keyring::KEYRING_FILENAME));
            Arc::new(crate::db::crypto_shred::CryptoShredState::open(path)?)
        };
        #[cfg(not(feature = "audit-export"))]
        let _ = data_root;
        #[cfg(feature = "semantic-reasoning")]
        let trust_policies = {
            use crate::experimental::reasoning::trust_propagation as trust;
            Arc::new(trust::TrustRegistry::open(trust::registry_path_for(
                &config.persistence,
            ))?)
        };
        #[cfg(feature = "semantic-temporal")]
        let drift_monitors = {
            use crate::experimental::temporal::drift_alarm as drift;
            Arc::new(drift::DriftMonitorRegistry::open(
                drift::registry_path_for(&config.persistence),
            )?)
        };
        Ok(Self {
            snapshots,
            namespaces,
            #[cfg(feature = "audit-export")]
            crypto_shred,
            #[cfg(feature = "semantic-reasoning")]
            trust_policies,
            #[cfg(feature = "semantic-temporal")]
            drift_monitors,
        })
    }
}

/// The version cap of the temporal indexes. It follows the historical cap, with
/// room for structural versions. The historical cap counts the versions in
/// memory, but the indexes also have the versions on disk, so with cold storage
/// they have no cap.
fn temporal_index_config(config: &HistoricalConfig) -> TemporalIndexConfig {
    if config.enable_cold_storage {
        TemporalIndexConfig {
            max_versions_per_entity: usize::MAX,
        }
    } else {
        TemporalIndexConfig::for_logical_cap(config.max_versions_per_entity)
    }
}

/// Builds the database struct from the phase outputs. Does no I/O.
pub(super) fn assemble(
    config: &AletheiaDBConfig,
    wal: Arc<ConcurrentWalSystem>,
    persistence: &PersistenceParts,
    keys: &AtRestKeys,
    registries: Registries,
    data_root: &Path,
    dir_lock: Arc<DirLock>,
) -> AletheiaDB {
    AletheiaDB {
        // Issue #3810: enroll the adjacency indexes in the shared maintenance
        // worker, so reads reach the frozen-CSR fast path.
        current: Arc::new(CurrentStorage::with_adjacency_maintenance(
            config.adjacency.clone(),
        )),
        role: crate::db::replication_role::new_role_cell(),
        historical: Arc::new(RwLock::new(HistoricalStorage::from_unified_config(
            config.historical.clone(),
        ))),
        temporal_indexes: Arc::new(TemporalIndexes::with_config(temporal_index_config(
            &config.historical,
        ))),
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
        default_durability: config.wal.durability_mode,
        stats: Arc::new(Statistics::new()),
        persistence_config: config.persistence.clone(),
        property_index_ddl: parking_lot::Mutex::new(()),
        temporal_tiers: crate::db::temporal_vector_sidecar::resolve_tiers(
            &config.vector.temporal_tiers,
            &config.persistence,
            config.encryption.enabled,
        ),
        persistence_manager: persistence.manager.clone(),
        persistence_tracker: persistence.tracker.clone(),
        persistence_thread_stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        persistence_thread_handle: None,
        encryption_manager: keys.manager.clone(),
        encryption_config: keys.stored_config.clone().map(RwLock::new),
        // Kept also when encryption is off, so `enable_encryption` pins the
        // configured algorithm (Issue #3616 PR3).
        configured_encryption_algorithm: config.encryption.algorithm,
        key_derivation: config.encryption.key_derivation,
        crypto_profile: config.crypto_profile,
        constraint_registry: Arc::new(crate::core::constraint::ConstraintRegistry::new()),
        write_admission: std::sync::OnceLock::new(),
        schema_constraint_path: config
            .persistence
            .enabled
            .then(|| crate::db::schema_constraint::sidecar_path(data_root)),
        #[cfg(feature = "audit-export")]
        crypto_shred: registries.crypto_shred,
        lineage: Arc::new(crate::core::lineage::LineageStore::new()),
        changefeed: Arc::new(
            crate::core::changefeed_subscription::ChangefeedBroadcaster::with_config(
                config.changefeed.clone(),
            ),
        ),
        snapshots: registries.snapshots,
        namespaces: registries.namespaces,
        #[cfg(feature = "semantic-reasoning")]
        trust_policies: registries.trust_policies,
        // Issue #3377: in-memory cohort-stats cache, off the write path.
        #[cfg(feature = "semantic-temporal")]
        half_life_cache: Arc::new(
            crate::experimental::temporal::half_life::CohortStatsCache::new(),
        ),
        #[cfg(feature = "semantic-temporal")]
        drift_monitors: registries.drift_monitors,
        chain: None,
        // Issue #3368: engine query limits come from the unified config.
        query_limits: config.query_limits.clone(),
        query_parallelism: config.query_parallelism,
        limit_counters: Arc::new(crate::query::limits::LimitCounters::default()),
        #[cfg(not(target_arch = "wasm32"))]
        replication: Arc::new(std::sync::Mutex::new(None)),
        #[cfg(not(target_arch = "wasm32"))]
        startup_manifest_lsn: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        #[cfg(not(target_arch = "wasm32"))]
        replication_server: None,
        #[cfg(not(target_arch = "wasm32"))]
        history_flush: None,
        remove_dir_on_close: crate::db::close_dir::RemoveDirOnClose::default(),
        dir_lock,
        _tempdir: None,
    }
}

impl AletheiaDB {
    /// Finishes interrupted key work before the index load, so the index dir
    /// holds one key generation when it is read.
    ///
    /// 1. Key rotation (Issue #488). `wal_persist = None`: the retire of old
    ///    WAL segments waits for [`Self::finish_resumed_wal_rotation`], after
    ///    replay (Issue #3617 PR2).
    /// 2. Plaintext to encrypted enable (Issue #3616 PR3).
    /// 3. Encrypted to plaintext disable (Issue #3616 PR4).
    ///
    /// Each step is a no-op when no ledger is pending.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn resume_key_work_before_load(
        &self,
        config: &AletheiaDBConfig,
        manager: Option<&Arc<IndexPersistenceManager>>,
    ) -> Result<()> {
        if let Some(manager) = manager
            && config.encryption.enabled
        {
            crate::db::rotation::resume_pending_rotation(
                manager,
                &config.encryption,
                Some(&self.wal),
                None,
            )?;
        }
        self.resume_pending_enable()?;
        self.resume_pending_disable()
    }

    /// Restores state: loads the index snapshot and replays the WAL tail, or,
    /// with no index persistence, replays the full WAL.
    ///
    /// With persistence on and `load_on_startup` off, nothing is restored.
    pub(super) fn restore_state(
        &self,
        config: &AletheiaDBConfig,
        persistence: &PersistenceParts,
        entries: StartupEntries,
    ) -> Result<()> {
        if let Some(manager) = &persistence.manager
            && config.persistence.load_on_startup
        {
            self.load_snapshot_and_replay_tail(
                manager,
                persistence.tracker.as_ref(),
                entries,
                config.persistence.incremental_saves,
            )
        } else if persistence.manager.is_none() {
            // WAL only: replay from LSN 0. The replay loop also restores the
            // constraint declarations.
            self.replay_startup_entries(entries.entries)
        } else {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(manager) = &persistence.manager {
                self.wal
                    .flush_coordinator()
                    .refuse_older_builds(!manager.has_index_files())?;
                manager.skip_sorted_files();
            }
            Ok(())
        }
    }

    /// Loads the index snapshot, then replays the WAL entries at or after the
    /// snapshot's manifest LSN.
    fn load_snapshot_and_replay_tail(
        &self,
        manager: &Arc<IndexPersistenceManager>,
        tracker: Option<&Arc<PersistenceTracker>>,
        entries: StartupEntries,
        incremental_saves: bool,
    ) -> Result<()> {
        let StartupEntries {
            mut entries,
            complete_from,
        } = entries;
        #[cfg(target_arch = "wasm32")]
        let _ = incremental_saves;
        #[cfg(not(target_arch = "wasm32"))]
        let fresh = !manager.has_index_files();
        #[cfg(not(target_arch = "wasm32"))]
        let loaded = crate::storage::index_persistence::operations::load_indexes_startup(
            manager,
            &self.current,
            &self.historical,
            &self.node_id_gen,
            &self.edge_id_gen,
            &self.version_id_gen,
        )?;
        #[cfg(not(target_arch = "wasm32"))]
        let loaded_lsn = loaded.map(|snapshot| snapshot.lsn);
        // The ephemeral wasm profile has no persisted indexes.
        #[cfg(target_arch = "wasm32")]
        let loaded_lsn: Option<u64> = {
            let _ = manager;
            None
        };

        if let Some(lsn) = loaded_lsn {
            self.apply_manifest_lsn(lsn, tracker);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(snapshot), Some(tracker)) = (loaded, tracker)
            && snapshot.complete
        {
            // With no write after this, a save has nothing to do.
            let history = self.historical.read();
            tracker.set_saved_versions(
                history.get_node_versions().len(),
                history.get_edge_versions().len(),
            );
            tracker.loaded_all_at(snapshot.lsn);
        }
        // Before the replay, so that a save finds what the replay changes.
        #[cfg(not(target_arch = "wasm32"))]
        if !crate::db::rotation::rotation_state_present(manager)? {
            // The log is readable, and no index file has changed yet.
            self.wal.flush_coordinator().refuse_older_builds(fresh)?;
            // A pending key rotation knows only the full files.
            manager.settle_layout(
                incremental_saves,
                &self.current,
                &self.historical,
                loaded,
                fresh,
            )?;
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.historical
            .write()
            .link_cold_history(&self.temporal_indexes)?;

        // Constraint declarations can be below the snapshot LSN, so fold them
        // from the whole log first (Issue #3429). Refuse a pre-v13 declaration
        // before any interning (Issue #3746, Finding A).
        refuse_pre_v13_constraint_declarations(&entries)?;
        crate::storage::recovery::apply_constraint_declarations(
            &entries,
            &self.constraint_registry,
        );

        let replicated = ReplicatedSet::load(manager, &entries)?;

        let start_lsn = self.replay_start_lsn(loaded_lsn);
        if start_lsn < complete_from {
            // The manifest was readable before the load, but the snapshot did
            // not load. Read what the first read released.
            drop(entries);
            return self
                .replay_with_constraints(self.wal.read_from(start_lsn)?, replicated.as_ref());
        }
        // `entries` is sorted by LSN, so this keeps exactly the suffix that
        // `read_from(start_lsn)` gives. If that sort goes, this split breaks.
        let split = entries.partition_point(|entry| entry.lsn < start_lsn);
        entries.drain(..split);
        self.replay_with_constraints(entries, replicated.as_ref())
    }

    /// Applies a loaded manifest LSN: the LSN floor, the WAL segments that the
    /// log can delete, the replication resume point, and the tracker start.
    fn apply_manifest_lsn(&self, lsn: u64, tracker: Option<&Arc<PersistenceTracker>>) {
        // Issue #3420: the manifest holds the next LSN to allocate. It is a
        // second floor, for a WAL truncated below the manifest LSN.
        let manifest_floor = LSN(lsn);
        if manifest_floor > self.wal.current_lsn() {
            self.wal.set_next_lsn(manifest_floor);
        }
        self.wal
            .flush_coordinator()
            .snapshot_lsn()
            .set(manifest_floor);
        // Issue #3355 (Slice B): a replica resumes streaming from here.
        #[cfg(not(target_arch = "wasm32"))]
        self.startup_manifest_lsn
            .store(lsn, std::sync::atomic::Ordering::Relaxed);
        if let Some(tracker) = tracker {
            tracker.set_start_lsn(lsn);
            tracker.update_last_persisted_counts(
                self.current.node_count() as u64,
                self.current.edge_count() as u64,
            );
            tracker.update_last_persisted_string_count(crate::core::GLOBAL_INTERNER.len() as u64);
        }
    }

    /// Returns the first LSN to replay after a snapshot load.
    ///
    /// Issue #3419: start AT the manifest LSN (inclusive); replay is
    /// idempotent for entries the snapshot already holds. With no manifest
    /// LSN but loaded data, skip replay: old entries could overwrite data or
    /// reuse ids.
    fn replay_start_lsn(&self, loaded_lsn: Option<u64>) -> LSN {
        if let Some(lsn) = loaded_lsn {
            return LSN(lsn);
        }
        if self.current.node_count() == 0 {
            return LSN::initial();
        }
        #[cfg(feature = "observability")]
        tracing::error!(
            "Database contains data ({} nodes) but no persistence LSN found. \
             Skipping WAL replay to prevent potential data corruption. \
             This may indicate a missing or corrupted manifest file.",
            self.current.node_count()
        );
        #[cfg(not(feature = "observability"))]
        eprintln!(
            "ERROR: Database contains data ({} nodes) but no persistence LSN found. \
             Skipping WAL replay to prevent potential data corruption.",
            self.current.node_count()
        );
        self.wal.current_lsn()
    }

    /// Replays `entries` into storage, rebuilds the unique-constraint
    /// reservations, and moves the id generators past the replayed ids.
    pub(super) fn replay_startup_entries(&self, entries: Vec<WalEntry>) -> Result<()> {
        self.replay_with_constraints(entries, None)
    }

    /// [`Self::replay_startup_entries`], with the constraint set that this
    /// node recorded as a replica, if it did.
    fn replay_with_constraints(
        &self,
        entries: Vec<WalEntry>,
        replicated: Option<&ReplicatedSet>,
    ) -> Result<()> {
        // Issue #3746: refuse a pre-v13 (0.1.x) tail before it can corrupt
        // interned labels.
        refuse_pre_v13_wal_tail(&entries)?;
        let initial_version_id = self.version_id_gen.current();
        let mut historical = self.historical.write();
        let (_final_lsn, max_node_id, max_edge_id, next_version_id) =
            crate::storage::recovery::replay_entries_into_storage_with_constraints(
                &self.wal,
                entries,
                &self.current,
                &mut historical,
                initial_version_id,
                Some(&self.constraint_registry),
            )?;
        drop(historical);

        // After the replay: the tail can hold constraint records that are older
        // than the recorded set.
        if let Some(replicated) = replicated {
            replicated.apply(&self.constraint_registry);
        }
        self.rebuild_unique_reservations();

        if let Some(max_nid) = max_node_id {
            self.node_id_gen.ensure_at_least(max_nid + 1);
        }
        if let Some(max_eid) = max_edge_id {
            self.edge_id_gen.ensure_at_least(max_eid + 1);
        }
        self.version_id_gen.ensure_at_least(next_version_id);
        Ok(())
    }

    /// Phase 2 of a resumed WAL key rotation (Issue #3617 PR2).
    ///
    /// A synchronous `persist_indexes()` captures the replayed writes before
    /// the old-generation segments are retired. Call this before the
    /// persistence worker starts. Then the synchronous persist, not an async
    /// checkpoint, closes the crash window. A no-op when no rotation is
    /// pending.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn finish_resumed_wal_rotation(
        &self,
        config: &AletheiaDBConfig,
        manager: Option<&Arc<IndexPersistenceManager>>,
    ) -> Result<()> {
        if let Some(manager) = manager
            && config.encryption.enabled
            && config.persistence.load_on_startup
        {
            crate::db::rotation::finalize_resumed_wal_rotation(
                manager,
                &config.encryption,
                &self.wal,
                || self.persist_indexes(),
            )?;
        }
        Ok(())
    }

    /// Starts the background persistence worker.
    ///
    /// The index manager must use the end-state cipher: the enable DEK when an
    /// enable is pending, plaintext when a disable is pending (Issue #3616
    /// PR3/PR4). Else the worker could write over freshly wrapped or unwrapped
    /// index files.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn start_persistence_worker(
        &mut self,
        config: &AletheiaDBConfig,
        persistence: &PersistenceParts,
        resume: &ResumeCiphers,
    ) {
        let (Some(tracker), Some(manager)) = (&persistence.tracker, &persistence.manager) else {
            return;
        };
        debug_assert!(
            resume.enable.is_none() || manager.keyring().is_some(),
            "enable-resume must build the index manager under the enable index \
             DEK; a plaintext manager with a pending enable ledger would let this \
             worker persist plaintext over encrypted index files (Issue #3616 PR3)"
        );
        debug_assert!(
            resume.disable.is_none() || manager.keyring().is_none(),
            "disable-resume must build the index manager PLAINTEXT; an encrypted \
             manager with a pending disable ledger would let this worker persist \
             encrypted index files over the unwrapped plaintext snapshot (Issue #3616 PR4)"
        );
        let handle = spawn_background_persistence_thread(
            Arc::clone(&self.current),
            Arc::clone(&self.historical),
            Arc::clone(&self.temporal_indexes),
            Arc::clone(&self.wal),
            Arc::clone(manager),
            Arc::clone(tracker),
            config.persistence.policies.clone(),
            Arc::clone(&self.persistence_thread_stopped),
            Arc::clone(&self.in_flight),
            Arc::clone(&self.current_timestamp),
        );
        self.persistence_thread_handle = Some(handle);
    }

    /// Opens the cold tier and attaches it to the history, before the state is
    /// restored.
    ///
    /// The restore reads cold versions, so each stored value must be readable
    /// after this step. A pending enable or disable finishes its cold layer here.
    /// A pending rotation gets its new key here, and
    /// [`finish_cold_tier`](Self::finish_cold_tier) re-encrypts the values.
    ///
    /// With no cold tier, a ledger that records a pending cold layer gives an
    /// error, so it cannot stay stuck with no diagnostic (Issue #3616).
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn attach_cold_tier(
        &self,
        config: &AletheiaDBConfig,
        keys: &AtRestKeys,
        resume: &ResumeCiphers,
        manager: Option<&Arc<IndexPersistenceManager>>,
    ) -> Result<()> {
        let cold_path = config
            .historical
            .cold_storage_path
            .as_ref()
            .filter(|_| config.historical.enable_cold_storage);
        let Some(cold_path) = cold_path else {
            self.fail_if_pending_enable_cold_without_tier()?;
            return self.fail_if_pending_disable_cold_without_tier();
        };
        let cold = build_cold_store(cold_path, keys, resume)?;
        if let Some(manager) = manager
            && config.encryption.enabled
        {
            crate::db::rotation::install_pending_cold_generation(
                manager,
                &config.encryption,
                &cold,
            )?;
        }
        // The cold tier can hold ids that the snapshot and the WAL do not: a
        // flush can be newer than the snapshot. A new version must not get one.
        if let Some(highest) = cold.highest_version_sequence()? {
            self.version_id_gen.ensure_at_least(highest + 1);
        }
        self.historical
            .write()
            .set_tiered_storage(Arc::new(TieredStorage::new(
                TieredStorageConfig::default(),
                cold,
            )));

        // Issue #3616 PR3/PR4: finish the cold layer of a pending enable or
        // disable, then flip the authority and clear the ledger. Each is a
        // no-op when none is pending.
        self.resume_pending_enable_cold()?;
        self.resume_pending_disable_cold()
    }

    /// Finishes the cold tier after the restore: the cold layer of a pending key
    /// rotation, and the cold part of the temporal extent.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn finish_cold_tier(
        &self,
        config: &AletheiaDBConfig,
        manager: Option<&Arc<IndexPersistenceManager>>,
    ) -> Result<()> {
        let Some(tiered) = self.historical.read().tiered_storage_arc() else {
            // This open has no cold tier to finish, but the cold layer of the
            // rotation can be done already.
            if let Some(manager) = manager
                && config.encryption.enabled
            {
                crate::db::rotation::finish_rotation_if_settled(manager, &config.encryption)?;
            }
            return Ok(());
        };

        // Issue #3617 PR3: finish a resumed cold key rotation. The cold store
        // settles after the index and the WAL. A no-op when none is pending.
        if let Some(manager) = manager
            && config.encryption.enabled
        {
            crate::db::rotation::finalize_resumed_cold_rotation(
                manager,
                &config.encryption,
                tiered.cold_storage(),
            )?;
        }

        // Issue #3389: widen the temporal extent with the cold tier's bounds.
        // Merging never narrows.
        if let Some(bounds) = tiered.cold_storage().get_temporal_extent_bounds()? {
            self.temporal_indexes.merge_extent_bounds(
                bounds.valid_earliest,
                bounds.valid_latest,
                bounds.tx_earliest,
                bounds.tx_latest,
            );
        }
        Ok(())
    }

    /// Finishes the subject-keyring re-wrap of a full MEK rotation (crypto-shred,
    /// Issue #3359).
    ///
    /// This is the last layer to settle, so it runs after the index, WAL, and
    /// cold resume passes. Without the crypto-shred (`audit-export`) feature,
    /// a pending re-wrap gives an error that tells the operator to reopen with
    /// that feature. A no-op when none is pending.
    pub(super) fn finish_subject_keyring_rotation(
        &self,
        config: &AletheiaDBConfig,
        manager: Option<&Arc<IndexPersistenceManager>>,
    ) -> Result<()> {
        let Some(manager) = manager.filter(|_| config.encryption.enabled) else {
            return Ok(());
        };
        #[cfg(feature = "audit-export")]
        crate::db::rotation::finalize_resumed_subject_keyring_rotation(
            manager,
            &config.encryption,
            self.crypto_shred.as_ref(),
        )?;
        #[cfg(all(not(feature = "audit-export"), not(target_arch = "wasm32")))]
        crate::db::rotation::fail_if_pending_subject_keyring_without_crypto_shred(manager)?;
        #[cfg(all(not(feature = "audit-export"), target_arch = "wasm32"))]
        let _ = manager;
        Ok(())
    }

    /// Opens the opt-in provenance hash chain (Issue #3351).
    ///
    /// Runs after replay, so the genesis anchors the post-recovery LSN and the
    /// tail rebuild folds each restored transaction. Does nothing (and makes no
    /// chain dir) when the chain is off, which is the default.
    pub(super) fn open_provenance_chain(
        &mut self,
        config: &crate::provenance_chain::ChainConfig,
        data_root: &Path,
    ) -> Result<()> {
        if !config.enabled {
            return Ok(());
        }
        let source: Arc<dyn crate::provenance_chain::VersionSource + Send + Sync> =
            Arc::new(crate::db::chain_source::DbVersionSource::new(
                Arc::clone(&self.historical),
                Arc::clone(&self.current),
            ));
        // A new chain hashes with the profile's digest. An existing chain keeps
        // its own, and the profile must permit it (ADR-0073 Phase 3).
        let new_hash = crate::provenance_chain::ChainHashAlgorithm::for_digest(
            self.crypto_profile.preferred_digest(),
        );
        let chain = crate::provenance_chain::ProvenanceChain::open(
            config,
            data_root,
            self.wal.current_lsn().0,
            time::now().wallclock(),
            new_hash,
            source,
        )
        .map_err(|e| {
            crate::core::error::Error::Other(format!("provenance hash chain open failed: {e}"))
        })?;
        let hash = chain.hash_algorithm();
        if !self.crypto_profile.permits_digest(hash.digest_algorithm()) {
            chain.shutdown();
            return Err(crate::crypto_profile::CryptoProfileError::NonCompliant(
                crate::crypto_profile::ComplianceReport::single(
                    self.crypto_profile,
                    crate::crypto_profile::Component::ProvenanceChain,
                    format!(
                        "the provenance hash chain at {} was created with {hash}; move it \
                         aside to start a new SHA-384 chain",
                        config.resolve_dir(data_root).display()
                    ),
                ),
            )
            .into());
        }
        self.rebuild_chain_tail(&chain);
        chain.start();
        self.chain = Some(chain);
        Ok(())
    }

    /// Loads the state that needs the full restored history and interner.
    /// Call this after WAL replay, index load, and cold-tier wiring.
    ///
    /// 1. Schema constraints (Issue #3378): strings re-intern to the ids that
    ///    live writes use. A bad sidecar never stops startup.
    /// 2. Temporal vector indexes (Issue #3888): rebuilt from history. A
    ///    failed entry gives a warning.
    /// 3. Property indexes: built from current nodes.
    /// 4. Drift monitors (Issue #3367): after a quarantine, `next_id` moves
    ///    past each orphaned alarm's `monitor_id`.
    pub(super) fn load_post_recovery_state(&self) {
        if let Some(ref path) = self.schema_constraint_path {
            crate::db::schema_constraint::load_sidecar(path, &self.constraint_registry);
        }
        self.restore_temporal_vector_indexes();
        self.restore_property_indexes();
        #[cfg(feature = "semantic-temporal")]
        self.reseed_drift_registry_after_quarantine();
    }

    /// Starts the replication transport (Issue #3355, Slice C).
    ///
    /// `primary_addr`: stream from a primary as a replica. `listen_addr`: serve
    /// this WAL feed. Both can be set (a serving replica). The listener is the
    /// entries-only backend: `db` is not in an `Arc` yet, so `FetchSnapshot`
    /// replies "unavailable" (see `storage::replication::tcp`).
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn start_replication_transport(
        &mut self,
        config: &ReplicationConfig,
        token: Option<String>,
        profile: crate::crypto_profile::CryptoProfile,
    ) -> Result<()> {
        use crate::storage::replication::tcp;
        let Some(token) = token else {
            return Ok(());
        };
        // Build both TLS configs before starting anything, so a bad
        // certificate fails the open with nothing running (ADR-0073).
        let client_tls = match &config.primary_addr {
            Some(addr) => tcp::client_tls_from_config(&config.tls, addr, profile)?,
            None => None,
        };
        let server_tls = match &config.listen_addr {
            Some(_) => tcp::server_tls_from_config(&config.tls, profile)?,
            None => None,
        };
        if let Some(ref primary_addr) = config.primary_addr {
            let source = Box::new(match client_tls {
                None => tcp::TcpSource::new(primary_addr.clone(), token.clone()),
                #[cfg(feature = "pq-tls")]
                Some(tls) => tcp::TcpSource::with_tls(primary_addr.clone(), token.clone(), tls),
                #[cfg(not(feature = "pq-tls"))]
                Some(never) => match never {},
            });
            let opts = crate::storage::replication::ReplicationOptions {
                poll_interval: std::time::Duration::from_millis(config.poll_interval_ms.max(1)),
                batch_max_entries: config.batch_max_entries.max(1),
                ..Default::default()
            };
            self.start_replication(source, opts)?;
        }
        if let Some(ref listen_addr) = config.listen_addr {
            let handle = tcp::ReplicationServer::start_entries_only(
                Arc::clone(&self.wal),
                listen_addr,
                token,
                server_tls,
            )?;
            self.replication_server = Some(handle);
        }
        Ok(())
    }
}

/// Page cache of the cold tier file. The default of redb is 1 GB, which would
/// give back the memory that a flush saves. The warm cache holds the decoded
/// versions, so the pages need little.
#[cfg(not(target_arch = "wasm32"))]
const COLD_PAGE_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Builds the redb cold store under the right cipher.
///
/// - Encryption on: the manager's cold cipher, at the provisioned key version
///   (Issue #3617 PR3).
/// - Enable pending: the enable cold DEK, so the resume wrap pass output reads
///   back in this open (Issue #3616 PR3).
/// - Disable pending: the decrypt cold DEK at the recorded version, so the
///   resume unwrap pass can decrypt (Issue #3616 PR4).
/// - Else: plaintext.
#[cfg(not(target_arch = "wasm32"))]
fn build_cold_store(
    path: &Path,
    keys: &AtRestKeys,
    resume: &ResumeCiphers,
) -> Result<Arc<RedbColdStorage>> {
    let config = RedbConfig::new().cache_size_bytes(COLD_PAGE_CACHE_BYTES);
    let cold = RedbColdStorage::new(path, config)?;
    let cold = if let Some(ref mgr) = keys.manager {
        let cipher = Arc::clone(mgr.cold_cipher());
        match keys.provisioned_key_version {
            Some(v) => cold.with_cipher_versioned(cipher, v),
            None => cold.with_cipher(cipher),
        }
    } else if let Some(ref e) = resume.enable {
        cold.with_cipher_versioned(Arc::clone(&e.cold), crate::db::rotation::ENABLE_KEY_VERSION)
    } else if let Some(ref d) = resume.disable {
        cold.with_cipher_versioned(Arc::clone(&d.cold), d.version)
    } else {
        cold
    };
    Ok(Arc::new(cold))
}
