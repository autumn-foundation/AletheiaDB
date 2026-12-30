//! Vector index configs in the `.albk` backup (Issue #3890).
//!
//! `backup` records the config of each vector index and each temporal vector
//! index. After a restore opens the database, it enables each index again and
//! fills it from the restored data. The HNSW files are not in the backup: the
//! vectors are in the node properties, and the history is in the backup.
//!
//! - The backup does not record a config with a custom metric, because it
//!   cannot store a closure. It also does not record a temporal index on that
//!   property.
//! - The restore makes a memory-mapped config an in-memory index. The file
//!   path is on the source host. It can point to a file of the source
//!   database.
//! - The archive can come from an attacker. The restore limits the reserved
//!   capacity, and `enable_vector_index` refuses a property name that is not
//!   one path part. The index grows when necessary.
//! - If an entry fails, the restore logs a warning and continues. The data is
//!   complete, and the caller can enable the index again.

use bitcode::{Decode, Encode};

use crate::core::error::Result;
use crate::db::AletheiaDB;
use crate::db::temporal_vector_sidecar::{PersistedEntry, PersistedHnsw, log_warning};
use crate::index::vector::hnsw::HnswConfig;
use crate::index::vector::{StorageMode, temporal::TemporalVectorConfig};

/// The restore reserves at most `max(MIN_RESTORE_CAPACITY, node count)`.
pub(crate) const MIN_RESTORE_CAPACITY: usize = 1024;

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
    /// Returns true if there are no configs.
    pub(crate) fn is_empty(&self) -> bool {
        self.current.is_empty() && self.temporal.is_empty()
    }
}

/// Make a stored HNSW config safe to use on this host.
///
/// - A memory-mapped file becomes in-memory storage.
/// - The reserved capacity is at most `max(MIN_RESTORE_CAPACITY, nodes)`.
fn for_restore(property: &str, mut hnsw: HnswConfig, nodes: usize) -> HnswConfig {
    if matches!(hnsw.storage, StorageMode::MemoryMapped { .. }) {
        log_warning(&format!(
            "vector index '{property}' used a memory-mapped file; \
             the restore makes it an in-memory index"
        ));
        hnsw.storage = StorageMode::InMemory;
    }
    hnsw.capacity = hnsw.capacity.min(nodes.max(MIN_RESTORE_CAPACITY));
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
        let mut not_stored = Vec::new();
        for info in self.current.list_vector_indexes() {
            let property = info.property_name;
            let Some(hnsw) = self.current.get_hnsw_config_for(&property) else {
                continue; // Another thread removed the index after the list call.
            };
            match PersistedHnsw::new(&hnsw) {
                Some(hnsw) => current.push(VectorIndexEntry { property, hnsw }),
                None => {
                    skipped(&property);
                    not_stored.push(property);
                }
            }
        }
        current.sort_by(|a, b| a.property.cmp(&b.property));

        let mut temporal = Vec::new();
        for property in self.current.list_temporal_vector_indexes() {
            // The restore would make a current-state index that differs from
            // the source. Do not record the temporal index.
            if not_stored.contains(&property) {
                continue;
            }
            let Some(config) = self.current.get_temporal_vector_config_for(&property) else {
                continue; // Another thread removed the index after the list call.
            };
            match PersistedEntry::new(&property, &config) {
                Some(entry) => temporal.push(entry),
                None => skipped(&property),
            }
        }
        temporal.sort_by(|a, b| a.property().cmp(b.property()));

        VectorIndexConfigs { current, temporal }
    }

    /// Fill a current-state index from the current nodes. If it fails, log
    /// a warning and return false.
    fn restore_current_index(&self, property: &str, hnsw: HnswConfig) -> bool {
        match self.current.rebuild_vector_index_skip_bad(property, hnsw) {
            Ok((_, 0)) => true,
            Ok((_, skipped)) => {
                log_warning(&format!(
                    "vector index '{property}': the index did not accept {skipped} vectors; \
                     the restore skipped them"
                ));
                true
            }
            Err(e) => {
                log_warning(&format!(
                    "could not restore the vector index for property '{property}': {e}"
                ));
                false
            }
        }
    }

    /// Enable each index in `configs` and fill it from the data.
    ///
    /// Call this after the restored data is complete (for PITR, after the
    /// replay). The current-state indexes come first, so that a temporal
    /// index uses the current-state index of its property. If an entry
    /// fails, this function logs a warning.
    pub(crate) fn restore_vector_index_configs(&self, configs: &VectorIndexConfigs) {
        let nodes = self.current.node_count();
        for entry in &configs.current {
            match entry.hnsw.to_config() {
                Ok(hnsw) => {
                    let hnsw = for_restore(&entry.property, hnsw, nodes);
                    self.restore_current_index(&entry.property, hnsw);
                }
                Err(e) => log_warning(&format!(
                    "could not restore the vector index for property '{}': {e}",
                    entry.property
                )),
            }
        }
        for entry in &configs.temporal {
            let property = entry.property();
            let mut made_current = false;
            let restored = entry.to_config().and_then(|config| {
                let hnsw = config
                    .hnsw_config
                    .map(|hnsw| for_restore(property, hnsw, nodes));
                // The temporal enable fills a missing current-state index
                // with no skip. Make it here with the skip.
                if let Some(ref hnsw) = hnsw
                    && !self.current.is_vector_index_enabled_for(property)
                {
                    if !self.restore_current_index(property, hnsw.clone()) {
                        return Err(crate::core::error::Error::Other(
                            "the current-state vector index could not be made".to_string(),
                        ));
                    }
                    made_current = true;
                }
                let config = TemporalVectorConfig {
                    hnsw_config: hnsw,
                    ..config
                };
                self.enable_temporal_vector_index(property, config)
            });
            if let Err(e) = restored {
                // Remove the current-state index that only this entry made.
                if made_current {
                    self.current.remove_vector_index(property);
                }
                log_warning(&format!(
                    "could not restore the temporal vector index for property '{property}': {e}"
                ));
            }
        }
        if !configs.is_empty()
            && let Some(ref tracker) = self.persistence_tracker
        {
            tracker.record_mutation(crate::storage::index_persistence::tracker::IndexPart::Vector);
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
        let _saves = manager.lock_saves();
        crate::storage::index_persistence::operations::persist_vector_indexes(
            &self.current,
            manager,
            self.persistence_tracker.as_ref(),
            self.wal.current_lsn().0,
        )
    }
}

#[cfg(test)]
mod tests;
