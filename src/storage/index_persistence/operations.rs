//! Index Persistence Operations
//!
//! This module coordinates the high-level operations for saving and loading indexes.
//! It serves as the "Controller" for the index persistence layer, orchestrating the interaction
//! between `CurrentStorage`, `HistoricalStorage`, and the disk.
//!
//! # Persistence Strategy
//!
//! Index persistence allows AletheiaDB to restart quickly (fast cold start) without replaying
//! the entire Write-Ahead Log (WAL).
//!
//! The process involves two main phases:
//!
//! 1. **Shutdown Persistence**: When the database shuts down, all in-memory indexes are flushed to disk.
//! 2. **Startup Loading**: On restart, these indexes are memory-mapped or loaded into memory,
//!    reconstructing the database state much faster than WAL replay.
//!
//! # Dependency Order
//!
//! The order of operations is critical due to internal dependencies:
//!
//! 1. **String Interner**: Must be saved/loaded first. All other indexes use `InternedString` IDs.
//! 2. **Graph Index**: Contains the current state (nodes/edges). Defines the max IDs.
//! 3. **Temporal Index**: Contains historical versions. Links back to nodes/edges.
//! 4. **Vector Indexes**: Auxiliary indexes for semantic search.
//! 5. **Manifest**: The final commit record. If present, it guarantees a successful previous save.

use std::sync::Arc;

use parking_lot::RwLock;

use crate::core::GLOBAL_INTERNER;
use crate::core::error::{Result, StorageError};
use crate::core::graph::{Edge, Node};
use crate::core::id::{EdgeId, IdGenerator, NodeId, TxId, VersionId, strip_structural_tag};
use crate::core::temporal::time;
use crate::core::version::VersionMetadata;
use crate::index::temporal::TemporalIndexes;
use crate::storage::current::CurrentStorage;
use crate::storage::historical::HistoricalStorage;
use crate::storage::index_persistence::IndexPersistenceManager;
use crate::storage::snapshot::{CurrentStorageSnapshot, HistoricalStorageSnapshot};
use crate::storage::wal::LSN;
use crate::storage::wal::concurrent_system::ConcurrentWalSystem;

use super::error::IndexPersistenceError;
use super::incremental::{ChangesCopy, IncrementalSaves};
use super::texts::{TextTable, share_texts};
use super::tracker::{IndexPart, PersistenceTracker, SaveMark};

#[cfg(test)]
mod tests;

/// Persist vector indexes to disk.
///
/// This function:
/// 1. Saves the global string interner (required for label/property lookups).
/// 2. Iterates over all active vector indexes.
/// 3. For each index, creates a directory and saves:
///    - `current.usearch`: The native HNSW index.
///    - `meta.idx`: Metadata including dimensions, metric, and configuration.
///    - `mappings.idx`: Mapping between internal `NodeId`s and usearch's `u64` keys.
pub(crate) fn persist_vector_indexes(
    current: &Arc<CurrentStorage>,
    manager: &Arc<IndexPersistenceManager>,
    tracker: Option<&Arc<PersistenceTracker>>,
    current_lsn: u64,
) -> Result<()> {
    use crate::storage::index_persistence::formats::PersistedHnswConfig;
    use crate::storage::index_persistence::vector::{
        new_vector_mappings, new_vector_meta, save_vector_mappings_with_keyring,
        save_vector_meta_with_keyring,
    };

    let mark = tracker.map(|t| t.start_save(IndexPart::Vector));
    let keyring = manager.keyring();

    // Save string interner first (required by all indexes)
    manager.save_string_interner().map_err(|e| {
        StorageError::PersistenceError(format!("Failed to save string interner: {e}"))
    })?;

    // Get list of all vector indexes
    let vector_indexes_info = current.list_vector_indexes();

    // Persist each vector index
    for info in vector_indexes_info {
        let property_name = &info.property_name;

        // Create vector directory
        let vec_path = manager.vector_path(property_name);
        std::fs::create_dir_all(&vec_path).map_err(|e| {
            StorageError::PersistenceError(format!(
                "Failed to create vector index directory for {property_name}: {e}"
            ))
        })?;

        // Get the index, config, vector count, and mappings
        let (index, config, vector_count, id_mappings) = current
            .get_vector_index_for_persistence(property_name)
            .ok_or_else(|| {
                StorageError::PersistenceError(format!(
                    "Failed to get vector index for persistence: {property_name}"
                ))
            })?;

        // Save HNSW index using usearch native format, encrypting the native
        // `current.usearch` file + its `.usearch.mappings` sidecar at rest when
        // a cipher is configured (Issue #481, closes AC #1).
        let usearch_path = vec_path.join("current.usearch");

        crate::storage::index_persistence::vector::save_hnsw_index_with_keyring(
            index.as_ref(),
            &usearch_path,
            keyring.as_ref(),
        )
        .map_err(|e| {
            StorageError::PersistenceError(format!("Failed to save usearch index: {e}"))
        })?;

        // Create and save metadata
        let hnsw_config = PersistedHnswConfig {
            m: config.m as u16,
            ef_construction: config.ef_construction as u16,
            ef_search: config.ef_search as u16,
        };

        let mut vector_meta = new_vector_meta(
            property_name,
            config.dimensions as u32,
            config.metric.to_u8(),
            hnsw_config,
        );

        // Set the actual vector count
        vector_meta.vector_count = vector_count as u64;

        save_vector_meta_with_keyring(&vector_meta, &vec_path.join("meta.idx"), keyring.as_ref())
            .map_err(|e| {
            StorageError::PersistenceError(format!(
                "Failed to save vector metadata for {property_name}: {e}"
            ))
        })?;

        // Create and save mappings
        use crate::storage::index_persistence::formats::VectorMapping;
        let mut vector_mappings = new_vector_mappings();
        vector_mappings.count = id_mappings.len() as u64;
        vector_mappings.mappings = id_mappings
            .into_iter()
            .map(|(node_id, usearch_key)| VectorMapping {
                node_id,
                usearch_key,
            })
            .collect();

        save_vector_mappings_with_keyring(
            &vector_mappings,
            &vec_path.join("mappings.idx"),
            keyring.as_ref(),
        )
        .map_err(|e| {
            StorageError::PersistenceError(format!(
                "Failed to save vector mappings for {property_name}: {e}"
            ))
        })?;
    }

    if let (Some(tracker), Some(mark)) = (tracker, mark) {
        tracker.finish_save(mark, current_lsn);
    }
    Ok(())
}

/// Outcome of [`load_vector_indexes`]: how many per-property vector indexes
/// were restored and how many were skipped because of per-index errors
/// (corrupted or missing files, unknown metric, invalid directory name).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct VectorIndexLoadSummary {
    /// Number of vector indexes successfully loaded and registered.
    pub loaded: usize,
    /// Number of vector index directories skipped due to errors.
    pub skipped: usize,
}

/// A vector index staged in memory, ready to be registered with `CurrentStorage`.
struct LoadedVectorIndex {
    property_name: String,
    index: crate::index::vector::HnswIndex,
    config: crate::index::vector::HnswConfig,
    dimensions: u32,
    /// Vector count recorded in `meta.idx` (may disagree with what was
    /// actually restored, e.g. when `current.usearch` is missing).
    meta_vector_count: u64,
    /// Non-fatal warnings collected during the (parallel) load, emitted
    /// later by the sequential registration phase so logging stays
    /// deterministic.
    warnings: Vec<String>,
}

/// Why a per-property vector index directory was skipped instead of loaded.
struct SkippedVectorIndex {
    /// Directory/property name (lossy if the name is not valid UTF-8).
    property_name: String,
    reason: String,
}

