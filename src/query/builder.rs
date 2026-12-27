//! Fluent Query Builder
//!
//! Provides a type-safe, fluent API for constructing hybrid queries.
//! The builder uses phantom types to track query state at compile time,
//! preventing invalid query compositions.
//!
//! # Example
//!
//! ```rust
//! use aletheiadb::query::QueryBuilder;
//! use aletheiadb::core::NodeId;
//! use aletheiadb::core::temporal::Timestamp;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let alice_id = NodeId::new(1)?;
//! let bob_id = NodeId::new(2)?;
//! let node_id = NodeId::new(3)?;
//! let embedding = vec![0.1, 0.2, 0.3];
//! let valid_time = Timestamp::new(1000, 0)?;
//! let tx_time = Timestamp::new(2000, 0)?;
//!
//! // Build a graph + vector query
//! let query = QueryBuilder::new()
//!     .start(alice_id)
//!     .traverse("KNOWS")
//!     .rank_by_similarity(&embedding, 10)
//!     .build();
//!
//! // Build a temporal query
//! let query = QueryBuilder::new()
//!     .as_of(valid_time, tx_time)
//!     .start(node_id)
//!     .build();
//!
//! // Build a vector similarity query (simple)
//! let query = QueryBuilder::new()
//!     .start(alice_id)
//!     .similar_to(bob_id, 10)
//!     .build();
//!
//! // Build a vector similarity query (advanced with builder)
//! let query = QueryBuilder::new()
//!     .start(alice_id)
//!     .similar_to_builder(bob_id, 10)
//!         .property("custom_embedding")
//!         .label_filter("Person")
//!         .finish()
//!     .build();
//! # Ok(())
//! # }
//! ```

use std::marker::PhantomData;
use std::sync::Arc;

use crate::core::NodeId;
use crate::core::error::TemporalError;
use crate::core::namespace::{Namespace, NamespaceScope};
use crate::core::temporal::{TimeRange, Timestamp};
use crate::core::vector::DistanceMetric as VectorMetric;
use crate::index::vector::DistanceMetric;

use super::ir::{Predicate, QueryOp, TraversalDepth};
use super::limits::QueryLimitsOverride;
use super::plan::{IndexHint, QueryHints, TemporalContext};

/// A fully constructed query ready for execution.
///
/// A query can contain an error from the builder. The planner returns this
/// error.
#[derive(Debug, Clone)]
pub struct Query {
    /// Sequence of query operations
    pub(crate) ops: Vec<QueryOp>,
    /// Temporal context (if any)
    pub(crate) temporal_context: Option<TemporalContext>,
    /// Query hints for optimization
    pub(crate) hints: QueryHints,
    /// Namespace scope (Issue #3349, PR2). `None` reproduces prior,
    /// namespace-agnostic behavior exactly. When set, the executor filters
    /// produced entities — start nodes, traversal results, and ranked results —
    /// to those whose (immutable) namespace ∈ scope, and traversal never crosses
    /// an out-of-scope edge or bridges through an out-of-scope node.
    pub(crate) scope: Option<NamespaceScope>,
    /// Per-call engine-lane resource-limit override (Issue #3368 public API),
    /// set via [`QueryBuilder::with_timeout`]/[`with_max_rows`](QueryBuilder::with_max_rows)/
    /// [`with_memory_budget`](QueryBuilder::with_memory_budget). `None` reproduces
    /// prior behavior exactly: the database's configured
    /// [`EngineQueryLimitsConfig`](crate::query::limits::EngineQueryLimitsConfig)
    /// defaults apply with no per-call override.
    pub(crate) limits: Option<QueryLimitsOverride>,
    /// The error from the first invalid time range given to the builder
    /// (Issue #3961). `QueryPlanner::plan` returns this error.
    pub(crate) time_range_error: Option<TemporalError>,
}

impl Query {
    /// Check if this query has temporal context.
    ///
    /// An invalid time range does not set temporal context.
    #[must_use]
    pub fn is_temporal(&self) -> bool {
        self.temporal_context.is_some()
    }

    /// Get the number of operations in this query
    #[must_use]
    pub fn operation_count(&self) -> usize {
        self.ops.len()
    }
}

/// Marker trait for query builder states.
pub trait QueryState: private::Sealed {}

mod private {
    /// Sealed trait pattern to prevent downstream crates from implementing query states.
    ///
    /// # Why?
    /// The query builder relies on a strict, internal state machine (Initial -> Traversing -> Filtered).
    /// If external users could implement this trait, they could bypass the compile-time safety checks
    /// and construct invalid queries that panic at runtime.
    pub trait Sealed {}
}

/// Query builder states for compile-time safety.
pub mod state {
    use super::private;

    /// Initial state - no source defined yet
    #[derive(Debug, Clone, Copy)]
    pub struct Initial;
    impl private::Sealed for Initial {}
    impl super::QueryState for Initial {}

    /// Have node source(s)
    #[derive(Debug, Clone, Copy)]
    pub struct HasNodes;
    impl private::Sealed for HasNodes {}
    impl super::QueryState for HasNodes {}

    /// Have vector search results
    #[derive(Debug, Clone, Copy)]
    pub struct HasVectorResults;
    impl private::Sealed for HasVectorResults {}
    impl super::QueryState for HasVectorResults {}

    /// Have graph traversal results
    #[derive(Debug, Clone, Copy)]
    pub struct HasTraversalResults;
    impl private::Sealed for HasTraversalResults {}
    impl super::QueryState for HasTraversalResults {}
}

