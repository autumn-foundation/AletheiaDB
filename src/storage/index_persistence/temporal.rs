//! Temporal index persistence.
//!
//! This module handles the serialization and deserialization of temporal index data,
//! which includes the version history of all nodes and edges.
//!
//! # Persistence Format
//!
//! The temporal index is stored as a `TemporalIndexData` struct, serialized using `bitcode`
//! and protected by a CRC32 checksum.
//!
//! File structure:
//! ```text
//! [bitcode_data][crc32_checksum_4_bytes]
//! ```
//!
//! The `TemporalIndexData` contains:
//! - `node_versions`: List of all node versions (both Anchors and Deltas).
//! - `edge_versions`: List of all edge versions (both Anchors and Deltas).
//!
//! # Version Entries
//!
//! Versions are persisted as `NodeVersionEntry` and `EdgeVersionEntry` structs, which flatten
//! the complex `VersionData` enum into a format suitable for serialization.
//!
//! - **Anchors**: Store full property maps.
//! - **Deltas**: Store only changed properties and a list of removed keys.
//!
//! # Vector Deltas
//!
//! Special handling is required for `VectorDelta`s:
//! - `VectorDelta::Full` is persisted as a regular property value.
//! - `VectorDelta::Sparse` **CANNOT** be persisted directly to prevent data loss. It must be
//!   materialized into a full vector before persistence using `PropertyDelta::materialize_vector_deltas()`.

mod loops;

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;

use crate::core::id::{EdgeId, NodeId};
use crate::core::interning::InternedString;
use crate::core::property::{PropertyMap, PropertyValue};
use crate::core::provenance::Provenance;
use crate::core::temporal::{BiTemporalInterval, TIMESTAMP_MAX, TimeRange};
use crate::core::version::{EdgeVersion, NodeVersion, PropertyDelta, VersionData};

use super::error::{IndexPersistenceError, Result};
use super::formats::{
    EdgeVersionEntry, NodeVersionEntry, PersistedProvenance, PersistedVersionType,
    TemporalIndexData, legacy_v1::TemporalIndexDataV1, legacy_v4::TemporalIndexDataV4,
};
use super::graph::{
    persist_property_map_in, restore_or_share_property_map, restore_property_map_from,
};
use super::texts::{Interned, StringIds, TextTable};
use super::{MANIFEST_VERSION, TEMPORAL_MAGIC};
use crate::encryption::cipher::Cipher;
use crate::storage::current::CurrentStorage;

/// Convert an in-memory [`Provenance`] into its persisted representation.
pub(crate) fn persist_provenance(provenance: Option<&Provenance>) -> Option<PersistedProvenance> {
    provenance.map(|p| PersistedProvenance {
        source: p.source().map(String::from),
        confidence: p.confidence(),
        note: p.note().map(String::from),
        correlation_id: p.correlation_id().map(String::from),
        principal: p.principal().map(String::from),
    })
}

/// Restore a persisted provenance bundle back into an in-memory [`Provenance`].
///
/// Returns an error if the persisted `confidence` is out of `[0.0, 1.0]`,
/// which would indicate on-disk corruption (the writer always validates
/// before persisting).
pub(crate) fn restore_provenance(
    persisted: Option<PersistedProvenance>,
) -> Result<Option<Arc<Provenance>>> {
    let Some(p) = persisted else {
        return Ok(None);
    };
    let provenance = Provenance::from_parts(
        p.source,
        p.confidence,
        p.note,
        p.correlation_id,
        p.principal,
    )
    .map_err(|e| {
        IndexPersistenceError::Serialization(format!("Invalid persisted provenance: {e}"))
    })?;
    Ok(Some(Arc::new(provenance)))
}

/// True if this version data carries a `VectorDelta::Sparse`, which cannot be
/// persisted without first materializing it against its base vector
/// (Issue #3387 availability fix: callers materialize instead of failing the
/// whole checkpoint/save).
pub fn needs_sparse_vector_materialization(data: &VersionData) -> bool {
    match data {
        VersionData::Delta { delta } => delta
            .vector_deltas
            .values()
            .any(|d| matches!(d, crate::core::version::VectorDelta::Sparse { .. })),
        VersionData::Anchor { .. } => false,
    }
}

/// Return a copy of `data` with all vector deltas materialized against
/// `base` (the fully reconstructed property state of the *previous* version),
/// ready for persistence. The live in-memory version is never mutated --
/// only the persisted copy carries the materialized (Full) vectors.
///
/// # Errors
///
/// Returns an error if a sparse delta cannot be resolved against `base`
/// (missing or non-vector base property) -- persisting it anyway would be
/// silent data loss.
pub fn materialize_version_data_for_persistence(
    data: &VersionData,
    base: &PropertyMap,
) -> Result<VersionData> {
    match data {
        VersionData::Delta { delta } => {
            let mut materialized = delta.clone();
            materialized
                .materialize_vector_deltas(base)
                .map_err(IndexPersistenceError::Serialization)?;
            Ok(VersionData::Delta {
                delta: materialized,
            })
        }
        anchor @ VersionData::Anchor { .. } => Ok(anchor.clone()),
    }
}