/// Load a single per-property vector index from its directory.
///
/// Returns `Err(SkippedVectorIndex)` (with the skip reason) if the directory
/// does not contain a loadable index: missing/corrupted metadata, unknown
/// distance metric, corrupted HNSW file or mappings (including a mapping key
/// beyond the maximum valid usearch key), or an invalid directory name.
/// Errors here are intentionally non-fatal so one bad index never prevents
/// its siblings from loading — a skipped index can be rebuilt from node
/// properties via [`crate::db::AletheiaDB::rebuild_vector_index`].
///
/// This function performs no logging itself; warnings and skip reasons are
/// reported by the sequential registration phase in [`load_vector_indexes`]
/// so output stays deterministic even though loads run in parallel.
fn load_single_vector_index(
    vec_path: &std::path::Path,
    keyring: Option<&crate::storage::index_persistence::common::IndexKeyring>,
) -> std::result::Result<LoadedVectorIndex, SkippedVectorIndex> {
    use crate::index::vector::{DistanceMetric, HnswConfig, HnswIndex};
    use crate::storage::index_persistence::vector::{
        load_hnsw_index_with_keyring, load_vector_mappings_with_keyring,
        load_vector_meta_with_keyring,
    };

    let skipped = |property_name: &str, reason: String| SkippedVectorIndex {
        property_name: property_name.to_string(),
        reason,
    };

    let property_name = match vec_path.file_name().and_then(|n| n.to_str()) {
        Some(name) => name.to_string(),
        None => {
            return Err(SkippedVectorIndex {
                property_name: vec_path.to_string_lossy().into_owned(),
                reason: "invalid directory name".to_string(),
            });
        }
    };

    // Test-only panic injection. The catch_unwind panic-isolation arm in
    // `load_vector_indexes` is unreachable with well-formed inputs (every
    // parser below returns `Err` instead of panicking), so tests inject a
    // panic via magic directory names to prove a panicking load is isolated
    // to a skip and cannot abort startup or its sibling loads. The three
    // names exercise the three panic-payload downcasts (&str, String, other).
    // Compiled out of production builds entirely.
    #[cfg(test)]
    match property_name.as_str() {
        "__panic_injection_str__" => panic!("injected &str panic (test-only)"),
        "__panic_injection_string__" => {
            panic!("injected String panic for '{property_name}' (test-only)")
        }
        "__panic_injection_other__" => std::panic::panic_any(42_u32),
        _ => {}
    }

    // Load metadata
    let meta_path = vec_path.join("meta.idx");
    if !meta_path.exists() {
        return Err(skipped(&property_name, "metadata not found".to_string()));
    }

    let meta = match load_vector_meta_with_keyring(&meta_path, keyring) {
        Ok(meta) => meta,
        Err(e) => {
            return Err(skipped(
                &property_name,
                format!("failed to load metadata: {e}"),
            ));
        }
    };

    // Convert metric from u8 to DistanceMetric using from_u8()
    let metric = match DistanceMetric::from_u8(meta.metric) {
        Ok(m) => m,
        Err(_) => {
            return Err(skipped(
                &property_name,
                format!("unknown metric {}", meta.metric),
            ));
        }
    };

    // Create config from metadata
    let config = HnswConfig::new(meta.dimensions as usize, metric)
        .with_m(meta.hnsw_config.m as usize)
        .with_ef_construction(meta.hnsw_config.ef_construction as usize)
        .with_ef_search(meta.hnsw_config.ef_search as usize);

    // Load or create index. When the native `current.usearch` file was written
    // encrypted (Issue #481), it is transparently decrypted to a temp file and
    // handed to usearch; a legacy plaintext file loads directly (sniffed).
    let usearch_path = vec_path.join("current.usearch");
    let index_result = if usearch_path.exists() {
        // Load existing index (decrypting first if encrypted at rest)
        load_hnsw_index_with_keyring(&usearch_path, config.clone(), keyring)
    } else {
        // Create new empty index
        HnswIndex::new(config.clone())
    };
    let index = match index_result {
        Ok(index) => index,
        Err(e) => {
            return Err(skipped(
                &property_name,
                format!("failed to load HNSW index: {e}"),
            ));
        }
    };

    // Load mappings and restore them to the index
    let mut warnings = Vec::new();
    let mappings_path = vec_path.join("mappings.idx");
    if mappings_path.exists() {
        let mappings_data = match load_vector_mappings_with_keyring(&mappings_path, keyring) {
            Ok(data) => data,
            Err(e) => {
                return Err(skipped(
                    &property_name,
                    format!("failed to load mappings: {e}"),
                ));
            }
        };

        // Restore ID mappings
        // Note: The usearch index already has the vectors loaded from disk,
        // but we need to restore the NodeId <-> usearch_key mappings
        use crate::core::id::NodeId;
        for mapping in &mappings_data.mappings {
            match NodeId::new(mapping.node_id) {
                Ok(node_id) => {
                    // An out-of-range usearch key means the mappings file is
                    // corrupted: skip the whole index rather than restore a
                    // key that would poison the index's key allocator.
                    if let Err(e) = index.restore_mapping(node_id, mapping.usearch_key) {
                        return Err(skipped(&property_name, format!("corrupted mappings: {e}")));
                    }
                }
                Err(e) => {
                    warnings.push(format!(
                        "Skipping invalid NodeId {} in vector index '{}': {}",
                        mapping.node_id, property_name, e
                    ));
                }
            }
        }
    }

    // An index that a cut save left refuses new vectors. Skip it, so that
    // `rebuild_vector_index` builds a new one.
    if let Err(e) = index.check_mapped() {
        return Err(skipped(&property_name, e.to_string()));
    }

    Ok(LoadedVectorIndex {
        property_name,
        index,
        config,
        dimensions: meta.dimensions,
        meta_vector_count: meta.vector_count,
        warnings,
    })
}

/// Load vector indexes from disk (Issue #451).
///
/// This function:
/// 1. Scans the vector index directory for per-property subdirectories.
/// 2. Loads each property's index **in parallel** (rayon): metadata,
///    mappings, and the HNSW graph via `usearch`.
/// 3. Restores the `NodeId` <-> `u64` key mappings.
/// 4. Registers each index with `CurrentStorage`, making it immediately
///    available for search.
///
/// # Error Isolation
///
/// Errors while loading an individual index (corrupted metadata, HNSW file,
/// or mappings; unknown metric) are logged and that index is skipped — they
/// never abort loading of the remaining indexes. The returned
/// [`VectorIndexLoadSummary`] reports how many indexes loaded vs. were
/// skipped. Only infrastructure failures (the vector directory itself is
/// unreadable) return `Err`.
pub(crate) fn load_vector_indexes(
    current: &Arc<CurrentStorage>,
    manager: &IndexPersistenceManager,
) -> Result<VectorIndexLoadSummary> {
    use rayon::prelude::*;

    // Get vector directory
    let vector_base = manager.indexes_path().join("vector");
    if !vector_base.exists() {
        return Ok(VectorIndexLoadSummary::default()); // No vector indexes to load
    }

    // Collect per-property subdirectories first so the (potentially
    // expensive) HNSW loads can run in parallel afterwards.
    let entries = std::fs::read_dir(&vector_base).map_err(|e| {
        StorageError::PersistenceError(format!("Failed to read vector directory: {e}"))
    })?;

    let mut index_dirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            StorageError::PersistenceError(format!("Failed to read directory entry: {e}"))
        })?;

        let vec_path = entry.path();
        if vec_path.is_dir() {
            index_dirs.push(vec_path);
        }
    }

    // Load every per-property index in parallel. Each load is independent
    // (separate files, separate in-memory structures), so loading scales with
    // the number of vector-indexed properties. A panic inside one load task
    // (e.g. a bug tripped by adversarial file contents) is caught and counted
    // as a skip: all state touched by the task is task-local and the
    // parking_lot locks used by `HnswIndex` do not poison, so unwinding is
    // safe and must not abort startup or kill the sibling loads (rayon would
    // otherwise propagate the panic through `collect`).
    // Clone the index cipher (cheap Arc clone) so each parallel task can decrypt
    // encrypted vector meta/mappings files (Issue #481).
    let keyring = manager.keyring();
    let staged: Vec<std::result::Result<LoadedVectorIndex, SkippedVectorIndex>> = index_dirs
        .par_iter()
        .map(|path| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                load_single_vector_index(path, keyring.as_ref())
            }))
            .unwrap_or_else(|payload| {
                let panic_msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "non-string panic payload".to_string()
                };
                Err(SkippedVectorIndex {
                    property_name: path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.to_string_lossy().into_owned()),
                    reason: format!("panicked during load: {panic_msg}"),
                })
            })
        })
        .collect();

    // Register the successfully loaded indexes sequentially (cheap: a DashMap
    // insert per index). All logging happens here, in directory-scan order,
    // rather than inside the parallel workers, so output is deterministic.
    let mut summary = VectorIndexLoadSummary::default();
    for staged_result in staged {
        match staged_result {
            Ok(loaded) => {
                for warning in &loaded.warnings {
                    eprintln!("Warning: {warning}");
                }
                // Report the number of vectors actually restored, which can
                // legitimately differ from the metadata's count (e.g. when
                // `current.usearch` is missing an empty index is registered).
                use crate::index::vector::VectorIndex;
                let restored_count = loaded.index.len();
                if loaded.meta_vector_count > 0 && restored_count == 0 {
                    eprintln!(
                        "Warning: vector index '{}' metadata records {} vectors but 0 were \
                         restored (current.usearch missing or empty); the index was registered \
                         empty — rebuild it from node properties via rebuild_vector_index to \
                         restore searchability",
                        loaded.property_name, loaded.meta_vector_count
                    );
                }
                current.register_vector_index(&loaded.property_name, loaded.index, loaded.config);
                eprintln!(
                    "✓ Loaded vector index '{}': {} dimensions, {} vectors",
                    loaded.property_name, loaded.dimensions, restored_count
                );
                summary.loaded += 1;
            }
            Err(skipped) => {
                eprintln!(
                    "Warning: Skipping vector index '{}': {}",
                    skipped.property_name, skipped.reason
                );
                summary.skipped += 1;
            }
        }
    }

    Ok(summary)
}

