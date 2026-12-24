//! Serialization logic for WAL entries.
//!
//! This module implements a highly optimized, zero-allocation binary format
//! specifically designed for the Write-Ahead Log (WAL).
//!
//! # Why a Custom Format?
//!
//! AletheiaDB requires extreme write throughput (~100K+ writes/sec). General-purpose
//! serialization formats like JSON, Bincode, or Protobuf introduce unacceptable
//! overhead due to intermediate allocations, schema encoding, or lack of
//! precise capacity prediction.
//!
//! By using a custom, tightly packed byte-level format, we achieve:
//! 1. **Zero-Allocation Hot Paths**: By predicting exact sizes using `estimate_entry_capacity`,
//!    we pre-allocate a single buffer and stream bytes directly into it via `serialize_operation_into`.
//!    This prevents heap fragmentation under heavy write load.
//! 2. **Ring Buffer Compatibility**: The fixed-size headers and predictable payloads
//!    allow us to write directly into the memory-mapped `RingBuffer` used by the
//!    concurrent WAL system.
//! 3. **Built-in Integrity**: Every record is suffixed with a CRC32 checksum over its
//!    contents (including the `LSN` and `Timestamp`). This guarantees that partial
//!    writes or disk corruption are detected during recovery before they can corrupt
//!    the database state.
//!
//! # Binary Layout
//!
//! Every WAL entry has a fixed 24-byte overhead, followed by a variable-length payload:
//!
//! `[LSN: 8 bytes] [Timestamp: 12 bytes] [Checksum: 4 bytes] [Payload: ...]`
//!
//! The Payload always begins with a 1-byte Operation Tag (e.g., `OP_CREATE_NODE`),
//! followed by the specific fields for that operation.

#[cfg(test)]
use super::entry::WalEntry;
use super::entry::{LSN, WalOperation};
use crate::core::error::Result;
use crate::core::id::VersionId;
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::provenance::Provenance;
use crate::core::temporal::Timestamp;

// WAL operation type tags for the binary format.
// These must match the deserialization in segment_reader.rs.
pub(crate) const OP_CREATE_NODE: u8 = 1;
pub(crate) const OP_CREATE_EDGE: u8 = 2;
pub(crate) const OP_UPDATE_NODE: u8 = 3;
pub(crate) const OP_UPDATE_EDGE: u8 = 4;
pub(crate) const OP_CHECKPOINT: u8 = 5;
pub(crate) const OP_DELETE_NODE: u8 = 6;
pub(crate) const OP_DELETE_EDGE: u8 = 7;
pub(crate) const OP_DECLARE_UNIQUE_CONSTRAINT: u8 = 8;
pub(crate) const OP_DROP_UNIQUE_CONSTRAINT: u8 = 9;
pub(crate) const OP_RETRACT_NODE: u8 = 10;
pub(crate) const OP_RETRACT_EDGE: u8 = 11;

/// Sentinel u64 stored in a v9+ delete/retract payload or a v17+ create payload
/// when the operation carries no `version_id` (Issues #3406, #4143). `u64::MAX` is always
/// `> MAX_VALID_ID` (`u64::MAX - 1000`), so it can never collide with a real
/// version id and round-trips cleanly back to `None` on parse. In practice the
/// live write path always logs `Some(id)`; the sentinel only exists to make the
/// `Option<VersionId>` serialization total.
pub(crate) const VERSION_ID_ABSENT: u64 = u64::MAX;
/// Terminal transaction-commit marker (Issue #3413). Only appears in segments
/// at or above `WAL_VERSION_TX_FRAMING`.
pub(crate) const OP_COMMIT_TX: u8 = 12;
/// Leading transaction-begin marker (Issue #3413). Only appears in segments at
/// or above `WAL_VERSION_TX_FRAMING`.
pub(crate) const OP_BEGIN_TX: u8 = 13;
/// Op tag for [`WalOperation::AbortTx`] (Issue #3799). Only a failed commit
/// writes it. See ADR-0062 for why it needs no WAL version bump.
pub(crate) const OP_ABORT_TX: u8 = 14;