/// Convert NodeVersion to NodeVersionEntry for persistence.
///
/// This function flattens the `NodeVersion` structure into a `NodeVersionEntry` suitable for disk storage.
/// It handles both `Anchor` and `Delta` versions.
///
/// # Vector Delta Handling
///
/// If the version contains `VectorDelta::Sparse`, this function will return an error.
/// Sparse deltas rely on the base version to be fully reconstructed, which is complex during persistence.
/// Therefore, sparse deltas must be materialized (converted to full vectors) before persistence.
///
/// # Errors
///
/// Returns an error if:
/// - Property conversion fails (e.g., unsupported Array type).
/// - A `VectorDelta::Sparse` is encountered (preventing data loss).
pub fn convert_node_version(version: &NodeVersion) -> Result<NodeVersionEntry> {
    convert_node_version_in(version, &mut Interned)
}

/// [`convert_node_version`], with the ids of string values from `strings`.
///
/// Use this with a [`TextTable`] for a file. [`convert_node_version`] keeps the
/// text of each value in memory until the process ends.
pub(crate) fn convert_node_version_in(
    version: &NodeVersion,
    strings: &mut impl StringIds,
) -> Result<NodeVersionEntry> {
    let valid_time = version.temporal.valid_time();
    let tx_time = version.temporal.transaction_time();

    // Extract properties based on version type
    let (version_type, properties, vector_snapshot_id) = match &version.data {
        VersionData::Anchor {
            properties,
            vector_snapshot_id,
        } => (
            PersistedVersionType::Anchor,
            persist_property_map_in(properties, strings)?,
            vector_snapshot_id.map(|id| id as u64),
        ),
        VersionData::Delta { delta } => {
            // For deltas, we persist changed properties AND removed keys
            let mut builder = crate::core::property::PropertyMapBuilder::new();

            // Add regular changed properties
            for (key, value) in &delta.changed {
                builder = builder.insert_by_key(*key, value.clone());
            }

            // Convert vector deltas to full vectors for persistence
            // VectorDelta::Sparse instances MUST be materialized before persistence
            // to prevent data loss. Use PropertyDelta::materialize_vector_deltas() first.
            for (key, vec_delta) in &delta.vector_deltas {
                match vec_delta {
                    crate::core::version::VectorDelta::Full(vec) => {
                        builder = builder.insert_by_key(*key, PropertyValue::Vector(vec.clone()));
                    }
                    crate::core::version::VectorDelta::Sparse { .. } => {
                        // CRITICAL: Cannot persist sparse deltas without base vector
                        // This would cause silent data loss - return error instead
                        return Err(IndexPersistenceError::Serialization(format!(
                            "Cannot persist NodeVersion {}: VectorDelta::Sparse found for property key {:?}. \
                             Call PropertyDelta::materialize_vector_deltas() before persistence to prevent data loss.",
                            version.id.as_u64(),
                            key
                        )));
                    }
                }
            }

            // Collect removed property keys (as interned string indices)
            let removed_keys: Vec<u32> = delta
                .removed
                .iter()
                .map(|k: &crate::core::interning::InternedString| k.as_u32())
                .collect();

            let props = builder.build();
            (
                PersistedVersionType::Delta {
                    // Phase 2: Extract wallclock for persistence format (i64)
                    base_anchor_tx: tx_time.start().wallclock(),
                    base_anchor_tx_logical: tx_time.start().logical(),
                    removed_keys,
                },
                persist_property_map_in(&props, strings)?,
                None,
            )
        }
    };

    // Phase 2: Extract wallclock components for persistence format
    Ok(NodeVersionEntry {
        version_id: version.id.as_u64(),
        node_id: version.node_id.as_u64(),
        label_idx: version.label.as_u32(),
        valid_from: valid_time.start().wallclock(),
        valid_from_logical: valid_time.start().logical(),
        valid_to: if valid_time.is_current() {
            None
        } else {
            Some(valid_time.end().wallclock())
        },
        valid_to_logical: if valid_time.is_current() {
            None
        } else {
            Some(valid_time.end().logical())
        },
        tx_time: tx_time.start().wallclock(),
        tx_time_logical: tx_time.start().logical(),
        version_type,
        properties,
        vector_snapshot_id,
        provenance: persist_provenance(version.provenance.as_deref()),
        // Issue #3387: round-trip the tx-time closure and chain links so a
        // restore-only recovery serves correct AS OF SYSTEM_TIME reads.
        tx_end: if tx_time.is_current() {
            None
        } else {
            Some(tx_time.end().wallclock())
        },
        tx_end_logical: if tx_time.is_current() {
            None
        } else {
            Some(tx_time.end().logical())
        },
        prev_version: version.prev_version.map(|v| v.as_u64()),
        next_version: version.next_version.map(|v| v.as_u64()),
    })
}

