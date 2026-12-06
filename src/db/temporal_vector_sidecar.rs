//! Durable record of the enabled temporal vector indexes (Issue #3888).
//!
//! Each enable writes the config of each temporal vector index to
//! `{persistence.data_dir}/temporal_vector_indexes.dat` (bitcode + CRC, atomic
//! write). At open, after recovery, the database enables each recorded index
//! again. The enable rebuilds the snapshots from history, so as-of vector
//! search survives a reopen.
//!
//! - A missing file means no index to restore.
//! - A bad file is quarantined (`*.corrupt-<micros>`). Open continues.
//! - Save merges with the file on disk, so an entry that failed to restore is
//!   not deleted.
//! - A config with a custom metric is not stored: a closure cannot be stored.
//! - Ephemeral databases (persistence disabled) have no file.

use std::path::{Path, PathBuf};
use std::time::Duration;

use bitcode::{Decode, Encode};

use crate::core::error::{Error, Result, StorageError};
use crate::db::AletheiaDB;
use crate::index::vector::hnsw::HnswConfig;
use crate::index::vector::temporal::timeline::spill::SPILL_EXTENSION;
use crate::index::vector::temporal::{
    RetentionPolicy, SnapshotStrategy, SnapshotTierConfig, TemporalVectorConfig,
};
use crate::index::vector::{DistanceMetric, Quantization, StorageMode};
use crate::storage::index_persistence::PersistenceConfig;
use crate::storage::index_persistence::common::{load_encoded_with_crc, save_encoded_with_crc};

/// File name of the sidecar in the persistence directory.
pub(crate) const SIDECAR_FILE: &str = "temporal_vector_indexes.dat";

/// Maximum sidecar size accepted on load (DoS guard).
const MAX_SIDECAR_BYTES: u64 = 1024 * 1024;

/// Current sidecar format version.
const SIDECAR_VERSION: u16 = 1;

#[derive(Debug, Clone, PartialEq, Encode, Decode)]
struct Sidecar {
    version: u16,
    entries: Vec<PersistedEntry>,
}

#[derive(Debug, Clone, PartialEq, Encode, Decode)]
pub(crate) struct PersistedEntry {
    property: String,
    config: PersistedConfig,
}

#[derive(Debug, Clone, PartialEq, Encode, Decode)]
struct PersistedConfig {
    strategy: PersistedStrategy,
    retention: PersistedRetention,
    max_snapshots: u64,
    full_snapshot_interval: u64,
    hnsw: PersistedHnsw,
}

#[derive(Debug, Clone, PartialEq, Encode, Decode)]
enum PersistedStrategy {
    TransactionInterval(u64),
    TimeInterval(u64),
    ChangeThreshold(f64),
    Hybrid {
        transaction_interval: u64,
        time_interval_secs: u64,
        change_threshold: f64,
    },
}

#[derive(Debug, Clone, PartialEq, Encode, Decode)]
enum PersistedRetention {
    KeepAll,
    KeepN(u64),
    KeepDuration { secs: u64, nanos: u32 },
}

/// A stored HNSW config. The `.albk` backup also uses it (Issue #3890).
#[derive(Debug, Clone, PartialEq, Encode, Decode)]
pub(crate) struct PersistedHnsw {
    dimensions: u64,
    metric: u8,
    m: u64,
    ef_construction: u64,
    ef_search: u64,
    capacity: u64,
    quantization: u8,
    /// `Some(path)` for `StorageMode::MemoryMapped`.
    mmap_path: Option<String>,
}

/// Convert a `usize` from the file. A value that does not fit is corrupt data.
fn to_usize(value: u64) -> Result<usize> {
    usize::try_from(value).map_err(|_| {
        StorageError::CorruptedData(format!("value {value} does not fit in usize")).into()
    })
}

impl PersistedEntry {
    /// Make an entry from a resolved config. Returns `None` if the config
    /// cannot be stored (no HNSW config, or a custom metric).
    pub(crate) fn new(property: &str, config: &TemporalVectorConfig) -> Option<Self> {
        let hnsw = PersistedHnsw::new(config.hnsw_config.as_ref()?)?;
        let strategy = match config.snapshot_strategy {
            SnapshotStrategy::TransactionInterval(n) => {
                PersistedStrategy::TransactionInterval(n as u64)
            }
            SnapshotStrategy::TimeInterval(secs) => PersistedStrategy::TimeInterval(secs),
            SnapshotStrategy::ChangeThreshold(t) => PersistedStrategy::ChangeThreshold(t),
            SnapshotStrategy::Hybrid {
                transaction_interval,
                time_interval_secs,
                change_threshold,
            } => PersistedStrategy::Hybrid {
                transaction_interval: transaction_interval as u64,
                time_interval_secs,
                change_threshold,
            },
        };
        let retention = match config.retention_policy {
            RetentionPolicy::KeepAll => PersistedRetention::KeepAll,
            RetentionPolicy::KeepN(n) => PersistedRetention::KeepN(n as u64),
            RetentionPolicy::KeepDuration(d) => PersistedRetention::KeepDuration {
                secs: d.as_secs(),
                nanos: d.subsec_nanos(),
            },
        };
        Some(Self {
            property: property.to_string(),
            config: PersistedConfig {
                strategy,
                retention,
                max_snapshots: config.max_snapshots as u64,
                full_snapshot_interval: config.full_snapshot_interval as u64,
                hnsw,
            },
        })
    }

