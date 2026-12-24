//! Write buffering for uncommitted transaction changes

use crate::core::error::{Result, StorageError};
use crate::core::hasher::IdentityHasher;
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::interning::InternedString;
use crate::core::property::PropertyMap;
use crate::core::provenance::Provenance;
use crate::core::temporal::Timestamp;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::sync::Arc;

type FastHashMap<K, V> = HashMap<K, V, BuildHasherDefault<IdentityHasher>>;

/// Buffered write operation
///
/// Represents an uncommitted write operation that will be applied
/// atomically when the transaction commits.
///
/// ## Bi-Temporal Semantics
///
/// Each write variant stores `valid_from` (when the fact became true in reality),
/// but not `transaction_time` (which is only known at commit time). This enables
/// true bi-temporal semantics where valid_time can be backdated independently
/// of when the transaction commits.
#[derive(Debug, Clone)]
pub enum BufferedWrite {
    /// Create a new node
    CreateNode {
        /// Node ID
        node_id: NodeId,
        /// Version ID for this node
        version_id: VersionId,
        /// Node label
        label: InternedString,
        /// Node properties
        properties: PropertyMap,
        /// When the node became valid in reality (user-controlled)
        valid_from: Timestamp,
        /// Write-time provenance bundle (Issue #3224), if supplied.
        provenance: Option<Arc<Provenance>>,
    },
    /// Create a new edge
    CreateEdge {
        /// Edge ID
        edge_id: EdgeId,
        /// Version ID for this edge
        version_id: VersionId,
        /// Source node ID
        source: NodeId,
        /// Target node ID
        target: NodeId,
        /// Edge label
        label: InternedString,
        /// Edge properties
        properties: PropertyMap,
        /// When the edge became valid in reality (user-controlled)
        valid_from: Timestamp,
        /// Write-time provenance bundle (Issue #3224), if supplied.
        provenance: Option<Arc<Provenance>>,
    },
    /// Update an existing node (creates new version)
    UpdateNode {
        /// Node ID being updated
        node_id: NodeId,
        /// New version ID
        version_id: VersionId,
        /// Node label (preserved from existing)
        label: InternedString,
        /// New properties
        properties: PropertyMap,
        /// When this update became valid in reality (user-controlled)
        valid_from: Timestamp,
        /// Write-time provenance bundle (Issue #3224), if supplied.
        provenance: Option<Arc<Provenance>>,
    },
    /// Update an existing edge (creates new version)
    UpdateEdge {
        /// Edge ID being updated
        edge_id: EdgeId,
        /// New version ID
        version_id: VersionId,
        /// Source node (preserved from existing)
        source: NodeId,
        /// Target node (preserved from existing)
        target: NodeId,
        /// Edge label (preserved from existing)
        label: InternedString,
        /// New properties
        properties: PropertyMap,
        /// When this update became valid in reality (user-controlled)
        valid_from: Timestamp,
        /// Write-time provenance bundle (Issue #3224), if supplied.
        provenance: Option<Arc<Provenance>>,
    },
    /// Delete a node
    DeleteNode {
        /// Node ID to delete
        node_id: NodeId,
        /// When the deletion became valid in reality (user-controlled)
        valid_from: Timestamp,
        /// Write-time provenance bundle recording the acting principal on the
        /// tombstone version (Issue #3427), if supplied.
        provenance: Option<Arc<Provenance>>,
    },
    /// Delete an edge
    DeleteEdge {
        /// Edge ID to delete
        edge_id: EdgeId,
        /// When the deletion became valid in reality (user-controlled)
        valid_from: Timestamp,
        /// Write-time provenance bundle recording the acting principal on the
        /// tombstone version (Issue #3427), if supplied.
        provenance: Option<Arc<Provenance>>,
    },
    /// Retract a node: close its valid-time interval at `valid_to` without
    /// deleting its history (Issue #3230).
    RetractNode {
        /// Node ID to retract
        node_id: NodeId,
        /// When the fact stopped being true in reality (user-controlled)
        valid_to: Timestamp,
        /// Write-time provenance bundle recording the acting principal on the
        /// retraction version (Issue #3427), if supplied.
        provenance: Option<Arc<Provenance>>,
    },
    /// Retract an edge: close its valid-time interval at `valid_to` without
    /// deleting its history (Issue #3230).
    RetractEdge {
        /// Edge ID to retract
        edge_id: EdgeId,
        /// When the relationship stopped being true in reality (user-controlled)
        valid_to: Timestamp,
        /// Write-time provenance bundle recording the acting principal on the
        /// retraction version (Issue #3427), if supplied.
        provenance: Option<Arc<Provenance>>,
    },
}