/// Convert EdgeVersion to EdgeVersionEntry for persistence.
///
/// Similar to `convert_node_version`, this flattens `EdgeVersion` for storage.
///
/// # Errors
///
/// Returns an error if property conversion fails or `VectorDelta::Sparse` is encountered.
pub fn convert_edge_version(version: &EdgeVersion) -> Result<EdgeVersionEntry> {
    convert_edge_version_in(version, &mut Interned)
}

/// [`convert_edge_version`], with the ids of string values from `strings`.
///
/// Use this with a [`TextTable`] for a file. [`convert_edge_version`] keeps the
/// text of each value in memory until the process ends.
pub(crate) fn convert_edge_version_in(
    version: &EdgeVersion,
    strings: &mut impl StringIds,
) -> Result<EdgeVersionEntry> {
    let valid_time = version.temporal.valid_time();
    let tx_time = version.temporal.transaction_time();

    // Extract properties based on version type
    let (version_type, properties) = match &version.data {
        VersionData::Anchor { properties, .. } => (
            PersistedVersionType::Anchor,
            persist_property_map_in(properties, strings)?,
        ),
        VersionData::Delta { delta } => {
            // For deltas, we persist changed properties AND removed keys
            let mut builder = crate::core::property::PropertyMapBuilder::new();

            // Add regular changed properties
            for (key, value) in &delta.changed {
                builder = builder.insert_by_key(*key, value.clone());
            }

            // Convert vector deltas to full vectors for persistence
            // VectorDelta::Sparse instances MUST be materialized before persistence
            for (key, vec_delta) in &delta.vector_deltas {
                match vec_delta {
                    crate::core::version::VectorDelta::Full(vec) => {
                        builder = builder.insert_by_key(*key, PropertyValue::Vector(vec.clone()));
                    }
                    crate::core::version::VectorDelta::Sparse { .. } => {
                        // CRITICAL: Cannot persist sparse deltas without base vector
                        return Err(IndexPersistenceError::Serialization(format!(
                            "Cannot persist EdgeVersion {}: VectorDelta::Sparse found for property key {:?}. \
                             Call PropertyDelta::materialize_vector_deltas() before persistence to prevent data loss.",
                            version.id.as_u64(),
                            key
                        )));
                    }
                }
            }

            // Collect removed property keys (as interned string indices)
            let removed_keys: Vec<u32> = delta.removed.iter().map(|k| k.as_u32()).collect();

            let props = builder.build();
            (
                PersistedVersionType::Delta {
                    // Phase 2: Extract wallclock for persistence format (i64)
                    base_anchor_tx: tx_time.start().wallclock(),
                    base_anchor_tx_logical: tx_time.start().logical(),
                    removed_keys,
                },
                persist_property_map_in(&props, strings)?,
            )
        }
    };

    // Phase 2: Extract wallclock components for persistence format
    Ok(EdgeVersionEntry {
        version_id: version.id.as_u64(),
        edge_id: version.edge_id.as_u64(),
        source_id: version.source.as_u64(),
        target_id: version.target.as_u64(),
        label_idx: version.label.as_u32(),
        valid_from: valid_time.start().wallclock(),
        valid_from_logical: valid_time.start().logical(),
        valid_to: if valid_time.is_current() {
            None
        } else {
            Some(valid_time.end().wallclock())
        },
        valid_to_logical: if valid_time.is_current() {
            None
        } else {
            Some(valid_time.end().logical())
        },
        tx_time: tx_time.start().wallclock(),
        tx_time_logical: tx_time.start().logical(),
        version_type,
        properties,
        provenance: persist_provenance(version.provenance.as_deref()),
        // Issue #3387: round-trip the tx-time closure and chain links so a
        // restore-only recovery serves correct AS OF SYSTEM_TIME reads.
        tx_end: if tx_time.is_current() {
            None
        } else {
            Some(tx_time.end().wallclock())
        },
        tx_end_logical: if tx_time.is_current() {
            None
        } else {
            Some(tx_time.end().logical())
        },
        prev_version: version.prev_version.map(|v| v.as_u64()),
        next_version: version.next_version.map(|v| v.as_u64()),
    })
}

