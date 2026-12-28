//! Read-only transactions
//!
//! Read-only transactions are lightweight:
//! - No write buffer
//! - No WAL logging
//! - Snapshot-based reads for consistency
//! - No commit overhead

use super::{ReadOps, TransactionSnapshot, TxId, TxMetadata, TxState, TxVisibilityManager};
use crate::core::error::{Result, ResultExt, StorageError};
use crate::core::graph::{Edge, Node};
use crate::core::id::{EdgeId, NodeId};
use crate::core::property::PropertyValue;

use crate::core::version::VersionMetadata;
use crate::storage::current::CurrentStorage;
use crate::storage::historical::HistoricalStorage;
use parking_lot::RwLock;
use std::sync::Arc;

/// Read-only transaction
///
/// Read-only transactions are lightweight:
/// - No write buffer
/// - No WAL logging
/// - Snapshot-based reads for consistency
/// - No commit overhead
///
/// # Example
///
/// ```rust,no_run
/// # use aletheiadb::{AletheiaDB, core::NodeId, api::transaction::ReadOps};
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let db = AletheiaDB::new()?;
/// # let node_id = NodeId::new(1)?;
/// let tx = db.read_transaction()?;
/// let node = tx.get_node(node_id)?;
/// // No commit needed - transaction is read-only
/// # Ok(())
/// # }
/// ```
pub struct ReadTransaction {
    tx_id: TxId,
    start_timestamp: crate::core::temporal::Timestamp,
    snapshot: TransactionSnapshot,
    handles: Arc<ReadHandles>,
}

/// The storage handles a read transaction needs, bundled behind one `Arc`.
///
/// Opening a read transaction used to clone three separate `Arc`s (and drop
/// them again), which is three atomic increments and three decrements on three
/// cache lines every thread shares. That refcount traffic -- not any lock --
/// was the dominant cost of `read_transaction()` once the visibility manager's
/// lock was gone: a control measuring four contended `Arc` clone+drop pairs and
/// nothing else reproduced most of the cost, and the same collapse in scaling.
///
/// Bundling makes it one clone and one drop. The handles are immutable for the
/// lifetime of the database, so the bundle is built once and shared.
pub struct ReadHandles {
    pub(crate) current: Arc<CurrentStorage>,
    pub(crate) visibility_manager: Arc<TxVisibilityManager>,
    pub(crate) historical: Arc<RwLock<HistoricalStorage>>,
}

impl std::fmt::Debug for ReadHandles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The handles themselves are not Debug; identity is all that is useful.
        f.write_str("ReadHandles { .. }")
    }
}

impl ReadHandles {
    /// Bundle three handles for sharing across read transactions.
    pub fn new(
        current: Arc<CurrentStorage>,
        visibility_manager: Arc<TxVisibilityManager>,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Self {
        Self {
            current,
            visibility_manager,
            historical,
        }
    }
}

impl ReadTransaction {
    /// Create a new read-only transaction
    ///
    /// # Arguments
    ///
    /// * `tx_id` - The unique identifier assigned to this transaction
    /// * `snapshot` - The isolated view of the database state captured at the start of this transaction
    /// * `current` - Reference to the current (latest) graph state storage
    /// * `visibility_manager` - Manages which versions of entities are visible to this transaction
    /// * `historical` - Reference to the historical graph state storage for resolving older versions
    pub(crate) fn new(
        tx_id: TxId,
        snapshot: TransactionSnapshot,
        handles: Arc<ReadHandles>,
    ) -> Self {
        ReadTransaction {
            tx_id,
            start_timestamp: snapshot.snapshot_timestamp,
            snapshot,
            handles,
        }
    }