/// Serialize a label as length-prefixed UTF-8: `[len: u32-LE][utf8 bytes]`
/// (Issue #3506, WAL v13/v14).
///
/// Byte-identical to the property-key codec ([`crate::core::property::PropertyMap::serialize_into`]).
/// Persisting the string itself (rather than a raw interner id) makes the label
/// correct under ANY interner layout on replay: the reader re-interns it into
/// the process-global interner instead of trusting a persisted id whose meaning
/// is layout-relative. Returns [`StorageError::InconsistentState`] if the label
/// cannot be resolved from the interner (data corruption).
#[inline]
fn serialize_label_str(s: InternedString, buffer: &mut Vec<u8>) -> Result<()> {
    GLOBAL_INTERNER
        .resolve_with(s, |label_str| {
            let bytes = label_str.as_bytes();
            buffer.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            buffer.extend_from_slice(bytes);
        })
        .ok_or_else(|| {
            crate::core::error::Error::Storage(
                crate::core::error::StorageError::InconsistentState {
                    reason: format!(
                        "Label {} not found in interner - data corruption detected",
                        s.as_u32()
                    ),
                },
            )
        })
}

/// Byte length of a label as serialized by [`serialize_label_str`]
/// (`4` length prefix + UTF-8 bytes). Falls back to `4` for an unresolvable id
/// (the write itself will error via [`serialize_label_str`]); this is only a
/// pre-allocation hint, so an underestimate merely costs a `Vec` realloc.
#[inline]
fn label_serialized_size(s: InternedString) -> usize {
    4 + GLOBAL_INTERNER
        .resolve_with(s, |label_str| label_str.len())
        .unwrap_or(0)
}

/// Serialize an optional create/tombstone/retraction `version_id` as a fixed
/// 8-byte LE u64 (Issues #3406, #4143). `None` is encoded as [`VERSION_ID_ABSENT`], a
/// value that can never be a valid version id, so parsing round-trips it back
/// to `None` and drives the replay synthesis fallback.
#[inline]
fn serialize_opt_version_id(version_id: Option<VersionId>, buffer: &mut Vec<u8>) {
    let raw = version_id.map_or(VERSION_ID_ABSENT, |v| v.as_u64());
    buffer.extend_from_slice(&raw.to_le_bytes());
}

/// Serialize an optional `&str`: `[1-byte presence][4-byte LE len][UTF-8 bytes]`.
#[inline]
fn serialize_opt_str(s: Option<&str>, buffer: &mut Vec<u8>) {
    match s {
        None => buffer.push(0),
        Some(s) => {
            buffer.push(1);
            let bytes = s.as_bytes();
            buffer.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            buffer.extend_from_slice(bytes);
        }
    }
}