/// Fluent query builder with compile-time state tracking.
///
/// The generic parameter `S` tracks the current state of the query,
/// which determines what operations are available.
#[derive(Debug, Clone)]
pub struct QueryBuilder<S: QueryState> {
    ops: Vec<QueryOp>,
    temporal_context: Option<TemporalContext>,
    hints: QueryHints,
    scope: Option<NamespaceScope>,
    limits: Option<QueryLimitsOverride>,
    time_range_error: Option<TemporalError>,
    _phantom: PhantomData<S>,
}

impl QueryBuilder<state::Initial> {
    /// Create a new query builder in initial state
    #[must_use]
    pub fn new() -> Self {
        QueryBuilder {
            ops: Vec::new(),
            temporal_context: None,
            hints: QueryHints::default(),
            scope: None,
            limits: None,
            time_range_error: None,
            _phantom: PhantomData,
        }
    }

    /// Start from a specific node
    #[must_use]
    pub fn start(self, node_id: NodeId) -> QueryBuilder<state::HasNodes> {
        self.add_op(QueryOp::StartNode(node_id))
    }

    /// Start from multiple nodes
    #[must_use]
    pub fn start_from(self, node_ids: Vec<NodeId>) -> QueryBuilder<state::HasNodes> {
        self.add_op(QueryOp::StartNodes(node_ids))
    }

    /// Start with a vector similarity search (simple version).
    ///
    /// Uses the default "embedding" property and Cosine distance.
    /// For custom properties or metrics, use [`find_similar_builder()`](Self::find_similar_builder).
    ///
    /// **Namespace scope caveat (Issue #3349, PR2):** when combined with
    /// [`in_namespace`](Self::in_namespace)/[`in_namespaces`](Self::in_namespaces),
    /// the executor performs the index k-NN first and then **post-filters** the
    /// `k` results to the scope, so a scoped vector search here may return
    /// **fewer than `k`** in-scope rows. For a filter-complete k-NN that
    /// over-fetches to guarantee `k` genuinely in-scope results, use
    /// [`AletheiaDB::find_similar_scoped`](crate::AletheiaDB::find_similar_scoped)
    /// /
    /// [`find_similar_by_embedding_scoped`](crate::AletheiaDB::find_similar_by_embedding_scoped)
    /// instead.
    #[must_use]
    pub fn find_similar(
        self,
        embedding: &[f32],
        k: usize,
    ) -> QueryBuilder<state::HasVectorResults> {
        self.add_op(QueryOp::VectorSearch {
            embedding: Arc::from(embedding),
            k,
            metric: None,
            property_key: None,
        })
    }

    /// Start with a vector similarity search using a specific metric.
    ///
    /// The vector index answers the search when it has this metric. For
    /// another metric the search is exact: it scans and scores every node with
    /// the property.
    #[must_use]
    pub fn find_similar_with_metric(
        self,
        embedding: &[f32],
        k: usize,
        metric: DistanceMetric,
    ) -> QueryBuilder<state::HasVectorResults> {
        self.add_op(QueryOp::VectorSearch {
            embedding: Arc::from(embedding),
            k,
            metric: Some(metric),
            property_key: None,
        })
    }

    /// Create a builder for advanced VectorSearch configuration.
    ///
    /// Use this when you need to specify a custom embedding property key
    /// or distance metric. For simple cases, use [`find_similar()`](Self::find_similar).
    ///
    /// # Example
    ///
    /// ```rust
    /// use aletheiadb::query::QueryBuilder;
    /// use aletheiadb::index::vector::DistanceMetric;
    ///
    /// let embedding = vec![0.1, 0.2, 0.3];
    /// let query = QueryBuilder::new()
    ///     .find_similar_builder(&embedding, 10)
    ///         .property("title_embedding")
    ///         .metric(DistanceMetric::Euclidean)
    ///         .finish()
    ///     .build();
    /// ```
    pub fn find_similar_builder(self, embedding: &[f32], k: usize) -> FindSimilarBuilder {
        FindSimilarBuilder::new(embedding, k, self)
    }

    /// Scan all nodes, optionally filtered by label
    #[must_use]
    pub fn scan(self, label: Option<&str>) -> QueryBuilder<state::HasNodes> {
        self.add_op(QueryOp::ScanNodes {
            label: label.map(String::from),
        })
    }

    /// Scan nodes with a specific label
    #[must_use]
    pub fn scan_label(self, label: &str) -> QueryBuilder<state::HasNodes> {
        self.add_op(QueryOp::ScanNodes {
            label: Some(label.to_string()),
        })
    }

    /// Find nodes by label and property value.
    ///
    /// Syntactic sugar for `scan_label(label).filter(Predicate::eq(key, value))`.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// let results = db.query()
    ///     .find_by_property("Person", "name", "Alice")
    ///     .build();
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn find_by_property(
        self,
        label: &str,
        key: &str,
        value: impl Into<super::ir::PredicateValue>,
    ) -> QueryBuilder<state::HasNodes> {
        self.scan_label(label).filter(Predicate::eq(key, value))
    }
}

impl Default for QueryBuilder<state::Initial> {
    fn default() -> Self {
        Self::new()
    }
}

impl QueryBuilder<state::HasNodes> {
    /// Traverse outgoing edges with a specific label.
    ///
    /// Gives one row per edge. Parallel edges to one node give that node more
    /// than once; add [`distinct`](Self::distinct) to get each node once. A
    /// later hop does not cross an edge that an earlier single hop crossed.
    #[must_use]
    pub fn traverse(self, label: &str) -> QueryBuilder<state::HasTraversalResults> {
        self.add_op(QueryOp::TraverseOut {
            label: Some(label.to_string()),
            depth: TraversalDepth::Exact(1),
        })
    }