/// Restore NodeVersionEntry back to NodeVersion.
///
/// This reconstructs the in-memory `NodeVersion` from the persisted entry.
/// It resolves interned strings and rebuilds `VersionData` (Anchor or Delta).
///
/// # Arguments
///
/// * `entry` - The persisted node version entry
///
/// Restore a persisted NodeVersionEntry back into a NodeVersion.
///
/// Rebuilds the complex `VersionData` structure (either Anchor or Delta) from the
/// flattened `NodeVersionEntry`. This maps raw integer labels back to `InternedString`s
/// and reconstructs `HybridTimestamp`s.
///
/// # Errors
///
/// Returns an error if property restoration fails (e.g., corrupted interned strings).
pub fn restore_node_version(entry: &NodeVersionEntry) -> Result<NodeVersion> {
    restore_node_version_sharing(entry, None, &[])
}

/// [`restore_node_version`], with an anchor that shares the properties of
/// `current` when they are the same.
///
/// `texts` is the text table of the file that `entry` is from.
fn restore_node_version_sharing(
    entry: &NodeVersionEntry,
    current: Option<&CurrentStorage>,
    texts: &[Arc<str>],
) -> Result<NodeVersion> {
    let label = resolve_label_or_error(entry.label_idx, "node")?;
    let node_id = NodeId::new(entry.node_id).map_err(|e| {
        IndexPersistenceError::Serialization(format!("Invalid node ID {}: {}", entry.node_id, e))
    })?;

    // Restore temporal interval
    // Phase 2: Convert i64 from persistence format to HybridTimestamp
    use crate::core::hlc::HybridTimestamp;
    let valid_start = HybridTimestamp::new_unchecked(entry.valid_from, entry.valid_from_logical);
    let valid_end = entry
        .valid_to
        .map(|t| HybridTimestamp::new_unchecked(t, entry.valid_to_logical.unwrap_or(0)))
        .unwrap_or(TIMESTAMP_MAX);

    let valid_time = TimeRange::new(valid_start, valid_end).map_err(|e| {
        IndexPersistenceError::Serialization(format!(
            "Invalid valid time range [{}, {:?}]: {}",
            entry.valid_from, entry.valid_to, e
        ))
    })?;

    let tx_start = HybridTimestamp::new_unchecked(entry.tx_time, entry.tx_time_logical);
    // Issue #3387: restore the persisted transaction-time closure
    // (None = still current knowledge, open-ended interval).
    let tx_time = match entry.tx_end {
        Some(end) => {
            // The writer always persists the pair together; a lone tx_end is
            // on-disk corruption, not a value to default.
            let end_logical = entry.tx_end_logical.ok_or_else(|| {
                IndexPersistenceError::Serialization(format!(
                    "Corrupt version entry {}: tx_end is set but tx_end_logical is missing",
                    entry.version_id
                ))
            })?;
            TimeRange::new(tx_start, HybridTimestamp::new_unchecked(end, end_logical)).map_err(
                |e| {
                    IndexPersistenceError::Serialization(format!(
                        "Invalid transaction time range [{}, {}]: {}",
                        entry.tx_time, end, e
                    ))
                },
            )?
        }
        None => TimeRange::from(tx_start),
    };
    let temporal = BiTemporalInterval::new(valid_time, tx_time);

    // Use the preserved version ID from the persisted entry
    let version_id = crate::core::id::VersionId::new(entry.version_id).map_err(|e| {
        IndexPersistenceError::Serialization(format!(
            "Invalid version ID {}: {}",
            entry.version_id, e
        ))
    })?;

    // Restore version data based on type
    let data = match &entry.version_type {
        PersistedVersionType::Anchor => {
            let live = current.and_then(|current| {
                let node = current.get_node(node_id).ok()?;
                (node.current_version == version_id).then_some(node.properties)
            });
            let properties =
                restore_or_share_property_map(&entry.properties, live.as_ref(), texts)?;
            let mut version_data = VersionData::anchor(properties);
            if let Some(snapshot_id) = entry.vector_snapshot_id {
                version_data.set_vector_snapshot_id(snapshot_id as usize);
            }
            version_data
        }
        PersistedVersionType::Delta { removed_keys, .. } => {
            // Restore delta - convert properties back to PropertyDelta
            let properties = restore_property_map_from(&entry.properties, texts)?;
            let mut delta = PropertyDelta::new();

            // Restore changed properties
            for (key, value) in properties.iter() {
                delta.changed.insert(*key, value.clone());
            }

            // Restore removed property keys
            for key_idx in removed_keys {
                delta
                    .removed
                    .insert(crate::core::InternedString::from_raw(*key_idx));
            }

            VersionData::Delta { delta }
        }
    };

    Ok(NodeVersion {
        id: version_id,
        node_id,
        commit_timestamp: temporal.transaction_time().start(),
        temporal,
        label,
        data,
        // Issue #3387: restore the persisted chain links (legacy formats
        // carry None here; `rebuild_version_chains` re-derives them).
        next_version: restore_version_link(entry.next_version, "next_version")?,
        prev_version: restore_version_link(entry.prev_version, "prev_version")?,
        provenance: restore_provenance(entry.provenance.clone())?,
    })
}

