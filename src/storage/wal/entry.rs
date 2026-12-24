//! WAL entry types and definitions.

use crate::core::{
    id::{EdgeId, NodeId, VersionId},
    interning::InternedString,
    property::PropertyMap,
    provenance::Provenance,
    temporal::{Timestamp, time},
};

/// Maximum size of a single WAL entry in bytes (64 MB).
///
/// This limit prevents DoS attacks where a malicious user constructs a huge
/// entry (e.g., 1GB PropertyMap) to exhaust memory in the WAL ring buffer.
/// Since the ring buffer has fixed slot count (default 1024), unbounded entry
/// size would allow unbounded memory usage (1024 * 1GB = 1TB).
///
/// The limit is set to 64MB to match the default segment size. Entries larger
/// than this would force immediate segment rotation anyway.
pub const MAX_WAL_ENTRY_SIZE: usize = 64 * 1024 * 1024;

/// Log Sequence Number - monotonically increasing identifier for WAL entries
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LSN(pub u64);

impl LSN {
    /// Create the first LSN
    pub fn initial() -> Self {
        LSN(1)
    }

    /// Get the next LSN
    pub fn next(&self) -> Self {
        LSN(self.0 + 1)
    }
}

/// WAL operation types
#[derive(Debug, Clone, PartialEq)]
pub enum WalOperation {
    /// Create a new node
    CreateNode {
        /// The node ID
        node_id: NodeId,
        /// The version ID that the live write path gave the node (Issue
        /// #4143). Replay reuses it, so an id that a client or the provenance
        /// chain holds stays valid. `None` for segments written before
        /// `WAL_VERSION_CREATE_VERSION_ID` (v17/v18): replay then makes an id.
        version_id: Option<VersionId>,
        /// The node label (interned for efficiency)
        label: InternedString,
        /// The node properties
        properties: PropertyMap,
        /// When the node became valid in reality (user-controlled)
        valid_from: Timestamp,
        /// Write-time provenance bundle (Issue #3224), if supplied.
        provenance: Option<Provenance>,
    },
    /// Create a new edge
    CreateEdge {
        /// The edge ID
        edge_id: EdgeId,
        /// The version ID that the live write path gave the edge (Issue
        /// #4143). See [`WalOperation::CreateNode`]'s `version_id`.
        version_id: Option<VersionId>,
        /// The source node ID
        source: NodeId,
        /// The target node ID
        target: NodeId,
        /// The edge label (interned for efficiency)
        label: InternedString,
        /// The edge properties
        properties: PropertyMap,
        /// When the edge became valid in reality (user-controlled)
        valid_from: Timestamp,
        /// Write-time provenance bundle (Issue #3224), if supplied.
        provenance: Option<Provenance>,
    },
    /// Update node (creates new version)
    UpdateNode {
        /// The node ID
        node_id: NodeId,
        /// The version ID
        version_id: VersionId,
        /// The new label (interned for efficiency)
        label: InternedString,
        /// The new properties
        properties: PropertyMap,
        /// When this update became valid in reality (user-controlled)
        valid_from: Timestamp,
        /// Write-time provenance bundle (Issue #3224), if supplied.
        provenance: Option<Provenance>,
    },
    /// Update edge (creates new version)
    UpdateEdge {
        /// The edge ID
        edge_id: EdgeId,
        /// The version ID
        version_id: VersionId,
        /// The new label (interned for efficiency)
        label: InternedString,
        /// The new properties
        properties: PropertyMap,
        /// When this update became valid in reality (user-controlled)
        valid_from: Timestamp,
        /// Write-time provenance bundle (Issue #3224), if supplied.
        provenance: Option<Provenance>,
    },
    /// Delete a node
    DeleteNode {
        /// The node ID
        node_id: NodeId,
        /// When the deletion became valid (typically commit time)
        valid_from: Timestamp,
        /// The tombstone version ID assigned by the live write path (Issue
        /// #3406). Logged so replay reproduces the exact same version chain
        /// instead of synthesizing a (potentially colliding) id. `None` for
        /// segments written before `WAL_VERSION_DELETE_VERSION_ID` (v9/v10),
        /// which fall back to synthesis during replay.
        version_id: Option<VersionId>,
        /// Write-time provenance bundle recording the acting principal for the
        /// deletion (Issue #3427), if supplied. `None` for segments written
        /// before `WAL_VERSION_DESTRUCTIVE_PROVENANCE` (v11/v12), which carry no
        /// provenance blob on the delete/retract payloads.
        provenance: Option<Provenance>,
    },
    /// Delete an edge
    DeleteEdge {
        /// The edge ID
        edge_id: EdgeId,
        /// When the deletion became valid (typically commit time)
        valid_from: Timestamp,
        /// The tombstone version ID assigned by the live write path (Issue
        /// #3406). See [`WalOperation::DeleteNode`]'s `version_id`.
        version_id: Option<VersionId>,
        /// Write-time provenance bundle (Issue #3427). See
        /// [`WalOperation::DeleteNode`]'s `provenance`.
        provenance: Option<Provenance>,
    },
    /// Retract a node: close its valid-time interval at `valid_to` without
    /// deleting its history (Issue #3230).
    RetractNode {
        /// The node ID
        node_id: NodeId,
        /// When the fact stopped being true in the real world (user-controlled)
        valid_to: Timestamp,
        /// The retraction (closing) version ID assigned by the live write path
        /// (Issue #3406). See [`WalOperation::DeleteNode`]'s `version_id`.
        version_id: Option<VersionId>,
        /// Write-time provenance bundle (Issue #3427). See
        /// [`WalOperation::DeleteNode`]'s `provenance`.
        provenance: Option<Provenance>,
    },
    /// Retract an edge: close its valid-time interval at `valid_to` without
    /// deleting its history (Issue #3230).
    RetractEdge {
        /// The edge ID
        edge_id: EdgeId,
        /// When the relationship stopped being true in the real world (user-controlled)
        valid_to: Timestamp,
        /// The retraction (closing) version ID assigned by the live write path
        /// (Issue #3406). See [`WalOperation::DeleteNode`]'s `version_id`.
        version_id: Option<VersionId>,
        /// Write-time provenance bundle (Issue #3427). See
        /// [`WalOperation::DeleteNode`]'s `provenance`.
        provenance: Option<Provenance>,
    },
    /// Checkpoint marker - indicates a snapshot was taken
    Checkpoint {
        /// The LSN at checkpoint
        lsn: LSN,
        /// When the checkpoint was created
        timestamp: Timestamp,
    },
    /// Declare a new uniqueness constraint (label, property).
    DeclareUniqueConstraint {
        /// The node label the constraint is scoped to.
        label: InternedString,
        /// The property key the constraint is on.
        property: InternedString,
    },
    /// Drop a uniqueness constraint (label, property).
    DropUniqueConstraint {
        /// The node label the constraint was scoped to.
        label: InternedString,
        /// The property key the constraint was on.
        property: InternedString,
    },
    /// Open a transaction frame (Issue #3413).
    ///
    /// Written as the FIRST entry of a committing `WriteTransaction`'s WAL
    /// batch (before its data ops), inside the SAME atomic `append_batch`
    /// allocation as the ops and the terminal [`WalOperation::CommitTx`]. Its
    /// presence tells replay "the following data ops belong to a transaction
    /// and must be buffered until the matching commit record"; its ABSENCE
    /// (a raw `append`/`append_async`, a control op, or a legacy pre-v7
    /// segment) keeps the immediate-apply path, so no existing non-framed
    /// producer is disturbed.
    BeginTx {
        /// The originating `WriteTransaction` id (provenance + pair matching).
        tx_id: u64,
    },
    /// Close (commit) a transaction frame (Issue #3413).
    ///
    /// Written as the LAST entry of a committing `WriteTransaction`'s WAL
    /// batch, in the same atomic `append_batch` allocation as its
    /// [`WalOperation::BeginTx`] and data ops. Carries the authoritative
    /// bi-temporal commit timestamp that replay re-stamps onto EVERY buffered
    /// version of the transaction (fixing per-op timestamp bisection), plus
    /// the data-op `entry_count` as a batch-integrity check. Only when this
    /// marker is durable does replay apply the buffered ops; a batch whose
    /// marker never reached disk (an uncommitted crash tail) is discarded
    /// whole.
    CommitTx {
        /// The originating `WriteTransaction` id (must match the frame's
        /// [`WalOperation::BeginTx`]).
        tx_id: u64,
        /// Number of DATA ops in this transaction (excludes Begin/Commit).
        entry_count: u32,
        /// The authoritative transaction commit timestamp.
        commit_timestamp: Timestamp,
    },
    /// Abort a transaction frame that was already appended (Issue #3799).
    ///
    /// The commit path writes this record when the commit step in the append,
    /// or the apply, fails. Recovery, PITR, and the replica applier then drop
    /// the band that starts at `begin_lsn`. The record always comes after its
    /// band, but the match does not depend on order.
    AbortTx {
        /// The `tx_id` of the band's [`WalOperation::BeginTx`].
        tx_id: u64,
        /// The LSN of the band's [`WalOperation::BeginTx`]. Transaction ids
        /// restart in each process, so the LSN is the unique key.
        begin_lsn: LSN,
    },
}