    /// Traverse outgoing edges without label filter
    #[must_use]
    pub fn traverse_all(self) -> QueryBuilder<state::HasTraversalResults> {
        self.add_op(QueryOp::TraverseOut {
            label: None,
            depth: TraversalDepth::Exact(1),
        })
    }

    /// Multi-hop traversal with a specific label
    #[must_use]
    pub fn traverse_n(self, label: &str, depth: usize) -> QueryBuilder<state::HasTraversalResults> {
        self.add_op(QueryOp::TraverseOut {
            label: Some(label.to_string()),
            depth: TraversalDepth::Exact(depth),
        })
    }

    /// Traverse incoming edges
    #[must_use]
    pub fn traverse_in(self, label: &str) -> QueryBuilder<state::HasTraversalResults> {
        self.add_op(QueryOp::TraverseIn {
            label: Some(label.to_string()),
            depth: TraversalDepth::Exact(1),
        })
    }

    /// Traverse edges in both directions
    #[must_use]
    pub fn traverse_both(self, label: &str) -> QueryBuilder<state::HasTraversalResults> {
        self.add_op(QueryOp::TraverseBoth {
            label: Some(label.to_string()),
            depth: TraversalDepth::Exact(1),
        })
    }

    /// Rank current nodes by similarity to an embedding (simple version).
    ///
    /// Uses the default "embedding" property. For custom properties,
    /// use [`rank_by_similarity_builder()`](Self::rank_by_similarity_builder).
    #[must_use]
    pub fn rank_by_similarity(
        self,
        embedding: &[f32],
        top_k: usize,
    ) -> QueryBuilder<state::HasVectorResults> {
        self.add_op(QueryOp::RankBySimilarity {
            embedding: Arc::from(embedding),
            top_k: Some(top_k),
            property_key: None,
            metric: None,
            threshold: None,
            score_alias: None,
        })
    }

    /// Create a builder for advanced RankBySimilarity configuration.
    ///
    /// Use this when you need to specify a custom embedding property key.
    /// For simple cases, use [`rank_by_similarity()`](Self::rank_by_similarity).
    ///
    /// # Example
    ///
    /// ```rust
    /// use aletheiadb::query::QueryBuilder;
    /// use aletheiadb::core::NodeId;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let alice_id = NodeId::new(1)?;
    /// let embedding = vec![0.1, 0.2, 0.3];
    ///
    /// let query = QueryBuilder::new()
    ///     .start(alice_id)
    ///     .traverse("KNOWS")
    ///     .rank_by_similarity_builder(&embedding, 10)
    ///         .property("custom_embedding")
    ///         .finish()
    ///     .build();
    /// # Ok(())
    /// # }
    /// ```
    pub fn rank_by_similarity_builder(
        self,
        embedding: &[f32],
        top_k: usize,
    ) -> RankBySimilarityBuilder<state::HasNodes> {
        RankBySimilarityBuilder::new(embedding, top_k, self)
    }

    /// Find nodes similar to a source node's embedding (simple version).
    ///
    /// This is a convenience method that uses:
    /// - Default property key: "embedding"
    /// - No label filter
    ///
    /// For advanced options (custom property, label filtering), use
    /// [`similar_to_builder()`](Self::similar_to_builder).
    ///
    /// # Arguments
    /// * `source_node` - Node whose embedding to use for similarity search
    /// * `k` - Number of similar nodes to return (must be > 0)
    ///
    /// # Errors
    /// Returns `QueryError::ExecutionError` if:
    /// - Source node doesn't exist
    /// - Source node doesn't have an "embedding" property
    /// - The "embedding" property is not a vector type
    /// - No vector index is enabled for "embedding"
    ///
    /// # Performance
    /// Cost = O(1) node lookup + O(log N) HNSW search where N = indexed vectors
    ///
    /// # Panics
    /// Panics if k = 0
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # use aletheiadb::core::NodeId;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let node_id = NodeId::new(1)?;
    /// # let bob_id = NodeId::new(2)?;
    /// let results = db.query()
    ///     .start(node_id)
    ///     .similar_to(bob_id, 10)
    ///     .execute(&db)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # See Also
    /// - [`similar_to_builder()`](Self::similar_to_builder) - Advanced configuration
    #[must_use]
    pub fn similar_to(
        self,
        source_node: NodeId,
        k: usize,
    ) -> QueryBuilder<state::HasVectorResults> {
        if k == 0 {
            panic!("k must be greater than 0");
        }
        self.add_op(QueryOp::SimilarTo {
            source_node,
            k,
            property_key: None,
            label_filter: None,
        })
    }

    /// Create a builder for advanced SimilarTo configuration.
    ///
    /// Use this when you need to:
    /// - Specify a custom embedding property key
    /// - Filter results by label
    /// - (Future) Configure distance metric, exclusions, etc.
    ///
    /// For simple cases, use [`similar_to()`](Self::similar_to) instead.
    ///
    /// # Arguments
    /// * `source_node` - Node whose embedding to use for similarity search
    /// * `k` - Number of similar nodes to return (must be > 0)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # use aletheiadb::core::NodeId;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let db = AletheiaDB::new()?;
    /// # let alice_id = NodeId::new(1)?;
    /// # let bob_id = NodeId::new(2)?;
    /// // Find similar documents using custom embedding
    /// let results = db.query()
    ///     .start(alice_id)
    ///     .similar_to_builder(bob_id, 10)
    ///         .property("custom_embedding")
    ///         .label_filter("Document")
    ///         .finish()
    ///     .execute(&db)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Panics
    /// Panics if k = 0
    pub fn similar_to_builder(
        self,
        source_node: NodeId,
        k: usize,
    ) -> SimilarToBuilder<state::HasNodes> {
        SimilarToBuilder::new(source_node, k, self)
    }