    /// The property name of this entry.
    pub(crate) fn property(&self) -> &str {
        &self.property
    }

    /// Convert this entry back to a config.
    ///
    /// # Errors
    ///
    /// Returns an error if a stored value is not valid.
    pub(crate) fn to_config(&self) -> Result<TemporalVectorConfig> {
        let c = &self.config;
        let snapshot_strategy = match c.strategy {
            PersistedStrategy::TransactionInterval(n) => {
                SnapshotStrategy::TransactionInterval(to_usize(n)?)
            }
            PersistedStrategy::TimeInterval(secs) => SnapshotStrategy::TimeInterval(secs),
            PersistedStrategy::ChangeThreshold(t) => SnapshotStrategy::ChangeThreshold(t),
            PersistedStrategy::Hybrid {
                transaction_interval,
                time_interval_secs,
                change_threshold,
            } => SnapshotStrategy::Hybrid {
                transaction_interval: to_usize(transaction_interval)?,
                time_interval_secs,
                change_threshold,
            },
        };
        let retention_policy = match c.retention {
            PersistedRetention::KeepAll => RetentionPolicy::KeepAll,
            PersistedRetention::KeepN(n) => RetentionPolicy::KeepN(to_usize(n)?),
            PersistedRetention::KeepDuration { secs, nanos } => {
                if nanos >= 1_000_000_000 {
                    return Err(StorageError::CorruptedData(format!(
                        "retention nanos {nanos} is not less than one second"
                    ))
                    .into());
                }
                RetentionPolicy::KeepDuration(Duration::new(secs, nanos))
            }
        };
        Ok(TemporalVectorConfig {
            snapshot_strategy,
            retention_policy,
            max_snapshots: to_usize(c.max_snapshots)?,
            full_snapshot_interval: to_usize(c.full_snapshot_interval)?,
            hnsw_config: Some(c.hnsw.to_config()?),
        })
    }
}

impl PersistedHnsw {
    /// Make a stored config. Returns `None` for a custom metric: a closure
    /// cannot be stored.
    pub(crate) fn new(hnsw: &HnswConfig) -> Option<Self> {
        if hnsw.custom_metric.is_some() {
            return None;
        }
        let mmap_path = match &hnsw.storage {
            StorageMode::InMemory => None,
            StorageMode::MemoryMapped { path } => Some(path.to_string_lossy().into_owned()),
        };
        Some(Self {
            dimensions: hnsw.dimensions as u64,
            metric: hnsw.metric.to_u8(),
            m: hnsw.m as u64,
            ef_construction: hnsw.ef_construction as u64,
            ef_search: hnsw.ef_search as u64,
            capacity: hnsw.capacity as u64,
            quantization: hnsw.quantization.to_u8(),
            mmap_path,
        })
    }

    /// Convert this stored config back to a config.
    ///
    /// # Errors
    ///
    /// Returns an error if a stored value is not valid.
    pub(crate) fn to_config(&self) -> Result<HnswConfig> {
        Ok(HnswConfig {
            dimensions: to_usize(self.dimensions)?,
            metric: DistanceMetric::from_u8(self.metric)?,
            m: to_usize(self.m)?,
            ef_construction: to_usize(self.ef_construction)?,
            ef_search: to_usize(self.ef_search)?,
            capacity: to_usize(self.capacity)?,
            quantization: Quantization::from_u8(self.quantization)?,
            storage: match &self.mmap_path {
                None => StorageMode::InMemory,
                Some(path) => StorageMode::MemoryMapped {
                    path: PathBuf::from(path),
                },
            },
            custom_metric: None,
        })
    }
}

/// The sidecar path, or `None` if the database is ephemeral.
pub(crate) fn sidecar_path(persistence: &PersistenceConfig) -> Option<PathBuf> {
    persistence
        .enabled
        .then(|| persistence.data_dir.join(SIDECAR_FILE))
}

/// Directory name of the snapshot spill files in the persistence directory.
pub(crate) const SPILL_DIR: &str = "temporal_vector_spill";