/// Persist graph index to disk.
///
/// This function saves the current state of the graph (nodes and edges) to a compact binary format.
///
/// Steps:
/// 1. Serialize all nodes and edges, including their properties and versions.
/// 2. Export CSR (Compressed Sparse Row) adjacency lists for fast graph traversal.
/// 3. Save the string interner (updated with any new strings encountered during serialization).
/// 4. Write everything to `adjacency.idx` in the graph directory.
///
/// This ensures that on restart, the graph structure can be reloaded 6-30x faster than
/// replaying the Write-Ahead Log (WAL).
///
/// # Examples
///
/// ```ignore
/// use aletheiadb::storage::index_persistence::operations::persist_graph_index;
///
/// // Example of persisting the graph (Internal API)
/// let (nodes, edges) = persist_graph_index(
///     &current_storage,
///     &manager,
///     Some(&tracker),
///     current_lsn
/// ).unwrap();
/// println!("Persisted {} nodes and {} edges", nodes, edges);
/// ```
pub(crate) fn persist_graph_index(
    current: &Arc<CurrentStorage>,
    manager: &Arc<IndexPersistenceManager>,
    tracker: Option<&Arc<PersistenceTracker>>,
    current_lsn: u64,
) -> Result<(u64, u64)> {
    use crate::storage::index_persistence::graph::{
        new_graph_index_data, persist_property_map_in, save_graph_index_with_keyring,
    };
    use crate::storage::index_persistence::{PersistedEdge, PersistedNode};

    let mark = tracker.map(|t| t.start_save(IndexPart::Graph));
    let mut graph_data = new_graph_index_data();
    let mut texts = TextTable::default();

    // Stream all nodes without collecting into intermediate Vec (prevents OOM on large graphs)
    for node in current.all_nodes() {
        let properties = persist_property_map_in(&node.properties, &mut texts)
            .map_err(|e| e.into_persist_storage_error("Failed to persist node properties"))?;

        graph_data.nodes.push(PersistedNode {
            id: node.id.as_u64(),
            label_idx: node.label.as_u32(),
            version_id: node.current_version.as_u64(),
            properties,
        });
    }
    graph_data.node_count = graph_data.nodes.len() as u64;

    // Stream all edges without collecting into intermediate Vec (prevents OOM on large graphs)
    for edge in current.all_edges() {
        let properties = persist_property_map_in(&edge.properties, &mut texts)
            .map_err(|e| e.into_persist_storage_error("Failed to persist edge properties"))?;

        graph_data.edges.push(PersistedEdge {
            id: edge.id.as_u64(),
            source_id: edge.source.as_u64(),
            target_id: edge.target.as_u64(),
            label_idx: edge.label.as_u32(),
            version_id: edge.current_version.as_u64(),
            properties,
        });
    }
    graph_data.edge_count = graph_data.edges.len() as u64;
    graph_data.texts = texts.into_file();

    // Export CSR adjacency structures for fast loading.
    //
    // As ONE compaction-consistent pair (Issue #3810): the outgoing and
    // incoming indexes are compacted independently by the background
    // maintenance worker, so two separate exports can capture an edge in one
    // direction's CSR and not the other's, and the restore path would then
    // either duplicate it in one direction's adjacency or lose it there.
    let (
        (outgoing_node_ids, outgoing_offsets, outgoing_neighbors),
        (incoming_node_ids, incoming_offsets, incoming_neighbors),
    ) = current.export_csr_pair();

    graph_data.outgoing_node_ids = outgoing_node_ids;
    graph_data.outgoing_offsets = outgoing_offsets;
    graph_data.outgoing_neighbors = outgoing_neighbors;
    graph_data.incoming_node_ids = incoming_node_ids;
    graph_data.incoming_offsets = incoming_offsets;
    graph_data.incoming_neighbors = incoming_neighbors;

    // Persist string interner AFTER graph conversion, so that it has each
    // label and property key that the graph data references.
    manager.save_string_interner().map_err(|e| {
        StorageError::PersistenceError(format!("Failed to save string interner: {e}"))
    })?;

    // Save to disk
    let graph_path = manager.graph_path().join("adjacency.idx");

    std::fs::create_dir_all(manager.graph_path()).map_err(|e| {
        StorageError::PersistenceError(format!("Failed to create graph directory: {e}"))
    })?;

    // Index files store file ids, never live ids (Issue #4021).
    manager
        .live_to_file_remap()
        .map_err(|e| StorageError::PersistenceError(format!("Failed to map interner ids: {e}")))?
        .remap_graph_index_data(&mut graph_data);
    save_graph_index_with_keyring(&graph_data, &graph_path, manager.keyring().as_ref())
        .map_err(|e| StorageError::PersistenceError(format!("Failed to save graph index: {e}")))?;

    if let (Some(tracker), Some(mark)) = (tracker, mark) {
        tracker.finish_save(mark, current_lsn);
        tracker.update_last_persisted_counts(graph_data.node_count, graph_data.edge_count);
    }
    Ok((graph_data.node_count, graph_data.edge_count))
}

/// Persist the graph index from a pre-captured [`CurrentStorageSnapshot`]
/// (lost-write persist race fix — coherent snapshot).
///
/// This is the snapshot-based counterpart of [`persist_graph_index`], used by
/// [`crate::db::AletheiaDB::persist_indexes`] so the graph, temporal, and
/// manifest-LSN captures are ONE atomic observation (taken under the coherence
/// barrier) instead of three independent live scans that can observe different
/// instants (which previously restored e.g. 85 graph nodes against 86 temporal
/// versions). Serialization runs OFF-LOCK from the immutable snapshot, exactly
/// like the checkpoint / backup paths.
///
/// Unlike the live scan, no CSR adjacency arrays are exported here (a snapshot
/// carries nodes + edges, not the live adjacency index); the loader rebuilds
/// adjacency from the persisted edges via `compact_adjacency()` when the CSR
/// arrays are absent, matching the checkpoint path's on-disk shape exactly.
pub(crate) fn persist_graph_index_from_snapshot(
    &GraphCopy { ref snapshot, mark }: &GraphCopy,
    manager: &Arc<IndexPersistenceManager>,
    tracker: Option<&Arc<PersistenceTracker>>,
    current_lsn: u64,
) -> Result<(u64, u64)> {
    use crate::storage::index_persistence::graph::{
        extract_graph_data_from_snapshot, save_graph_index_with_keyring,
    };

    // Extract nodes/edges from the coherent snapshot. This precedes the interner
    // save below, as in `persist_graph_index`.
    let mut graph_data = extract_graph_data_from_snapshot(snapshot)
        .map_err(|e| e.into_persist_storage_error("Failed to extract graph snapshot"))?;

    manager.save_string_interner().map_err(|e| {
        StorageError::PersistenceError(format!("Failed to save string interner: {e}"))
    })?;

    let graph_path = manager.graph_path().join("adjacency.idx");
    std::fs::create_dir_all(manager.graph_path()).map_err(|e| {
        StorageError::PersistenceError(format!("Failed to create graph directory: {e}"))
    })?;
    // Route through the same at-rest encryption path as the live `persist_graph_index`
    // (Issue #3564): when a cipher is configured the snapshot-persisted file MUST be
    // encrypted, not plaintext, or the coherent-snapshot path would be a security
    // regression vs the live path.
    // Index files store file ids, never live ids (Issue #4021).
    manager
        .live_to_file_remap()
        .map_err(|e| StorageError::PersistenceError(format!("Failed to map interner ids: {e}")))?
        .remap_graph_index_data(&mut graph_data);
    save_graph_index_with_keyring(&graph_data, &graph_path, manager.keyring().as_ref())
        .map_err(|e| StorageError::PersistenceError(format!("Failed to save graph index: {e}")))?;

    if let (Some(tracker), Some(mark)) = (tracker, mark) {
        tracker.finish_save(mark, current_lsn);
        tracker.update_last_persisted_counts(graph_data.node_count, graph_data.edge_count);
    }
    Ok((graph_data.node_count, graph_data.edge_count))
}

