//! Vector index configs in the `.albk` backup (Issue #3890).
//!
//! `backup` records the config of each vector index and each temporal vector
//! index. After a restore opens the database, it enables each index again and
//! fills it from the restored data. The HNSW files are not in the backup: the
//! vectors are in the node properties, and the history is in the backup.
//!
//! - A config with a custom metric is not stored: a closure cannot be stored.
//! - A memory-mapped config is restored as in-memory. Its file path is for
//!   the source host and can be the file of the source database.
//! - A failed entry gives a warning. The restore continues: the data is
//!   complete, and the caller can enable the index again.

use bitcode::{Decode, Encode};

use crate::core::error::Result;
use crate::db::AletheiaDB;
use crate::db::temporal_vector_sidecar::{PersistedEntry, PersistedHnsw, log_warning};
use crate::index::vector::hnsw::HnswConfig;
use crate::index::vector::{StorageMode, temporal::TemporalVectorConfig};

/// The vector index configs of a database, sorted by property.
#[derive(Debug, Clone, Default, PartialEq, Encode, Decode)]
pub(crate) struct VectorIndexConfigs {
    /// Current-state vector indexes.
    pub(crate) current: Vec<VectorIndexEntry>,
    /// Temporal vector indexes.
    pub(crate) temporal: Vec<PersistedEntry>,
}

/// The config of one current-state vector index.
#[derive(Debug, Clone, PartialEq, Encode, Decode)]
pub(crate) struct VectorIndexEntry {
    property: String,
    hnsw: PersistedHnsw,
}

impl VectorIndexConfigs {
    /// True if there is no config.
    pub(crate) fn is_empty(&self) -> bool {
        self.current.is_empty() && self.temporal.is_empty()
    }
}

/// Use in-memory storage in place of a memory-mapped file.
fn in_memory(property: &str, mut hnsw: HnswConfig) -> HnswConfig {
    if matches!(hnsw.storage, StorageMode::MemoryMapped { .. }) {
        log_warning(&format!(
            "vector index '{property}' used a memory-mapped file; \
             the restore makes it an in-memory index"
        ));
        hnsw.storage = StorageMode::InMemory;
    }
    hnsw
}

impl AletheiaDB {
    /// Get the vector index configs to put in a backup.
    pub(crate) fn export_vector_index_configs(&self) -> VectorIndexConfigs {
        let skipped = |property: &str| {
            log_warning(&format!(
                "vector index '{property}' has a custom metric; \
                 the backup does not record it"
            ));
        };

        let mut current = Vec::new();
        for info in self.current.list_vector_indexes() {
            let property = info.property_name;
            let Some(hnsw) = self.current.get_hnsw_config_for(&property) else {
                continue; // Removed after the list.
            };
            match PersistedHnsw::new(&hnsw) {
                Some(hnsw) => current.push(VectorIndexEntry { property, hnsw }),
                None => skipped(&property),
            }
        }
        current.sort_by(|a, b| a.property.cmp(&b.property));

        let mut temporal = Vec::new();
        for property in self.current.list_temporal_vector_indexes() {
            let Some(config) = self.current.get_temporal_vector_config_for(&property) else {
                continue; // Removed after the list.
            };
            match PersistedEntry::new(&property, &config) {
                Some(entry) => temporal.push(entry),
                None => skipped(&property),
            }
        }
        temporal.sort_by(|a, b| a.property().cmp(b.property()));

        VectorIndexConfigs { current, temporal }
    }

    /// Enable each index in `configs` and fill it from the data.
    ///
    /// Call this after the restored data is complete (for PITR, after the
    /// replay). The current-state indexes come first, so that a temporal
    /// index uses the current-state index of its property. A failed entry
    /// gives a warning.
    pub(crate) fn restore_vector_index_configs(&self, configs: &VectorIndexConfigs) {
        for entry in &configs.current {
            let restored = entry.hnsw.to_config().and_then(|hnsw| {
                self.current.rebuild_vector_index_skip_bad(
                    &entry.property,
                    in_memory(&entry.property, hnsw),
                )
            });
            match restored {
                Ok((_, 0)) => {}
                Ok((_, skipped)) => log_warning(&format!(
                    "vector index '{}': {skipped} vectors were not accepted and were skipped",
                    entry.property
                )),
                Err(e) => log_warning(&format!(
                    "could not restore the vector index for property '{}': {e}",
                    entry.property
                )),
            }
        }
        if !configs.current.is_empty()
            && let Some(ref tracker) = self.persistence_tracker
        {
            tracker.record_vector_mutation();
        }
        for entry in &configs.temporal {
            let restored = entry.to_config().and_then(|config| {
                let config = TemporalVectorConfig {
                    hnsw_config: config
                        .hnsw_config
                        .map(|hnsw| in_memory(entry.property(), hnsw)),
                    ..config
                };
                self.enable_temporal_vector_index(entry.property(), config)
            });
            if let Err(e) = restored {
                log_warning(&format!(
                    "could not restore the temporal vector index for property '{}': {e}",
                    entry.property()
                ));
            }
        }
    }