    /// Construct from loose handles, bundling them.
    ///
    /// For tests and callers that hold the three `Arc`s separately. The hot
    /// path uses [`ReadTransaction::new`] with a bundle the database built once,
    /// so it pays one refcount increment instead of three.
    #[cfg(test)]
    pub(crate) fn from_parts(
        tx_id: TxId,
        snapshot: TransactionSnapshot,
        current: Arc<CurrentStorage>,
        visibility_manager: Arc<TxVisibilityManager>,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Self {
        Self::new(
            tx_id,
            snapshot,
            Arc::new(ReadHandles::new(current, visibility_manager, historical)),
        )
    }

    /// Get transaction metadata.
    ///
    /// This metadata provides information about the transaction's lifecycle,
    /// such as its unique ID, start timestamp, and current state. Since this
    /// is a read-only transaction, the state will always be `Active` until dropped,
    /// and the commit timestamp will be `None`.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use aletheiadb::AletheiaDB;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// let tx = db.read_transaction()?;
    /// let meta = tx.metadata();
    ///
    /// assert!(meta.is_read_only);
    /// assert_eq!(meta.tx_id, tx.tx_id());
    /// # Ok(())
    /// # }
    /// ```
    pub fn metadata(&self) -> TxMetadata {
        TxMetadata {
            tx_id: self.tx_id,
            start_timestamp: self.start_timestamp,
            commit_timestamp: None,
            state: TxState::Active,
            is_read_only: true,
        }
    }

    /// Get transaction ID.
    ///
    /// Returns the unique identifier assigned to this transaction when it was created.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use aletheiadb::AletheiaDB;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// let tx = db.read_transaction()?;
    /// let id = tx.tx_id();
    ///
    /// println!("Running in transaction context: {:?}", id);
    /// # Ok(())
    /// # }
    /// ```
    pub fn tx_id(&self) -> TxId {
        self.tx_id
    }

    /// Query historical storage for a node version visible at snapshot time.
    ///
    /// This is the slow path used when the current version is not visible
    /// or when the node has been deleted from current storage.
    fn get_node_from_historical(&self, id: NodeId) -> Result<Node> {
        node_at_snapshot(&self.handles.historical, id, &self.snapshot)
    }

    /// Filter a list of edge IDs to only include those visible in our snapshot.
    ///
    /// This prevents phantom reads by checking each edge's visibility.
    /// Edges that don't exist or aren't visible are filtered out.
    ///
    /// ⚡ Bolt Optimization: Uses `.retain()` instead of `.into_iter().filter(...).collect()`
    /// to filter in-place and avoid allocating a new `Vec`.
    fn filter_visible_edges(&self, mut edge_ids: Vec<EdgeId>) -> Vec<EdgeId> {
        edge_ids.retain(|&edge_id| {
            // Use embedded commit_timestamp for visibility check (Issue #238).
            if let Ok(edge) = self.handles.current.get_edge(edge_id) {
                self.handles.visibility_manager.is_visible_with_embedded_ts(
                    &self.snapshot,
                    edge.metadata.created_by_tx,
                    edge.metadata.commit_timestamp,
                )
            } else {
                // Edge doesn't exist or was deleted - not visible
                false
            }
        });
        edge_ids
    }

    /// Query historical storage for an edge version visible at snapshot time.
    ///
    /// This is the slow path used when the current version is not visible
    /// or when the edge has been deleted from current storage.
    fn get_edge_from_historical(&self, id: EdgeId) -> Result<Edge> {
        edge_at_snapshot(&self.handles.historical, id, &self.snapshot)
    }
}

impl ReadOps for ReadTransaction {
    fn get_node(&self, id: NodeId) -> Result<Node> {
        let result = if let Ok(current_node) = self.handles.current.get_node(id) {
            // Use embedded commit_timestamp for visibility check (HyPer/TiDB pattern, Issue #238).
            // Bypasses the TxVisibilityManager::committed map lock for the common fast path.
            if self.handles.visibility_manager.is_visible_with_embedded_ts(
                &self.snapshot,
                current_node.metadata.created_by_tx,
                current_node.metadata.commit_timestamp,
            ) {
                Ok(current_node)
            } else {
                // If not visible, fall through to the slow path.
                self.get_node_from_historical(id)
            }
        } else {
            // If the node is not in current storage (e.g., it was deleted),
            // we must still check historical storage.
            self.get_node_from_historical(id)
        };

        result.record_error_metric()
    }

    fn get_edge(&self, id: EdgeId) -> Result<Edge> {
        let result = if let Ok(current_edge) = self.handles.current.get_edge(id) {
            // Use embedded commit_timestamp for visibility check (HyPer/TiDB pattern, Issue #238).
            if self.handles.visibility_manager.is_visible_with_embedded_ts(
                &self.snapshot,
                current_edge.metadata.created_by_tx,
                current_edge.metadata.commit_timestamp,
            ) {
                Ok(current_edge)
            } else {
                // If not visible, fall through to the slow path.
                self.get_edge_from_historical(id)
            }
        } else {
            // If the edge is not in current storage (e.g., it was deleted),
            // we must still check historical storage.
            self.get_edge_from_historical(id)
        };

        result.record_error_metric()
    }

    fn get_outgoing_edges(&self, node_id: NodeId) -> Result<Vec<EdgeId>> {
        // Existence check (Issue #359): a missing node is an error, so callers can
        // distinguish "node has no edges" (Ok(empty)) from "node doesn't exist".
        self.get_node(node_id)?;
        // Filter edges to only return those visible in our snapshot
        // This prevents phantom reads where we see edges created after our snapshot
        // Note: CurrentStorage::get_outgoing_edges() uses frozen view when available
        let edge_ids = self.handles.current.get_outgoing_edges(node_id);
        Ok(self.filter_visible_edges(edge_ids))
    }