/// Validate that a persisted label id resolves against the live interner,
/// returning the [`InternedString`] on success.
///
/// Issue #3490: persisted labels are file-space interner ids translated to
/// live ids by the load-time [`InternerRemap`](super::strings::InternerRemap).
/// An unmappable id (the remap's `UNMAPPABLE_FILE_ID` sentinel, or genuine
/// on-disk corruption) must fail LOUDLY here rather than be stored as a garbage
/// [`InternedString`] via `from_raw`, mirroring the graph restore path and
/// `restore_property_map`'s property-key check.
fn resolve_label_or_error(label_idx: u32, kind: &str) -> Result<InternedString> {
    let label = InternedString::from_raw(label_idx);
    if crate::core::GLOBAL_INTERNER
        .resolve_with(label, |_| ())
        .is_none()
    {
        return Err(IndexPersistenceError::Serialization(format!(
            "Failed to resolve interned {kind} label with ID: {label_idx}. \
             This likely indicates data corruption."
        )));
    }
    Ok(label)
}

/// Restore an optional persisted version-chain link, validating the raw ID.
fn restore_version_link(
    raw: Option<u64>,
    field: &str,
) -> Result<Option<crate::core::id::VersionId>> {
    raw.map(crate::core::id::VersionId::new)
        .transpose()
        .map_err(|e| {
            IndexPersistenceError::Serialization(format!("Invalid {field} ID {raw:?}: {e}"))
        })
}

/// Restore EdgeVersionEntry back to EdgeVersion.
///
/// Reconstructs the in-memory `EdgeVersion` from the persisted entry.
///
/// # Arguments
///
/// * `entry` - The persisted edge version entry
///
/// Restore a persisted EdgeVersionEntry back into an EdgeVersion.
///
/// Like `restore_node_version`, this rebuilds the runtime representation of an edge
/// from its serialized format, resolving interned strings and timestamps.
///
/// # Errors
///
/// Returns an error if property restoration fails (e.g., corrupted interned strings).
pub fn restore_edge_version(entry: &EdgeVersionEntry) -> Result<EdgeVersion> {
    restore_edge_version_sharing(entry, None, &[])
}

/// [`restore_edge_version`], with an anchor that shares the properties of
/// `current` when they are the same.
///
/// `texts` is the text table of the file that `entry` is from.
fn restore_edge_version_sharing(
    entry: &EdgeVersionEntry,
    current: Option<&CurrentStorage>,
    texts: &[Arc<str>],
) -> Result<EdgeVersion> {
    let label = resolve_label_or_error(entry.label_idx, "edge")?;
    let edge_id = EdgeId::new(entry.edge_id).map_err(|e| {
        IndexPersistenceError::Serialization(format!("Invalid edge ID {}: {}", entry.edge_id, e))
    })?;

    let source = NodeId::new(entry.source_id).map_err(|e| {
        IndexPersistenceError::Serialization(format!(
            "Invalid source node ID {}: {}",
            entry.source_id, e
        ))
    })?;

    let target = NodeId::new(entry.target_id).map_err(|e| {
        IndexPersistenceError::Serialization(format!(
            "Invalid target node ID {}: {}",
            entry.target_id, e
        ))
    })?;

    // Restore temporal interval
    // Phase 2: Convert i64 from persistence format to HybridTimestamp
    use crate::core::hlc::HybridTimestamp;
    let valid_start = HybridTimestamp::new_unchecked(entry.valid_from, entry.valid_from_logical);
    let valid_end = entry
        .valid_to
        .map(|t| HybridTimestamp::new_unchecked(t, entry.valid_to_logical.unwrap_or(0)))
        .unwrap_or(TIMESTAMP_MAX);

    let valid_time = TimeRange::new(valid_start, valid_end).map_err(|e| {
        IndexPersistenceError::Serialization(format!(
            "Invalid valid time range [{}, {:?}]: {}",
            entry.valid_from, entry.valid_to, e
        ))
    })?;

    let tx_start = HybridTimestamp::new_unchecked(entry.tx_time, entry.tx_time_logical);
    // Issue #3387: restore the persisted transaction-time closure
    // (None = still current knowledge, open-ended interval).
    let tx_time = match entry.tx_end {
        Some(end) => {
            // The writer always persists the pair together; a lone tx_end is
            // on-disk corruption, not a value to default.
            let end_logical = entry.tx_end_logical.ok_or_else(|| {
                IndexPersistenceError::Serialization(format!(
                    "Corrupt version entry {}: tx_end is set but tx_end_logical is missing",
                    entry.version_id
                ))
            })?;
            TimeRange::new(tx_start, HybridTimestamp::new_unchecked(end, end_logical)).map_err(
                |e| {
                    IndexPersistenceError::Serialization(format!(
                        "Invalid transaction time range [{}, {}]: {}",
                        entry.tx_time, end, e
                    ))
                },
            )?
        }
        None => TimeRange::from(tx_start),
    };
    let temporal = BiTemporalInterval::new(valid_time, tx_time);

    // Use the preserved version ID from the persisted entry
    let version_id = crate::core::id::VersionId::new(entry.version_id).map_err(|e| {
        IndexPersistenceError::Serialization(format!(
            "Invalid version ID {}: {}",
            entry.version_id, e
        ))
    })?;

    // Restore version data based on type
    let data = match &entry.version_type {
        PersistedVersionType::Anchor => {
            let live = current.and_then(|current| {
                let edge = current.get_edge(edge_id).ok()?;
                (edge.current_version == version_id).then_some(edge.properties)
            });
            let properties =
                restore_or_share_property_map(&entry.properties, live.as_ref(), texts)?;
            VersionData::anchor(properties)
        }
        PersistedVersionType::Delta { removed_keys, .. } => {
            // Restore delta - convert properties back to PropertyDelta
            let properties = restore_property_map_from(&entry.properties, texts)?;
            let mut delta = PropertyDelta::new();

            // Restore changed properties
            for (key, value) in properties.iter() {
                delta.changed.insert(*key, value.clone());
            }

            // Restore removed property keys
            for key_idx in removed_keys {
                delta
                    .removed
                    .insert(crate::core::InternedString::from_raw(*key_idx));
            }

            VersionData::Delta { delta }
        }
    };

    Ok(EdgeVersion {
        id: version_id,
        edge_id,
        commit_timestamp: temporal.transaction_time().start(),
        temporal,
        label,
        source,
        target,
        data,
        // Issue #3387: restore the persisted chain links (legacy formats
        // carry None here; `rebuild_version_chains` re-derives them).
        next_version: restore_version_link(entry.next_version, "next_version")?,
        prev_version: restore_version_link(entry.prev_version, "prev_version")?,
        provenance: restore_provenance(entry.provenance.clone())?,
    })
}