/// A single WAL entry.
///
/// # Binary Format
///
/// WAL entries are serialized to disk with the following layout (little-endian):
///
/// ```text
/// ┌──────────┬───────────┬───────────────┬───────────────┬──────────────────┐
/// │ LSN (8b) │ Time (12b)│ Checksum (4b) │ Op Type (1b)  │ Operation Data...│
/// └──────────┴───────────┴───────────────┴───────────────┴──────────────────┘
/// ```
///
/// - **LSN** (8 bytes): Log Sequence Number for ordering.
/// - **Time** (12 bytes): [`Timestamp`] (HybridTimestamp) - 8 bytes wallclock, 4 bytes logical.
/// - **Checksum** (4 bytes): CRC32 of the entry (excluding the checksum field itself).
/// - **Op Type** (1 byte): Tag identifying the [`WalOperation`] variant.
/// - **Operation Data**: Variable-length data specific to the operation type.
///
/// See `src/storage/wal/serialization.rs` for detailed serialization logic.
#[derive(Debug, Clone, PartialEq)]
pub struct WalEntry {
    /// Log sequence number - unique, monotonically increasing identifier.
    pub lsn: LSN,
    /// Timestamp when the entry was logged (Hybrid Logical Clock).
    pub timestamp: Timestamp,
    /// The actual database operation (CreateNode, UpdateEdge, etc.).
    pub operation: WalOperation,
    /// CRC32 checksum for data integrity verification.
    ///
    /// The checksum is computed over the entire serialized entry, excluding the checksum field itself.
    pub checksum: u32,
    /// Whether this entry was read from a transaction-framing-capable segment
    /// (WAL format version >= `WAL_VERSION_TX_FRAMING`, Issue #3413).
    ///
    /// Additive, in-memory-only metadata set by the segment parsers from the
    /// segment header version; it is NOT part of the serialized entry. Replay
    /// uses it to keep legacy (pre-v7) segments on the immediate-apply path:
    /// only framed entries can participate in `BeginTx`/`CommitTx` buffering.
    /// Entries constructed in-process (e.g. via [`WalEntry::new`]) default to
    /// `false` — the flag is meaningful only for entries recovered from disk.
    pub framed: bool,
    /// The WAL segment/payload format version this entry was decoded from
    /// (`None` for entries constructed in-process, `Some(v)` for entries
    /// recovered from disk), Issue #3746.
    ///
    /// Additive, in-memory-only metadata set by the segment parsers from the
    /// segment header (mapped to its plaintext payload version); like
    /// [`framed`](Self::framed) it is NOT part of the serialized entry — the
    /// on-disk format is unchanged. Recovery uses it to detect a pre-v13 WAL
    /// tail (labels encoded as raw process-local interner ids) that would be
    /// replayed under a differently-ordered interner and silently corrupt those
    /// labels; `open()` refuses such a tail instead of replaying it (see
    /// `carries_string_labels` and
    /// `StorageError::PreV13WalTailRequiresMigration`). Entries constructed
    /// in-process (e.g. via [`WalEntry::new`]) default to `None` — the version
    /// is meaningful only for entries recovered from disk.
    pub segment_version: Option<u8>,
}

impl WalEntry {
    /// Create a new WAL entry with computed checksum
    pub fn new(lsn: LSN, operation: WalOperation) -> Self {
        let timestamp = time::now();
        // Checksum will be computed during serialization
        WalEntry {
            lsn,
            timestamp,
            operation,
            checksum: 0, // Will be set during serialization
            framed: false,
            segment_version: None,
        }
    }

    /// Verify the checksum against serialized data
    pub fn verify_checksum(&self, serialized_data: &[u8]) -> bool {
        // Phase 2: Checksum now at bytes 20-24 (LSN=8 + HybridTimestamp=12)
        if serialized_data.len() < 24 {
            return false;
        }
        let stored_checksum = u32::from_le_bytes([
            serialized_data[20],
            serialized_data[21],
            serialized_data[22],
            serialized_data[23],
        ]);

        // Compute checksum over everything except the checksum field itself
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&serialized_data[0..20]); // LSN + timestamp
        hasher.update(&serialized_data[24..]); // Operation data
        let computed = hasher.finalize();

        stored_checksum == computed
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sentry_tests;