    /// Filter results by predicate
    #[must_use]
    pub fn filter(self, predicate: Predicate) -> QueryBuilder<state::HasNodes> {
        self.add_op_same(QueryOp::Filter(predicate))
    }

    /// Filter by label
    #[must_use]
    pub fn with_label(self, label: &str) -> QueryBuilder<state::HasNodes> {
        self.add_op_same(QueryOp::FilterLabel(label.to_string()))
    }
}

impl QueryBuilder<state::HasTraversalResults> {
    /// Continue traversing with a specific label
    #[must_use]
    pub fn traverse(self, label: &str) -> QueryBuilder<state::HasTraversalResults> {
        self.add_op_same(QueryOp::TraverseOut {
            label: Some(label.to_string()),
            depth: TraversalDepth::Exact(1),
        })
    }

    /// Rank traversal results by similarity (simple version).
    ///
    /// Uses the default "embedding" property. For custom properties,
    /// use [`rank_by_similarity_builder()`](Self::rank_by_similarity_builder).
    #[must_use]
    pub fn rank_by_similarity(
        self,
        embedding: &[f32],
        top_k: usize,
    ) -> QueryBuilder<state::HasVectorResults> {
        self.add_op(QueryOp::RankBySimilarity {
            embedding: Arc::from(embedding),
            top_k: Some(top_k),
            property_key: None,
            metric: None,
            threshold: None,
            score_alias: None,
        })
    }

    /// Create a builder for advanced RankBySimilarity configuration.
    ///
    /// Use this when you need to specify a custom embedding property key.
    /// For simple cases, use [`rank_by_similarity()`](Self::rank_by_similarity).
    ///
    /// # Example
    ///
    /// ```ignore
    /// let query = QueryBuilder::new()
    ///     .start(alice_id)
    ///     .traverse("KNOWS")
    ///     .traverse("WORKS_AT")
    ///     .rank_by_similarity_builder(&embedding, 10)
    ///         .property("custom_embedding")
    ///         .finish()
    ///     .build();
    /// ```
    pub fn rank_by_similarity_builder(
        self,
        embedding: &[f32],
        top_k: usize,
    ) -> RankBySimilarityBuilder<state::HasTraversalResults> {
        RankBySimilarityBuilder::new(embedding, top_k, self)
    }

    /// Filter traversal results
    #[must_use]
    pub fn filter(self, predicate: Predicate) -> QueryBuilder<state::HasTraversalResults> {
        self.add_op_same(QueryOp::Filter(predicate))
    }

    /// Filter by label
    #[must_use]
    pub fn with_label(self, label: &str) -> QueryBuilder<state::HasTraversalResults> {
        self.add_op_same(QueryOp::FilterLabel(label.to_string()))
    }
}

impl QueryBuilder<state::HasVectorResults> {
    /// Traverse from vector search results
    #[must_use]
    pub fn traverse(self, label: &str) -> QueryBuilder<state::HasTraversalResults> {
        self.add_op(QueryOp::TraverseOut {
            label: Some(label.to_string()),
            depth: TraversalDepth::Exact(1),
        })
    }

    /// Filter vector results
    #[must_use]
    pub fn filter(self, predicate: Predicate) -> QueryBuilder<state::HasVectorResults> {
        self.add_op_same(QueryOp::Filter(predicate))
    }

    /// Filter by label
    #[must_use]
    pub fn with_label(self, label: &str) -> QueryBuilder<state::HasVectorResults> {
        self.add_op_same(QueryOp::FilterLabel(label.to_string()))
    }
}

// Methods available in any state
impl<S: QueryState> QueryBuilder<S> {
    /// Set temporal context: query as of a specific point in time
    #[must_use]
    pub fn as_of(mut self, valid_time: Timestamp, transaction_time: Timestamp) -> Self {
        self.temporal_context = Some(TemporalContext::as_of(valid_time, transaction_time));
        self
    }

    /// Set temporal context: query as of a specific valid time only.
    ///
    /// Transaction time will resolve to "now" during query execution.
    /// This enables querying "what was valid at time T" regardless of when it was recorded.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // "Who did Alice know on 2024-01-15?"
    /// let results = db.query()
    ///     .as_of_valid_time(jan_15)
    ///     .start(alice_id)
    ///     .traverse("KNOWS")
    ///     .execute(&db)?;
    /// ```
    #[must_use]
    pub fn as_of_valid_time(mut self, valid_time: Timestamp) -> Self {
        let mut ctx = self.temporal_context.take().unwrap_or_default();
        ctx.valid_time_as_of = Some(valid_time);
        self.temporal_context = Some(ctx);
        self
    }

    /// Set temporal context: query as of a specific transaction time only.
    ///
    /// Valid time will resolve to "now" during query execution.
    /// This enables querying "what did we know at time T" regardless of when facts were valid.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // "What did we know about Alice on 2024-01-15?"
    /// let results = db.query()
    ///     .as_of_transaction_time(jan_15)
    ///     .start(alice_id)
    ///     .execute(&db)?;
    /// ```
    #[must_use]
    pub fn as_of_transaction_time(mut self, transaction_time: Timestamp) -> Self {
        let mut ctx = self.temporal_context.take().unwrap_or_default();
        ctx.transaction_time_as_of = Some(transaction_time);
        self.temporal_context = Some(ctx);
        self
    }