    /// Write the current-state vector indexes to disk now.
    ///
    /// A durable restore calls this, so that a reopen finds the rebuilt
    /// indexes. A no-op if index persistence is off.
    ///
    /// # Errors
    ///
    /// Returns an error if the index files cannot be written.
    pub(crate) fn persist_vector_indexes_now(&self) -> Result<()> {
        let Some(manager) = self.persistence_manager.as_ref() else {
            return Ok(());
        };
        crate::storage::index_persistence::operations::persist_vector_indexes(
            &self.current,
            manager,
            self.persistence_tracker.as_ref(),
            self.wal.current_lsn().0,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PropertyMapBuilder;
    use crate::index::vector::temporal::{RetentionPolicy, SnapshotStrategy};
    use crate::index::vector::{DistanceMetric, Quantization};
    use std::path::PathBuf;

    fn tuned() -> HnswConfig {
        HnswConfig::new(4, DistanceMetric::Euclidean)
            .with_m(24)
            .with_ef_construction(150)
            .with_ef_search(70)
            .with_capacity(500)
            .with_quantization(Quantization::F16)
    }

    fn entry(property: &str, hnsw: &HnswConfig) -> VectorIndexEntry {
        VectorIndexEntry {
            property: property.to_string(),
            hnsw: PersistedHnsw::new(hnsw).unwrap(),
        }
    }

    #[test]
    fn export_then_restore_keeps_each_config_value() {
        let src = AletheiaDB::new().unwrap();
        let temporal = TemporalVectorConfig {
            snapshot_strategy: SnapshotStrategy::TimeInterval(30),
            retention_policy: RetentionPolicy::KeepN(9),
            max_snapshots: 123,
            full_snapshot_interval: 3,
            hnsw_config: Some(tuned()),
        };
        src.enable_vector_index("b", HnswConfig::new(2, DistanceMetric::Cosine))
            .unwrap();
        src.enable_vector_index("a", tuned()).unwrap();
        src.enable_temporal_vector_index("a", temporal.clone())
            .unwrap();

        let configs = src.export_vector_index_configs();
        let names: Vec<&str> = configs
            .current
            .iter()
            .map(|e| e.property.as_str())
            .collect();
        assert_eq!(names, vec!["a", "b"], "sorted by property");
        assert_eq!(configs.temporal.len(), 1);

        let dst = AletheiaDB::new().unwrap();
        dst.restore_vector_index_configs(&configs);
        assert_eq!(dst.current.get_hnsw_config_for("a"), Some(tuned()));
        assert_eq!(
            dst.current.get_hnsw_config_for("b"),
            Some(HnswConfig::new(2, DistanceMetric::Cosine))
        );
        assert_eq!(
            dst.current.get_temporal_vector_config_for("a"),
            Some(temporal)
        );
    }

    #[test]
    fn empty_database_exports_no_config() {
        let db = AletheiaDB::new().unwrap();
        let configs = db.export_vector_index_configs();
        assert!(configs.is_empty());
        assert_eq!(configs, VectorIndexConfigs::default());
    }

    #[test]
    fn memory_mapped_config_restores_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path: PathBuf = dir.path().join("source.usearch");
        let mut hnsw = tuned();
        hnsw.storage = StorageMode::MemoryMapped { path: path.clone() };
        let temporal = TemporalVectorConfig::default_with_hnsw(hnsw.clone());
        let configs = VectorIndexConfigs {
            current: vec![entry("a", &hnsw)],
            temporal: vec![PersistedEntry::new("a", &temporal).unwrap()],
        };

        let db = AletheiaDB::new().unwrap();
        db.restore_vector_index_configs(&configs);
        let restored = db.current.get_hnsw_config_for("a").unwrap();
        assert_eq!(restored.storage, StorageMode::InMemory);
        let restored = db.current.get_temporal_vector_config_for("a").unwrap();
        assert_eq!(restored.hnsw_config.unwrap().storage, StorageMode::InMemory);
        assert!(!path.exists(), "the source file path is not used");
    }

    #[test]
    fn vector_with_wrong_dimension_is_skipped() {
        let db = AletheiaDB::new().unwrap();
        // No index yet, so both writes are accepted.
        let good = db
            .create_node(
                "N",
                PropertyMapBuilder::new()
                    .insert_vector("e", &[1.0, 0.0])
                    .build(),
            )
            .unwrap();
        db.create_node(
            "N",
            PropertyMapBuilder::new()
                .insert_vector("e", &[1.0, 0.0, 0.0])
                .build(),
        )
        .unwrap();

        let configs = VectorIndexConfigs {
            current: vec![entry("e", &HnswConfig::new(2, DistanceMetric::Cosine))],
            temporal: Vec::new(),
        };
        db.restore_vector_index_configs(&configs);
        let hits = db.search_vectors_in("e", &[1.0, 0.0], 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, good);
    }

    #[test]
    fn failed_entry_does_not_stop_the_others() {
        let configs = VectorIndexConfigs {
            // Zero dimensions fail at enable.
            current: vec![
                entry("bad", &HnswConfig::new(0, DistanceMetric::Cosine)),
                entry("good", &HnswConfig::new(2, DistanceMetric::Cosine)),
            ],
            temporal: vec![
                PersistedEntry::new(
                    "bad",
                    &TemporalVectorConfig {
                        max_snapshots: 0,
                        ..TemporalVectorConfig::default_with_hnsw(HnswConfig::new(
                            2,
                            DistanceMetric::Cosine,
                        ))
                    },
                )
                .unwrap(),
                PersistedEntry::new(
                    "good",
                    &TemporalVectorConfig::default_with_hnsw(HnswConfig::new(
                        2,
                        DistanceMetric::Cosine,
                    )),
                )
                .unwrap(),
            ],
        };
        let db = AletheiaDB::new().unwrap();
        db.restore_vector_index_configs(&configs);
        assert!(db.is_vector_index_enabled_for("good"));
        assert!(!db.is_vector_index_enabled_for("bad"));
        assert_eq!(db.list_temporal_vector_indexes(), vec!["good"]);
    }

    #[test]
    fn persist_now_is_a_no_op_without_persistence() {
        let config = crate::config::AletheiaDBConfig::builder().build();
        let db = AletheiaDB::with_unified_config(config).unwrap();
        assert!(db.persistence_manager.is_none());
        db.persist_vector_indexes_now().unwrap();
    }
}
