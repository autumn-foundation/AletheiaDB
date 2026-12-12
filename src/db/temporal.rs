//! Temporal query operations for bi-temporal data.
//!
//! Methods for querying historical states of the graph using valid and transaction times.
use crate::core::changefeed::{
    ChangeCursor, ChangeFeedPage, ChangeFeedQuery, ChangeRecord, RawChange,
};
use crate::core::error::{Result, ResultExt};
use crate::core::graph::{Edge, Node};
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::temporal::{TimeRange, Timestamp, time};
use crate::db::AletheiaDB;
use crate::query::{EntityHistory, VersionDiff};

#[cfg(test)]
thread_local! {
    /// Test-only instrumentation: the number of candidate [`RawChange`] rows the most recent
    /// [`AletheiaDB::list_changes`] call **on this thread** held for pagination — i.e. the
    /// "materialize / refilter" working set the filter+limit pushdown is meant to bound. Parity
    /// and bench tests read this to assert the hot/cold pushdown actually shrinks the working set
    /// to `O(page)` instead of `O(total matches)`.
    ///
    /// It is **thread-local**, not a process-global static, on purpose: libtest runs each test on
    /// its own thread and `list_changes` records the count synchronously on that same thread, so a
    /// test reads exactly the count from its own call. A shared mutable global would race under
    /// default `cargo test` parallelism (a concurrent test's call could clobber the value between
    /// this test's production call and its read), producing both false reds and false greens.
    pub(crate) static LAST_LIST_CHANGES_CANDIDATES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

impl AletheiaDB {
    /// Get outgoing edges from a node at a specific point in time.
    ///
    /// This method uses the temporal adjacency index to efficiently find all
    /// edges that were valid at the specified time, including edges that have
    /// been deleted in current storage.
    ///
    /// # Arguments
    ///
    /// * `source` - The source node ID
    /// * `valid_time` - The valid time to query
    /// * `tx_time` - The transaction time to query
    ///
    /// # Returns
    ///
    /// A vector of edge IDs that were valid at the specified time. Returns an
    /// empty vector if no temporal adjacency index is configured.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use aletheiadb::AletheiaDB;
    /// use aletheiadb::core::temporal::time;
    ///
    /// let db = AletheiaDB::new().unwrap();
    /// // ... create and delete edges ...
    /// let edges = db.get_outgoing_edges_at_time(node_id, valid_time, tx_time);
    /// ```
    pub fn get_outgoing_edges_at_time(
        &self,
        source: NodeId,
        valid_time: Timestamp,
        tx_time: Timestamp,
    ) -> Vec<EdgeId> {
        self.historical
            .read()
            .get_outgoing_edges_at_time(source, valid_time, tx_time)
    }

    /// Get incoming edges to a node at a specific point in time.
    ///
    /// This method uses the temporal adjacency index to efficiently find all
    /// edges that were valid at the specified time, including edges that have
    /// been deleted in current storage.
    ///
    /// # Arguments
    ///
    /// * `target` - The target node ID
    /// * `valid_time` - The valid time to query
    /// * `tx_time` - The transaction time to query
    ///
    /// # Returns
    ///
    /// A vector of edge IDs that were valid at the specified time. Returns an
    /// empty vector if no temporal adjacency index is configured.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use aletheiadb::AletheiaDB;
    /// use aletheiadb::core::temporal::time;
    ///
    /// let db = AletheiaDB::new().unwrap();
    /// // ... create and delete edges ...
    /// let edges = db.get_incoming_edges_at_time(node_id, valid_time, tx_time);
    /// ```
    pub fn get_incoming_edges_at_time(
        &self,
        target: NodeId,
        valid_time: Timestamp,
        tx_time: Timestamp,
    ) -> Vec<EdgeId> {
        self.historical
            .read()
            .get_incoming_edges_at_time(target, valid_time, tx_time)
    }

    /// Get a node as it existed at a specific point in bi-temporal space.
    ///
    /// Uses the temporal index for O(log n) candidate lookup, then verifies
    /// visibility with historical storage (handles closed intervals from deletions).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_node_at_time(
        &self,
        node_id: NodeId,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Result<Node> {
        #[cfg(feature = "observability")]
        let _span = crate::observability::temporal_query_span("get_node_at_time").entered();

        let node = self
            .historical
            .read()
            .get_node_at_time(node_id, valid_time, transaction_time)
            .record_error_metric()?;
        // GDPR crypto-shred (Issue #3359, PR-1b): unseal designated properties on
        // the point-in-time read boundary. No-op unless the DB has designations.
        #[cfg(feature = "audit-export")]
        let node = self.unseal_node_view(node);
        Ok(node)
    }

    /// Get an edge as it existed at a specific point in bi-temporal space.
    ///
    /// Uses the temporal index for O(log n) candidate lookup, then verifies
    /// visibility with historical storage (handles closed intervals from deletions).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_edge_at_time(
        &self,
        edge_id: EdgeId,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Result<Edge> {
        #[cfg(feature = "observability")]
        let _span = crate::observability::temporal_query_span("get_edge_at_time").entered();

        let edge = self
            .historical
            .read()
            .get_edge_at_time(edge_id, valid_time, transaction_time)
            .record_error_metric()?;
        // GDPR crypto-shred (Issue #3359, PR-1b): unseal designated properties on
        // the point-in-time read boundary. No-op unless the DB has designations.
        #[cfg(feature = "audit-export")]
        let edge = self.unseal_edge_view(edge);
        Ok(edge)
    }

    /// Get multiple nodes as they existed at a specific point in bi-temporal space.
    ///
    /// This is more efficient than calling `get_node_at_time` in a loop because it
    /// acquires the historical storage lock only once for all queries.
    ///
    /// **Note**: This implementation is similar to `get_edges_at_time()`. While the
    /// duplication could be eliminated with a generic helper function, we keep them
    /// separate for clarity and maintainability, as the type-specific operations
    /// (Node vs Edge construction) would require complex trait bounds.
    ///
    /// # Arguments
    ///
    /// * `node_ids` - Slice of node IDs to query
    /// * `valid_time` - The valid time to query
    /// * `transaction_time` - The transaction time to query
    ///
    /// # Returns
    ///
    /// A vector of (NodeId, `Option<Node>`) pairs, where None indicates the node
    /// did not exist at the specified time. Results are returned in the same
    /// order as the input node_ids.
    ///
    /// # Error Handling
    ///
    /// Unlike `get_node_at_time()` which returns an error when a node is not found,
    /// this batch API returns `None` for individual nodes that don't exist at the
    /// specified time. This allows partial results when querying multiple nodes.
    /// The method only returns `Err` for systemic failures (lock poisoning, storage
    /// corruption, property reconstruction failures).
    ///
    /// # Duplicate Handling
    ///
    /// If `node_ids` contains duplicate IDs, each will be processed independently
    /// and appear in the results. No deduplication is performed. The caller is
    /// responsible for deduplication if needed.
    ///
    /// # Performance Characteristics
    ///
    /// The current implementation holds a read lock on historical storage for the
    /// entire batch processing duration, including property reconstruction. This
    /// design prioritizes simplicity and correctness for the initial implementation.
    ///
    /// For very large batches (1000+ entities), consider:
    /// - Breaking the batch into smaller chunks
    /// - Using this method when temporal consistency across the batch is required
    ///
    /// Future optimization: A two-phase approach (gather version IDs, then reconstruct)
    /// could reduce lock hold time for better concurrency, at the cost of additional
    /// lock acquisitions.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # use aletheiadb::core::NodeId;
    /// # use aletheiadb::core::temporal::Timestamp;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let node1 = NodeId::new(1)?;
    /// # let valid_time = Timestamp::from(0);
    /// # let tx_time = Timestamp::from(0);
    /// // Query 100 nodes at a historical point with single lock acquisition
    /// let node_ids = vec![node1];
    /// let results = db.get_nodes_at_time(&node_ids, valid_time, tx_time)?;
    ///
    /// for (node_id, node_opt) in results {
    ///     if let Some(node) = node_opt {
    ///         println!("Node {} existed with properties: {:?}", node_id, node.properties);
    ///     } else {
    ///         println!("Node {} did not exist at this time", node_id);
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_nodes_at_time(
        &self,
        node_ids: &[NodeId],
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Result<Vec<(NodeId, Option<Node>)>> {
        #[cfg(feature = "observability")]
        let _span = crate::observability::temporal_query_span("get_nodes_at_time").entered();

        self.historical
            .read()
            .get_nodes_at_time(node_ids, valid_time, transaction_time)
            .record_error_metric()
    }

    /// Get multiple edges as they existed at a specific point in bi-temporal space.
    ///
    /// This is more efficient than calling `get_edge_at_time` in a loop because it
    /// acquires the historical storage lock only once for all queries.
    ///
    /// # Arguments
    ///
    /// * `edge_ids` - Slice of edge IDs to query
    /// * `valid_time` - The valid time to query
    /// * `transaction_time` - The transaction time to query
    ///
    /// # Returns
    ///
    /// A vector of (EdgeId, `Option<Edge>`) pairs, where None indicates the edge
    /// did not exist at the specified time. Results are returned in the same
    /// order as the input edge_ids.
    ///
    /// # Error Handling
    ///
    /// Unlike `get_edge_at_time()` which returns an error when an edge is not found,
    /// this batch API returns `None` for individual edges that don't exist at the
    /// specified time. This allows partial results when querying multiple edges.
    /// The method only returns `Err` for systemic failures (lock poisoning, storage
    /// corruption, property reconstruction failures).
    ///
    /// # Duplicate Handling
    ///
    /// If `edge_ids` contains duplicate IDs, each will be processed independently
    /// and appear in the results. No deduplication is performed. The caller is
    /// responsible for deduplication if needed.
    ///
    /// # Performance Characteristics
    ///
    /// The current implementation holds a read lock on historical storage for the
    /// entire batch processing duration, including property reconstruction. This
    /// design prioritizes simplicity and correctness for the initial implementation.
    ///
    /// For very large batches (1000+ entities), consider:
    /// - Breaking the batch into smaller chunks
    /// - Using this method when temporal consistency across the batch is required
    ///
    /// Future optimization: A two-phase approach (gather version IDs, then reconstruct)
    /// could reduce lock hold time for better concurrency, at the cost of additional
    /// lock acquisitions.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # use aletheiadb::core::EdgeId;
    /// # use aletheiadb::core::temporal::Timestamp;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let edge1 = EdgeId::new(1)?;
    /// # let valid_time = Timestamp::from(0);
    /// # let tx_time = Timestamp::from(0);
    /// // Query multiple edges at a historical point with single lock acquisition
    /// let edge_ids = vec![edge1];
    /// let results = db.get_edges_at_time(&edge_ids, valid_time, tx_time)?;
    ///
    /// for (edge_id, edge_opt) in results {
    ///     if let Some(edge) = edge_opt {
    ///         println!("Edge {} existed: {} -> {}", edge_id, edge.source, edge.target);
    ///     } else {
    ///         println!("Edge {} did not exist at this time", edge_id);
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_edges_at_time(
        &self,
        edge_ids: &[EdgeId],
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Result<Vec<(EdgeId, Option<Edge>)>> {
        #[cfg(feature = "observability")]
        let _span = crate::observability::temporal_query_span("get_edges_at_time").entered();

        self.historical
            .read()
            .get_edges_at_time(edge_ids, valid_time, transaction_time)
            .record_error_metric()
    }

    // ========================================================================
    // History & Version API (Phase 9: True Bi-Temporal)
    // ========================================================================

    /// Get a node as it was valid at a specific valid time.
    ///
    /// Transaction time defaults to "now" - queries what was valid at the given time,
    /// based on the latest knowledge.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # use aletheiadb::core::NodeId;
    /// # use aletheiadb::core::temporal::Timestamp;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let alice_id = NodeId::new(1)?;
    /// # let jan_15 = Timestamp::from(0);
    /// // "What were Alice's properties on January 15th?"
    /// let node = db.get_node_at_valid_time(alice_id, jan_15)?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_node_at_valid_time(&self, node_id: NodeId, valid_time: Timestamp) -> Result<Node> {
        let tx_time = time::now();
        self.get_node_at_time(node_id, valid_time, tx_time)
    }

    /// Get a node as it was recorded at a specific transaction time.
    ///
    /// Valid time defaults to "now" - queries what we knew at the given time,
    /// regardless of when facts were valid.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # use aletheiadb::core::NodeId;
    /// # use aletheiadb::core::temporal::Timestamp;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let alice_id = NodeId::new(1)?;
    /// # let feb_1 = Timestamp::from(0);
    /// // "What did we know about Alice on February 1st?"
    /// let node = db.get_node_at_transaction_time(alice_id, feb_1)?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_node_at_transaction_time(
        &self,
        node_id: NodeId,
        transaction_time: Timestamp,
    ) -> Result<Node> {
        let valid_time = time::now();
        self.get_node_at_time(node_id, valid_time, transaction_time)
    }

    /// Get the complete version history of a node.
    ///
    /// Returns all versions in chronological order (oldest first).
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # use aletheiadb::core::NodeId;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let alice_id = NodeId::new(1)?;
    /// let history = db.get_node_history(alice_id)?;
    /// println!("Alice has {} versions", history.version_count());
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_node_history(&self, node_id: NodeId) -> Result<EntityHistory> {
        self.historical
            .read()
            .get_node_history(node_id)
            .record_error_metric()
    }

    /// Get a node at a specific logical version number.
    ///
    /// Version numbers are 1-indexed (1 = first version, 2 = second version, etc.).
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # use aletheiadb::core::NodeId;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let alice_id = NodeId::new(1)?;
    /// let v1 = db.get_node_at_version(alice_id, 1)?;  // Original version
    /// let v2 = db.get_node_at_version(alice_id, 2)?;  // After first update
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_node_at_version(&self, node_id: NodeId, version_number: u64) -> Result<Node> {
        self.historical
            .read()
            .get_node_at_version(node_id, version_number)
            .record_error_metric()
    }

    /// Compute the difference between two versions of a node.
    ///
    /// Shows which properties were added, removed, or modified.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # use aletheiadb::core::NodeId;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let alice_id = NodeId::new(1)?;
    /// let history = db.get_node_history(alice_id)?;
    /// let v1 = history.first_version().unwrap().version_id;
    /// let v2 = history.current_version().unwrap().version_id;
    ///
    /// let diff = db.diff_node_versions(alice_id, v1, v2)?;
    /// if diff.has_changes() {
    ///     println!("Properties changed: {}", diff.change_count());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn diff_node_versions(
        &self,
        node_id: NodeId,
        from_version: VersionId,
        to_version: VersionId,
    ) -> Result<VersionDiff> {
        self.historical
            .read()
            .diff_node_versions(node_id, from_version, to_version)
            .record_error_metric()
    }

    /// Get an edge at a specific valid time.
    ///
    /// Query by valid time only (transaction time defaults to now).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_edge_at_valid_time(&self, edge_id: EdgeId, valid_time: Timestamp) -> Result<Edge> {
        let transaction_time = time::now();
        self.get_edge_at_time(edge_id, valid_time, transaction_time)
    }

    /// Get an edge at a specific transaction time.
    ///
    /// Query by transaction time only (valid time defaults to now).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_edge_at_transaction_time(
        &self,
        edge_id: EdgeId,
        transaction_time: Timestamp,
    ) -> Result<Edge> {
        let valid_time = time::now();
        self.get_edge_at_time(edge_id, valid_time, transaction_time)
    }

    /// Get the complete version history of an edge.
    ///
    /// Returns all versions in chronological order (oldest first).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_edge_history(&self, edge_id: EdgeId) -> Result<EntityHistory> {
        self.historical
            .read()
            .get_edge_history(edge_id)
            .record_error_metric()
    }

    /// The node's current belief over valid time (ADR-0061).
    ///
    /// Returns every still-recorded version — the current head plus the
    /// carry-forward slices earlier updates left behind — sorted by valid
    /// start. For a live node they partition `[creation, ∞)` with no gaps or
    /// overlaps, so each entry says "as of now, the node held these properties
    /// over this valid interval". Unlike [`get_node_history`](Self::get_node_history)
    /// (one entry per write), this includes structural versions
    /// ([`VersionId::is_structural`](crate::core::id::VersionId::is_structural)).
    /// A deleted node has no slices.
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # use aletheiadb::core::NodeId;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let id = NodeId::new(1)?;
    /// for slice in db.get_node_valid_time_slices(id)? {
    ///     let valid = slice.temporal.valid_time();
    ///     println!("[{}, {}): {:?}", valid.start(), valid.end(), slice.properties);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn get_node_valid_time_slices(
        &self,
        node_id: NodeId,
    ) -> Result<Vec<crate::core::history::VersionInfo>> {
        self.historical
            .read()
            .get_node_valid_time_slices(node_id)
            .record_error_metric()
    }

    /// Edge counterpart of [`get_node_valid_time_slices`](Self::get_node_valid_time_slices).
    pub fn get_edge_valid_time_slices(
        &self,
        edge_id: EdgeId,
    ) -> Result<Vec<crate::core::history::VersionInfo>> {
        self.historical
            .read()
            .get_edge_valid_time_slices(edge_id)
            .record_error_metric()
    }

    /// A node's writes, then its structural slices, under one read guard.
    /// The flag is `true` for a slice. History export uses it (Issue #3989).
    #[cfg(feature = "parquet")]
    pub(crate) fn node_history_rows(
        &self,
        node_id: NodeId,
    ) -> Result<Vec<(crate::core::history::VersionInfo, bool)>> {
        let h = self.historical.read();
        let writes = h.get_node_history(node_id).record_error_metric()?.versions;
        let slices = h.get_node_structural_slices(node_id).unwrap_or_default();
        Ok(tag_rows(writes, slices))
    }

    /// Edge counterpart of [`node_history_rows`](Self::node_history_rows).
    #[cfg(feature = "parquet")]
    pub(crate) fn edge_history_rows(
        &self,
        edge_id: EdgeId,
    ) -> Result<Vec<(crate::core::history::VersionInfo, bool)>> {
        let h = self.historical.read();
        let writes = h.get_edge_history(edge_id).record_error_metric()?.versions;
        let slices = h.get_edge_structural_slices(edge_id).unwrap_or_default();
        Ok(tag_rows(writes, slices))
    }

    /// Compute the difference between two versions of an edge.
    ///
    /// Shows which properties were added, removed, or modified.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn diff_edge_versions(
        &self,
        edge_id: EdgeId,
        from_version: VersionId,
        to_version: VersionId,
    ) -> Result<VersionDiff> {
        self.historical
            .read()
            .diff_edge_versions(edge_id, from_version, to_version)
            .record_error_metric()
    }

    /// Enumerate the entities (nodes **and** edges) that changed within a transaction-time
    /// window — the graph-wide temporal changefeed (Issue #3216).
    ///
    /// This is the *discovery* counterpart to the per-entity history/diff APIs: it answers
    /// "**which** entities were created, modified, or deleted between T1 and T2?" without the
    /// caller already knowing any IDs. Each returned [`ChangeRecord`](crate::core::ChangeRecord)
    /// carries the entity id, kind, change type, and the version's transaction- and valid-time
    /// bounds, so a caller can then drill in with `get_node_history` / `diff_node_versions`.
    ///
    /// # Semantics
    ///
    /// - The transaction-time window `[tx_from, tx_to)` is **required** and half-open: a
    ///   version is included iff its commit timestamp lies in the window.
    /// - An optional valid-time window further constrains results (both `valid_from` and
    ///   `valid_to` must be supplied together). Deletions (tombstones) have an empty valid-time
    ///   range and are included iff their deletion instant lies within the valid window.
    /// - An optional label filter matches both node labels and edge types by exact string.
    /// - Results are deterministically ordered (transaction-time ascending, then kind, then id)
    ///   and bounded by `limit`; when more rows remain, `next_cursor` carries an opaque,
    ///   replayable continuation token.
    /// - An empty window (`tx_from == tx_to`) yields an empty page — it is **not** an error.
    /// - Only committed versions are ever returned; uncommitted/rolled-back versions are never
    ///   present in historical storage.
    ///
    /// # Errors
    ///
    /// Returns `TemporalError::InvalidTimeRange` when `tx_from > tx_to` (or for an inverted
    /// valid-time window), and `QueryError::InvalidParameter` for a malformed `cursor` or a
    /// half-specified valid-time window.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn list_changes(&self, query: &ChangeFeedQuery) -> Result<ChangeFeedPage> {
        #[cfg(feature = "observability")]
        let _span = crate::observability::temporal_query_span("list_changes").entered();

        // Validate the (required) transaction-time window. `TimeRange::new` rejects start > end
        // but allows start == end, so an empty window is valid and yields no rows.
        let tx_window = TimeRange::new(query.tx_from, query.tx_to)?;

        // Validate the optional valid-time window: both bounds or neither.
        let valid_window = match (query.valid_from, query.valid_to) {
            (Some(from), Some(to)) => Some(TimeRange::new(from, to)?),
            (None, None) => None,
            _ => {
                return Err(crate::core::error::QueryError::InvalidParameter {
                    parameter: "valid_time".to_string(),
                    reason: "valid_from and valid_to must be supplied together".to_string(),
                }
                .into());
            }
        };

        // Decode the continuation cursor (if any) before touching storage.
        let cursor = match &query.cursor {
            Some(token) => Some(ChangeCursor::decode(token)?),
            None => None,
        };

        let label = query.label.as_deref();
        let valid = valid_window.as_ref();

        // A page must be able to carry a continuation cursor, so it can never be empty while more
        // rows exist: treat limit 0 as 1. Computed up front so the filter + limit can be pushed
        // down into both tiers' scans.
        let limit = query.limit.max(1);

        // Filter + limit pushdown (Issue #3216, PR 2): each tier applies the transaction-/valid-
        // time window, label filter, and the strict `> cursor` resume *during* its scan, and
        // retains only the `bound = limit + 1`-smallest survivors by cursor. The `+1` lets us
        // detect `has_more` without materializing the rest. Bounding per tier is sound because
        // the page is the `limit`-smallest of the union: a survivor beyond a tier's
        // `limit + 1`-smallest has at least `limit` smaller survivors in the union and can never
        // reach the page. The retained per-tier sets therefore always contain the true page, so
        // the merged result below is byte-identical to an unbounded scan.
        let bound = limit.saturating_add(1);

        // Scan the hot tier under the read lock, but keep the lock hold short: `collect_changes`
        // returns lightweight `RawChange`s (no label allocation), already filtered/resumed and
        // bounded. The cold-tier scan (disk I/O) happens after the lock is released using the
        // cloned tiered handle.
        #[cfg(not(target_arch = "wasm32"))]
        let (mut changes, tiered) = {
            let hist = self.historical.read();
            (
                hist.collect_changes(&tx_window, valid, label, cursor, bound),
                hist.tiered_storage_arc(),
            )
        };
        // Ephemeral wasm profile is hot-only: no cold tier to merge.
        #[cfg(target_arch = "wasm32")]
        let mut changes = self
            .historical
            .read()
            .collect_changes(&tx_window, valid, label, cursor, bound);

        // Include versions that have migrated out of the hot maps into cold storage, so the feed
        // is complete when tiered storage is enabled. The cold scan applies the same filter +
        // resume + bound; dedup against hot by (kind, version_id) covers a version transiently
        // present in both tiers during migration (its cursor is identical in both, so it survives
        // in the smaller-cursor region of each bounded set and dedup keeps the hot copy).
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(tiered) = tiered {
            let mut seen: std::collections::HashSet<(u8, u64)> = changes
                .iter()
                .map(|r| (r.cursor.kind_ord, r.cursor.version_id))
                .collect();

            for rec in tiered.collect_cold_changes(&tx_window, valid, label, cursor, bound)? {
                if seen.insert((rec.cursor.kind_ord, rec.cursor.version_id)) {
                    changes.push(rec);
                }
            }
        }

        // Test-only: record the candidate working-set size before pagination bounds it. With the
        // pushdown this is `O(page)` (<= 2 * (limit + 1)) rather than `O(total matches)`. Recorded
        // in a thread-local so parallel tests never clobber each other's readings.
        #[cfg(test)]
        LAST_LIST_CHANGES_CANDIDATES.with(|c| c.set(changes.len()));

        // The resume cursor was already applied inside each tier's scan, so no post-merge
        // `retain` is needed here.

        // Bound the page. When more rows remain than fit, select the `limit` smallest by cursor
        // in O(n) before sorting just that page, rather than fully sorting the whole scan.
        let has_more = changes.len() > limit;
        if has_more {
            changes.select_nth_unstable_by_key(limit, |record| record.cursor);
            changes.truncate(limit);
        }

        // Deterministic order: transaction-time ascending, then kind, id, version.
        changes.sort_unstable_by_key(|record| record.cursor);

        // Re-derive any records the fast-path derivation left UNRESOLVED (fail-closed
        // sentinel), Issue #3349 PR3c: a cold-tier delta whose covering anchor stayed
        // HOT under LRU migration cannot be resolved by the cold scan alone. The
        // historical layer sees both tiers and re-derives the real namespace via
        // tier-aware reconstruction; a genuine hard-failure keeps the sentinel (never
        // `default`). Cheap no-op when nothing is unresolved (common case), and only
        // then is the read lock re-taken.
        {
            let sentinel = crate::core::namespace::unresolved_namespace_id();
            if changes.iter().any(|r| r.namespace_id == sentinel) {
                self.historical
                    .read()
                    .resolve_unresolved_namespaces(&mut changes);
            }
        }

        let next_cursor = if has_more {
            changes.last().map(|record| record.cursor.encode())
        } else {
            None
        };

        // Resolve labels only for the rows that made it onto this page.
        let records: Vec<ChangeRecord> = changes.into_iter().map(RawChange::into_record).collect();

        Ok(ChangeFeedPage {
            changes: records,
            next_cursor,
        })
    }
}