    /// Set temporal context: query across a valid time range.
    ///
    /// Transaction time will resolve to "now" during query execution.
    /// This enables querying "what was valid between time T1 and T2".
    ///
    /// # Arguments
    ///
    /// * `start` - Start of the valid time range (inclusive)
    /// * `end` - End of the valid time range (inclusive)
    ///
    /// # Errors
    ///
    /// This method does not panic. The range is not valid if `start` is after
    /// `end`, or if a timestamp is more than
    /// [`MAX_VALID_TIMESTAMP`](crate::core::temporal::MAX_VALID_TIMESTAMP) and
    /// is not `TIMESTAMP_MAX`. For an invalid range, the builder does not set
    /// the range and records a `TemporalError`. The planner then returns
    /// [`Error::Temporal`](crate::core::error::Error::Temporal).
    /// [`execute`](Self::execute) and `AletheiaDB::execute_query` return this
    /// error if no earlier check fails. If more than one range is invalid, the
    /// builder records only the first error.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // "Who did Alice know during Q1 2024?"
    /// let results = db.query()
    ///     .valid_time_between(jan_1, mar_31)
    ///     .start(alice_id)
    ///     .traverse("KNOWS")
    ///     .execute(&db)?;
    /// ```
    #[must_use]
    pub fn valid_time_between(mut self, start: Timestamp, end: Timestamp) -> Self {
        if let Some(range) = self.checked_range(start, end) {
            let mut ctx = self.temporal_context.take().unwrap_or_default();
            ctx.valid_time_between = Some(range);
            self.temporal_context = Some(ctx);
        }
        self
    }

    /// Set temporal context: query across a transaction time range.
    ///
    /// Valid time will resolve to "now" during query execution.
    /// This enables querying "what we knew between time T1 and T2".
    ///
    /// # Arguments
    ///
    /// * `start` - Start of the transaction time range (inclusive)
    /// * `end` - End of the transaction time range (inclusive)
    ///
    /// # Errors
    ///
    /// Same as [`valid_time_between`](Self::valid_time_between).
    ///
    /// # Example
    ///
    /// ```ignore
    /// // "What did we learn about Alice during Q1 2024?"
    /// let results = db.query()
    ///     .transaction_time_between(jan_1, mar_31)
    ///     .start(alice_id)
    ///     .execute(&db)?;
    /// ```
    #[must_use]
    pub fn transaction_time_between(mut self, start: Timestamp, end: Timestamp) -> Self {
        if let Some(range) = self.checked_range(start, end) {
            let mut ctx = self.temporal_context.take().unwrap_or_default();
            ctx.transaction_time_between = Some(range);
            self.temporal_context = Some(ctx);
        }
        self
    }

    /// Make a range from `start` and `end`. On error, keep the first error
    /// and return `None`.
    fn checked_range(&mut self, start: Timestamp, end: Timestamp) -> Option<TimeRange> {
        match TimeRange::between(start, end) {
            Ok(range) => Some(range),
            Err(e) => {
                self.time_range_error.get_or_insert(e);
                None
            }
        }
    }

    /// Set temporal context: query across a valid time range.
    ///
    /// This is an alias for [`valid_time_between()`](Self::valid_time_between).
    /// Transaction time will resolve to "now" during query execution.
    ///
    /// # Deprecated
    ///
    /// Prefer using [`valid_time_between()`](Self::valid_time_between) or
    /// [`transaction_time_between()`](Self::transaction_time_between) for clarity.
    ///
    /// # Errors
    ///
    /// Same as [`valid_time_between`](Self::valid_time_between).
    #[must_use]
    pub fn between(self, start: Timestamp, end: Timestamp) -> Self {
        self.valid_time_between(start, end)
    }

    /// Limit the number of results
    #[must_use]
    pub fn limit(self, n: usize) -> Self {
        self.add_op_same(QueryOp::Limit(n))
    }

    /// Keep one row per entity: the first one.
    ///
    /// A single-hop traversal gives one row per edge, so parallel edges to one
    /// node give that node more than once. Use this to get each node once.
    #[must_use]
    pub fn distinct(self) -> Self {
        self.add_op_same(QueryOp::Distinct)
    }

    /// Skip a number of results
    #[must_use]
    pub fn skip(self, n: usize) -> Self {
        self.add_op_same(QueryOp::Skip(n))
    }

    /// Add an optimization hint
    #[must_use]
    pub fn with_hint(mut self, hint: IndexHint) -> Self {
        self.hints.force_index = Some(hint);
        self
    }

    /// Run on all cores.
    ///
    /// A large query does this by default, when it is worth it. This skips that
    /// check, and also works on a database with
    /// [`QueryParallelism::Off`](crate::config::QueryParallelism::Off). The rows
    /// and their order do not change.
    #[must_use]
    pub fn parallel(mut self) -> Self {
        self.hints.parallel = true;
        self
    }