impl BufferedWrite {
    /// Return the node ID if this operation applies to a node
    pub fn node_id(&self) -> Option<NodeId> {
        match self {
            Self::CreateNode { node_id, .. } => Some(*node_id),
            Self::UpdateNode { node_id, .. } => Some(*node_id),
            Self::DeleteNode { node_id, .. } => Some(*node_id),
            Self::RetractNode { node_id, .. } => Some(*node_id),
            _ => None,
        }
    }

    /// Return the edge ID if this operation applies to an edge
    pub fn edge_id(&self) -> Option<EdgeId> {
        match self {
            Self::CreateEdge { edge_id, .. } => Some(*edge_id),
            Self::UpdateEdge { edge_id, .. } => Some(*edge_id),
            Self::DeleteEdge { edge_id, .. } => Some(*edge_id),
            Self::RetractEdge { edge_id, .. } => Some(*edge_id),
            _ => None,
        }
    }

    /// Return a reference to the properties map if the operation has one
    pub fn properties(&self) -> Option<&PropertyMap> {
        match self {
            Self::CreateNode { properties, .. } => Some(properties),
            Self::UpdateNode { properties, .. } => Some(properties),
            Self::CreateEdge { properties, .. } => Some(properties),
            Self::UpdateEdge { properties, .. } => Some(properties),
            _ => None,
        }
    }

    /// Return a mutable reference to the properties map if the operation has one
    /// (Issue #3359, PR-1b: in-place crypto-shred sealing of the buffer before
    /// WAL logging).
    #[cfg(feature = "audit-export")]
    pub(crate) fn properties_mut(&mut self) -> Option<&mut PropertyMap> {
        match self {
            Self::CreateNode { properties, .. } => Some(properties),
            Self::UpdateNode { properties, .. } => Some(properties),
            Self::CreateEdge { properties, .. } => Some(properties),
            Self::UpdateEdge { properties, .. } => Some(properties),
            _ => None,
        }
    }

    /// Check if this is a node operation
    pub fn is_node_operation(&self) -> bool {
        matches!(
            self,
            Self::CreateNode { .. }
                | Self::UpdateNode { .. }
                | Self::DeleteNode { .. }
                | Self::RetractNode { .. }
        )
    }

    /// Check if this is an edge operation
    pub fn is_edge_operation(&self) -> bool {
        matches!(
            self,
            Self::CreateEdge { .. }
                | Self::UpdateEdge { .. }
                | Self::DeleteEdge { .. }
                | Self::RetractEdge { .. }
        )
    }

    /// Check if this operation modifies edge structure
    ///
    /// RetractEdge counts: like DeleteEdge, it removes the edge from
    /// current storage, changing the adjacency topology.
    pub fn is_edge_structure_modification(&self) -> bool {
        matches!(
            self,
            Self::CreateEdge { .. } | Self::DeleteEdge { .. } | Self::RetractEdge { .. }
        )
    }
}

/// Default maximum number of operations per transaction (DoS protection)
///
/// Set to 50,000 to accommodate realistic batch operations (imports, migrations)
/// while still providing protection against unbounded memory growth from malicious
/// or buggy clients. Production workloads commonly need >10k ops per transaction.
pub const DEFAULT_MAX_OPERATIONS: usize = 50_000;

/// Write buffer for collecting uncommitted changes
///
/// Buffers all write operations in a transaction until commit time,
/// enabling atomicity and validation before applying changes.
pub struct WriteBuffer {
    /// Buffered operations in order
    operations: Vec<BufferedWrite>,

    /// Quick lookup: which nodes have been written to
    /// Maps NodeId → index in operations vector
    ///
    /// Using IdentityHasher avoids SipHash overhead since NodeId is already a high-quality unique u64 ID.
    modified_nodes: FastHashMap<NodeId, usize>,

    /// Quick lookup: which edges have been written to
    /// Maps EdgeId → index in operations vector
    ///
    /// Using IdentityHasher avoids SipHash overhead since EdgeId is already a high-quality unique u64 ID.
    modified_edges: FastHashMap<EdgeId, usize>,

    /// Maximum number of operations allowed (DoS protection)
    max_operations: usize,

    /// Track whether any vector properties were written in this transaction.
    /// This flag is used to optimize the commit path by only triggering
    /// temporal vector index updates when vector data was actually modified.
    has_vector_operations: bool,

    /// Track whether any edge structure changes occurred in this transaction.
    /// This flag is used to optimize the commit path by only calling
    /// compact_adjacency() when the graph topology was modified.
    /// Only CreateEdge and DeleteEdge set this flag; UpdateEdge does not,
    /// since property-only updates don't affect adjacency structure.
    has_edge_operations: bool,
}

impl WriteBuffer {
    /// Create a new empty write buffer with default capacity limit
    ///
    /// ## Examples
    ///
    /// ```rust
    /// use aletheiadb::api::transaction::WriteBuffer;
    ///
    /// let buffer = WriteBuffer::new();
    /// assert!(buffer.is_empty());
    /// ```
    pub fn new() -> Self {
        Self::with_max_operations(DEFAULT_MAX_OPERATIONS)
    }

