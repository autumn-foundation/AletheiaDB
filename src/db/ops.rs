//! Basic graph operations for creating and reading nodes and edges.
//!
//! Contains convenience methods for the most common graph operations.
use crate::api::transaction::WriteOps;
use crate::core::error::{Error, Result, ResultExt, StorageError};
use crate::core::graph::{Edge, Node};
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::{PropertyMap, PropertyValue};
use crate::core::temporal::{BiTemporalInterval, Timestamp};
use crate::db::AletheiaDB;
use crate::storage::current::{IncomingEdgesIter, OutgoingEdgesIter};
use crate::storage::historical::{NO_END, NodeCandidates, split_ids};
use crate::storage::wal::WalOperation;

/// How many candidate node ids the AS OF node-find scan reconstructs per
/// historical read-guard acquisition (Issue #3236). Chunking keeps cold-tier
/// I/O during property reconstruction from pinning the guard -- and thereby
/// blocking writers -- for the whole scan.
const AS_OF_FIND_CHUNK_SIZE: usize = 4096;

/// The smallest first chunk of an AS OF node find. A page with a small limit
/// starts here, and each chunk doubles the size of the one before it.
const AS_OF_FIND_FIRST_CHUNK: usize = 64;

/// Result of a point-in-time (AS OF) node find (Issue #3236): the matching
/// nodes plus a disclosure flag for candidate-set truncation.
///
/// Returned by [`AletheiaDB::find_nodes_at_time`] and
/// [`AletheiaDB::find_nodes_by_property_at`].
#[derive(Debug, Clone, Default)]
pub struct NodesAtTime {
    /// Matching nodes, reconstructed at the queried bi-temporal coordinate
    /// and sorted by node id (so pagination over the set is deterministic).
    pub nodes: Vec<Node>,
    /// `true` when the candidate set (every node that has ever had a version
    /// recorded) exceeded the configured cap
    /// ([`crate::config::HistoricalConfigBuilder::max_schema_as_of_entities`],
    /// default 50,000) and was truncated to the lowest `cap` node ids before
    /// scanning. When set, `nodes` -- and any count derived from it -- may
    /// be incomplete: they reflect only the sampled candidate set. Mirrors
    /// [`GraphSchema::sampled`](crate::db::schema::GraphSchema::sampled).
    pub sampled: bool,
}

/// One page of an AS OF node find ([`AletheiaDB::find_nodes_page_at`]).
#[derive(Debug, Default)]
pub(crate) struct NodesPage {
    /// The matching nodes, sorted by id.
    pub(crate) nodes: Vec<Node>,
    /// The id the next page starts at, when candidates may remain. `None` when
    /// the scan read the last candidate.
    pub(crate) resume_from: Option<u64>,
}