#[cfg(test)]
mod changefeed_tests;

/// Parity + edge-case tests for the `list_changes` filter/limit pushdown (PR 2, Issue #3216).
///
/// Every scenario runs the same query through the production [`AletheiaDB::list_changes`] (the
/// filter+limit-pushed-down path) and through [`list_changes_reference`] — a faithful copy of the
/// pre-pushdown algorithm (unbounded hot collect + full cold scan + post-merge cursor retain +
/// `select_nth` limit) — and asserts the two produce a byte-identical page (`changes` Vec +
/// `next_cursor`). The reference is independent of the pushdown's bounding logic, so it is a
/// genuine old-vs-new oracle rather than a restatement of the optimized code.
#[cfg(test)]
mod changefeed_pushdown_tests;

/// Tag writes `false` and slices `true`, writes first.
#[cfg(feature = "parquet")]
fn tag_rows(
    writes: Vec<crate::core::history::VersionInfo>,
    slices: Vec<crate::core::history::VersionInfo>,
) -> Vec<(crate::core::history::VersionInfo, bool)> {
    let mut rows = Vec::with_capacity(writes.len() + slices.len());
    rows.extend(writes.into_iter().map(|v| (v, false)));
    rows.extend(slices.into_iter().map(|v| (v, true)));
    rows
}