    /// Create a write buffer with a custom maximum operations limit
    pub fn with_max_operations(max_operations: usize) -> Self {
        WriteBuffer {
            operations: Vec::new(),
            modified_nodes: FastHashMap::default(),
            modified_edges: FastHashMap::default(),
            max_operations,
            has_vector_operations: false,
            has_edge_operations: false,
        }
    }

    /// Create a write buffer with pre-allocated capacity
    ///
    /// Sets max_operations to the requested capacity to avoid confusing behavior
    /// where the buffer is pre-allocated but still enforces the default limit.
    pub fn with_capacity(capacity: usize) -> Self {
        WriteBuffer {
            operations: Vec::with_capacity(capacity),
            modified_nodes: FastHashMap::with_capacity_and_hasher(
                capacity / 2,
                BuildHasherDefault::default(),
            ),
            modified_edges: FastHashMap::with_capacity_and_hasher(
                capacity / 2,
                BuildHasherDefault::default(),
            ),
            max_operations: capacity,
            has_vector_operations: false,
            has_edge_operations: false,
        }
    }

    /// Add a write operation to the buffer
    ///
    /// Returns an error if the maximum number of operations is exceeded (DoS protection).
    ///
    /// ## Examples
    ///
    /// ```rust
    /// use aletheiadb::api::transaction::{WriteBuffer, BufferedWrite};
    /// use aletheiadb::core::id::{NodeId, VersionId};
    /// use aletheiadb::core::interning::GLOBAL_INTERNER;
    /// use aletheiadb::core::property::PropertyMap;
    /// use aletheiadb::core::temporal::time;
    ///
    /// let mut buffer = WriteBuffer::new();
    /// let node_id = NodeId::new(1).unwrap();
    /// let version_id = VersionId::new(1).unwrap();
    /// let label = GLOBAL_INTERNER.intern("Person").unwrap();
    ///
    /// buffer.add(BufferedWrite::CreateNode {
    ///     node_id,
    ///     version_id,
    ///     label,
    ///     properties: PropertyMap::new(),
    ///     valid_from: time::now(),
    ///     provenance: None,
    /// }).unwrap();
    ///
    /// assert_eq!(buffer.len(), 1);
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn add(&mut self, write: BufferedWrite) -> Result<()> {
        // Check capacity limit (DoS protection)
        if self.operations.len() >= self.max_operations {
            return Err(StorageError::CapacityExceeded {
                resource: "transaction operations".to_string(),
                current: self.operations.len(),
                limit: self.max_operations,
            }
            .into());
        }

        let index = self.operations.len();

        // Track which entities are modified for conflict detection
        if let Some(node_id) = write.node_id() {
            self.modified_nodes.insert(node_id, index);
        } else if let Some(edge_id) = write.edge_id() {
            self.modified_edges.insert(edge_id, index);
        }

        // Check if this operation contains vector properties
        if let Some(properties) = write.properties() {
            self.has_vector_operations |= properties.contains_vector();
        }

        // Check if edge structure was modified
        if write.is_edge_structure_modification() {
            self.has_edge_operations = true;
        }

        self.operations.push(write);
        Ok(())
    }

    /// Get all operations in order
    pub fn operations(&self) -> &[BufferedWrite] {
        &self.operations
    }

    /// Mutable access to all operations in order (Issue #3359, PR-1b: in-place
    /// crypto-shred sealing of buffered property maps before WAL logging).
    #[cfg(feature = "audit-export")]
    pub(crate) fn operations_mut(&mut self) -> &mut [BufferedWrite] {
        &mut self.operations
    }

    /// Check if a node has been modified in this buffer
    pub fn has_modified_node(&self, node_id: NodeId) -> bool {
        self.modified_nodes.contains_key(&node_id)
    }

    /// Check if an edge has been modified in this buffer
    pub fn has_modified_edge(&self, edge_id: EdgeId) -> bool {
        self.modified_edges.contains_key(&edge_id)
    }

    /// Get the buffered write for a node, if any
    pub fn get_node_write(&self, node_id: NodeId) -> Option<&BufferedWrite> {
        self.modified_nodes
            .get(&node_id)
            .map(|&index| &self.operations[index])
    }

    /// Get the buffered write for an edge, if any
    pub fn get_edge_write(&self, edge_id: EdgeId) -> Option<&BufferedWrite> {
        self.modified_edges
            .get(&edge_id)
            .map(|&index| &self.operations[index])
    }

    /// Clear all buffered operations
    pub fn clear(&mut self) {
        self.operations.clear();
        self.modified_nodes.clear();
        self.modified_edges.clear();
        self.has_vector_operations = false;
        self.has_edge_operations = false;
    }