/// Serialize an optional `f64`: `[1-byte presence][8-byte LE value]`.
#[inline]
fn serialize_opt_f64(v: Option<f64>, buffer: &mut Vec<u8>) {
    match v {
        None => buffer.push(0),
        Some(v) => {
            buffer.push(1);
            buffer.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// Byte size of an optional `&str` as serialized by [`serialize_opt_str`].
#[inline]
fn opt_str_size(s: Option<&str>) -> usize {
    1 + s.map(|s| 4 + s.len()).unwrap_or(0)
}

/// Byte size of an optional `f64` as serialized by [`serialize_opt_f64`].
#[inline]
fn opt_f64_size(v: Option<f64>) -> usize {
    1 + if v.is_some() { 8 } else { 0 }
}

/// Serialize an optional [`Provenance`] bundle:
/// `[1-byte presence][source][confidence][note][correlation_id][principal]`.
///
/// The five fields are only present when the outer presence byte is nonzero;
/// each is itself independently optional (see [`serialize_opt_str`] /
/// [`serialize_opt_f64`]). Written unconditionally by writers on this format
/// version -- readers on older WAL versions never look for these bytes at
/// all (see `WAL_VERSION_PROVENANCE` / `WAL_VERSION_PROVENANCE_PRINCIPAL`
/// in `segment_reader.rs`; `principal` was added by Issue #3350).
#[inline]
fn serialize_provenance_into(provenance: Option<&Provenance>, buffer: &mut Vec<u8>) {
    match provenance {
        None => buffer.push(0),
        Some(p) => {
            buffer.push(1);
            serialize_opt_str(p.source(), buffer);
            serialize_opt_f64(p.confidence(), buffer);
            serialize_opt_str(p.note(), buffer);
            serialize_opt_str(p.correlation_id(), buffer);
            serialize_opt_str(p.principal(), buffer);
        }
    }
}

/// Byte size of an optional [`Provenance`] bundle as serialized by
/// [`serialize_provenance_into`].
#[inline]
fn provenance_serialized_size(provenance: Option<&Provenance>) -> usize {
    match provenance {
        None => 1,
        Some(p) => {
            1 + opt_str_size(p.source())
                + opt_f64_size(p.confidence())
                + opt_str_size(p.note())
                + opt_str_size(p.correlation_id())
                + opt_str_size(p.principal())
        }
    }
}

/// Estimate the required buffer capacity for serializing a WAL entry.
///
/// This function provides an upper-bound estimate of the buffer size needed
/// to serialize a WAL entry, allowing pre-allocation to avoid reallocations
/// during the hot-path serialization process.
///
/// # Why Estimate Instead of Exact Size?
///
/// Property maps contain nested, variable-length elements (Strings, Arrays, Vectors).
/// Calculating the *exact* byte-for-byte size requires iterating through the entire
/// property map. Instead of doing a full pass before serialization, we use a
/// conservative upper-bound estimate. Slightly over-allocating a `Vec` is vastly
/// cheaper (CPU cycles) than traversing the properties twice or hitting a memory
/// reallocation mid-serialization.
///
/// # Size Breakdown
///
/// Fixed overhead (per entry):
/// - LSN: 8 bytes
/// - Timestamp (HybridTimestamp): 12 bytes
/// - Checksum: 4 bytes
/// - Total fixed: 24 bytes
///
/// Variable sizes by operation:
/// - `CreateNode`: 1 (op type) + 8 (node_id) + 8 (version_id) + 4 (label ID) +
///   properties size + 12 (Timestamp)
/// - `CreateEdge`: 1 (op type) + 8 (edge_id) + 8 (version_id) + 8 (source) +
///   8 (target) + 4 (label ID) + properties size + 12 (Timestamp)
/// - `UpdateNode`: 1 (op type) + 8 (node_id) + 8 (version_id) + 4 (label ID) +
///   properties size + 12 (Timestamp)
/// - `UpdateEdge`: 1 (op type) + 8 (edge_id) + 8 (version_id) + 4 (label ID) +
///   properties size + 12 (Timestamp)
/// - `DeleteNode`: 1 (op type) + 8 (node_id) + 12 (Timestamp) = 21 bytes
/// - `DeleteEdge`: 1 (op type) + 8 (edge_id) + 12 (Timestamp) = 21 bytes
/// - `Checkpoint`: 1 (op type) + 8 (lsn) + 12 (timestamp) = 21 bytes
///
/// # Returns
///
/// An estimated capacity in bytes. The estimate is conservative (may slightly
/// over-allocate) to ensure the buffer doesn't need to grow during serialization.
///
/// # Performance Impact
///
/// Pre-allocating the correct capacity eliminates dynamic reallocation overhead,
/// which is especially important for the high-throughput WAL write path. Typical
/// savings are 10-30% reduction in allocation overhead for property-heavy operations.
///
/// # Examples
///
/// ```rust
/// use aletheiadb::storage::wal::entry::{WalOperation, LSN};
/// use aletheiadb::core::id::NodeId;
/// use aletheiadb::core::temporal::Timestamp;
///
/// // A lightweight operation without properties
/// // (Using timestamp from wallclock because internal constructor is private)
/// let delete_op = WalOperation::DeleteNode {
///     node_id: NodeId::try_from(1).unwrap(),
///     valid_from: Timestamp::from(12345),
///     version_id: None, // no logged tombstone id (synthesized on replay)
///     provenance: None, // no acting-principal attribution (#3427)
/// };
///
/// // Fixed overhead (24 bytes) + DeleteNode payload (21 bytes)
/// // Note: This function is pub(crate) so we can't directly call it in doctests
/// // let capacity = estimate_entry_capacity(&delete_op);
/// // assert_eq!(capacity, 45);
/// ```
pub(crate) fn estimate_entry_capacity(operation: &WalOperation) -> usize {
    // Fixed overhead: LSN (8) + Timestamp (12) + Checksum (4)
    const FIXED_OVERHEAD: usize = 24;
    // Timestamp (HybridTimestamp) is always 12 bytes (wallclock + logical)
    const TIMESTAMP_SIZE: usize = 12;

    let variable_size = match operation {
        WalOperation::CreateNode {
            label,
            properties,
            provenance,
            ..
        } => {
            // op type (1) + node_id (8) + version_id (8, #4143) + label ([len:4][utf8], #3506) + properties + valid_from (12) + provenance
            let base = 1 + 8 + 8 + label_serialized_size(*label) + TIMESTAMP_SIZE;
            base + properties.serialized_size() + provenance_serialized_size(provenance.as_ref())
        }
        WalOperation::CreateEdge {
            label,
            properties,
            provenance,
            ..
        } => {
            // op type (1) + edge_id (8) + version_id (8, #4143) + source (8) + target (8) + label ([len:4][utf8], #3506) + properties + valid_from (12) + provenance
            let base = 1 + 8 + 8 + 8 + 8 + label_serialized_size(*label) + TIMESTAMP_SIZE;
            base + properties.serialized_size() + provenance_serialized_size(provenance.as_ref())
        }
        WalOperation::UpdateNode {
            label,
            properties,
            provenance,
            ..
        } => {
            // op type (1) + node_id (8) + version_id (8) + label ([len:4][utf8], #3506) + properties + valid_from (12) + provenance
            let base = 1 + 8 + 8 + label_serialized_size(*label) + TIMESTAMP_SIZE;
            base + properties.serialized_size() + provenance_serialized_size(provenance.as_ref())
        }
        WalOperation::UpdateEdge {
            label,
            properties,
            provenance,
            ..
        } => {
            // op type (1) + edge_id (8) + version_id (8) + label ([len:4][utf8], #3506) + properties + valid_from (12) + provenance
            let base = 1 + 8 + 8 + label_serialized_size(*label) + TIMESTAMP_SIZE;
            base + properties.serialized_size() + provenance_serialized_size(provenance.as_ref())
        }
        WalOperation::DeleteNode { provenance, .. } => {
            // op type (1) + node_id (8) + valid_from (12) + version_id (8, #3406)
            // + provenance blob (#3427)
            1 + 8 + TIMESTAMP_SIZE + 8 + provenance_serialized_size(provenance.as_ref())
        }
        WalOperation::DeleteEdge { provenance, .. } => {
            // op type (1) + edge_id (8) + valid_from (12) + version_id (8, #3406)
            // + provenance blob (#3427)
            1 + 8 + TIMESTAMP_SIZE + 8 + provenance_serialized_size(provenance.as_ref())
        }
        WalOperation::RetractNode { provenance, .. } => {
            // op type (1) + node_id (8) + valid_to (12) + version_id (8, #3406)
            // + provenance blob (#3427)
            1 + 8 + TIMESTAMP_SIZE + 8 + provenance_serialized_size(provenance.as_ref())
        }
        WalOperation::RetractEdge { provenance, .. } => {
            // op type (1) + edge_id (8) + valid_to (12) + version_id (8, #3406)
            // + provenance blob (#3427)
            1 + 8 + TIMESTAMP_SIZE + 8 + provenance_serialized_size(provenance.as_ref())
        }
        WalOperation::Checkpoint { .. } => {
            // op type (1) + lsn (8) + timestamp (12)
            1 + 8 + 12
        }
        WalOperation::DeclareUniqueConstraint { label, property }
        | WalOperation::DropUniqueConstraint { label, property } => {
            // op type (1) + label ([len:4][utf8]) + property ([len:4][utf8], #3506)
            1 + label_serialized_size(*label) + label_serialized_size(*property)
        }
        WalOperation::BeginTx { .. } => {
            // op type (1) + tx_id (8)
            1 + 8
        }
        WalOperation::CommitTx { .. } => {
            // op type (1) + tx_id (8) + entry_count (4) + commit_timestamp (12)
            1 + 8 + 4 + TIMESTAMP_SIZE
        }
        WalOperation::AbortTx { .. } => {
            // op type (1) + tx_id (8) + begin_lsn (8)
            1 + 8 + 8
        }
    };

    FIXED_OVERHEAD + variable_size
}

/// Serialize a WAL entry components into the provided buffer
///
/// This allows serialization without creating a `WalEntry` wrapper. By providing
/// a mutable buffer, callers can reuse memory across multiple serializations,
/// preventing the allocator from becoming a bottleneck during heavy write bursts.
///
/// # Memory Management
///
/// This function **appends** to the provided buffer. It is the caller's
/// responsibility to clear the buffer (`buffer.clear()`) before reuse to maintain
/// its capacity without retaining stale data.
///
/// # Format Structure
///
/// 1. `LSN` (8 bytes, little-endian)
/// 2. `Timestamp` (12 bytes, Phase 2 HybridTimestamp)
/// 3. `Checksum` Placeholder (4 bytes of zeroes)
/// 4. Operation Payload (`OP_*` tag + specific fields)
/// 5. (After payload is written, a CRC32 checksum is calculated and written into the placeholder).
///
/// # Examples
///
/// ```rust
/// use aletheiadb::storage::wal::entry::{WalOperation, LSN};
/// use aletheiadb::core::id::NodeId;
/// use aletheiadb::core::temporal::Timestamp;
///
/// let op = WalOperation::DeleteNode {
///     node_id: NodeId::try_from(42).unwrap(),
///     valid_from: Timestamp::from(100),
///     version_id: None, // no logged tombstone id (synthesized on replay)
///     provenance: None, // no acting-principal attribution (#3427)
/// };
///
/// // 1. Pre-allocate the buffer using our estimate
/// // let capacity = estimate_entry_capacity(&op);
/// // let mut buffer = Vec::with_capacity(capacity);
///
/// // 2. Serialize
/// // serialize_operation_into(
/// //     LSN(1000),
/// //     Timestamp::from(12345),
/// //     &op,
/// //     &mut buffer
/// // ).unwrap();
///
/// // The buffer now holds the exact binary representation
/// // assert_eq!(buffer.len(), 45); // Fixed length for DeleteNode
/// ```
pub(crate) fn serialize_operation_into(
    lsn: LSN,
    timestamp: Timestamp,
    operation: &WalOperation,
    buffer: &mut Vec<u8>,
) -> Result<()> {
    serialize_operation(lsn, timestamp, operation, true, buffer)
}

/// [`serialize_operation_into`] in the layout of `WAL_VERSION_STRING_LABELS`
/// (v13), which has no version id on a create.
///
/// Only the replication server uses it, for a replica that cannot read the
/// newer layout.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn serialize_operation_without_create_ids_into(
    lsn: LSN,
    timestamp: Timestamp,
    operation: &WalOperation,
    buffer: &mut Vec<u8>,
) -> Result<()> {
    serialize_operation(lsn, timestamp, operation, false, buffer)
}

fn serialize_operation(
    lsn: LSN,
    timestamp: Timestamp,
    operation: &WalOperation,
    create_ids: bool,
    buffer: &mut Vec<u8>,
) -> Result<()> {
    // Write LSN (8 bytes)
    buffer.extend_from_slice(&lsn.0.to_le_bytes());

    // Write timestamp (12 bytes: Phase 2 HybridTimestamp)
    timestamp.serialize_into(buffer);

    // Reserve space for checksum (4 bytes) - will fill in later
    let checksum_offset = buffer.len();
    buffer.extend_from_slice(&[0u8; 4]);

    // Write operation type and data with full serialization
    match operation {
        WalOperation::CreateNode {
            node_id,
            version_id,
            label,
            properties,
            valid_from,
            provenance,
        } => {
            buffer.push(OP_CREATE_NODE);
            buffer.extend_from_slice(&node_id.as_u64().to_le_bytes());
            if create_ids {
                serialize_opt_version_id(*version_id, buffer);
            }
            serialize_label_str(*label, buffer)?;
            properties.serialize_into(buffer)?;
            valid_from.serialize_into(buffer);
            serialize_provenance_into(provenance.as_ref(), buffer);
        }
        WalOperation::CreateEdge {
            edge_id,
            version_id,
            source,
            target,
            label,
            properties,
            valid_from,
            provenance,
        } => {
            buffer.push(OP_CREATE_EDGE);
            buffer.extend_from_slice(&edge_id.as_u64().to_le_bytes());
            if create_ids {
                serialize_opt_version_id(*version_id, buffer);
            }
            buffer.extend_from_slice(&source.as_u64().to_le_bytes());
            buffer.extend_from_slice(&target.as_u64().to_le_bytes());
            serialize_label_str(*label, buffer)?;
            properties.serialize_into(buffer)?;
            valid_from.serialize_into(buffer);
            serialize_provenance_into(provenance.as_ref(), buffer);
        }
        WalOperation::UpdateNode {
            node_id,
            version_id,
            label,
            properties,
            valid_from,
            provenance,
        } => {
            buffer.push(OP_UPDATE_NODE);
            buffer.extend_from_slice(&node_id.as_u64().to_le_bytes());
            buffer.extend_from_slice(&version_id.as_u64().to_le_bytes());
            serialize_label_str(*label, buffer)?;
            properties.serialize_into(buffer)?;
            valid_from.serialize_into(buffer);
            serialize_provenance_into(provenance.as_ref(), buffer);
        }
        WalOperation::UpdateEdge {
            edge_id,
            version_id,
            label,
            properties,
            valid_from,
            provenance,
        } => {
            buffer.push(OP_UPDATE_EDGE);
            buffer.extend_from_slice(&edge_id.as_u64().to_le_bytes());
            buffer.extend_from_slice(&version_id.as_u64().to_le_bytes());
            serialize_label_str(*label, buffer)?;
            properties.serialize_into(buffer)?;
            valid_from.serialize_into(buffer);
            serialize_provenance_into(provenance.as_ref(), buffer);
        }
        WalOperation::DeleteNode {
            node_id,
            valid_from,
            version_id,
            provenance,
        } => {
            buffer.push(OP_DELETE_NODE);
            buffer.extend_from_slice(&node_id.as_u64().to_le_bytes());
            valid_from.serialize_into(buffer);
            // Issue #3406: log the tombstone version id (v9+ format). New
            // segments always use the highest version, so this field is always
            // present on disk; the sentinel handles a `None` (never produced by
            // the live path) so the encoding is total.
            serialize_opt_version_id(*version_id, buffer);
            // Issue #3427: append the acting-principal provenance blob (v11+),
            // byte-identical to the create/update encoding.
            serialize_provenance_into(provenance.as_ref(), buffer);
        }
        WalOperation::DeleteEdge {
            edge_id,
            valid_from,
            version_id,
            provenance,
        } => {
            buffer.push(OP_DELETE_EDGE);
            buffer.extend_from_slice(&edge_id.as_u64().to_le_bytes());
            valid_from.serialize_into(buffer);
            serialize_opt_version_id(*version_id, buffer);
            // Issue #3427: append the acting-principal provenance blob (v11+).
            serialize_provenance_into(provenance.as_ref(), buffer);
        }
        WalOperation::RetractNode {
            node_id,
            valid_to,
            version_id,
            provenance,
        } => {
            buffer.push(OP_RETRACT_NODE);
            buffer.extend_from_slice(&node_id.as_u64().to_le_bytes());
            valid_to.serialize_into(buffer);
            serialize_opt_version_id(*version_id, buffer);
            // Issue #3427: append the acting-principal provenance blob (v11+).
            serialize_provenance_into(provenance.as_ref(), buffer);
        }
        WalOperation::RetractEdge {
            edge_id,
            valid_to,
            version_id,
            provenance,
        } => {
            buffer.push(OP_RETRACT_EDGE);
            buffer.extend_from_slice(&edge_id.as_u64().to_le_bytes());
            valid_to.serialize_into(buffer);
            serialize_opt_version_id(*version_id, buffer);
            // Issue #3427: append the acting-principal provenance blob (v11+).
            serialize_provenance_into(provenance.as_ref(), buffer);
        }
        WalOperation::Checkpoint { lsn, timestamp } => {
            buffer.push(OP_CHECKPOINT);
            buffer.extend_from_slice(&lsn.0.to_le_bytes());
            // Phase 2: Use HybridTimestamp serialization
            timestamp.serialize_into(buffer);
        }
        WalOperation::DeclareUniqueConstraint { label, property } => {
            buffer.push(OP_DECLARE_UNIQUE_CONSTRAINT);
            serialize_label_str(*label, buffer)?;
            serialize_label_str(*property, buffer)?;
        }
        WalOperation::DropUniqueConstraint { label, property } => {
            buffer.push(OP_DROP_UNIQUE_CONSTRAINT);
            serialize_label_str(*label, buffer)?;
            serialize_label_str(*property, buffer)?;
        }
        WalOperation::BeginTx { tx_id } => {
            buffer.push(OP_BEGIN_TX);
            buffer.extend_from_slice(&tx_id.to_le_bytes());
        }
        WalOperation::CommitTx {
            tx_id,
            entry_count,
            commit_timestamp,
        } => {
            buffer.push(OP_COMMIT_TX);
            buffer.extend_from_slice(&tx_id.to_le_bytes());
            buffer.extend_from_slice(&entry_count.to_le_bytes());
            commit_timestamp.serialize_into(buffer);
        }
        WalOperation::AbortTx { tx_id, begin_lsn } => {
            buffer.push(OP_ABORT_TX);
            buffer.extend_from_slice(&tx_id.to_le_bytes());
            buffer.extend_from_slice(&begin_lsn.0.to_le_bytes());
        }
    }

    // Compute CRC32 over everything except the checksum field
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&buffer[0..checksum_offset]); // LSN + timestamp
    hasher.update(&buffer[checksum_offset + 4..]); // Operation data
    let checksum = hasher.finalize();

    // Write the checksum into the reserved space
    buffer[checksum_offset..checksum_offset + 4].copy_from_slice(&checksum.to_le_bytes());

    Ok(())
}

/// Serialize a WAL entry with CRC32 checksum into the provided buffer
///
/// This function reuses the provided buffer to avoid per-entry allocation.
/// The caller should clear the buffer before calling this function to maintain its capacity.
#[cfg(test)]
pub(crate) fn serialize_entry_into(entry: &WalEntry, buffer: &mut Vec<u8>) -> Result<()> {
    serialize_operation_into(entry.lsn, entry.timestamp, &entry.operation, buffer)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod prop_tests;