    fn get_incoming_edges(&self, node_id: NodeId) -> Result<Vec<EdgeId>> {
        // Existence check (Issue #359): a missing node is an error.
        self.get_node(node_id)?;
        // Filter edges to only return those visible in our snapshot
        // Note: CurrentStorage::get_incoming_edges() uses frozen view when available
        let edge_ids = self.handles.current.get_incoming_edges(node_id);
        Ok(self.filter_visible_edges(edge_ids))
    }

    fn get_outgoing_edges_with_label(&self, node_id: NodeId, label: &str) -> Result<Vec<EdgeId>> {
        // Existence check (Issue #359): a missing node is an error. An existing
        // node with no edges matching `label` is Ok(empty) - the label is a
        // filter, not an existence check.
        self.get_node(node_id)?;
        // Filter edges to only return those visible in our snapshot
        let edge_ids = self
            .handles
            .current
            .get_outgoing_edges_with_label(node_id, label);
        Ok(self.filter_visible_edges(edge_ids))
    }

    fn node_count(&self) -> usize {
        self.handles.current.node_count()
    }

    fn edge_count(&self) -> usize {
        self.handles.current.edge_count()
    }

    fn find_nodes_by_property(
        &self,
        label: &str,
        property_key: &str,
        property_value: &PropertyValue,
    ) -> Vec<NodeId> {
        // ⚡ Bolt Optimization: Uses `.retain()` to filter in-place and avoid allocating a new `Vec`.
        let mut node_ids =
            self.handles
                .current
                .find_nodes_by_property(label, property_key, property_value);

        node_ids.retain(|node_id| {
            self.handles
                .current
                .get_node(*node_id)
                .map(|node| {
                    // Use embedded commit_timestamp for visibility check (Issue #238).
                    self.handles.visibility_manager.is_visible_with_embedded_ts(
                        &self.snapshot,
                        node.metadata.created_by_tx,
                        node.metadata.commit_timestamp,
                    )
                })
                .unwrap_or(false)
        });

        node_ids
    }
}

/// The version of node `id` visible at `snapshot`, reconstructed from
/// historical storage.
///
/// Snapshot reads use this when current storage holds a version committed
/// after the snapshot, or no longer holds the node. Shared by read and write
/// transactions so both see the same snapshot.
pub(super) fn node_at_snapshot(
    historical: &RwLock<HistoricalStorage>,
    id: NodeId,
    snapshot: &TransactionSnapshot,
) -> Result<Node> {
    let historical = historical.read();
    let ts = snapshot.snapshot_timestamp;
    let Some(vid) = historical.find_node_version_at_time(id, ts, ts) else {
        return Err(StorageError::NodeNotFound(id).into());
    };
    let version = historical
        .node_version_any_tier(vid)
        .ok_or(StorageError::VersionNotFound(vid))?;
    let properties = historical.reconstruct_node_properties(vid)?;
    // Historical versions do not record the creating transaction, so TxId(0);
    // the commit timestamp is the start of the transaction-time interval.
    let metadata = VersionMetadata::new(TxId::new(0), version.temporal.transaction_time().start());
    Ok(Node::with_metadata(
        id,
        version.label,
        properties,
        vid,
        metadata,
    ))
}

/// Edge counterpart of [`node_at_snapshot`].
pub(super) fn edge_at_snapshot(
    historical: &RwLock<HistoricalStorage>,
    id: EdgeId,
    snapshot: &TransactionSnapshot,
) -> Result<Edge> {
    let historical = historical.read();
    let ts = snapshot.snapshot_timestamp;
    let Some(vid) = historical.find_edge_version_at_time(id, ts, ts) else {
        return Err(StorageError::EdgeNotFound(id).into());
    };
    let version = historical
        .edge_version_any_tier(vid)
        .ok_or(StorageError::VersionNotFound(vid))?;
    let properties = historical.reconstruct_edge_properties(vid)?;
    let metadata = VersionMetadata::new(TxId::new(0), version.temporal.transaction_time().start());
    Ok(Edge::with_metadata(
        id,
        version.label,
        version.source,
        version.target,
        properties,
        vid,
        metadata,
    ))
}

// No `Drop` impl on purpose.
//
// This used to call `register_abort` to take the transaction back out of the
// visibility manager's active set. Read transactions no longer go *into* that
// set (see `TxVisibilityManager`), so there is nothing to remove -- and removing
// it was a lock acquisition plus a copy-on-write clone of the entire set on
// every read transaction, on the drop path where it is easiest to miss.

#[cfg(test)]
mod tests;