/// A copy of the current state and of the history, for a save.
///
/// Making it needs the locks. Converting and writing it does not, so writers
/// wait only for the copy.
pub(crate) struct StateCopy {
    /// The current nodes and edges, if asked for.
    pub(crate) graph: Option<GraphCopy>,
    /// The version history, if asked for.
    pub(crate) history: Option<HistoryCopy>,
    /// What changed, in place of the other two, with incremental saves.
    pub(crate) changes: Option<ChangesCopy>,
}

/// A copy of the current state, and the changes that it covers.
pub(crate) struct GraphCopy {
    pub(crate) snapshot: CurrentStorageSnapshot,
    pub(crate) mark: Option<SaveMark>,
}

/// A copy of the history, and the changes that it covers.
pub(crate) struct HistoryCopy {
    pub(crate) snapshot: HistoricalStorageSnapshot,
    pub(crate) mark: Option<SaveMark>,
}

/// Copy the current state, the history, or both at one instant.
///
/// `lsn` must be the applied watermark, read before this call: then the copy
/// has every write below it. With `incremental`, the copy has only what changed
/// since the last save, of both. `check` runs under the history lock, before the
/// copy. It must refuse while the divergence fence is set (Issue #3799): a
/// failed apply sets the fence under `historical.write()`, so the check sees
/// each failure that the copy could contain.
///
/// # Lock order
///
/// `historical` and then `snapshot_lock`, as a commit takes them.
///
/// # Errors
///
/// Returns the error of `check`.
pub(crate) fn copy_state(
    current: &CurrentStorage,
    historical: &RwLock<HistoricalStorage>,
    tracker: Option<&PersistenceTracker>,
    lsn: u64,
    (graph, history): (bool, bool),
    incremental: Option<&IncrementalSaves>,
    check: impl FnOnce() -> Result<()>,
) -> Result<StateCopy> {
    if let Some(incremental) = incremental {
        let guard = historical.write();
        check()?;
        return Ok(StateCopy {
            graph: None,
            history: None,
            changes: Some(incremental.copy(current, guard, tracker)?),
        });
    }
    let start = |part| tracker.map(|t| t.start_save(part));
    let guard = historical.read();
    check()?;
    let graph = graph.then(|| {
        let mark = start(IndexPart::Graph);
        let _commits = current.snapshot_lock.write();
        let snapshot = current.create_snapshot(LSN(lsn));
        GraphCopy { snapshot, mark }
    });
    let history = history.then(|| HistoryCopy {
        mark: start(IndexPart::Temporal),
        snapshot: guard.create_snapshot(LSN(lsn)),
    });
    Ok(StateCopy {
        graph,
        history,
        changes: None,
    })
}

/// Persist temporal index to disk.
///
/// Copies the version history under the read lock of `historical`, and then
/// converts and writes the copy to `versions.idx` with no lock held.
pub(crate) fn persist_temporal_index(
    historical: &Arc<RwLock<HistoricalStorage>>,
    manager: &Arc<IndexPersistenceManager>,
    tracker: &Arc<PersistenceTracker>,
    current_lsn: u64,
) -> Result<()> {
    let copy = {
        let guard = historical.read();
        HistoryCopy {
            mark: Some(tracker.start_save(IndexPart::Temporal)),
            snapshot: guard.create_snapshot(LSN(current_lsn)),
        }
    };
    persist_temporal_index_from_snapshot(&copy, historical, manager, Some(tracker), current_lsn)
}