impl AletheiaDB {
    /// Create a node with the given label and properties.
    ///
    /// This is a convenience method that internally uses a write transaction.
    /// For multiple operations, prefer using `write()` or `write_transaction()`.
    /// `valid_time` defaults to the transaction start time; use
    /// [`create_node_with_valid_time`](Self::create_node_with_valid_time) to
    /// backdate or future-date the fact.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::{AletheiaDB, PropertyMapBuilder};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// let node_id = db.create_node(
    ///     "Person",
    ///     PropertyMapBuilder::new()
    ///         .insert("name", "Alice")
    ///         .build()
    /// )?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # See Also
    ///
    /// * [`write`](Self::write) - For batched write operations.
    /// * [`create_node_with_valid_time`](Self::create_node_with_valid_time) - To set a specific valid time.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn create_node(&self, label: &str, properties: PropertyMap) -> Result<NodeId> {
        self.create_node_with_valid_time(label, properties, None)
    }

    /// Create a node with the given label, properties, and an optional valid time.
    ///
    /// Use this to record a fact whose real-world effective date differs from
    /// "now" -- for example, an LLM extracting "Alice became CEO on 2021-03-01"
    /// from a document ingested today. When `valid_from` is `None`, this behaves
    /// exactly like [`create_node`](Self::create_node) (valid time defaults to
    /// the transaction start time). Transaction time is always system-assigned
    /// to the commit time and cannot be set by the caller.
    ///
    /// # Errors
    ///
    /// Returns a typed [`TemporalError`](crate::core::error::TemporalError) if
    /// `valid_from` is more than one year in the future; it is never silently
    /// coerced.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::{AletheiaDB, PropertyMapBuilder};
    /// # use aletheiadb::core::temporal::time;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// // Record that Alice became CEO on 2021-03-01, even though we're
    /// // recording it today.
    /// let march_2021 = time::from_secs(1614556800);
    /// let node_id = db.create_node_with_valid_time(
    ///     "Person",
    ///     PropertyMapBuilder::new()
    ///         .insert("name", "Alice")
    ///         .insert("title", "CEO")
    ///         .build(),
    ///     Some(march_2021),
    /// )?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # See Also
    ///
    /// * [`write`](Self::write) - For batched write operations.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn create_node_with_valid_time(
        &self,
        label: &str,
        properties: PropertyMap,
        valid_from: Option<Timestamp>,
    ) -> Result<NodeId> {
        self.write(|tx| tx.create_node_with_valid_time(label, properties, valid_from))
    }

    /// Create an edge between two nodes.
    ///
    /// This is a convenience method that internally uses a write transaction.
    /// For multiple operations, prefer using `write()` or `write_transaction()`.
    /// `valid_time` defaults to the transaction start time; use
    /// [`create_edge_with_valid_time`](Self::create_edge_with_valid_time) to
    /// backdate or future-date the fact.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::{AletheiaDB, PropertyMapBuilder, core::NodeId};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let source_id = NodeId::new(1)?;
    /// # let target_id = NodeId::new(2)?;
    /// let edge_id = db.create_edge(
    ///     source_id,
    ///     target_id,
    ///     "KNOWS",
    ///     PropertyMapBuilder::new().insert("since", 2024).build()
    /// )?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # See Also
    ///
    /// * [`write`](Self::write) - For batched write operations.
    /// * [`create_edge_with_valid_time`](Self::create_edge_with_valid_time) - To set a specific valid time.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn create_edge(
        &self,
        source: NodeId,
        target: NodeId,
        label: &str,
        properties: PropertyMap,
    ) -> Result<EdgeId> {
        self.create_edge_with_valid_time(source, target, label, properties, None)
    }

    /// Create an edge between two nodes with an optional valid time.
    ///
    /// See [`create_node_with_valid_time`](Self::create_node_with_valid_time)
    /// for the bi-temporal semantics: `valid_from` sets when the relationship
    /// became true in the real world, while transaction time always remains
    /// system-assigned to the commit time.
    ///
    /// # Errors
    ///
    /// Returns a typed [`TemporalError`](crate::core::error::TemporalError) if
    /// `valid_from` is more than one year in the future.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::{AletheiaDB, PropertyMapBuilder, core::NodeId};
    /// # use aletheiadb::core::temporal::time;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let source_id = NodeId::new(1)?;
    /// # let target_id = NodeId::new(2)?;
    /// let since_2021 = time::from_secs(1609459200);
    /// let edge_id = db.create_edge_with_valid_time(
    ///     source_id,
    ///     target_id,
    ///     "KNOWS",
    ///     PropertyMapBuilder::new().build(),
    ///     Some(since_2021),
    /// )?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # See Also
    ///
    /// * [`write`](Self::write) - For batched write operations.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn create_edge_with_valid_time(
        &self,
        source: NodeId,
        target: NodeId,
        label: &str,
        properties: PropertyMap,
        valid_from: Option<Timestamp>,
    ) -> Result<EdgeId> {
        self.write(|tx| {
            tx.create_edge_with_valid_time(source, target, label, properties, valid_from)
        })
    }

    /// Update a node's properties with an optional valid time (PATCH semantics).
    ///
    /// When `valid_from` is `None`, valid time defaults to the transaction
    /// start time. Pass `Some(ts)` to retroactively correct or future-date a
    /// fact. Transaction time is always system-assigned.
    ///
    /// # Errors
    ///
    /// Returns a typed [`TemporalError`](crate::core::error::TemporalError) if
    /// `valid_from` is more than one year in the future, or precedes the
    /// node's own creation time.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::{AletheiaDB, PropertyMapBuilder, core::NodeId};
    /// # use aletheiadb::core::temporal::time;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let node_id = NodeId::new(1)?;
    /// let yesterday = time::from_secs(time::now().wallclock() / 1_000_000 - 86_400);
    /// db.update_node_with_valid_time(
    ///     node_id,
    ///     PropertyMapBuilder::new().insert("city", "London").build(),
    ///     Some(yesterday),
    /// )?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn update_node_with_valid_time(
        &self,
        node_id: NodeId,
        properties: PropertyMap,
        valid_from: Option<Timestamp>,
    ) -> Result<()> {
        self.write(|tx| tx.update_node_with_valid_time(node_id, properties, valid_from))
    }

    /// Update an edge's properties with an optional valid time (PATCH semantics).
    ///
    /// See [`update_node_with_valid_time`](Self::update_node_with_valid_time)
    /// for the bi-temporal semantics.
    ///
    /// # Errors
    ///
    /// Returns a typed [`TemporalError`](crate::core::error::TemporalError) if
    /// `valid_from` is more than one year in the future, or precedes the
    /// edge's own creation time.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn update_edge_with_valid_time(
        &self,
        edge_id: EdgeId,
        properties: PropertyMap,
        valid_from: Option<Timestamp>,
    ) -> Result<()> {
        self.write(|tx| tx.update_edge_with_valid_time(edge_id, properties, valid_from))
    }

    /// Delete a node with an optional valid time (without deleting connected edges).
    ///
    /// # Warning
    ///
    /// This does NOT delete edges connected to the node, which may leave
    /// orphaned edges in the graph. For most use cases, prefer a cascade
    /// delete that also removes connected edges. Only use this method if you
    /// explicitly need to preserve edges for a specialized use case.
    ///
    /// # Valid time
    ///
    /// The delete withdraws the node: later reads do not find it at any valid
    /// time, including times before `valid_from`, which only dates the
    /// tombstone. To end a fact and keep it readable before the end, use
    /// [`retract_node`](Self::retract_node).
    ///
    /// # Errors
    ///
    /// Returns a typed [`TemporalError`](crate::core::error::TemporalError) if
    /// `valid_from` is more than one year in the future, or precedes the
    /// node's own creation time.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn delete_node_with_valid_time(
        &self,
        node_id: NodeId,
        valid_from: Option<Timestamp>,
    ) -> Result<()> {
        self.write(|tx| tx.delete_node_with_valid_time(node_id, valid_from))
    }

    /// Delete an edge with an optional valid time.
    ///
    /// The delete withdraws the edge: later reads do not find it at any valid
    /// time, including times before `valid_from`, which only dates the
    /// tombstone. To end a fact and keep it readable before the end, use
    /// [`retract_edge`](Self::retract_edge).
    ///
    /// # Errors
    ///
    /// Returns a typed [`TemporalError`](crate::core::error::TemporalError) if
    /// `valid_from` is more than one year in the future, or precedes the
    /// edge's own creation time.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn delete_edge_with_valid_time(
        &self,
        edge_id: EdgeId,
        valid_from: Option<Timestamp>,
    ) -> Result<()> {
        self.write(|tx| tx.delete_edge_with_valid_time(edge_id, valid_from))
    }

    /// Delete a node with an optional
    /// [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions)
    /// bundle: a backdated deletion `valid_from` and/or a write-time
    /// [`Provenance`] bundle recording the acting principal on the tombstone
    /// version (Issue #3427). Does NOT delete connected edges — see
    /// [`delete_node_cascade_with_options`](Self::delete_node_cascade_with_options).
    ///
    /// Passing `WriteRequestOptions::default()` is identical to
    /// [`delete_node`](crate::api::transaction::WriteOps::delete_node).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn delete_node_with_options(
        &self,
        node_id: NodeId,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<()> {
        self.write(|tx| tx.delete_node_with_options(node_id, options))
    }

    /// Delete an edge with an optional
    /// [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions)
    /// bundle. See [`delete_node_with_options`](Self::delete_node_with_options).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn delete_edge_with_options(
        &self,
        edge_id: EdgeId,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<()> {
        self.write(|tx| tx.delete_edge_with_options(edge_id, options))
    }

    /// Delete a node and all connected edges (cascade) with an optional
    /// [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions)
    /// bundle. The same options (backdated `valid_from` and/or the acting
    /// principal's provenance) are stamped onto the node's tombstone AND every
    /// co-deleted edge's tombstone (Issue #3427).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn delete_node_cascade_with_options(
        &self,
        node_id: NodeId,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<()> {
        self.write(|tx| tx.delete_node_cascade_with_options(node_id, options))
    }

    /// Retract a node as of valid time `valid_to` (Issue #3230): close its
    /// valid-time interval at `valid_to` without deleting its history.
    ///
    /// After retraction, `AS OF VALID_TIME` queries strictly before
    /// `valid_to` still return the node; queries at or after `valid_to` do
    /// not. `AS OF SYSTEM_TIME` queries positioned before the retraction's
    /// commit still show the fact as open-ended (append-only — retraction
    /// never rewrites the past record). The node is absent from
    /// current-state queries, like a delete, while its full history remains
    /// queryable via [`get_node_history`](Self::get_node_history).
    ///
    /// Note that this holds even when `valid_to` is in the **future**:
    /// current state reflects post-retraction *knowledge*, not post-`T`
    /// reality. A node retracted at `now + 1h` is absent from current-state
    /// queries immediately (parity with
    /// [`delete_node_with_valid_time`](Self::delete_node_with_valid_time)),
    /// even though `get_node_at_valid_time(id, now)` still returns it.
    ///
    /// # Referential safety (mirrors the #3209 DETACH contract)
    ///
    /// If the node has connected edges, this method **refuses** with a
    /// [`TransactionError::ValidationFailed`](crate::core::error::TransactionError::ValidationFailed)
    /// naming the connected-edge count (**distinct** edges — a self-loop
    /// counts once, matching what the detach form would retract) — it never
    /// silently strands edges pointing at a retracted node. Use
    /// [`retract_node_detach`](Self::retract_node_detach) to co-retract the
    /// connected edges at the same `valid_to`.
    ///
    /// # Idempotency
    ///
    /// Retracting an already-retracted (or deleted) node is a no-op that
    /// returns the *existing* `valid_to` with `already_retracted: true`.
    /// For a node that was **deleted** (rather than retracted), the
    /// returned interval is the tombstone's degenerate `[d, d)` — both
    /// bounds equal the deletion's valid time, not the node's original
    /// `valid_from`.
    ///
    /// # Errors
    ///
    /// Returns a typed [`TemporalError`](crate::core::error::TemporalError)
    /// if `valid_to` precedes the node's `valid_from` (equality is allowed,
    /// yielding an empty interval) or is more than one year in the future;
    /// a nonexistent node is
    /// [`StorageError::NodeNotFound`](crate::core::error::StorageError::NodeNotFound).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn retract_node(
        &self,
        node_id: NodeId,
        valid_to: Timestamp,
    ) -> Result<crate::api::transaction::RetractionResult> {
        self.retract_node_with_provenance(node_id, valid_to, None)
    }

    /// Retract a node (Issue #3230), stamping a write-time [`Provenance`]
    /// bundle recording the acting principal onto the retraction version
    /// (Issue #3427).
    ///
    /// Behaves identically to [`retract_node`](Self::retract_node) — including
    /// the #3209 connected-edge refusal contract — other than persisting
    /// `provenance` on the appended retraction version. Passing `None` is
    /// exactly [`retract_node`](Self::retract_node).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn retract_node_with_provenance(
        &self,
        node_id: NodeId,
        valid_to: Timestamp,
        provenance: Option<crate::core::provenance::Provenance>,
    ) -> Result<crate::api::transaction::RetractionResult> {
        // The connected-edge check and the retraction run inside a single
        // write transaction so they observe the same storage state — no
        // check-then-act gap for a concurrent writer to slip an edge into
        // (same rationale as the MCP delete_node handler, Issue #3209).
        self.write(|tx| {
            use crate::api::transaction::ReadOps;
            if tx.get_node(node_id).is_ok() {
                // Count DISTINCT connected edges with the same sort/dedup
                // enumeration the detach form uses, so the refusal count
                // always equals what retract_node_detach would retract (a
                // self-loop appears in both adjacency directions but is one
                // edge — count_connected_edges would report 2).
                let mut edge_ids = tx.get_outgoing_edges(node_id)?;
                edge_ids.extend(tx.get_incoming_edges(node_id)?);
                edge_ids.sort_unstable();
                edge_ids.dedup();
                let connected_edges = edge_ids.len();
                if connected_edges > 0 {
                    return Err(crate::core::error::TransactionError::ValidationFailed {
                        reason: format!(
                            "Node {} has {} connected edge(s); refusing to retract. \
                             Use retract_node_detach to co-retract the connected edges \
                             at the same valid time, or retract the edges first.",
                            node_id.as_u64(),
                            connected_edges
                        ),
                    }
                    .into());
                }
            }
            tx.retract_node_with_provenance(node_id, valid_to, provenance.clone())
        })
    }

    /// Retract a node and co-retract every connected edge at the same
    /// `valid_to` (Issue #3230) — the retraction analog of
    /// `DETACH DELETE` / [`delete_node_cascade`](crate::api::transaction::WriteOps::delete_node_cascade).
    ///
    /// The returned
    /// [`RetractionResult::edges_retracted`](crate::api::transaction::RetractionResult::edges_retracted)
    /// reports how many edges were newly retracted alongside the node
    /// (edges already retracted beforehand are not double-counted).
    ///
    /// See [`retract_node`](Self::retract_node) for the bi-temporal
    /// semantics, idempotency, and validation errors. Note that every
    /// co-retracted edge is validated too: `valid_to` must not precede any
    /// connected edge's own `valid_from`. If ANY connected edge fails that
    /// check, the whole detach **fails atomically** — neither the node nor
    /// any edge is retracted; retract the offending edge separately at a
    /// later `valid_to` first.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn retract_node_detach(
        &self,
        node_id: NodeId,
        valid_to: Timestamp,
    ) -> Result<crate::api::transaction::RetractionResult> {
        self.retract_node_detach_with_provenance(node_id, valid_to, None)
    }

    /// Retract a node and co-retract every connected edge at the same
    /// `valid_to` (Issue #3230), stamping a write-time [`Provenance`] bundle
    /// recording the acting principal onto the node's retraction version AND
    /// every co-retracted edge's retraction version (Issue #3427).
    ///
    /// Behaves identically to
    /// [`retract_node_detach`](Self::retract_node_detach) other than persisting
    /// `provenance`. Passing `None` is exactly
    /// [`retract_node_detach`](Self::retract_node_detach).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn retract_node_detach_with_provenance(
        &self,
        node_id: NodeId,
        valid_to: Timestamp,
        provenance: Option<crate::core::provenance::Provenance>,
    ) -> Result<crate::api::transaction::RetractionResult> {
        self.write(|tx| {
            use crate::api::transaction::ReadOps;
            // Enumerate connected edges INSIDE the write transaction (same
            // no-check-then-act rationale as retract_node). Deduplicate so a
            // self-loop (present in both adjacency directions) is retracted
            // once.
            // A node that is not visible (e.g. already retracted or never
            // created) has no enumerable edges; `retract_node` below still
            // owns the idempotency / not-found semantics for that case, so a
            // NodeNotFound here must not fail the detach early (Issue #359).
            let mut edge_ids = tx.get_outgoing_edges(node_id).unwrap_or_default();
            edge_ids.extend(tx.get_incoming_edges(node_id).unwrap_or_default());
            edge_ids.sort_unstable();
            edge_ids.dedup();

            let mut edges_retracted = 0;
            for edge_id in edge_ids {
                // Issue #3427: co-retracted edges carry the SAME acting
                // principal as the node retraction.
                let edge_result =
                    tx.retract_edge_with_provenance(edge_id, valid_to, provenance.clone())?;
                if !edge_result.already_retracted {
                    edges_retracted += 1;
                }
            }

            let mut result =
                tx.retract_node_with_provenance(node_id, valid_to, provenance.clone())?;
            result.edges_retracted = edges_retracted;
            Ok(result)
        })
    }

    /// Retract an edge as of valid time `valid_to` (Issue #3230): close its
    /// valid-time interval at `valid_to` without deleting its history.
    ///
    /// See [`retract_node`](Self::retract_node) for the bi-temporal
    /// semantics, idempotency, and validation errors (edges have no
    /// connected-entity concern, so there is no refusing/detach split).
    /// As with nodes, a **future** `valid_to` removes the edge from
    /// current-state queries immediately — current state reflects
    /// post-retraction knowledge, not post-`T` reality — while
    /// `get_edge_at_valid_time` before `valid_to` keeps returning it.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn retract_edge(
        &self,
        edge_id: EdgeId,
        valid_to: Timestamp,
    ) -> Result<crate::api::transaction::RetractionResult> {
        self.retract_edge_with_provenance(edge_id, valid_to, None)
    }

    /// Retract an edge (Issue #3230), stamping a write-time [`Provenance`]
    /// bundle recording the acting principal onto the retraction version
    /// (Issue #3427).
    ///
    /// Behaves identically to [`retract_edge`](Self::retract_edge) other than
    /// persisting `provenance`. Passing `None` is exactly
    /// [`retract_edge`](Self::retract_edge).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn retract_edge_with_provenance(
        &self,
        edge_id: EdgeId,
        valid_to: Timestamp,
        provenance: Option<crate::core::provenance::Provenance>,
    ) -> Result<crate::api::transaction::RetractionResult> {
        self.write(|tx| tx.retract_edge_with_provenance(edge_id, valid_to, provenance.clone()))
    }

    /// Create a node with an optional [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions)
    /// bundle: a backdated `valid_from` and/or a write-time [`Provenance`] bundle (Issue #3224).
    ///
    /// Passing `WriteRequestOptions::default()` is identical to [`create_node`](Self::create_node).
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::{AletheiaDB, PropertyMapBuilder, Provenance};
    /// # use aletheiadb::api::transaction::WriteRequestOptions;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// let provenance = Provenance::builder().source("hr-system").confidence(0.95).build()?;
    /// let node_id = db.create_node_with_options(
    ///     "Person",
    ///     PropertyMapBuilder::new().insert("name", "Alice").build(),
    ///     WriteRequestOptions::new().with_provenance(provenance),
    /// )?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn create_node_with_options(
        &self,
        label: &str,
        properties: PropertyMap,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<NodeId> {
        self.write(|tx| tx.create_node_with_options(label, properties, options))
    }

    /// Create an edge with an optional [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions)
    /// bundle. See [`create_node_with_options`](Self::create_node_with_options).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn create_edge_with_options(
        &self,
        source: NodeId,
        target: NodeId,
        label: &str,
        properties: PropertyMap,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<EdgeId> {
        self.write(|tx| tx.create_edge_with_options(source, target, label, properties, options))
    }

    /// Update a node's properties (PATCH semantics) with an optional
    /// [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions) bundle.
    ///
    /// The provenance recorded here describes *this* version only -- it is
    /// not inherited from the version being updated.
    /// See [`create_node_with_options`](Self::create_node_with_options).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn update_node_with_options(
        &self,
        node_id: NodeId,
        properties: PropertyMap,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<()> {
        self.write(|tx| tx.update_node_with_options(node_id, properties, options))
    }

    /// Update an edge's properties (PATCH semantics) with an optional
    /// [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions) bundle.
    ///
    /// The provenance recorded here describes *this* version only -- it is
    /// not inherited from the version being updated.
    /// See [`create_node_with_options`](Self::create_node_with_options).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn update_edge_with_options(
        &self,
        edge_id: EdgeId,
        properties: PropertyMap,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<()> {
        self.write(|tx| tx.update_edge_with_options(edge_id, properties, options))
    }

    /// Compare-and-set a node's properties, conditional on its committed head
    /// still being `expected_version` (Issue #3577).
    ///
    /// A conditional **full replace** of the property map (label preserved). On
    /// success the new version id is returned; on a lost claim the write is
    /// aborted with
    /// [`TransactionError::CasMismatch`](crate::core::error::TransactionError::CasMismatch)
    /// (non-retriable) and nothing is written. The version match is re-checked
    /// at commit under the commit-serialization guard, so concurrent claimants
    /// cannot both win. See
    /// [`WriteOps::compare_and_set_node`](crate::api::transaction::WriteOps::compare_and_set_node).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn compare_and_set_node(
        &self,
        node_id: NodeId,
        expected_version: VersionId,
        properties: PropertyMap,
    ) -> Result<VersionId> {
        self.write(|tx| tx.compare_and_set_node(node_id, expected_version, properties))
    }

    /// [`compare_and_set_node`](Self::compare_and_set_node) with a
    /// [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions)
    /// bundle (backdated `valid_from` and/or write-time provenance).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn compare_and_set_node_with_options(
        &self,
        node_id: NodeId,
        expected_version: VersionId,
        properties: PropertyMap,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<VersionId> {
        self.write(|tx| {
            tx.compare_and_set_node_with_options(node_id, expected_version, properties, options)
        })
    }

    /// Compare-and-set an edge's properties, conditional on its committed head
    /// still being `expected_version` (Issue #3577). Endpoints and type are
    /// immutable. See [`compare_and_set_node`](Self::compare_and_set_node).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn compare_and_set_edge(
        &self,
        edge_id: EdgeId,
        expected_version: VersionId,
        properties: PropertyMap,
    ) -> Result<VersionId> {
        self.write(|tx| tx.compare_and_set_edge(edge_id, expected_version, properties))
    }

    /// [`compare_and_set_edge`](Self::compare_and_set_edge) with a
    /// [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions) bundle.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn compare_and_set_edge_with_options(
        &self,
        edge_id: EdgeId,
        expected_version: VersionId,
        properties: PropertyMap,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<VersionId> {
        self.write(|tx| {
            tx.compare_and_set_edge_with_options(edge_id, expected_version, properties, options)
        })
    }

    /// Claim a node via a lease, succeeding iff the version still matches OR the
    /// existing lease is expired at commit time (Issue #3577).
    ///
    /// Stamps `lease_owner_key = owner` and `lease_until_key = lease_until` into
    /// the property map (full replace) and enforces the claim under the
    /// commit-serialization guard. See
    /// [`WriteOps::claim_with_lease`](crate::api::transaction::WriteOps::claim_with_lease).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    #[allow(clippy::too_many_arguments)]
    pub fn claim_with_lease(
        &self,
        node_id: NodeId,
        expected_version: VersionId,
        lease_owner_key: &str,
        lease_until_key: &str,
        owner: PropertyValue,
        lease_until: Timestamp,
        properties: PropertyMap,
    ) -> Result<VersionId> {
        self.write(|tx| {
            tx.claim_with_lease(
                node_id,
                expected_version,
                lease_owner_key,
                lease_until_key,
                owner,
                lease_until,
                properties,
            )
        })
    }

    /// [`claim_with_lease`](Self::claim_with_lease) with a
    /// [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions)
    /// bundle, so a top-level caller can backdate the claim's `valid_from` and/or
    /// attach write-time provenance (Issue #3577).
    ///
    /// The "exactly one winner" lease guarantee is unaffected: claimants write a
    /// **future** `lease_until`, so at most one concurrent claim can find the
    /// lease expired-or-matching under the commit-serialization guard. See
    /// [`WriteOps::claim_with_lease_with_options`](crate::api::transaction::WriteOps::claim_with_lease_with_options).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    #[allow(clippy::too_many_arguments)]
    pub fn claim_with_lease_with_options(
        &self,
        node_id: NodeId,
        expected_version: VersionId,
        lease_owner_key: &str,
        lease_until_key: &str,
        owner: PropertyValue,
        lease_until: Timestamp,
        properties: PropertyMap,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<VersionId> {
        self.write(|tx| {
            tx.claim_with_lease_with_options(
                node_id,
                expected_version,
                lease_owner_key,
                lease_until_key,
                owner,
                lease_until,
                properties,
                options,
            )
        })
    }

    /// Fenced claim (DBOS Phase 3e): a safe-for-multi-executor
    /// [`claim_with_lease`](Self::claim_with_lease) that enforces a **server-side
    /// monotonic fence** and computes the lease deadline on the **DB** clock.
    ///
    /// The claim stamps `fence_key = new_fence` and is admitted only if
    /// `new_fence` is strictly greater than the entity's committed fence (re-read
    /// under the commit-serialization guard), making the stale-fence steal
    /// collision impossible — a violation aborts with
    /// [`TransactionError::FenceTooLow`](crate::core::error::TransactionError::FenceTooLow)
    /// (non-retriable). `lease_until` is computed as `engine_now + lease_ttl`, so
    /// a skewed-fast executor cannot install a far-future, un-stealable lease.
    ///
    /// # Crash-durable fence (Issue #3413)
    ///
    /// The fence re-check now runs BEFORE the WAL append (under
    /// `current_timestamp`), so a `FenceTooLow`-rejected claim appends **no WAL
    /// frame** and is therefore never re-applied by crash recovery. The fence is
    /// safe for zombie fencing across a crash. See
    /// [`WriteOps::claim_with_lease_fenced`](crate::api::transaction::WriteOps::claim_with_lease_fenced).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    #[allow(clippy::too_many_arguments)]
    pub fn claim_with_lease_fenced(
        &self,
        node_id: NodeId,
        expected_version: VersionId,
        lease_owner_key: &str,
        lease_until_key: &str,
        fence_key: &str,
        owner: PropertyValue,
        lease_ttl: std::time::Duration,
        new_fence: i64,
        properties: PropertyMap,
    ) -> Result<VersionId> {
        self.write(|tx| {
            tx.claim_with_lease_fenced(
                node_id,
                expected_version,
                lease_owner_key,
                lease_until_key,
                fence_key,
                owner,
                lease_ttl,
                new_fence,
                properties,
            )
        })
    }

    /// [`claim_with_lease_fenced`](Self::claim_with_lease_fenced) with a
    /// [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions)
    /// bundle (backdated `valid_from` and/or write-time provenance).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    #[allow(clippy::too_many_arguments)]
    pub fn claim_with_lease_fenced_with_options(
        &self,
        node_id: NodeId,
        expected_version: VersionId,
        lease_owner_key: &str,
        lease_until_key: &str,
        fence_key: &str,
        owner: PropertyValue,
        lease_ttl: std::time::Duration,
        new_fence: i64,
        properties: PropertyMap,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<VersionId> {
        self.write(|tx| {
            tx.claim_with_lease_fenced_with_options(
                node_id,
                expected_version,
                lease_owner_key,
                lease_until_key,
                fence_key,
                owner,
                lease_ttl,
                new_fence,
                properties,
                options,
            )
        })
    }

    // ===== Replace / tombstone (non-PATCH) writes (Issue #3549) =====

    /// Replace a node's entire property map AND label (full overwrite, non-PATCH).
    ///
    /// Unlike [`update_node`](Self::update_node) (PATCH-merge), the node's
    /// resulting map is *exactly* `properties`: any prior key it omits is
    /// removed from current state (history preserved), and the label is
    /// overwritten. See
    /// [`WriteOps::replace_node_with_options`](crate::api::transaction::WriteOps::replace_node_with_options).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn replace_node(
        &self,
        node_id: NodeId,
        label: &str,
        properties: PropertyMap,
    ) -> Result<()> {
        self.write(|tx| tx.replace_node(node_id, label, properties))
    }

    /// Replace a node's entire map and label with an optional backdated valid time.
    ///
    /// See [`replace_node`](Self::replace_node).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn replace_node_with_valid_time(
        &self,
        node_id: NodeId,
        label: &str,
        properties: PropertyMap,
        valid_from: Option<Timestamp>,
    ) -> Result<()> {
        self.write(|tx| tx.replace_node_with_valid_time(node_id, label, properties, valid_from))
    }

    /// Replace a node's entire map and label with an optional
    /// [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions)
    /// bundle (backdated `valid_from` and/or write-time provenance).
    ///
    /// See [`replace_node`](Self::replace_node).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn replace_node_with_options(
        &self,
        node_id: NodeId,
        label: &str,
        properties: PropertyMap,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<()> {
        self.write(|tx| tx.replace_node_with_options(node_id, label, properties, options))
    }

    /// Replace an edge's entire property map (full overwrite, non-PATCH).
    ///
    /// The edge's source, target, and type are immutable and preserved; any
    /// prior property key omitted from `properties` is removed from current
    /// state (history preserved). See
    /// [`WriteOps::replace_edge_with_options`](crate::api::transaction::WriteOps::replace_edge_with_options).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn replace_edge(&self, edge_id: EdgeId, properties: PropertyMap) -> Result<()> {
        self.write(|tx| tx.replace_edge(edge_id, properties))
    }

    /// Replace an edge's entire map with an optional backdated valid time.
    ///
    /// See [`replace_edge`](Self::replace_edge).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn replace_edge_with_valid_time(
        &self,
        edge_id: EdgeId,
        properties: PropertyMap,
        valid_from: Option<Timestamp>,
    ) -> Result<()> {
        self.write(|tx| tx.replace_edge_with_valid_time(edge_id, properties, valid_from))
    }

    /// Replace an edge's entire map with an optional
    /// [`WriteRequestOptions`](crate::api::transaction::WriteRequestOptions) bundle.
    ///
    /// See [`replace_edge`](Self::replace_edge).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn replace_edge_with_options(
        &self,
        edge_id: EdgeId,
        properties: PropertyMap,
        options: crate::api::transaction::WriteRequestOptions,
    ) -> Result<()> {
        self.write(|tx| tx.replace_edge_with_options(edge_id, properties, options))
    }

    /// Remove a single property key from a node (read-modify-replace).
    ///
    /// Removing an absent key is a no-op success that records no new version.
    /// See
    /// [`WriteOps::remove_node_property`](crate::api::transaction::WriteOps::remove_node_property).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn remove_node_property(&self, node_id: NodeId, key: &str) -> Result<()> {
        self.write(|tx| tx.remove_node_property(node_id, key))
    }

    /// Remove a single property key from an edge (read-modify-replace).
    ///
    /// Removing an absent key is a no-op success that records no new version.
    /// See
    /// [`WriteOps::remove_edge_property`](crate::api::transaction::WriteOps::remove_edge_property).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn remove_edge_property(&self, edge_id: EdgeId, key: &str) -> Result<()> {
        self.write(|tx| tx.remove_edge_property(edge_id, key))
    }

    /// Get the provenance bundle attached to a node's *current* version, if any.
    ///
    /// Returns `Ok(None)` (not an error) if the node has no provenance --
    /// never a fabricated default (Issue #3224).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_node_provenance(
        &self,
        node_id: NodeId,
    ) -> Result<Option<crate::core::provenance::Provenance>> {
        self.historical
            .read()
            .get_current_node_provenance(node_id)
            .record_error_metric()
    }

    /// Get the provenance bundle attached to an edge's *current* version, if any.
    ///
    /// See [`get_node_provenance`](Self::get_node_provenance) for semantics.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_edge_provenance(
        &self,
        edge_id: EdgeId,
    ) -> Result<Option<crate::core::provenance::Provenance>> {
        self.historical
            .read()
            .get_current_edge_provenance(edge_id)
            .record_error_metric()
    }

    /// Get the provenance bundle attached to a *specific* node version, if any.
    ///
    /// Unlike [`get_node_provenance`](Self::get_node_provenance), this looks
    /// up an exact version rather than re-resolving "whichever version is
    /// current right now". Callers that already hold a [`Node`] snapshot
    /// (e.g. from [`get_node`](Self::get_node)) should pass that snapshot's
    /// `current_version` here to get a consistent, race-free provenance read
    /// for the exact version they already have, rather than risking a
    /// concurrent write shifting "current" between two independent reads.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_node_version_provenance(
        &self,
        version_id: VersionId,
    ) -> Result<Option<crate::core::provenance::Provenance>> {
        self.historical
            .read()
            .get_node_version_provenance(version_id)
            .record_error_metric()
    }

    /// Get the provenance bundle attached to a *specific* edge version, if any.
    ///
    /// See [`get_node_version_provenance`](Self::get_node_version_provenance)
    /// for semantics.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_edge_version_provenance(
        &self,
        version_id: VersionId,
    ) -> Result<Option<crate::core::provenance::Provenance>> {
        self.historical
            .read()
            .get_edge_version_provenance(version_id)
            .record_error_metric()
    }

    /// Get the provenance bundle and bi-temporal interval of a *specific*
    /// node version in a single historical-storage read (Issue #3232).
    ///
    /// Like [`get_node_version_provenance`](Self::get_node_version_provenance),
    /// this resolves the exact version already captured in a [`Node`]
    /// snapshot's `current_version` -- which the point-in-time read paths set
    /// to the matched historical version -- so the returned interval reflects
    /// the version the caller is actually holding, for current-state and
    /// at-time reads alike.
    ///
    /// Returns `Ok(None)` when the version cannot be found in any tier.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_node_version_read_metadata(
        &self,
        version_id: VersionId,
    ) -> Result<
        Option<(
            Option<crate::core::provenance::Provenance>,
            BiTemporalInterval,
        )>,
    > {
        self.historical
            .read()
            .get_node_version_read_metadata(version_id)
            .record_error_metric()
    }

    /// Edge counterpart of
    /// [`get_node_version_read_metadata`](Self::get_node_version_read_metadata).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_edge_version_read_metadata(
        &self,
        version_id: VersionId,
    ) -> Result<
        Option<(
            Option<crate::core::provenance::Provenance>,
            BiTemporalInterval,
        )>,
    > {
        self.historical
            .read()
            .get_edge_version_read_metadata(version_id)
            .record_error_metric()
    }

    /// Get the current state of a node.
    ///
    /// This uses the fast path (current storage) for O(1) lookup.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_node(&self, node_id: NodeId) -> Result<Node> {
        let node = self.current.get_node(node_id).record_error_metric()?;
        // GDPR crypto-shred (Issue #3359, PR-1b): unseal designated properties on
        // read (active subjects -> plaintext; erased -> opaque ciphertext). No-op
        // unless the database has designations.
        #[cfg(feature = "audit-export")]
        let node = self.unseal_node_view(node);
        Ok(node)
    }

    /// Access a node without cloning, executing a closure on the node data.
    ///
    /// This method provides zero-copy read access to node data for hot paths
    /// where only specific fields are needed.
    ///
    /// # Performance
    ///
    /// - **No allocation**: Does not clone the Node
    /// - **No Arc increment**: Does not increment PropertyMap reference count (unless cloned in closure)
    /// - **Lock duration**: Holds DashMap read lock only during closure execution
    ///
    /// # Safety & Deadlocks
    ///
    /// **WARNING**: The closure is executed while holding a read lock on the node shard.
    /// Do NOT attempt to modify the graph or perform operations that might acquire a
    /// write lock on the same shard (e.g., `update_node`, `delete_node`) within the closure.
    /// Doing so will cause a deadlock (lock re-entrancy hazard).
    #[inline]
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn with_node<F, R>(&self, id: NodeId, f: F) -> Result<R>
    where
        F: FnOnce(&Node) -> R,
    {
        self.current.with_node(id, f).record_error_metric()
    }

    /// Get the current state of an edge.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_edge(&self, edge_id: EdgeId) -> Result<Edge> {
        let edge = self.current.get_edge(edge_id).record_error_metric()?;
        // GDPR crypto-shred (Issue #3359, PR-1b): unseal designated properties on
        // read. No-op unless the database has designations.
        #[cfg(feature = "audit-export")]
        let edge = self.unseal_edge_view(edge);
        Ok(edge)
    }

    /// Scan all nodes with a specific label, returning an iterator over node IDs.
    ///
    /// This method provides efficient iteration over all nodes matching a given label/type.
    /// Useful for operations that need to process all entities of a certain type.
    ///
    /// # Arguments
    ///
    /// * `label` - The label/type to filter by (e.g., "Person", "Product", "Event")
    ///
    /// # Returns
    ///
    /// An iterator yielding `NodeId` for all nodes with the specified label.
    ///
    /// # Performance
    ///
    /// - **Time**: O(n) scan of all nodes with efficient label filtering
    /// - **Space**: O(1) - lazy iterator, no allocation
    /// - **Comparison**: Uses interned string pointer equality (very fast)
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// // Process all Person nodes
    /// for node_id in db.scan_nodes_by_label("Person") {
    ///     let node = db.get_node(node_id)?;
    ///     println!("Person: {:?}", node.properties.get("name"));
    /// }
    ///
    /// // Count nodes by label
    /// let person_count = db.scan_nodes_by_label("Person").count();
    /// let product_count = db.scan_nodes_by_label("Product").count();
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # See Also
    ///
    /// - [`find_nodes_by_property`](Self::find_nodes_by_property) - Find nodes by label + property value
    /// - [`node_count`](Self::node_count) - Total node count across all labels
    pub fn scan_nodes_by_label(&self, label: &str) -> impl Iterator<Item = NodeId> + '_ {
        self.current.scan_nodes_by_label(label)
    }

    // ========================================================================
    // Zero-copy access methods (Issue #190)
    // ========================================================================

    /// Get the target node of an edge without cloning the entire edge.
    ///
    /// # Performance
    ///
    /// - **Zero-copy**: Only reads and returns the target NodeId (8 bytes)
    /// - **No allocation**: Does not clone Edge or PropertyMap
    #[inline]
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_edge_target(&self, edge_id: EdgeId) -> Result<NodeId> {
        self.current.get_edge_target(edge_id).record_error_metric()
    }

    /// Get the source node of an edge without cloning the entire edge.
    ///
    /// # Performance
    ///
    /// - **Zero-copy**: Only reads and returns the source NodeId (8 bytes)
    /// - **No allocation**: Does not clone Edge or PropertyMap
    #[inline]
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn get_edge_source(&self, edge_id: EdgeId) -> Result<NodeId> {
        self.current.get_edge_source(edge_id).record_error_metric()
    }

    /// Layer occupancy of the two current-state adjacency indexes (Issue #3810).
    ///
    /// Adjacency reads (`get_outgoing_edges`, `get_incoming_edges`, traversal)
    /// take the frozen-CSR fast path only while both indexes are compacted --
    /// i.e. while `stats.is_fully_compacted()` holds. Background maintenance
    /// restores that state on its own shortly after writes go quiet; this is
    /// how you observe it.
    ///
    /// # Example
    ///
    /// ```
    /// # use aletheiadb::AletheiaDB;
    /// let db = AletheiaDB::new()?;
    /// let stats = db.adjacency_stats();
    /// assert_eq!(stats.outgoing.frozen_edges, 0);
    /// assert!(stats.is_fully_compacted());
    /// # Ok::<(), aletheiadb::Error>(())
    /// ```
    #[must_use = "the statistics snapshot should be used"]
    pub fn adjacency_stats(&self) -> crate::index::current::AdjacencyIndexStats {
        self.current.adjacency_stats()
    }

    /// Merge the adjacency delta buffers into the frozen CSR now (Issue #3810).
    ///
    /// Background maintenance does this automatically once writes go quiet, so
    /// an application normally never needs to call it. It is useful to force a
    /// deterministic state: right after a bulk load, before benchmarking reads,
    /// or when background maintenance is disabled via
    /// [`AdjacencyMaintenanceConfig::disabled`](crate::index::adjacency_maintenance::AdjacencyMaintenanceConfig::disabled).
    ///
    /// Cost is O(E log E) in the number of edges. Reads stay correct and never
    /// block on it: they keep using the previous frozen CSR until the new one is
    /// published atomically, and the entries the two layers briefly share are
    /// de-duplicated. Compacting an already-compacted index is a cheap no-op.
    ///
    /// # Deadlock
    ///
    /// Retiring the merged delta entries takes the same per-shard locks a live
    /// adjacency guard holds, so do not call this while holding an adjacency
    /// iterator from the *same* thread:
    ///
    /// ```ignore
    /// let edges = db.get_outgoing_edges_iter(node); // holds a shard guard
    /// db.compact_adjacency();                       // deadlocks: same shard
    /// ```
    ///
    /// Collect the iterator (or drop it) first. Other threads are unaffected --
    /// they never wait on compaction, compaction waits on them.
    pub fn compact_adjacency(&self) {
        self.current.compact_adjacency();
    }

    /// Get outgoing edges from a node (current state).
    pub fn get_outgoing_edges(&self, node_id: NodeId) -> Vec<EdgeId> {
        self.current.get_outgoing_edges(node_id)
    }

    /// Append the outgoing edges of a node to `out` (current state). Return
    /// the number appended (Issue #3808).
    ///
    /// Same edges, in the same order, as [`Self::get_outgoing_edges`].
    /// Existing entries in `out` stay. The call does not allocate when the
    /// spare capacity of `out` is at least the node degree. Deleted edges that
    /// are not yet compacted count too. A loop that reuses one warm buffer
    /// makes no allocation per hop. Unlike [`Self::get_outgoing_edges_iter`],
    /// the call keeps no shard guard after it returns. On a replica, it runs
    /// in the apply gate.
    ///
    /// # Examples
    ///
    /// ```
    /// # use aletheiadb::{AletheiaDB, PropertyMapBuilder};
    /// let db = AletheiaDB::new()?;
    /// let a = db.create_node("N", PropertyMapBuilder::new().build())?;
    /// let b = db.create_node("N", PropertyMapBuilder::new().build())?;
    /// db.create_edge(a, b, "KNOWS", PropertyMapBuilder::new().build())?;
    ///
    /// let mut buf = Vec::new();
    /// for node in [a, b] {
    ///     buf.clear(); // `_into` appends: clear to reuse.
    ///     db.get_outgoing_edges_into(node, &mut buf);
    ///     assert_eq!(buf, db.get_outgoing_edges(node));
    /// }
    /// # Ok::<(), aletheiadb::Error>(())
    /// ```
    pub fn get_outgoing_edges_into(&self, node_id: NodeId, out: &mut Vec<EdgeId>) -> usize {
        self.current.get_outgoing_edges_into(node_id, out)
    }

    /// Get outgoing edges from a node as an iterator (current state).
    ///
    /// This provides zero-allocation traversal.
    pub fn get_outgoing_edges_iter(&self, node_id: NodeId) -> OutgoingEdgesIter<'_> {
        self.current.get_outgoing_edges_iter(node_id)
    }

    /// Get incoming edges to a node (current state).
    pub fn get_incoming_edges(&self, node_id: NodeId) -> Vec<EdgeId> {
        self.current.get_incoming_edges(node_id)
    }

    /// Append the incoming edges of a node to `out` (current state). Return
    /// the number appended (Issue #3808).
    ///
    /// The incoming counterpart of [`Self::get_outgoing_edges_into`].
    pub fn get_incoming_edges_into(&self, node_id: NodeId, out: &mut Vec<EdgeId>) -> usize {
        self.current.get_incoming_edges_into(node_id, out)
    }

    /// Get incoming edges to a node as an iterator (current state).
    ///
    /// This provides zero-allocation traversal.
    pub fn get_incoming_edges_iter(&self, node_id: NodeId) -> IncomingEdgesIter<'_> {
        self.current.get_incoming_edges_iter(node_id)
    }

    /// Get incoming edges with a specific label (current state).
    pub fn get_incoming_edges_with_label(&self, node_id: NodeId, label: &str) -> Vec<EdgeId> {
        self.current.get_incoming_edges_with_label(node_id, label)
    }

    /// Get outgoing edges with a specific label (current state).
    pub fn get_outgoing_edges_with_label(&self, node_id: NodeId, label: &str) -> Vec<EdgeId> {
        self.current.get_outgoing_edges_with_label(node_id, label)
    }

    /// Append the incoming edges of a node with `label` to `out` (current
    /// state). Return the number appended (Issue #3808).
    ///
    /// An unknown label appends nothing. Otherwise as
    /// [`Self::get_incoming_edges_into`]. It reserves space for all edges of the
    /// node, not only the edges with `label`.
    pub fn get_incoming_edges_with_label_into(
        &self,
        node_id: NodeId,
        label: &str,
        out: &mut Vec<EdgeId>,
    ) -> usize {
        self.current
            .get_incoming_edges_with_label_into(node_id, label, out)
    }

    /// Append the outgoing edges of a node with `label` to `out` (current
    /// state). Return the number appended (Issue #3808).
    ///
    /// An unknown label appends nothing. Otherwise as
    /// [`Self::get_outgoing_edges_into`]. It reserves space for all edges of the
    /// node, not only the edges with `label`.
    pub fn get_outgoing_edges_with_label_into(
        &self,
        node_id: NodeId,
        label: &str,
        out: &mut Vec<EdgeId>,
    ) -> usize {
        self.current
            .get_outgoing_edges_with_label_into(node_id, label, out)
    }

    /// Count the edges connected to a node (both outgoing and incoming).
    ///
    /// This is an additive, non-breaking helper (Issue #3209) that lets callers
    /// learn how many edges reference a node *before* deleting it, so they can
    /// decide whether a detach/cascade delete is required to avoid orphaning
    /// edges.
    ///
    /// Returns [`StorageError::NodeNotFound`](crate::storage::StorageError::NodeNotFound)
    /// if the node does not exist in the current state, so callers never receive
    /// a misleading zero count for a missing node.
    ///
    /// # Self-loops count once (Issue #3416)
    ///
    /// A self-loop edge (`n -> n`) appears in BOTH the outgoing and incoming
    /// adjacency lists. This counts **distinct** edge ids, so a self-loop is
    /// one connected edge, converging with `retract_node` / `retract_node_detach`
    /// and `apply_batch`'s in-batch delete (all DISTINCT-count) so the #3209
    /// `details.connected_edges` refusal count means the same thing everywhere.
    /// A naive `out_degree + in_degree` would double-count a self-loop as 2.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn count_connected_edges(&self, node_id: NodeId) -> Result<usize> {
        // Verify the node exists first; an absent node should error rather than
        // silently report zero connected edges.
        let _ = self.current.get_node_label(node_id)?;
        // Materialize + dedup edge ids (rather than summing degree counters) so
        // a self-loop is counted once — the DISTINCT semantics the retract and
        // apply_batch cascade paths already use.
        // One buffer for both directions (Issue #3808).
        let mut edge_ids = Vec::new();
        self.current.get_outgoing_edges_into(node_id, &mut edge_ids);
        self.current.get_incoming_edges_into(node_id, &mut edge_ids);
        edge_ids.sort_unstable();
        edge_ids.dedup();
        Ok(edge_ids.len())
    }

    /// Get the number of nodes in the current state.
    #[inline]
    pub fn node_count(&self) -> usize {
        self.current.node_count()
    }

    /// Get all node IDs currently in the database.
    ///
    /// Returns a snapshot of all live node IDs. For large graphs prefer
    /// [`scan_nodes_by_label`](Self::scan_nodes_by_label) to avoid loading
    /// the full set into memory.
    #[inline]
    pub fn get_all_node_ids(&self) -> Vec<NodeId> {
        self.current.get_all_node_ids()
    }

    /// Get the number of edges in the current state.
    #[inline]
    pub fn edge_count(&self) -> usize {
        self.current.edge_count()
    }

    /// Get the out-degree of a node (current state).
    #[inline]
    pub fn out_degree(&self, node_id: NodeId) -> usize {
        self.current.out_degree(node_id)
    }

    /// Get the in-degree of a node (current state).
    #[inline]
    pub fn in_degree(&self, node_id: NodeId) -> usize {
        self.current.in_degree(node_id)
    }

    /// Find nodes by label and property value (current state).
    ///
    /// Returns the IDs of all nodes with the given label whose specified property
    /// equals the given value.
    ///
    /// Equality is [`PropertyValue`]'s `==`, which is type-strict: `Int(30)`
    /// does not match a stored `Float(30.0)`. `WHERE` in the query languages
    /// compares numbers by value and does match it.
    #[inline]
    pub fn find_nodes_by_property(
        &self,
        label: &str,
        property_key: &str,
        property_value: &PropertyValue,
    ) -> Vec<NodeId> {
        self.current
            .find_nodes_by_property(label, property_key, property_value)
    }

    /// Return all currently-valid nodes with the given label.
    ///
    /// Useful for pre-flight checks before enabling a uniqueness constraint.
    pub fn get_nodes_by_label(&self, label: &str) -> Vec<Node> {
        self.current.get_nodes_by_label(label)
    }

    /// Find nodes by label as of a bi-temporal point (AS OF scan, Issue #3236).
    ///
    /// Returns every node with the given label **as it existed** at
    /// `(valid_time, transaction_time)`, with properties reconstructed from
    /// the historical version visible at that coordinate. Nodes that did not
    /// exist at the queried point are excluded; nodes since deleted from
    /// current state are still found when both dimensions anchor before the
    /// deletion.
    ///
    /// Results are sorted by node ID so pagination over the result set is
    /// deterministic. A label that has never been written yields an empty
    /// result, never an error.
    ///
    /// # Completeness and the candidate cap
    ///
    /// Candidates are every node that has ever had a version recorded (the
    /// same enumeration [`schema_as_of`](Self::schema_as_of) uses), capped
    /// at the same configurable limit
    /// ([`crate::config::HistoricalConfigBuilder::max_schema_as_of_entities`],
    /// default 50,000) to keep a single call bounded on databases with
    /// substantial bi-temporal history. When the cap is hit, the lowest
    /// `cap` node ids are kept (a deterministic set, so pagination stays
    /// stable) and [`NodesAtTime::sampled`] is `true` to disclose that the
    /// result -- including its length -- reflects only the sampled
    /// candidate set.
    ///
    /// # Performance
    ///
    /// Version-at-time resolution runs for every candidate, but property
    /// reconstruction runs only for candidates whose at-time label matches.
    /// A dedicated temporal label index is a deliberate follow-up if this
    /// path proves too slow at scale.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn find_nodes_at_time(
        &self,
        label: &str,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Result<NodesAtTime> {
        self.find_nodes_at_time_filtered(label, None, valid_time, transaction_time)
    }

    /// Whether an as-of scan over all nodes leaves some out, because more nodes
    /// have a recorded version than `max_schema_as_of_entities`.
    #[cfg(feature = "mcp-server")]
    pub(crate) fn as_of_scan_is_capped(&self) -> bool {
        let historical = self.historical.read();
        historical.versioned_node_count() > historical.max_schema_as_of_entities()
    }

    /// Find nodes by label and exact property match as of a bi-temporal
    /// point (Issue #3236).
    ///
    /// The bi-temporal counterpart of
    /// [`find_nodes_by_property`](Self::find_nodes_by_property): the property
    /// comparison runs against each node's state **at**
    /// `(valid_time, transaction_time)`, so a node whose property only
    /// matched before (or after) the queried point is excluded.
    ///
    /// With both dimensions at the current time this returns the same node
    /// set as `find_nodes_by_property` **for nodes whose valid interval has
    /// begun**. The one divergence is future-dated facts: a node created
    /// with a `valid_from` in the future is already present in current
    /// storage (and thus in `find_nodes_by_property`) but is not yet visible
    /// at `(now, now)` in the bi-temporal view, so this method excludes it
    /// until its valid time arrives.
    ///
    /// See [`find_nodes_at_time`](Self::find_nodes_at_time) for ordering,
    /// completeness (including the candidate cap and
    /// [`NodesAtTime::sampled`]), and performance characteristics.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn find_nodes_by_property_at(
        &self,
        label: &str,
        property_key: &str,
        property_value: &PropertyValue,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Result<NodesAtTime> {
        self.find_nodes_at_time_filtered(
            label,
            Some((property_key, property_value)),
            valid_time,
            transaction_time,
        )
    }

    /// Shared implementation for the AS OF node-find methods: every match of
    /// [`find_nodes_page_at`](Self::find_nodes_page_at) from the first
    /// candidate on.
    fn find_nodes_at_time_filtered(
        &self,
        label: &str,
        property_filter: Option<(&str, &PropertyValue)>,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Result<NodesAtTime> {
        let page = self.find_nodes_page_at(
            label,
            property_filter,
            valid_time,
            transaction_time,
            0..NO_END,
            usize::MAX,
        )?;
        Ok(NodesAtTime {
            nodes: page.nodes,
            sampled: page.resume_from.is_some(),
        })
    }

    /// Up to `limit` nodes that match at `(valid_time, transaction_time)`,
    /// among the candidates whose id is in `ids`, sorted by id.
    ///
    /// Candidates are every node that has ever had a version recorded. Unlike
    /// the current-state label index, this set stays complete for nodes
    /// deleted from current state, so anchoring both dimensions before a
    /// deletion still recalls the node. One call reads at most
    /// `max_schema_as_of_entities` candidates, the lowest ids first, and stops
    /// at `limit` matches. Properties are reconstructed only for candidates
    /// whose *at-time* label matches.
    ///
    /// Candidates are read in chunks, and each chunk takes the historical read
    /// guard anew, so cold-tier I/O cannot pin the guard (and block writers)
    /// for the entire scan. Recorded history is immutable and every candidate
    /// is resolved at the same coordinate, so for a past `transaction_time`
    /// the chunks agree with each other. With a `transaction_time` at or near
    /// now, a write committed between chunks can be visible to later chunks
    /// but not to earlier ones.
    pub(crate) fn find_nodes_page_at(
        &self,
        label: &str,
        property_filter: Option<(&str, &PropertyValue)>,
        valid_time: Timestamp,
        transaction_time: Timestamp,
        ids: std::ops::Range<u64>,
        limit: usize,
    ) -> Result<NodesPage> {
        // A label (or property key) that has never been interned has never
        // been written anywhere -- current or historical -- so the result is
        // an empty set, never an error (mirroring `find_nodes_by_property`).
        let Some(label_id) = GLOBAL_INTERNER.get_id(label) else {
            return Ok(NodesPage::default());
        };
        let key_filter = match property_filter {
            Some((key, value)) => match GLOBAL_INTERNER.get_id(key) {
                Some(key_id) => Some((key_id, value)),
                None => return Ok(NodesPage::default()),
            },
            None => None,
        };

        let mut candidates = NodeCandidates::within(ids, &self.historical.read());
        let mut chunk_size = limit.clamp(AS_OF_FIND_FIRST_CHUNK, AS_OF_FIND_CHUNK_SIZE);
        let mut matches = Vec::new();
        loop {
            let historical = self.historical.read();
            let chunk = candidates.take(&historical, chunk_size);
            if chunk.is_empty() {
                return Ok(NodesPage {
                    nodes: matches,
                    resume_from: candidates.resume_from(&historical),
                });
            }
            let chunk_nodes = historical
                .get_nodes_at_time_with_label(&chunk, label_id, valid_time, transaction_time)
                .record_error_metric()?;
            drop(historical);
            matches.extend(chunk_nodes.into_iter().filter(|node| {
                key_filter.as_ref().is_none_or(|(key_id, expected)| {
                    node.properties
                        .get_by_interned_key(key_id)
                        .is_some_and(|v| v == *expected)
                })
            }));
            if matches.len() >= limit {
                matches.truncate(limit);
                return Ok(NodesPage {
                    resume_from: matches.last().map(|node| node.id.as_u64() + 1),
                    nodes: matches,
                });
            }
            chunk_size = (chunk_size * 2).min(AS_OF_FIND_CHUNK_SIZE);
        }
    }

    /// Split the node ids into at most `parts` ranges for scans that run in
    /// parallel. The ranges hold about the same number of nodes with recorded
    /// history, and together they hold every id once.
    #[cfg_attr(not(feature = "mcp-server"), allow(dead_code))]
    pub(crate) fn split_node_ids(&self, parts: usize) -> Vec<std::ops::Range<u64>> {
        let ids = self.historical.read().versioned_node_ids();
        split_ids(ids, parts)
    }

    // ========================================================================
    // Uniqueness constraint API
    // ========================================================================

    /// Begin building a uniqueness constraint for a label+property pair.
    ///
    /// Call `.enable()` on the returned builder to activate the constraint.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// db.unique_constraint("Person", "email").enable()?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "call .enable() to activate the constraint"]
    pub fn unique_constraint(
        &self,
        label: impl Into<String>,
        property: impl Into<String>,
    ) -> crate::db::constraint_builder::UniqueConstraintBuilder<'_> {
        crate::db::constraint_builder::UniqueConstraintBuilder::new(self, label, property)
    }

    /// Enable a uniqueness constraint on `(label, property)`.
    ///
    /// Fails with [`ConstraintError::DuplicateOnEnable`] if existing nodes already
    /// violate the constraint. No constraint is enabled in that case. Fails
    /// with `TransactionError::ReadOnlyReplica` on a replica.
    pub(crate) fn enable_unique_constraint(&self, label: &str, property: &str) -> Result<()> {
        // The declaration is a WAL record written without a write transaction,
        // so it needs its own replica check: a replica's WAL holds only what it
        // applied from the primary.
        crate::db::replication_role::reject_if_replica(&self.role)?;
        let label_id = GLOBAL_INTERNER.intern(label).record_error_metric()?;
        let prop_id = GLOBAL_INTERNER.intern(property).record_error_metric()?;

        // One DDL call at a time, so a compensating record cannot cancel a
        // concurrent success (Issue #3804).
        let _ddl = self.constraint_registry.lock_unique_ddl();

        // Pre-flight: scan current nodes for the label and reject if duplicates exist.
        let nodes = self.current.get_nodes_by_label(label);
        crate::core::constraint::ConstraintRegistry::check_no_duplicates(
            &nodes, label_id, prop_id, label, property,
        )?;

        // Populate the reservation index from existing nodes before declaring,
        // so that in-flight transactions observe the full index immediately.
        self.constraint_registry
            .rebuild_from_nodes(&nodes, label_id, prop_id);

        // Persist the declaration to the WAL BEFORE activating it in memory.
        // If the flush fails, we return an error without touching the in-memory
        // registry, so the constraint is never partially active.
        self.persist_constraint_record(
            WalOperation::DeclareUniqueConstraint {
                label: label_id,
                property: prop_id,
            },
            WalOperation::DropUniqueConstraint {
                label: label_id,
                property: prop_id,
            },
        )?;

        // Record the declaration in the in-memory registry only after it is durable.
        self.constraint_registry.declare(label_id, prop_id);

        Ok(())
    }

    /// Disable a uniqueness constraint on `(label, property)`.
    ///
    /// Existing data is unaffected; the index slot is freed.
    ///
    /// # Errors
    ///
    /// `TransactionError::ReadOnlyReplica` on a replica, or a WAL error if the
    /// drop record is not confirmed durable.
    pub fn disable_unique_constraint(&self, label: &str, property: &str) -> Result<()> {
        // A WAL record, like `enable_unique_constraint`: refused on a replica.
        crate::db::replication_role::reject_if_replica(&self.role)?;
        let label_id = match GLOBAL_INTERNER.get_id(label) {
            Some(id) => id,
            None => return Ok(()), // never declared — nothing to do
        };
        let prop_id = match GLOBAL_INTERNER.get_id(property) {
            Some(id) => id,
            None => return Ok(()),
        };

        // One DDL call at a time (Issue #3804), as in `enable_unique_constraint`.
        let _ddl = self.constraint_registry.lock_unique_ddl();

        // Persist the drop to the WAL BEFORE removing it from memory.
        // If the flush fails, we return an error without touching the in-memory
        // registry, so the constraint is never silently lost.
        self.persist_constraint_record(
            WalOperation::DropUniqueConstraint {
                label: label_id,
                property: prop_id,
            },
            WalOperation::DeclareUniqueConstraint {
                label: label_id,
                property: prop_id,
            },
        )?;

        self.constraint_registry.undeclare(label_id, prop_id);

        Ok(())
    }

    /// Append `record` to the WAL and flush it. On failure, buffer `undo`.
    ///
    /// A failed append or flush can leave `record` in the ring buffer, and a
    /// later flush can make it durable (Issue #3804). `undo` gets a higher
    /// LSN, so recovery cancels `record` when both reach disk. Replay of both
    /// records is idempotent. A later flush or the WAL shutdown writes `undo`.
    /// If a crash occurs before `undo` is durable, the state after recovery is
    /// UNKNOWN, and the error says so. The caller must hold the unique DDL
    /// lock.
    fn persist_constraint_record(&self, record: WalOperation, undo: WalOperation) -> Result<()> {
        let result = self.wal.append(record).and_then(|_| self.wal.flush());
        let Err(err) = result.record_error_metric() else {
            return Ok(());
        };
        let undo_note = match self.wal.append_async(undo) {
            Ok(_) => {
                "A compensating record is buffered after it, so recovery cancels it when \
                      both records reach disk."
            }
            Err(_) => "The compensating record could not be buffered.",
        };
        Err(Error::Storage(StorageError::WalError {
            reason: format!(
                "the constraint record was not confirmed durable: {err}. The record can still \
                 reach disk. {undo_note} The durability status is UNKNOWN until a later flush \
                 succeeds."
            ),
        }))
    }

    /// Replace the unique-constraint reservations with the values that current
    /// state holds for each declared constraint.
    ///
    /// Recovery, point-in-time restore, and replica promotion call this. Replay
    /// writes current state without a reservation, so an index built before the
    /// replay can miss new values and hold freed ones (Issue #4059). The caller
    /// must make sure that no transaction commits at the same time.
    pub(crate) fn rebuild_unique_reservations(&self) {
        let registry = &self.constraint_registry;
        registry.clear_reservations();
        for (label, property) in registry.declared_pairs() {
            if let Some(name) = GLOBAL_INTERNER.resolve_with(label, |s| s.to_string()) {
                let nodes = self.current.get_nodes_by_label(&name);
                registry.rebuild_from_nodes(&nodes, label, property);
            }
        }
    }

    /// List all active uniqueness constraints as `(label, property)` string pairs.
    pub fn list_unique_constraints(&self) -> Vec<(String, String)> {
        self.constraint_registry.list()
    }
}

#[cfg(test)]
mod tests;