/// Restore temporal index data into HistoricalStorage.
///
/// This function populates the `HistoricalStorage` with versions loaded from disk.
/// It also triggers `rebuild_version_chains()` to reconstruct the linked lists
/// of versions (prev/next pointers).
///
/// # Arguments
///
/// * `data` - The temporal index data loaded from disk
/// * `historical` - The HistoricalStorage to populate
///
/// Restore all persisted versions into `HistoricalStorage`.
///
/// Processes the deserialized `TemporalIndexData`, converting each entry back into its
/// runtime `NodeVersion` or `EdgeVersion` format, and inserts them sequentially into
/// the provided `HistoricalStorage` instance.
///
/// # Errors
///
/// Returns an error if version restoration or insertion fails.
pub fn restore_into_historical_storage(
    data: &TemporalIndexData,
    historical: &mut crate::storage::historical::HistoricalStorage,
) -> Result<()> {
    // A loop is rare, so only a looped history pays for a copy.
    let mended = loops::has_loop(data).then(|| {
        let mut data = data.clone();
        loops::mend(&mut data, |_| None, |_| None);
        data
    });
    let data = mended.as_ref().unwrap_or(data);

    // Pre-allocate capacity for better performance during bulk restoration
    historical.reserve_restoration_capacity(data.node_versions.len(), data.edge_versions.len());

    for entry in &data.node_versions {
        insert_node_version(
            historical,
            restore_node_version_sharing(entry, None, &data.texts)?,
        )?;
    }
    for entry in &data.edge_versions {
        insert_edge_version(
            historical,
            restore_edge_version_sharing(entry, None, &data.texts)?,
        )?;
    }

    // Rebuild version chains now that all versions are loaded.
    historical.rebuild_version_chains();

    Ok(())
}

/// [`restore_into_historical_storage`], sharing property maps with `current`.
///
/// Restore the current state first. The newest version of a live record then
/// holds the map of the record, as it does after the write that made both.
/// Without this, each restart would hold those properties twice.
///
/// The properties of `data` are released entry by entry, so the file data and
/// the restored history are not both in memory in full. The rest of each
/// entry stays.
///
/// # Errors
///
/// Returns an error if version restoration or insertion fails.
pub(crate) fn restore_history_sharing(
    data: &mut TemporalIndexData,
    historical: &mut crate::storage::historical::HistoricalStorage,
    current: &CurrentStorage,
) -> Result<()> {
    // Both closures add texts to the table.
    let table = RefCell::new(TextTable::from_file(std::mem::take(&mut data.texts)));
    loops::mend(
        data,
        |id| {
            let node = current.get_node(NodeId::new(id).ok()?).ok()?;
            let properties =
                persist_property_map_in(&node.properties, &mut *table.borrow_mut()).ok()?;
            Some((node.current_version.as_u64(), properties))
        },
        |id| {
            let edge = current.get_edge(EdgeId::new(id).ok()?).ok()?;
            let properties =
                persist_property_map_in(&edge.properties, &mut *table.borrow_mut()).ok()?;
            Some((edge.current_version.as_u64(), properties))
        },
    );
    let texts = table.into_inner().into_file();
    historical.reserve_restoration_capacity(data.node_versions.len(), data.edge_versions.len());

    for entry in &mut data.node_versions {
        let version = restore_node_version_sharing(entry, Some(current), &texts)?;
        entry.properties.entries = Vec::new();
        insert_node_version(historical, version)?;
    }
    for entry in &mut data.edge_versions {
        let version = restore_edge_version_sharing(entry, Some(current), &texts)?;
        entry.properties.entries = Vec::new();
        insert_edge_version(historical, version)?;
    }

    historical.rebuild_version_chains();
    Ok(())
}