/// The snapshot tiers that the temporal vector indexes of a database use.
///
/// - With encryption at rest, all snapshots stay in memory: the spill file
///   holds plain vectors.
/// - With persistence and no `spill_dir`, the spill files go in
///   `{persistence.data_dir}/temporal_vector_spill`.
pub(crate) fn resolve_tiers(
    tiers: &SnapshotTierConfig,
    persistence: &PersistenceConfig,
    encrypted: bool,
) -> SnapshotTierConfig {
    if encrypted {
        return SnapshotTierConfig {
            spill_dir: None,
            ..SnapshotTierConfig::memory_only()
        }
        .with_cache_capacity(tiers.cache_capacity)
        .with_exact_search_limit(tiers.exact_search_limit);
    }
    if tiers.spill_dir.is_some() || !persistence.enabled {
        return tiers.clone();
    }
    tiers
        .clone()
        .with_spill_dir(persistence.data_dir.join(SPILL_DIR))
}

/// Delete the spill files in `dir` that another process made. A spill file
/// is scratch data, so a file of an old run has no use.
pub(crate) fn remove_stale_spill_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let own = format!("tvs-{}-", std::process::id());
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.extension().is_some_and(|e| e == SPILL_EXTENSION)
            && name.starts_with("tvs-")
            && !name.starts_with(&own)
            && let Err(e) = std::fs::remove_file(&path)
        {
            log_warning(&format!(
                "cannot delete old spill file {}: {e}",
                path.display()
            ));
        }
    }
}

/// Log a warning with or without the `observability` feature.
pub(crate) fn log_warning(message: &str) {
    #[cfg(feature = "observability")]
    tracing::warn!("{}", message);
    #[cfg(not(feature = "observability"))]
    eprintln!("WARNING: {message}");
}

/// Move a bad sidecar aside, so open continues with no entries.
fn quarantine(path: &Path, reason: &str) {
    let micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    let aside = path.with_extension(format!("dat.corrupt-{micros}"));
    let moved = std::fs::rename(path, &aside);
    log_warning(&format!(
        "temporal vector sidecar {} is not usable ({reason}); moved to {} ({}). \
         No temporal vector index is restored from it.",
        path.display(),
        aside.display(),
        if moved.is_ok() { "done" } else { "move failed" },
    ));
}

/// Read the sidecar strictly. A missing file gives no entries.
fn read_entries(path: &Path) -> Result<Vec<PersistedEntry>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let sidecar: Sidecar = load_encoded_with_crc(path, MAX_SIDECAR_BYTES, "temporal vector")
        .map_err(|e| StorageError::CorruptedData(e.to_string()))?;
    if sidecar.version != SIDECAR_VERSION {
        return Err(StorageError::CorruptedData(format!(
            "sidecar version {} is not supported (supported: {SIDECAR_VERSION})",
            sidecar.version
        ))
        .into());
    }
    Ok(sidecar.entries)
}

/// Read the sidecar at open. A bad file is quarantined and gives no entries.
pub(crate) fn load_entries(path: &Path) -> Vec<PersistedEntry> {
    match read_entries(path) {
        Ok(entries) => entries,
        Err(e) => {
            quarantine(path, &e.to_string());
            Vec::new()
        }
    }
}

/// Add or replace `entry` in the sidecar. Entries for other properties stay.
///
/// # Errors
///
/// Returns an error if the file cannot be written.
pub(crate) fn upsert_entry(path: &Path, entry: PersistedEntry) -> Result<()> {
    // Keep a bad file for diagnosis, then write a new one.
    let mut entries = match read_entries(path) {
        Ok(entries) => entries,
        Err(e) => {
            quarantine(path, &e.to_string());
            Vec::new()
        }
    };
    entries.retain(|e| e.property != entry.property);
    entries.push(entry);
    entries.sort_by(|a, b| a.property.cmp(&b.property));
    let sidecar = Sidecar {
        version: SIDECAR_VERSION,
        entries,
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    save_encoded_with_crc(&sidecar, path)
        .map_err(|e| Error::Other(format!("failed to write temporal vector sidecar: {e}")))
}

impl AletheiaDB {
    /// Enable again each temporal vector index that the sidecar records.
    ///
    /// Call this at open, after WAL replay and index load. A failed entry
    /// gives a warning and stays in the sidecar.
    pub(crate) fn restore_temporal_vector_indexes(&self) {
        if let Some(dir) = self.temporal_tiers.spill_dir.as_deref() {
            remove_stale_spill_files(dir);
        }
        let Some(path) = sidecar_path(&self.persistence_config) else {
            return;
        };
        for entry in load_entries(&path) {
            let restored = entry.to_config().and_then(|config| {
                self.enable_temporal_vector_index_impl(entry.property(), config, false)
            });
            if let Err(e) = restored {
                log_warning(&format!(
                    "could not restore the temporal vector index for property '{}': {e}",
                    entry.property()
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests;