    /// Get the number of buffered operations
    pub fn len(&self) -> usize {
        self.operations.len()
    }

    /// Check if buffer is empty
    pub fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }

    /// Check if this transaction contains any vector property operations.
    ///
    /// This is used to optimize the commit path by only triggering valid_from
    /// vector index updates when vector data was actually modified.
    pub fn has_vector_operations(&self) -> bool {
        self.has_vector_operations
    }

    /// Mark that this transaction contains vector property operations.
    ///
    /// This is typically called when deleting entities that contain vector
    /// properties, ensuring the temporal vector index is notified even though
    /// the delete operation itself doesn't include property data in the buffer.
    pub fn mark_has_vector_operations(&mut self) {
        self.has_vector_operations = true;
    }

    /// Check whether any edge structure changes occurred in this transaction.
    ///
    /// This is used to optimize the commit path by only calling compact_adjacency()
    /// when the graph topology was modified. Returns true only for CreateEdge and
    /// DeleteEdge operations; UpdateEdge (property-only changes) returns false.
    pub fn has_edge_operations(&self) -> bool {
        self.has_edge_operations
    }
}

impl Default for WriteBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl From<&BufferedWrite> for crate::storage::wal::WalOperation {
    fn from(write: &BufferedWrite) -> Self {
        match write {
            BufferedWrite::CreateNode {
                node_id,
                version_id,
                label,
                properties,
                valid_from,
                provenance,
            } => crate::storage::wal::WalOperation::CreateNode {
                node_id: *node_id,
                version_id: Some(*version_id),
                label: *label,
                properties: properties.clone(),
                valid_from: *valid_from,
                provenance: provenance.as_deref().cloned(),
            },
            BufferedWrite::CreateEdge {
                edge_id,
                version_id,
                source,
                target,
                label,
                properties,
                valid_from,
                provenance,
            } => crate::storage::wal::WalOperation::CreateEdge {
                edge_id: *edge_id,
                version_id: Some(*version_id),
                source: *source,
                target: *target,
                label: *label,
                properties: properties.clone(),
                valid_from: *valid_from,
                provenance: provenance.as_deref().cloned(),
            },
            BufferedWrite::UpdateNode {
                node_id,
                version_id,
                label,
                properties,
                valid_from,
                provenance,
                ..
            } => crate::storage::wal::WalOperation::UpdateNode {
                node_id: *node_id,
                version_id: *version_id,
                label: *label,
                properties: properties.clone(),
                valid_from: *valid_from,
                provenance: provenance.as_deref().cloned(),
            },
            BufferedWrite::UpdateEdge {
                edge_id,
                version_id,
                label,
                properties,
                valid_from,
                provenance,
                ..
            } => crate::storage::wal::WalOperation::UpdateEdge {
                edge_id: *edge_id,
                version_id: *version_id,
                label: *label,
                properties: properties.clone(),
                valid_from: *valid_from,
                provenance: provenance.as_deref().cloned(),
            },
            // The tombstone/retraction `version_id` (Issue #3406) is not known
            // at the buffer level — it is pre-generated at commit time and
            // stamped onto the WAL op by `log_operations_to_wal`. This blanket
            // conversion therefore emits `None` for it; see that function.
            //
            // Issue #3427 Phase B: the caller-supplied destructive-op
            // provenance (acting principal) IS known at the buffer level, so we
            // thread it into the WAL op here, converting `Arc<Provenance>` to the
            // owned `Provenance` the WAL payload carries — exactly as the
            // create/update arms above do.
            BufferedWrite::DeleteNode {
                node_id,
                valid_from,
                provenance,
            } => crate::storage::wal::WalOperation::DeleteNode {
                node_id: *node_id,
                valid_from: *valid_from,
                version_id: None,
                provenance: provenance.as_deref().cloned(),
            },
            BufferedWrite::DeleteEdge {
                edge_id,
                valid_from,
                provenance,
            } => crate::storage::wal::WalOperation::DeleteEdge {
                edge_id: *edge_id,
                valid_from: *valid_from,
                version_id: None,
                provenance: provenance.as_deref().cloned(),
            },
            BufferedWrite::RetractNode {
                node_id,
                valid_to,
                provenance,
            } => crate::storage::wal::WalOperation::RetractNode {
                node_id: *node_id,
                valid_to: *valid_to,
                version_id: None,
                provenance: provenance.as_deref().cloned(),
            },
            BufferedWrite::RetractEdge {
                edge_id,
                valid_to,
                provenance,
            } => crate::storage::wal::WalOperation::RetractEdge {
                edge_id: *edge_id,
                valid_to: *valid_to,
                version_id: None,
                provenance: provenance.as_deref().cloned(),
            },
        }
    }
}

#[cfg(test)]
mod tests;