fn insert_node_version(
    historical: &mut crate::storage::historical::HistoricalStorage,
    version: NodeVersion,
) -> Result<()> {
    historical
        .insert_restored_node_version(version)
        .map_err(|e| {
            IndexPersistenceError::Serialization(format!("Failed to insert node version: {e}"))
        })
}

fn insert_edge_version(
    historical: &mut crate::storage::historical::HistoricalStorage,
    version: EdgeVersion,
) -> Result<()> {
    historical
        .insert_restored_edge_version(version)
        .map_err(|e| {
            IndexPersistenceError::Serialization(format!("Failed to insert edge version: {e}"))
        })
}

/// Save temporal index data to disk with CRC32 checksum using atomic write.
///
/// Ensures the integrity of the stored temporal data by computing and appending a CRC32
/// checksum. This allows AletheiaDB to verify data hasn't been corrupted at rest.
///
/// # Errors
///
/// Returns an error if serialization or disk I/O fails.
pub fn save_temporal_index(data: &TemporalIndexData, path: &Path) -> Result<()> {
    save_temporal_index_with_cipher(data, path, None)
}

/// Save temporal index data, optionally encrypting it at rest (Issue #481).
/// With `cipher == None` this is identical to [`save_temporal_index`].
///
/// # Errors
///
/// Returns an error if serialization, encryption, or disk I/O fails.
pub fn save_temporal_index_with_cipher(
    data: &TemporalIndexData,
    path: &Path,
    cipher: Option<&Arc<dyn Cipher>>,
) -> Result<()> {
    super::common::save_encoded_maybe_encrypted(data, path, cipher)
}

/// Save temporal index data, encrypting with an
/// [`IndexKeyring`](super::common::IndexKeyring) (Issue #488 key rotation).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn save_temporal_index_with_keyring(
    data: &TemporalIndexData,
    path: &Path,
    keyring: Option<&super::common::IndexKeyring>,
) -> Result<()> {
    super::common::save_encoded_maybe_encrypted_with_keyring(data, path, keyring)
}

/// Save temporal data of a backup, which has no text table. A load takes it as
/// a file of version 4.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn save_backup_temporal_with_keyring(
    data: &TemporalIndexDataV4,
    path: &Path,
    keyring: Option<&super::common::IndexKeyring>,
) -> Result<()> {
    super::common::save_encoded_maybe_encrypted_with_keyring(data, path, keyring)
}

/// Load temporal index data from disk and validate CRC32 checksum.
///
/// # Validation
///
/// This function performs strict validation:
/// - CRC32 checksum verification
/// - Magic bytes check (`TEMPORAL_MAGIC`)
/// - Version check (`MANIFEST_VERSION`)
///
/// Load temporal index data from disk.
///
/// Reads the encoded temporal data and verifies its CRC32 checksum before decoding
/// to ensure we don't load corrupted historical states into memory.
///
/// # Errors
///
/// Returns an error if the file is missing, corrupted, or incompatible.
pub fn load_temporal_index(path: &Path) -> Result<TemporalIndexData> {
    decode_temporal_blob(path, None)
}

/// Load temporal index data, transparently decrypting it if written encrypted
/// (Issue #481). A legacy plaintext temporal index is loaded even when a
/// cipher is supplied (header sniffing), and all four version fallbacks run on
/// the decrypted bytes.
///
/// # Errors
///
/// Same as [`load_temporal_index`], plus a structured error if the file is
/// encrypted but no cipher is supplied or decryption fails.
pub fn load_temporal_index_with_cipher(
    path: &Path,
    cipher: Option<&Arc<dyn Cipher>>,
) -> Result<TemporalIndexData> {
    let ring = cipher.map(|c| super::common::IndexKeyring::single(c.clone()));
    decode_temporal_blob(path, ring.as_ref())
}