    /// Include provenance metadata in query results.
    ///
    /// When enabled, query results will include additional metadata:
    /// - Timestamps for temporal queries (valid time and transaction time)
    /// - Traversal paths showing how each result was reached
    /// - Version information for historical queries
    ///
    /// This is useful for:
    /// - Audit trails and compliance
    /// - Understanding data lineage
    /// - Debugging complex queries
    /// - LLM reasoning about knowledge evolution
    ///
    /// # Example
    ///
    /// ```rust
    /// # use aletheiadb::query::QueryBuilder;
    /// # use aletheiadb::core::NodeId;
    /// # use aletheiadb::core::temporal::Timestamp;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let timestamp = Timestamp::new(1000, 0)?;
    /// # let tx_time = Timestamp::new(2000, 0)?;
    /// # let node_id = NodeId::new(1)?;
    /// let query = QueryBuilder::new()
    ///     .as_of(timestamp, tx_time)
    ///     .start(node_id)
    ///     .traverse("KNOWS")
    ///     .with_provenance()
    ///     .build();
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_provenance(mut self) -> Self {
        self.hints.include_provenance = true;
        self
    }

    /// Set a per-call wall-clock timeout for this query (Issue #3368 public API).
    ///
    /// The requested value is folded with the database's configured
    /// [`EngineQueryLimitsConfig`](crate::query::limits::EngineQueryLimitsConfig)
    /// operator ceiling at [`execute`](Self::execute) time: a request within the
    /// ceiling is honored (even when tighter than the server default); a request
    /// exceeding the ceiling — or requesting unlimited (`Duration::ZERO`) under a
    /// finite ceiling — is rejected with `INVALID_ARGUMENT` before any work is
    /// done. The duration is saturated to milliseconds (`as_millis() as u64`).
    #[must_use]
    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        let millis = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        self.limits.get_or_insert_with(Default::default).timeout_ms = Some(millis);
        self
    }

    /// Set a per-call maximum result-row cap for this query (Issue #3368
    /// public API). See [`with_timeout`](Self::with_timeout) for the ceiling
    /// merge/rejection semantics (identical, applied per-dimension).
    #[must_use]
    pub fn with_max_rows(mut self, max_rows: usize) -> Self {
        self.limits
            .get_or_insert_with(Default::default)
            .max_result_rows = Some(max_rows);
        self
    }

    /// Set a per-call estimated working-memory budget in bytes for this query
    /// (Issue #3368 public API). See [`with_timeout`](Self::with_timeout) for
    /// the ceiling merge/rejection semantics (identical, applied
    /// per-dimension).
    #[must_use]
    pub fn with_memory_budget(mut self, max_bytes: usize) -> Self {
        self.limits
            .get_or_insert_with(Default::default)
            .max_memory_bytes = Some(max_bytes);
        self
    }

    /// Execute the query against the database.
    ///
    /// This is a convenience method that combines `build()` and `db.execute_query()`.
    /// It builds the query, optimizes it through the query planner, and executes it.
    ///
    /// # Arguments
    ///
    /// * `db` - Reference to the database to execute against
    ///
    /// # Returns
    ///
    /// `QueryResults` iterator that can be consumed to retrieve results
    ///
    /// # Errors
    ///
    /// Returns an error if query execution fails, including:
    /// - Invalid node/edge IDs
    /// - Missing vector index when required
    /// - Temporal reconstruction failures
    /// - An invalid time range from
    ///   [`valid_time_between`](Self::valid_time_between) or
    ///   [`transaction_time_between`](Self::transaction_time_between)
    /// - Internal execution errors
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use aletheiadb::AletheiaDB;
    /// use aletheiadb::core::NodeId;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let db = AletheiaDB::new()?;
    /// let alice_id = NodeId::new(1)?;
    ///
    /// let results = db.query()
    ///     .start(alice_id)
    ///     .traverse("KNOWS")
    ///     .execute(&db)?;
    ///
    /// for row in results {
    ///     let row = row?;
    ///     println!("Found: {:?}", row.entity);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn execute(
        self,
        db: &crate::AletheiaDB,
    ) -> crate::core::error::Result<super::executor::QueryResults> {
        let query = self.build();
        db.execute_query(query)
    }
    /// Scope the query to a single namespace (Issue #3349, PR2).
    ///
    /// Results — start nodes, traversal results, and ranked results — are
    /// filtered to entities whose (immutable) namespace equals `namespace`, and
    /// traversal never crosses an out-of-scope edge or bridges through an
    /// out-of-scope node. Omitting the scope reproduces prior behavior exactly.
    ///
    /// Note: for a filter-complete index-backed k-NN (`k` guaranteed in-scope
    /// results even under a highly selective scope), prefer
    /// [`AletheiaDB::find_similar_scoped`](crate::AletheiaDB::find_similar_scoped);
    /// the builder applies scope as a post-filter, so an index-search start
    /// (`find_similar`/`similar_to`) may yield fewer than `k` in-scope rows.
    #[must_use]
    pub fn in_namespace(mut self, namespace: Namespace) -> Self {
        self.scope = Some(NamespaceScope::single(namespace));
        self
    }

    /// Scope the query to the **union** of a non-empty list of namespaces
    /// (Issue #3349, PR2). See [`in_namespace`](Self::in_namespace).
    ///
    /// An empty list is an **invalid** scope, not "no scope": an empty union
    /// would silently match nothing, which the never-silently-wrong contract
    /// forbids. Because the builder cannot surface an error, the empty-list
    /// intent is preserved as an empty [`NamespaceScope::List`] and rejected with
    /// `INVALID_ARGUMENT` when the query is executed
    /// ([`execute`](Self::execute) → `AletheiaDB::execute_query` calls
    /// `validate_scope`). It must never silently degrade to the unscoped
    /// (all-namespaces) path.
    #[must_use]
    pub fn in_namespaces(mut self, namespaces: impl IntoIterator<Item = Namespace>) -> Self {
        let list: Vec<Namespace> = namespaces.into_iter().collect();
        // Preserve the empty-list intent (do NOT collapse to `None`, which would
        // mean "unscoped / all namespaces"). An empty `List` is a distinct,
        // match-nothing scope that the execute path validates and rejects as
        // INVALID_ARGUMENT (Issue #3349 A2).
        self.scope = Some(NamespaceScope::List(list));
        self
    }

    /// Scope the query to every namespace (Issue #3349, PR2) — i.e. no namespace
    /// filtering, the `all` selector. Useful to make cross-namespace intent
    /// explicit at a call site.
    #[must_use]
    pub fn in_all_namespaces(mut self) -> Self {
        self.scope = Some(NamespaceScope::all());
        self
    }

    /// Build the final query.
    ///
    /// The query keeps the first invalid-range error. Refer to
    /// [`valid_time_between`](Self::valid_time_between).
    #[must_use]
    pub fn build(self) -> Query {
        Query {
            ops: self.ops,
            temporal_context: self.temporal_context,
            hints: self.hints,
            scope: self.scope,
            limits: self.limits,
            time_range_error: self.time_range_error,
        }
    }

    // Internal helper to add op and change state
    fn add_op<T: QueryState>(mut self, op: QueryOp) -> QueryBuilder<T> {
        self.ops.push(op);
        QueryBuilder {
            ops: self.ops,
            temporal_context: self.temporal_context,
            hints: self.hints,
            scope: self.scope,
            limits: self.limits,
            time_range_error: self.time_range_error,
            _phantom: PhantomData,
        }
    }

    // Internal helper to add op and keep same state
    fn add_op_same(mut self, op: QueryOp) -> Self {
        self.ops.push(op);
        self
    }
}