/// Reconstruct the full property state of the version PRECEDING `version`,
/// using only versions captured in `by_id` (lost-write persist race fix —
/// coherent snapshot). Mirrors the checkpoint path's helper of the same intent.
///
/// Walks `prev_version` links back to the nearest anchor within the snapshot,
/// then re-applies the intervening deltas oldest-first. Fails (rather than
/// persisting a silently-lossy entry) if the chain leaves the snapshot or
/// carries no anchor. Only invoked for the rare sparse-vector-delta case.
fn reconstruct_node_base_from_snapshot(
    by_id: &std::collections::HashMap<VersionId, Arc<crate::core::version::NodeVersion>>,
    version: &crate::core::version::NodeVersion,
) -> Result<crate::core::property::PropertyMap> {
    use crate::core::version::VersionData;
    let err = |reason: String| StorageError::PersistenceError(reason);

    let mut chain: Vec<&Arc<crate::core::version::NodeVersion>> = Vec::new();
    let mut cur = version.prev_version;
    while let Some(vid) = cur {
        if chain.len() >= crate::storage::historical::MAX_RECONSTRUCTION_DEPTH {
            return Err(err(format!(
                "Version chain for node {} exceeds max reconstruction depth while \
                 materializing sparse vector deltas",
                version.node_id
            ))
            .into());
        }
        let v = by_id.get(&vid).ok_or_else(|| {
            err(format!(
                "Cannot materialize sparse vector delta for node version {}: base version \
                 {} is not in the persistence snapshot (cold-migrated?)",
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
            return Err(err(format!(
                "Cannot materialize sparse vector delta for node version {}: no anchor in chain",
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

/// Edge mirror of [`reconstruct_node_base_from_snapshot`].
fn reconstruct_edge_base_from_snapshot(
    by_id: &std::collections::HashMap<VersionId, Arc<crate::core::version::EdgeVersion>>,
    version: &crate::core::version::EdgeVersion,
) -> Result<crate::core::property::PropertyMap> {
    use crate::core::version::VersionData;
    let err = |reason: String| StorageError::PersistenceError(reason);

    let mut chain: Vec<&Arc<crate::core::version::EdgeVersion>> = Vec::new();
    let mut cur = version.prev_version;
    while let Some(vid) = cur {
        if chain.len() >= crate::storage::historical::MAX_RECONSTRUCTION_DEPTH {
            return Err(err(format!(
                "Version chain for edge {} exceeds max reconstruction depth while \
                 materializing sparse vector deltas",
                version.edge_id
            ))
            .into());
        }
        let v = by_id.get(&vid).ok_or_else(|| {
            err(format!(
                "Cannot materialize sparse vector delta for edge version {}: base version \
                 {} is not in the persistence snapshot (cold-migrated?)",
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
            return Err(err(format!(
                "Cannot materialize sparse vector delta for edge version {}: no anchor in chain",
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

/// Persist the temporal index from a pre-captured [`HistoricalStorageSnapshot`]
/// (lost-write persist race fix — coherent snapshot).
///
/// The snapshot-based counterpart of [`persist_temporal_index`], producing the
/// byte-identical on-disk shape (only `node_versions`/`edge_versions` are read
/// back by the loader; anchors are identified by `version_type` in the entries)
/// but serializing OFF-LOCK from an immutable snapshot taken under the same
/// coherence barrier as the graph snapshot, so both reflect the same applied
/// set at the same manifest LSN.
pub(crate) fn persist_temporal_index_from_snapshot(
    &HistoryCopy { ref snapshot, mark }: &HistoryCopy,
    historical: &RwLock<HistoricalStorage>,
    manager: &Arc<IndexPersistenceManager>,
    tracker: Option<&Arc<PersistenceTracker>>,
    current_lsn: u64,
) -> Result<()> {
    use crate::storage::index_persistence::temporal::{
        convert_edge_version_in, convert_node_version_in, materialize_version_data_for_persistence,
        needs_sparse_vector_materialization, new_temporal_index_data,
        save_temporal_index_with_keyring,
    };

    // Build id->version maps only when a sparse-vector delta is actually present
    // (the common case pays only the detection scan), so their base state can be
    // reconstructed within the snapshot.
    let node_by_id: std::collections::HashMap<VersionId, Arc<crate::core::version::NodeVersion>> =
        if snapshot
            .iter_node_versions()
            .any(|v| needs_sparse_vector_materialization(&v.data))
        {
            snapshot.iter_node_versions().map(|v| (v.id, v)).collect()
        } else {
            std::collections::HashMap::new()
        };
    let edge_by_id: std::collections::HashMap<VersionId, Arc<crate::core::version::EdgeVersion>> =
        if snapshot
            .iter_edge_versions()
            .any(|v| needs_sparse_vector_materialization(&v.data))
        {
            snapshot.iter_edge_versions().map(|v| (v.id, v)).collect()
        } else {
            std::collections::HashMap::new()
        };

    let mut texts = TextTable::default();
    let mut node_versions = Vec::with_capacity(snapshot.node_version_count());
    for version_arc in snapshot.iter_node_versions() {
        let version = &*version_arc;
        let entry = if needs_sparse_vector_materialization(&version.data) {
            // Part of the chain can be in the cold tier, and then the
            // copy does not have it.
            let base = match reconstruct_node_base_from_snapshot(&node_by_id, version) {
                Ok(base) => base,
                Err(e) => version
                    .prev_version
                    .and_then(|prev| {
                        let guard = historical.read();
                        guard.reconstruct_node_properties(prev).ok()
                    })
                    .ok_or(e)?,
            };
            let mut persisted = version.clone();
            persisted.data = materialize_version_data_for_persistence(&version.data, &base)
                .map_err(|e| {
                    StorageError::PersistenceError(format!(
                        "Failed to materialize node version {}: {}",
                        version.id.as_u64(),
                        e
                    ))
                })?;
            convert_node_version_in(&persisted, &mut texts)
        } else {
            convert_node_version_in(version, &mut texts)
        }
        // Preserve a structured interner-capacity signal: the background worker
        // must classify it as deterministic (suspend), not transient. Every
        // other conversion failure keeps the contextual wrap.
        .map_err(|e| {
            e.into_persist_storage_error(&format!(
                "Failed to convert node version {}",
                version.id.as_u64()
            ))
        })?;
        node_versions.push(entry);
    }

    let mut edge_versions = Vec::with_capacity(snapshot.edge_version_count());
    for version_arc in snapshot.iter_edge_versions() {
        let version = &*version_arc;
        let entry = if needs_sparse_vector_materialization(&version.data) {
            // Part of the chain can be in the cold tier, and then the
            // copy does not have it.
            let base = match reconstruct_edge_base_from_snapshot(&edge_by_id, version) {
                Ok(base) => base,
                Err(e) => version
                    .prev_version
                    .and_then(|prev| {
                        let guard = historical.read();
                        guard.reconstruct_edge_properties(prev).ok()
                    })
                    .ok_or(e)?,
            };
            let mut persisted = version.clone();
            persisted.data = materialize_version_data_for_persistence(&version.data, &base)
                .map_err(|e| {
                    StorageError::PersistenceError(format!(
                        "Failed to materialize edge version {}: {}",
                        version.id.as_u64(),
                        e
                    ))
                })?;
            convert_edge_version_in(&persisted, &mut texts)
        } else {
            convert_edge_version_in(version, &mut texts)
        }
        // Preserve a structured interner-capacity signal (configurable interner
        // cap), same rationale as the node-version path above.
        .map_err(|e| {
            e.into_persist_storage_error(&format!(
                "Failed to convert edge version {}",
                version.id.as_u64()
            ))
        })?;
        edge_versions.push(entry);
    }

    let mut temporal_data = new_temporal_index_data();
    temporal_data.node_versions = node_versions;
    temporal_data.edge_versions = edge_versions;
    temporal_data.texts = texts.into_file();

    // Persist string interner AFTER converting temporal data, as above.
    manager.save_string_interner().map_err(|e| {
        StorageError::PersistenceError(format!("Failed to save string interner: {e}"))
    })?;

    let temporal_path = manager.indexes_path().join("temporal").join("versions.idx");
    // Route through the same at-rest encryption path as the live `persist_temporal_index`
    // (Issue #3564): when a cipher is configured the snapshot-persisted file MUST be
    // encrypted, not plaintext.
    // Index files store file ids, never live ids (Issue #4021).
    manager
        .live_to_file_remap()
        .map_err(|e| StorageError::PersistenceError(format!("Failed to map interner ids: {e}")))?
        .remap_temporal_index_data(&mut temporal_data);
    save_temporal_index_with_keyring(&temporal_data, &temporal_path, manager.keyring().as_ref())
        .map_err(|e| {
            StorageError::PersistenceError(format!("Failed to save temporal index: {e}"))
        })?;

    if let (Some(tracker), Some(mark)) = (tracker, mark) {
        tracker.set_saved_versions(snapshot.node_version_count(), snapshot.edge_version_count());
        tracker.finish_save(mark, current_lsn);
    }
    Ok(())
}

/// Persist string interner to disk.
///
/// Writes the global string interner state so that `InternedString` IDs can be accurately
/// resolved across restarts. This must be the first index loaded on startup.
pub(crate) fn persist_string_interner(
    manager: &Arc<IndexPersistenceManager>,
    tracker: &Arc<PersistenceTracker>,
    current_lsn: u64,
) -> Result<u64> {
    let mark = tracker.start_save(IndexPart::Strings);
    // Use the EXACT number of strings the save actually wrote for the manifest
    // count, not a later `GLOBAL_INTERNER.len()` sample that can race a
    // concurrent writer interning more strings between the write and the read
    // (configurable interner cap fix).
    let count = manager.save_string_interner().map_err(|e| {
        StorageError::PersistenceError(format!("Failed to save string interner: {e}"))
    })?;

    tracker.finish_save(mark, current_lsn);
    tracker.update_last_persisted_string_count(count);
    Ok(count)
}

/// Persist temporal adjacency index to disk.
///
/// Saves the temporal adjacency index which allows fast temporal edge traversal.
/// If the index is not enabled or empty, this does nothing.
pub(crate) fn persist_temporal_adjacency_index(
    historical: &Arc<RwLock<HistoricalStorage>>,
    manager: &Arc<IndexPersistenceManager>,
) -> Result<()> {
    use crate::storage::index_persistence::temporal_adjacency::save_temporal_adjacency_index_with_keyring;

    // Get the temporal adjacency index from historical storage
    let historical_read = historical.read();
    if let Some(adj_index) = historical_read.get_temporal_adjacency_index() {
        // Index files store file ids, never live ids (Issue #4021).
        let to_file = manager.live_to_file_remap().map_err(|e| {
            StorageError::PersistenceError(format!("Failed to map interner ids: {e}"))
        })?;
        save_temporal_adjacency_index_with_keyring(
            adj_index,
            manager.base_path(),
            manager.keyring().as_ref(),
            &to_file,
        )
        .map_err(|e| {
            StorageError::PersistenceError(format!("Failed to save temporal adjacency index: {e}"))
        })?;
    }

    Ok(())
}

/// Persist all indexes on shutdown.
///
/// This is the master function for clean shutdown persistence. It ensures that all
/// indexes are flushed to disk in the correct order, creating a consistent snapshot.
///
/// # Workflow
/// 1. Persist String Interner (basic vocabulary)
/// 2. Persist Graph Index (current nodes/edges)
/// 3. Persist Temporal Index (historical versions)
/// 4. Persist Temporal Adjacency (if enabled)
/// 5. Persist Vector Indexes (semantic search)
/// 6. Save Manifest (commit point)
///
/// # Manifest
/// The manifest is written last. On startup, we first check for a valid manifest.
/// If it exists and matches the WAL LSN, we know the shutdown was clean and we can
/// safely load the indexes.
pub(crate) fn persist_all_indexes(
    current: &Arc<CurrentStorage>,
    historical: &Arc<RwLock<HistoricalStorage>>,
    temporal_indexes: &Arc<TemporalIndexes>,
    wal: &Arc<ConcurrentWalSystem>,
    manager: &Arc<IndexPersistenceManager>,
    tracker: &Arc<PersistenceTracker>,
) -> Result<()> {
    persist_all_indexes_at_lsn(
        current,
        historical,
        temporal_indexes,
        manager,
        tracker,
        tracker.lsn_to_record(wal.current_lsn().0),
    )
}

/// Persist all indexes, stamping the manifest (and every component's tracked
/// LSN) with an explicit `manifest_lsn` rather than the local WAL's current
/// LSN.
///
/// This is the seam the replication engine (Issue #3355, Slice B) uses: a
/// replica applies entries from a PRIMARY's independent LSN space and never
/// appends that data to its own local WAL, so `wal.current_lsn()` (which
/// [`persist_all_indexes`] uses) would stamp the manifest with the wrong
/// coordinate. Passing the replica's `applied_lsn` here instead means a
/// restarted replica resumes fetching from the correct primary LSN (see
/// [`load_indexes_startup`]'s returned `manifest.lsn`).
///
/// Identical to [`persist_all_indexes`] in every other respect (same
/// component order, same best-effort error handling, same manifest shape).
pub(crate) fn persist_all_indexes_at_lsn(
    current: &Arc<CurrentStorage>,
    historical: &Arc<RwLock<HistoricalStorage>>,
    _temporal_indexes: &Arc<TemporalIndexes>,
    manager: &Arc<IndexPersistenceManager>,
    tracker: &Arc<PersistenceTracker>,
    current_lsn: u64,
) -> Result<()> {
    // Persist all indexes - log errors but continue with remaining indexes
    if let Err(e) = persist_string_interner(manager, tracker, current_lsn) {
        eprintln!("Failed to persist string interner: {e}");
    }
    if let Some(incremental) = manager.incremental() {
        let wanted = (true, true);
        let saved = copy_state(
            current,
            historical,
            Some(tracker),
            current_lsn,
            wanted,
            Some(&incremental),
            || Ok(()),
        )
        .and_then(|copy| match &copy.changes {
            Some(changes) => incremental.save(changes, Some(tracker), current_lsn),
            None => Ok(()),
        });
        if let Err(e) = saved {
            eprintln!("Failed to persist the changes: {e}");
        }
    } else {
        let graph = persist_graph_index(current, manager, Some(tracker), current_lsn);
        if let Err(e) = &graph {
            eprintln!("Failed to persist graph index: {e}");
        }
        let history = persist_temporal_index(historical, manager, tracker, current_lsn);
        if let Err(e) = &history {
            eprintln!("Failed to persist temporal index: {e}");
        }
        if let Err(e) = persist_temporal_adjacency_index(historical, manager) {
            eprintln!("Failed to persist temporal adjacency index: {e}");
        }
        if !manager.allows_partial_saves() {
            // The sorted files stay the valid ones unless both are written.
            graph?;
            history?;
            manager.finish_leaving()?;
        }
    }
    if let Err(e) = persist_vector_indexes(current, manager, Some(tracker), current_lsn) {
        eprintln!("Failed to persist vector indexes: {e}");
    }

    // Save manifest
    use crate::storage::index_persistence::formats::{
        GraphIndexManifestEntry, IndexManifest, StringInternerManifestEntry,
        TemporalAdjacencyIndexManifestEntry,
    };

    // Use safe LSN from tracker (min of all components)
    // On full persist, this should theoretically equal current_lsn if all succeeded.
    // If some failed, we fallback to the safe LSN.
    let safe_lsn = tracker.get_safe_manifest_lsn();
    let mut manifest = IndexManifest::new(safe_lsn);

    // Add string interner entry
    let string_count = tracker.get_last_persisted_string_count();
    manifest.string_interner = Some(StringInternerManifestEntry {
        interner_file: "strings/interner.idx".to_string(),
        string_count,
    });

    // Add graph index entry if we have nodes/edges
    // Use tracker counts to ensure we only point to what was actually persisted
    let node_count = tracker.get_last_persisted_node_count();
    let edge_count = tracker.get_last_persisted_edge_count();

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

    manager
        .save_manifest(&manifest)
        .map_err(|e| StorageError::PersistenceError(format!("Failed to save manifest: {e}")))?;

    Ok(())
}

/// What [`load_indexes_startup`] loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoadedSnapshot {
    /// The LSN of the manifest.
    pub(crate) lsn: u64,
    /// Whether every file loaded in full, so that memory and disk agree.
    pub(crate) complete: bool,
    /// The current state and the history were read in full. Every other index
    /// file can be made again from these.
    pub(crate) records_loaded: bool,
}

/// Load all indexes on startup.
///
/// This function coordinates the restoration of the entire database state from persisted indexes.
/// It follows a specific dependency order:
///
/// 1. **String Interner**: Loaded first so that `InternedString` IDs in subsequent indexes can be resolved.
/// 2. **Graph Index**: Restores the current state (nodes, edges, properties).
/// 3. **ID Generators**: Initialized from the maximum IDs found in the graph index AND the
///    temporal index (step 4) to prevent collisions — deleted entities survive only in the
///    temporal index, and their ids must never be reissued (PR #3428 review).
/// 4. **Temporal Index**: Restores historical versions into `HistoricalStorage`.
/// 5. **Vector Indexes**: Rebuilds HNSW indexes and attaches them to the graph.
/// 6. **Adjacency Index**: Restores optimized graph traversal structures (CSR).
///
/// # Error Handling
///
/// This function is designed to be **best-effort**. It swallows most errors
/// (logging them as warnings) to allow the database to start up even if
/// some indexes are corrupted or missing, typically by falling back to an
/// empty state for the corrupted component.
///
/// # Errors
///
/// Returns an error if the version history decodes but does not restore, for
/// example when two versions have one id (Issue #4072).
pub(crate) fn load_indexes_startup(
    manager: &IndexPersistenceManager,
    current: &Arc<CurrentStorage>,
    historical: &Arc<RwLock<HistoricalStorage>>,
    node_id_gen: &Arc<IdGenerator>,
    edge_id_gen: &Arc<IdGenerator>,
    version_id_gen: &Arc<IdGenerator>,
) -> Result<Option<LoadedSnapshot>> {
    // Try to load manifest and string interner, but don't fail if manifest doesn't exist yet
    // (manifest is only saved on shutdown, not during background persistence)
    // Issue #3490: obtain the file-id -> live-id remap alongside the manifest.
    // Before this runs, the process-global GLOBAL_INTERNER is generally already
    // populated at ids unrelated to the saved interner file: WAL bootstrap
    // deserialization (`wal.read_from` in db::config) interns every property KEY
    // decoded by `PropertyMap::deserialize`, and the interner is a process-wide
    // singleton shared across instances/opens. Re-interning the saved strings
    // therefore assigns them DIFFERENT live ids than their saved file positions,
    // so persisted interner ids must be translated through this remap before
    // being resolved against the live interner. When no interner/manifest could
    // be loaded, we fall back to an identity remap (ids pass through unchanged),
    // reproducing the pre-#3490 behavior for that path.
    let (manifest_lsn, interner_remap) = match manager.load_manifest_and_strings_with_remap() {
        Ok((manifest, remap)) => (Some(manifest.lsn), remap), // Successfully loaded
        // The log no longer has what these files hold. An open without them
        // loses it, and the next save makes that final (ADR-0095).
        Err(e @ IndexPersistenceError::UnsupportedVersion { .. }) => {
            return Err(StorageError::PersistenceError(format!(
                "A newer version of AletheiaDB wrote these index files: {e}"
            ))
            .into());
        }
        Err(e) => {
            if !e.is_not_found() {
                eprintln!("Warning: Failed to load manifest: {e}");
            }
            (
                None,
                crate::storage::index_persistence::strings::InternerRemap::identity(),
            )
        }
    };

    // Whether each index file on disk went through the remap.
    let mut all_loaded = true;
    // Whether the state in memory has everything that the files have.
    let mut complete = true;
    // The history shares the text of the current state.
    let mut graph_texts = Vec::new();

    // Try to restore graph data even if manifest loading failed
    let graph_path = manager.graph_path().join("adjacency.idx");
    let sorted = manager
        .load_sorted_files()
        .map_err(|e| StorageError::PersistenceError(format!("Failed to load sorted files: {e}")))?;
    let from_sorted = sorted.is_some();
    // A crash before the first manifest. The log still has everything then, and
    // a replay of what the files have changes nothing.
    let manifest_lsn = manifest_lsn.or(from_sorted.then_some(0));
    let (sorted_graph, sorted_history) =
        sorted.map(|loaded| (loaded.graph, loaded.history)).unzip();
    if from_sorted || graph_path.exists() {
        use crate::storage::index_persistence::graph::{
            load_graph_index_with_keyring, restore_property_map_from,
        };

        let graph_file = match sorted_graph {
            Some(graph_data) => Ok(graph_data),
            None => load_graph_index_with_keyring(&graph_path, manager.keyring().as_ref()),
        };
        match graph_file {
            Ok(mut graph_data) => {
                // Issue #3490: translate persisted (file-space) interner ids
                // (node/edge labels, property keys, and string property values)
                // to live interner ids before any of the resolution sites below
                // touch them. A no-op for an identity remap.
                // Sorted files give live ids.
                if !from_sorted {
                    interner_remap.remap_graph_index_data(&mut graph_data);
                }
                graph_texts = std::mem::take(&mut graph_data.texts);
                let current_time = time::now();
                let mut max_node_id = 0u64;
                let mut max_edge_id = 0u64;

                // Track restoration statistics
                let total_nodes = graph_data.nodes.len();
                let total_edges = graph_data.edges.len();
                let mut nodes_loaded = 0usize;
                let mut edges_loaded = 0usize;
                let mut nodes_failed_label = 0usize;
                let mut nodes_failed_properties = 0usize;
                let mut nodes_failed_version = 0usize;
                let mut edges_failed_label = 0usize;
                let mut edges_failed_properties = 0usize;
                let mut edges_failed_version = 0usize;

                // Calculate the maximum IDs before you insert entities. This
                // prevents race conditions. Strip the structural tag from each
                // version ID before you take the maximum. A raw structural ID
                // is larger than every ordinary ID, but its sequence can be
                // lower (Issue #3967).
                let mut max_version_id = 0u64;
                for persisted_node in &graph_data.nodes {
                    max_node_id = max_node_id.max(persisted_node.id);
                    max_version_id =
                        max_version_id.max(strip_structural_tag(persisted_node.version_id));
                }
                for persisted_edge in &graph_data.edges {
                    max_edge_id = max_edge_id.max(persisted_edge.id);
                    max_version_id =
                        max_version_id.max(strip_structural_tag(persisted_edge.version_id));
                }

                // Initialize ID generators BEFORE inserting entities to prevent collisions.
                // Never lower a generator: the open raised the version generator above
                // the ids in the cold tier, which can be higher than all of these.
                // Note: IDs start at 0, so a single node with NodeId(0) yields max_node_id == 0.
                // Seed the generator whenever any entity was found, not only when the max > 0.
                if !graph_data.nodes.is_empty() {
                    node_id_gen.ensure_at_least(max_node_id + 1);
                }
                if !graph_data.edges.is_empty() {
                    edge_id_gen.ensure_at_least(max_edge_id + 1);
                }
                if !graph_data.nodes.is_empty() || !graph_data.edges.is_empty() {
                    version_id_gen.ensure_at_least(max_version_id + 1);
                }

                // Restore nodes with explicit error tracking
                for persisted_node in &mut graph_data.nodes {
                    // Validate label exists in string interner
                    let label_str = match GLOBAL_INTERNER.resolve_with(
                        crate::core::InternedString::from_raw(persisted_node.label_idx),
                        |s| s.to_string(),
                    ) {
                        Some(s) => s,
                        None => {
                            nodes_failed_label += 1;
                            eprintln!(
                                "Warning: Skipping node {}: label index {} not found in string interner",
                                persisted_node.id, persisted_node.label_idx
                            );
                            continue;
                        }
                    };

                    // Restore properties. Take them, so that the file data
                    // and the restored graph are not both in memory in full.
                    let persisted_properties = std::mem::take(&mut persisted_node.properties);
                    let properties = match restore_property_map_from(
                        &persisted_properties,
                        &graph_texts,
                    ) {
                        Ok(p) => p,
                        Err(e) => {
                            nodes_failed_properties += 1;
                            eprintln!(
                                "Warning: Skipping node {} (label '{}'): property restoration failed: {}",
                                persisted_node.id, label_str, e
                            );
                            continue;
                        }
                    };

                    // Restore version ID from persisted data (CRITICAL for temporal provenance)
                    let version_id = match VersionId::new(persisted_node.version_id) {
                        Ok(v) => v,
                        Err(e) => {
                            nodes_failed_version += 1;
                            eprintln!(
                                "Warning: Skipping node {} (label '{}'): invalid version ID {}: {}",
                                persisted_node.id, label_str, persisted_node.version_id, e
                            );
                            continue;
                        }
                    };

                    let node = Node {
                        id: NodeId::new_unchecked(persisted_node.id),
                        label: crate::core::InternedString::from_raw(persisted_node.label_idx),
                        properties,
                        current_version: version_id,
                        metadata: VersionMetadata {
                            created_by_tx: TxId::new(0), // Restored from disk
                            commit_timestamp: Some(current_time),
                        },
                    };

                    let _ = current.insert_node_direct(node, current_time);
                    nodes_loaded += 1;
                }

                // Restore edges with explicit error tracking
                for persisted_edge in &mut graph_data.edges {
                    // Validate label exists in string interner
                    let label_str = match GLOBAL_INTERNER.resolve_with(
                        crate::core::InternedString::from_raw(persisted_edge.label_idx),
                        |s| s.to_string(),
                    ) {
                        Some(s) => s,
                        None => {
                            edges_failed_label += 1;
                            eprintln!(
                                "Warning: Skipping edge {}: label index {} not found in string interner",
                                persisted_edge.id, persisted_edge.label_idx
                            );
                            continue;
                        }
                    };

                    // Restore properties. Take them, as for a node.
                    let persisted_properties = std::mem::take(&mut persisted_edge.properties);
                    let properties = match restore_property_map_from(
                        &persisted_properties,
                        &graph_texts,
                    ) {
                        Ok(p) => p,
                        Err(e) => {
                            edges_failed_properties += 1;
                            eprintln!(
                                "Warning: Skipping edge {} (label '{}'): property restoration failed: {}",
                                persisted_edge.id, label_str, e
                            );
                            continue;
                        }
                    };

                    // Restore version ID from persisted data (CRITICAL for temporal provenance)
                    let version_id = match VersionId::new(persisted_edge.version_id) {
                        Ok(v) => v,
                        Err(e) => {
                            edges_failed_version += 1;
                            eprintln!(
                                "Warning: Skipping edge {} (label '{}'): invalid version ID {}: {}",
                                persisted_edge.id, label_str, persisted_edge.version_id, e
                            );
                            continue;
                        }
                    };

                    let edge = Edge {
                        id: EdgeId::new_unchecked(persisted_edge.id),
                        source: NodeId::new_unchecked(persisted_edge.source_id),
                        target: NodeId::new_unchecked(persisted_edge.target_id),
                        label: crate::core::InternedString::from_raw(persisted_edge.label_idx),
                        properties,
                        current_version: version_id,
                        metadata: VersionMetadata {
                            created_by_tx: TxId::new(0), // Restored from disk
                            commit_timestamp: Some(current_time),
                        },
                    };

                    let _ = current.insert_edge_direct(edge);
                    edges_loaded += 1;
                }

                // Log restoration summary
                let nodes_skipped = total_nodes - nodes_loaded;
                let edges_skipped = total_edges - edges_loaded;

                if nodes_skipped > 0 || edges_skipped > 0 {
                    complete = false;
                    eprintln!(
                        "Index restoration completed with data loss:\n                         Nodes: {nodes_loaded}/{total_nodes} loaded ({nodes_skipped} skipped - {nodes_failed_label} label errors, {nodes_failed_properties} property errors, {nodes_failed_version} version errors)\n                         Edges: {edges_loaded}/{total_edges} loaded ({edges_skipped} skipped - {edges_failed_label} label errors, {edges_failed_properties} property errors, {edges_failed_version} version errors)"
                    );
                } else if total_nodes > 0 || total_edges > 0 {
                    eprintln!(
                        "Index restoration completed successfully: {nodes_loaded} nodes, {edges_loaded} edges loaded"
                    );
                }

                // Import CSR adjacency structures if available, otherwise rebuild
                if !graph_data.outgoing_offsets.is_empty()
                    && !graph_data.incoming_offsets.is_empty()
                {
                    current.import_csr(
                        graph_data.outgoing_node_ids,
                        graph_data.outgoing_offsets,
                        graph_data.outgoing_neighbors,
                        graph_data.incoming_node_ids,
                        graph_data.incoming_offsets,
                        graph_data.incoming_neighbors,
                    );
                } else {
                    // Fallback for older index files without CSR data
                    current.compact_adjacency();
                }
            }
            Err(e) => {
                // The graph index file EXISTS (checked above) but could not be
                // loaded: corruption, or — under encryption-at-rest (Issue #481)
                // — a missing/wrong/misconfigured key. Warn before falling back
                // to an empty graph + WAL replay so an operator gets a
                // diagnostic instead of silent data loss. The error Display
                // carries only the path and a cipher-opaque failure string
                // (never key material).
                eprintln!("Warning: index 'graph' load failed, recovering from WAL: {e}");
                all_loaded = false;
            }
        }
    }

    // Load temporal index (version history)
    let temporal_path = manager.temporal_path().join("versions.idx");
    if from_sorted || temporal_path.exists() {
        use crate::storage::index_persistence::temporal::{
            load_temporal_index_with_keyring, restore_history_sharing,
        };

        let temporal_file = match sorted_history {
            Some(temporal_data) => Ok(temporal_data),
            None => load_temporal_index_with_keyring(&temporal_path, manager.keyring().as_ref()),
        };
        match temporal_file {
            Ok(mut temporal_data) => {
                // Issue #3490: translate persisted (file-space) interner ids in
                // the historical versions/anchors (labels, property keys, string
                // values, and delta removed_keys) to live interner ids before
                // restoring them. A no-op for an identity remap.
                if !from_sorted {
                    interner_remap.remap_temporal_index_data(&mut temporal_data);
                }
                // The texts of sorted files are shared already.
                if !from_sorted {
                    share_texts(&mut temporal_data.texts, &graph_texts);
                }
                // Restore versions into historical storage
                // Labels are now stored directly in the persisted entries
                let mut historical_guard = historical.write();
                match restore_history_sharing(&mut temporal_data, &mut historical_guard, current) {
                    Ok(()) => {
                        eprintln!(
                            "Temporal index restored: {} node versions, {} edge versions",
                            temporal_data.node_versions.len(),
                            temporal_data.edge_versions.len()
                        );
                    }
                    // Part of the history is in storage now. Going on would
                    // serve it, and the next persist would write it over the
                    // complete file.
                    Err(e) => {
                        return Err(StorageError::PersistenceError(format!(
                            "failed to restore version history from {}: {e}",
                            temporal_path.display()
                        ))
                        .into());
                    }
                }
                drop(historical_guard);

                // Seed version_id_gen from temporal index so that new versions don't
                // collide with IDs already present in historical storage.  This is
                // necessary even when the graph index failed to load (corruption
                // recovery): the temporal index still holds valid version IDs and the
                // generator must start above the highest one.
                //
                // Use ensure_at_least (not reset_to) so we take the max of what the
                // graph-index seeding already set and what the temporal data requires.
                // Note: version IDs start at 0, so a single entry with version 0 yields
                // max == 0; we must seed whenever entries exist, not only when max > 0.
                //
                // Review round 2 (PR #3428): the node/edge id generators must
                // ALSO be seeded from historical versions, not only from the
                // live graph snapshot above. Deleted entities are invisible in
                // the live snapshot, and their create/delete WAL entries lie
                // below the manifest LSN (outside the differential replay
                // window), so seeding from the live snapshot alone lets a
                // restarted process REISSUE a deleted entity's id — the next
                // restart's replay then splices the new entity onto the dead
                // entity's version chain (silent bi-temporal corruption).
                // Historical versions (tombstones and superseded versions
                // included) carry the ids of every entity that ever existed in
                // hot-tier history. Cost: one pass over version entries that
                // were already deserialized for the restore above — O(history
                // size) at startup, no extra I/O.
                if !temporal_data.node_versions.is_empty()
                    || !temporal_data.edge_versions.is_empty()
                {
                    // Strip the tag from each ID first (Issue #3967).
                    let mut max_temporal_version = 0u64;
                    let mut max_historical_node_id: Option<u64> = None;
                    let mut max_historical_edge_id: Option<u64> = None;
                    for v in &temporal_data.node_versions {
                        max_temporal_version =
                            max_temporal_version.max(strip_structural_tag(v.version_id));
                        max_historical_node_id =
                            Some(max_historical_node_id.map_or(v.node_id, |m| m.max(v.node_id)));
                    }
                    for v in &temporal_data.edge_versions {
                        max_temporal_version =
                            max_temporal_version.max(strip_structural_tag(v.version_id));
                        max_historical_edge_id =
                            Some(max_historical_edge_id.map_or(v.edge_id, |m| m.max(v.edge_id)));
                    }
                    version_id_gen.ensure_at_least(max_temporal_version + 1);
                    if let Some(max_nid) = max_historical_node_id {
                        node_id_gen.ensure_at_least(max_nid + 1);
                    }
                    if let Some(max_eid) = max_historical_edge_id {
                        edge_id_gen.ensure_at_least(max_eid + 1);
                    }
                }
            }
            Err(e) => {
                // File exists but failed to load (corruption, or a missing/
                // wrong encryption key under Issue #481). Warn, then fall back
                // to WAL replay for this component. Error text carries no key
                // material.
                eprintln!("Warning: index 'temporal' load failed, recovering from WAL: {e}");
                all_loaded = false;
            }
        }
    }

    // Load vector indexes (parallel, per-index error isolation; Issue #451)
    match load_vector_indexes(current, manager) {
        Ok(summary) => {
            if summary.skipped > 0 {
                complete = false;
                eprintln!(
                    "Warning: Skipped {} corrupted/unreadable vector index(es); {} loaded. \
                     Recover each skipped index with \
                     AletheiaDB::rebuild_vector_index(property, config), which re-enables \
                     it and backfills it from node properties. Do NOT just re-enable it: \
                     enable_vector_index creates an empty index that the next persistence \
                     cycle writes over the on-disk files, permanently losing the vectors. \
                     The skipped directory is left in place and this warning repeats on \
                     every startup until the index is rebuilt (and re-persisted).",
                    summary.skipped, summary.loaded
                );
            }
        }
        Err(e) => {
            complete = false;
            eprintln!("Warning: Failed to load vector indexes: {e}");
        }
    }

    // Load temporal adjacency index.
    // Issue #481: the persisted file may be encrypted at rest and must be
    // decrypted with the configured index cipher.
    // Issue #3490: the persisted edge-type labels are file-space interner ids
    // and MUST be translated through the same remap as the graph/temporal
    // indexes before they are resolved, or AS-OF (#3225) edge-type traversal
    // filtering silently matches the wrong edge type after a reload whose
    // interner order diverged from the saved file. The combined loader decrypts
    // first, then applies the remap to the decoded data.
    use crate::storage::index_persistence::temporal_adjacency::load_temporal_adjacency_index_with_keyring_and_remap;

    let adjacency_file = manager
        .base_path()
        .join("temporal_adjacency")
        .join("adjacency.idx");
    let records_loaded =
        complete && all_loaded && (from_sorted || (graph_path.exists() && temporal_path.exists()));
    if !from_sorted && adjacency_file.exists() {
        match load_temporal_adjacency_index_with_keyring_and_remap(
            manager.base_path(),
            manager.keyring().as_ref(),
            &interner_remap,
        ) {
            Ok(adj_index) => {
                let mut hist_write = historical.write();
                hist_write.set_temporal_adjacency_index(adj_index);
                eprintln!("Loaded temporal adjacency index from disk");
            }
            Err(e) => {
                // File exists but failed to load (corruption, or a missing/
                // wrong encryption key under Issue #481). Warn, then continue
                // without the adjacency index (rebuilt lazily). No key material
                // in the error text.
                all_loaded = false;
                eprintln!(
                    "Warning: index 'temporal_adjacency' load failed, recovering from WAL: {e}"
                );
            }
        }
    }

    manager.settle_strings(&interner_remap, all_loaded);
    Ok(manifest_lsn.map(|lsn| LoadedSnapshot {
        lsn,
        records_loaded,
        complete: records_loaded && all_loaded,
    }))
}