/// Load temporal index data, decrypting via an
/// [`IndexKeyring`](super::common::IndexKeyring) that dispatches on the header
/// `key_version` (Issue #488 key rotation).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn load_temporal_index_with_keyring(
    path: &Path,
    keyring: Option<&super::common::IndexKeyring>,
) -> Result<TemporalIndexData> {
    decode_temporal_blob(path, keyring)
}

/// Decode temporal index bytes, transparently upgrading files without a text
/// table (ADR-0089, `version == 4`), pre-fidelity
/// (Issue #3387, `version == 3`), pre-principal (Issue #3350,
/// `version == 2`), and pre-provenance (Issue #3224, `version == 1`) files.
///
/// `bitcode` is positional and non-self-describing, so an older-version file
/// cannot decode directly as the current [`TemporalIndexData`]: version 1
/// predates the `provenance` field on `NodeVersionEntry`/`EdgeVersionEntry`,
/// version 2 predates the `principal` field inside [`PersistedProvenance`],
/// and version 3 predates the Issue #3387 tx-end/chain-link fields. We try
/// decoding candidate shapes newest-first; a decode only "wins" when it
/// also produces a plausible magic + the version that shape was written at
/// (guarding against a decode "succeeding" on bytes it wasn't meant for) --
/// this is the same magic+version cross-check used throughout this module,
/// just applied across five candidate shapes instead of one.
///
/// The file is read from disk and CRC32-verified exactly once via
/// [`super::common::read_and_verify_crc`]; all candidate decodes are
/// attempted against that single in-memory buffer, avoiding extra disk
/// reads and checksum passes on the (common, cheap) legacy-fallback paths.
fn decode_temporal_blob(
    path: &Path,
    keyring: Option<&super::common::IndexKeyring>,
) -> Result<TemporalIndexData> {
    use crate::storage::index_persistence::formats::legacy_v2::TemporalIndexDataV2;
    use crate::storage::index_persistence::formats::legacy_v3::TemporalIndexDataV3;

    let bytes = super::common::read_and_verify_crc_maybe_encrypted_with_keyring(path, keyring)?;

    if let Ok(data) = bitcode::decode::<TemporalIndexData>(&bytes)
        && data.magic == TEMPORAL_MAGIC
        && data.version == MANIFEST_VERSION
    {
        return Ok(data);
    }

    // The shape without a text table (ADR-0089), written at version 4.
    if let Ok(v4) = bitcode::decode::<TemporalIndexDataV4>(&bytes)
        && v4.magic == TEMPORAL_MAGIC
        && v4.version == 4
    {
        return Ok(v4.into());
    }

    // Issue #3350 shape (principal-carrying provenance, no tx-end /
    // chain-link fields), written at MANIFEST_VERSION == 3.
    if let Ok(v3) = bitcode::decode::<TemporalIndexDataV3>(&bytes)
        && v3.magic == TEMPORAL_MAGIC
        && v3.version == 3
    {
        return Ok(TemporalIndexDataV4::from(v3).into());
    }

    // Issue #3224 shape (provenance without principal), written at
    // MANIFEST_VERSION == 2.
    if let Ok(v2) = bitcode::decode::<TemporalIndexDataV2>(&bytes)
        && v2.magic == TEMPORAL_MAGIC
        && v2.version == 2
    {
        return Ok(TemporalIndexDataV4::from(v2).into());
    }

    let legacy: TemporalIndexDataV1 =
        bitcode::decode(&bytes).map_err(|e| IndexPersistenceError::Corrupted {
            path: path.to_path_buf(),
            source: format!("Failed to decode temporal index: {e}").into(),
        })?;

    if legacy.magic != TEMPORAL_MAGIC {
        return Err(IndexPersistenceError::InvalidMagic {
            path: path.to_path_buf(),
            expected: TEMPORAL_MAGIC,
            got: legacy.magic,
        });
    }
    // The V1 shape is the last candidate: only an exact version-1 stamp may
    // decode through it. Anything else (0, or a 2/3/4/5 whose proper-shape
    // decode failed above, or a future version) would be a misdecode, not a
    // legacy file.
    if legacy.version != 1 {
        return Err(IndexPersistenceError::UnsupportedVersion {
            found: legacy.version,
            supported: MANIFEST_VERSION,
        });
    }

    Ok(TemporalIndexDataV4::from(legacy).into())
}

/// Create a new empty TemporalIndexData.
///
/// Initializes a new temporal index container with the correct magic bytes
/// (`TEMPORAL_MAGIC`) and the current manifest version.
pub fn new_temporal_index_data() -> TemporalIndexData {
    TemporalIndexData {
        magic: TEMPORAL_MAGIC,
        version: MANIFEST_VERSION,
        node_versions: Vec::new(),
        node_anchors: Vec::new(),
        edge_versions: Vec::new(),
        edge_anchors: Vec::new(),
        texts: Vec::new(),
    }
}

#[cfg(test)]
mod tests;