/// Builder for configuring SimilarTo operations with optional parameters.
///
/// Created by calling [`QueryBuilder::similar_to_builder()`].
///
/// # Example
///
/// ```rust
/// # use aletheiadb::query::QueryBuilder;
/// # use aletheiadb::core::NodeId;
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let alice_id = NodeId::new(1)?;
/// # let bob_id = NodeId::new(2)?;
/// let query = QueryBuilder::new()
///     .start(alice_id)
///     .similar_to_builder(bob_id, 10)
///         .property("custom_embedding")
///         .label_filter("Person")
///         .finish()
///     .build();
/// # Ok(())
/// # }
/// ```
#[must_use = "builders do nothing unless you call finish()"]
pub struct SimilarToBuilder<S: QueryState> {
    source_node: NodeId,
    k: usize,
    property_key: Option<String>,
    label_filter: Option<String>,
    query_builder: QueryBuilder<S>,
}

impl<S: QueryState> SimilarToBuilder<S> {
    fn new(source_node: NodeId, k: usize, query_builder: QueryBuilder<S>) -> Self {
        if k == 0 {
            panic!("k must be greater than 0");
        }
        SimilarToBuilder {
            source_node,
            k,
            property_key: None,
            label_filter: None,
            query_builder,
        }
    }

    /// Specify which vector property to use for similarity.
    ///
    /// Default: "embedding"
    ///
    /// # Example
    ///
    /// ```rust
    /// # use aletheiadb::query::QueryBuilder;
    /// # use aletheiadb::core::NodeId;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let node_id = NodeId::new(1)?;
    /// QueryBuilder::new()
    ///     .start(node_id)
    ///     .similar_to_builder(node_id, 10)
    ///     .property("custom_embedding")
    ///     .finish();
    /// # Ok(())
    /// # }
    /// ```
    pub fn property(mut self, key: impl Into<String>) -> Self {
        self.property_key = Some(key.into());
        self
    }

    /// Filter results to only include nodes with this label.
    ///
    /// # Example
    ///
    /// ```rust
    /// # use aletheiadb::query::QueryBuilder;
    /// # use aletheiadb::core::NodeId;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let node_id = NodeId::new(1)?;
    /// QueryBuilder::new()
    ///     .start(node_id)
    ///     .similar_to_builder(node_id, 10)
    ///     .label_filter("Document")
    ///     .finish();
    /// # Ok(())
    /// # }
    /// ```
    pub fn label_filter(mut self, label: impl Into<String>) -> Self {
        self.label_filter = Some(label.into());
        self
    }

    /// Finish building and add the SimilarTo operation to the query.
    pub fn finish(self) -> QueryBuilder<state::HasVectorResults> {
        self.query_builder.add_op(QueryOp::SimilarTo {
            source_node: self.source_node,
            k: self.k,
            property_key: self.property_key,
            label_filter: self.label_filter,
        })
    }
}

/// Builder for configuring RankBySimilarity operations with optional parameters.
///
/// Created by calling [`QueryBuilder::rank_by_similarity_builder()`].
///
/// # Example
///
/// ```rust
/// # use aletheiadb::query::QueryBuilder;
/// # use aletheiadb::core::NodeId;
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let alice_id = NodeId::new(1)?;
/// # let embedding = vec![0.1, 0.2, 0.3];
/// let query = QueryBuilder::new()
///     .start(alice_id)
///     .traverse("KNOWS")
///     .rank_by_similarity_builder(&embedding, 10)
///         .property("custom_embedding")
///         .finish()
///     .build();
/// # Ok(())
/// # }
/// ```
#[must_use = "builders do nothing unless you call finish()"]
pub struct RankBySimilarityBuilder<S: QueryState> {
    embedding: Arc<[f32]>,
    top_k: usize,
    property_key: Option<String>,
    metric: Option<VectorMetric>,
    query_builder: QueryBuilder<S>,
}

impl<S: QueryState> RankBySimilarityBuilder<S> {
    fn new(embedding: &[f32], top_k: usize, query_builder: QueryBuilder<S>) -> Self {
        RankBySimilarityBuilder {
            embedding: Arc::from(embedding),
            top_k,
            property_key: None,
            metric: None,
            query_builder,
        }
    }

    /// Specify which vector property to use for ranking.
    ///
    /// Default: "embedding"
    ///
    /// # Example
    ///
    /// ```rust
    /// # use aletheiadb::query::QueryBuilder;
    /// # use aletheiadb::core::NodeId;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let alice_id = NodeId::new(1)?;
    /// # let embedding = vec![0.1, 0.2, 0.3];
    /// QueryBuilder::new()
    ///     .start(alice_id)
    ///     .traverse("KNOWS")
    ///     .rank_by_similarity_builder(&embedding, 10)
    ///     .property("custom_embedding")
    ///     .finish();
    /// # Ok(())
    /// # }
    /// ```
    pub fn property(mut self, key: impl Into<String>) -> Self {
        self.property_key = Some(key.into());
        self
    }

    /// Specify the metric that scores each row.
    ///
    /// Default: the metric of the property's vector index.
    ///
    /// # Example
    ///
    /// ```rust
    /// # use aletheiadb::query::QueryBuilder;
    /// # use aletheiadb::core::NodeId;
    /// use aletheiadb::core::vector::DistanceMetric;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let alice_id = NodeId::new(1)?;
    /// # let embedding = vec![0.1, 0.2, 0.3];
    /// QueryBuilder::new()
    ///     .start(alice_id)
    ///     .traverse("KNOWS")
    ///     .rank_by_similarity_builder(&embedding, 10)
    ///     .metric(DistanceMetric::Euclidean)
    ///     .finish();
    /// # Ok(())
    /// # }
    /// ```
    pub fn metric(mut self, metric: VectorMetric) -> Self {
        self.metric = Some(metric);
        self
    }

    /// Finish building and add the RankBySimilarity operation to the query.
    pub fn finish(self) -> QueryBuilder<state::HasVectorResults> {
        self.query_builder.add_op(QueryOp::RankBySimilarity {
            embedding: self.embedding,
            top_k: Some(self.top_k),
            property_key: self.property_key,
            metric: self.metric,
            threshold: None,
            score_alias: None,
        })
    }
}

/// Builder for configuring VectorSearch (find_similar) operations with optional parameters.
///
/// Created by calling [`QueryBuilder::find_similar_builder()`].
///
/// # Example
///
/// ```rust
/// # use aletheiadb::query::QueryBuilder;
/// # use aletheiadb::index::vector::DistanceMetric;
/// # fn main() {
/// # let embedding = vec![0.1, 0.2, 0.3];
/// let query = QueryBuilder::new()
///     .find_similar_builder(&embedding, 10)
///         .property("title_embedding")
///         .metric(DistanceMetric::Euclidean)
///         .finish()
///     .build();
/// # }
/// ```
#[must_use = "builders do nothing unless you call finish()"]
pub struct FindSimilarBuilder {
    embedding: Arc<[f32]>,
    k: usize,
    metric: Option<DistanceMetric>,
    property_key: Option<String>,
    query_builder: QueryBuilder<state::Initial>,
}

impl FindSimilarBuilder {
    fn new(embedding: &[f32], k: usize, query_builder: QueryBuilder<state::Initial>) -> Self {
        FindSimilarBuilder {
            embedding: Arc::from(embedding),
            k,
            metric: None,
            property_key: None,
            query_builder,
        }
    }

    /// Specify which vector property to search.
    ///
    /// Default: "embedding"
    ///
    /// # Example
    ///
    /// ```rust
    /// # use aletheiadb::query::QueryBuilder;
    /// # fn main() {
    /// # let embedding = vec![0.1, 0.2, 0.3];
    /// QueryBuilder::new()
    ///     .find_similar_builder(&embedding, 10)
    ///     .property("body_embedding")
    ///     .finish();
    /// # }
    /// ```
    pub fn property(mut self, key: impl Into<String>) -> Self {
        self.property_key = Some(key.into());
        self
    }

    /// Specify the distance metric to use.
    ///
    /// Default: the metric of the vector index. Another metric is scored
    /// exactly, with a scan of the nodes, because an index has one metric.
    ///
    /// # Example
    ///
    /// ```rust
    /// # use aletheiadb::query::QueryBuilder;
    /// # use aletheiadb::index::vector::DistanceMetric;
    /// # fn main() {
    /// # let embedding = vec![0.1, 0.2, 0.3];
    /// QueryBuilder::new()
    ///     .find_similar_builder(&embedding, 10)
    ///     .metric(DistanceMetric::Euclidean)
    ///     .finish();
    /// # }
    /// ```
    pub fn metric(mut self, metric: DistanceMetric) -> Self {
        self.metric = Some(metric);
        self
    }

    /// Finish building and add the VectorSearch operation to the query.
    pub fn finish(self) -> QueryBuilder<state::HasVectorResults> {
        self.query_builder.add_op(QueryOp::VectorSearch {
            embedding: self.embedding,
            k: self.k,
            metric: self.metric,
            property_key: self.property_key,
        })
    }
}

#[cfg(test)]
mod tests;
