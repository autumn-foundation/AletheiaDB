//! Logical Query Plan
//!
//! Represents the structure of a query as a tree of logical operations.
//! The logical plan is optimized and then converted to a physical plan
//! for execution.

use std::sync::Arc;

use crate::core::NodeId;
use crate::core::temporal::{TimeRange, Timestamp};
use crate::core::vector::DistanceMetric as VectorMetric;
use crate::index::vector::DistanceMetric;

use super::ir::{Direction, Predicate, ScoreThreshold, TraversalDepth};

/// A logical query plan represented as a tree of operations.
#[derive(Debug, Clone, PartialEq)]
pub struct LogicalPlan {
    /// Root operation of the plan tree
    pub root: LogicalOp,
    /// Temporal context for the entire query (if any)
    pub temporal_context: Option<TemporalContext>,
    /// Hints for query optimization
    pub hints: QueryHints,
}

impl LogicalPlan {
    /// Create a new logical plan with the given root operation
    #[must_use]
    pub fn new(root: LogicalOp) -> Self {
        LogicalPlan {
            root,
            temporal_context: None,
            hints: QueryHints::default(),
        }
    }

    /// Add temporal context to the plan
    #[must_use]
    pub fn with_temporal_context(mut self, context: TemporalContext) -> Self {
        self.temporal_context = Some(context);
        self
    }

    /// Add query hints
    #[must_use]
    pub fn with_hints(mut self, hints: QueryHints) -> Self {
        self.hints = hints;
        self
    }

    /// Check if this query requires temporal storage access
    #[must_use]
    pub fn is_temporal(&self) -> bool {
        self.temporal_context.is_some()
    }

    /// Check if this query involves vector operations
    #[must_use]
    pub fn has_vector_ops(&self) -> bool {
        self.root.has_vector_ops()
    }

    /// Check if this query involves graph traversal
    #[must_use]
    pub fn has_traversal(&self) -> bool {
        self.root.has_traversal()
    }
}

/// Logical operation nodes in the query plan tree.
#[derive(Debug, Clone, PartialEq)]
pub enum LogicalOp {
    /// Leaf operation: data source (scan, lookup, search)
    Scan(ScanOp),

    /// Unary operation: transforms a single input
    Unary {
        /// The operation to apply
        op: UnaryOp,
        /// Input to this operation
        input: Box<LogicalOp>,
    },

    /// Binary operation: combines two inputs
    Binary {
        /// The operation to apply
        op: BinaryOp,
        /// Left input
        left: Box<LogicalOp>,
        /// Right input
        right: Box<LogicalOp>,
    },

    /// Empty result (used for optimization)
    Empty,
}

impl LogicalOp {
    /// Create a unary operation
    #[must_use]
    pub fn unary(op: UnaryOp, input: LogicalOp) -> Self {
        LogicalOp::Unary {
            op,
            input: Box::new(input),
        }
    }

    /// Create a binary operation
    #[must_use]
    pub fn binary(op: BinaryOp, left: LogicalOp, right: LogicalOp) -> Self {
        LogicalOp::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
        }
    }

    /// Check if this operation or its children involve vector operations
    #[must_use]
    pub fn has_vector_ops(&self) -> bool {
        match self {
            LogicalOp::Scan(scan) => matches!(scan, ScanOp::VectorSearch { .. }),
            LogicalOp::Unary { op, input } => {
                matches!(op, UnaryOp::VectorRank { .. } | UnaryOp::VectorScore { .. })
                    || input.has_vector_ops()
            }
            LogicalOp::Binary { left, right, .. } => {
                left.has_vector_ops() || right.has_vector_ops()
            }
            LogicalOp::Empty => false,
        }
    }

    /// Check if this operation or its children involve graph traversal
    #[must_use]
    pub fn has_traversal(&self) -> bool {
        match self {
            LogicalOp::Scan(_) => false,
            LogicalOp::Unary { op, input } => {
                matches!(op, UnaryOp::Traverse { .. }) || input.has_traversal()
            }
            LogicalOp::Binary { left, right, .. } => left.has_traversal() || right.has_traversal(),
            LogicalOp::Empty => false,
        }
    }
}

/// Scan operations (leaf nodes in the plan tree).
///
/// These represent data sources - the starting points for query execution.
#[derive(Debug, Clone, PartialEq)]
pub enum ScanOp {
    /// Direct node lookup by ID(s) - O(1) per node
    NodeLookup(Vec<NodeId>),

    /// Full node scan with optional label filter
    NodeScan {
        /// Optional label to filter by
        label: Option<String>,
        /// Estimated number of rows (for cost estimation)
        estimated_rows: Option<usize>,
    },

    /// Vector k-NN search using HNSW index
    VectorSearch {
        /// Query embedding
        embedding: Arc<[f32]>,
        /// Number of results to return
        k: usize,
        /// Optional label filter
        label_filter: Option<String>,
        /// Distance metric (None = the metric of the vector index)
        metric: Option<DistanceMetric>,
        /// Property key containing the embedding (None = "embedding")
        property_key: Option<String>,
    },

    /// Temporal point-in-time node lookup
    TemporalNodeLookup {
        /// Node IDs to look up
        node_ids: Vec<NodeId>,
        /// Valid time for the query
        valid_time: Timestamp,
        /// Transaction time for the query
        transaction_time: Timestamp,
    },

    /// Temporal vector search using historical snapshots
    TemporalVectorSearch {
        /// Query embedding
        embedding: Arc<[f32]>,
        /// Number of results to return
        k: usize,
        /// Timestamp for the historical query
        timestamp: Timestamp,
        /// Property key containing the embedding vector
        /// If None, uses "embedding"
        property_key: Option<String>,
    },
    /// Find nodes similar to a specific node by extracting its embedding
    SimilarToNode {
        /// Source node whose embedding to use
        source_node: NodeId,
        /// Property key containing the embedding vector
        property_key: String,
        /// Number of results to return
        k: usize,
        /// Optional label filter for results
        label_filter: Option<String>,
    },

    /// Full edge scan with optional edge type filter
    EdgeScan {
        /// Optional edge type to filter by (e.g., "KNOWS", "FOLLOWS")
        edge_type: Option<String>,
        /// Estimated number of rows (for cost estimation)
        estimated_rows: Option<usize>,
    },

    /// Property-based node scan: nodes with a given label where property == value.
    ///
    /// This is the fused form of `NodeScan { label } + Filter(Eq { key, value })`,
    /// produced by the `FilterScanFusion` optimization rule. It delegates to
    /// `CurrentStorage::find_nodes_by_property` which avoids per-node predicate
    /// evaluation on non-matching nodes.
    PropertyScan {
        /// Label to filter by
        label: String,
        /// Property key to match
        key: String,
        /// Expected property value
        value: super::ir::PredicateValue,
    },
}

/// Unary operations that transform a single input.
#[derive(Debug, Clone, PartialEq)]
pub enum UnaryOp {
    /// Filter rows by predicate
    Filter(Predicate),

    /// Project specific properties
    Project(Vec<String>),

    /// Project provenance accessors as output columns (Issue #3354). Mirrors
    /// [`super::ir::QueryOp::ProjectProvenance`].
    ProjectProvenance(super::ir::ProvenanceProjection),

    /// Keep or read a named `MATCH` variable on each row (Issue #4001).
    /// Mirrors [`super::ir::QueryOp::Variables`].
    Variables(super::ir::VariableOp),

    /// Limit number of results
    Limit(usize),

    /// Skip a number of results
    Skip(usize),

    /// Graph traversal
    Traverse {
        /// Traversal direction
        direction: Direction,
        /// Edge labels to follow: an edge with any of them matches. Empty
        /// means every edge.
        labels: Vec<String>,
        /// Depth specification
        depth: TraversalDepth,
    },

    /// Rank by vector similarity
    VectorRank {
        /// Target embedding for comparison
        embedding: Arc<[f32]>,
        /// Optional limit on ranked results
        top_k: Option<usize>,
        /// Property key containing the embedding (None = "embedding")
        property_key: Option<String>,
        /// Distance/similarity metric selected by the calling surface (None =
        /// the metric of the vector index).
        metric: Option<VectorMetric>,
        /// Optional similarity-score threshold (keeps only passing rows).
        threshold: Option<ScoreThreshold>,
        /// Optional output-column alias for the materialized similarity score.
        score_alias: Option<String>,
    },

    /// Score each row without a reorder. Mirrors
    /// [`super::ir::QueryOp::ScoreBySimilarity`].
    VectorScore {
        /// Query embedding
        embedding: Arc<[f32]>,
        /// Property that holds the vectors
        property_key: String,
        /// Metric that scores each row
        metric: VectorMetric,
        /// Column that also gets the score, if any
        score_alias: Option<String>,
    },

    /// Sort by property or score
    Sort {
        /// Sort key
        key: SortKey,
        /// Sort order (true = descending)
        descending: bool,
    },

    /// Track temporal changes
    TemporalTrack {
        /// Time range to track within
        time_range: TimeRange,
    },

    /// Distinct/deduplicate results
    Distinct,

    /// Count results (aggregate)
    Count,

    /// Grouped aggregation (openCypher implicit grouping): partition by
    /// `group_keys` and compute `aggregates` per group. Mirrors
    /// [`super::ir::QueryOp::Aggregate`].
    Aggregate {
        /// Grouping keys (empty = single global group).
        group_keys: Vec<super::ir::AggregateGroupKey>,
        /// Aggregate expressions computed per group.
        aggregates: Vec<super::ir::AggregateSpec>,
    },

    /// Temporal aggregation window (Issue #3363). Mirrors
    /// [`super::ir::QueryOp::TemporalWindowAggregate`]: buckets each upstream
    /// entity's valid-time history into tumbling windows and emits per-window
    /// aggregate rows.
    TemporalWindowAggregate(super::ir::TemporalWindowSpec),

    /// Temporal join / align (Issue #3379). Mirrors
    /// [`super::ir::QueryOp::TemporalAlign`]: aligns the upstream matched
    /// participants at matching valid-time coordinates and emits per-coordinate
    /// computed-column rows.
    TemporalAlign(super::ir::TemporalAlignSpec),

    /// Left-outer application of an optional sub-pattern (`OPTIONAL MATCH`).
    ///
    /// For each input row, the `steps` sub-pipeline runs seeded from that row;
    /// if it produces nothing, a single null-bound row is emitted instead, so
    /// the input row is never lost. When the first step is
    /// [`OptionalStep::Scan`] the operator is *standalone* (a leading
    /// `OPTIONAL MATCH`): the sub-pipeline runs once from its own scan and
    /// the input (typically [`LogicalOp::Empty`]) is ignored. The planner
    /// lowers that scan as it does the scan of a `MATCH`, so it honors the
    /// query's temporal context.
    ///
    /// The steps are deliberately opaque to optimization rules: filters
    /// inside the optional segment participate in the matched/unmatched
    /// decision and must not be reordered across this boundary.
    OptionalApply {
        /// The optional sub-pipeline, applied per input row.
        steps: Vec<OptionalStep>,
    },
}

/// A single step inside an [`UnaryOp::OptionalApply`] sub-pipeline.
#[derive(Debug, Clone, PartialEq)]
pub enum OptionalStep {
    /// Scan source for a standalone (first-clause) `OPTIONAL MATCH`.
    /// Only valid as the first step.
    Scan {
        /// Optional node label filter.
        label: Option<String>,
    },

    /// A traversal hop inside the optional pattern.
    Traverse {
        /// Traversal direction.
        direction: Direction,
        /// Edge labels to follow: an edge with any of them matches. Empty
        /// means every edge.
        labels: Vec<String>,
        /// Depth specification.
        depth: TraversalDepth,
    },

    /// A predicate filter inside the optional pattern (inline pattern
    /// properties or the clause's `WHERE`).
    Filter(Predicate),
}

/// Binary operations that combine two inputs.
#[derive(Debug, Clone, PartialEq)]
pub enum BinaryOp {
    /// Set union of results
    Union,

    /// Set intersection of results
    Intersect,

    /// Set difference (left - right)
    Except,

    /// Join on matching property values
    Join {
        /// Property key from left input
        left_key: String,
        /// Property key from right input
        right_key: String,
    },
}

/// Re-export `SortKey` from the IR to avoid maintaining two identical enums.
pub use super::ir::SortKey;

/// Temporal context for a query.
///
/// Specifies when to evaluate the query in time.
/// Temporal query context supporting independent valid_time and transaction_time dimensions.
///
/// Enables true bi-temporal queries where each dimension can be queried independently:
/// - "What did we know at time T?" → `as_of_transaction_time(T)`
/// - "What was true at time T?" → `as_of_valid_time(T)`
/// - "What did we know at time T about what was true at time V?" → `as_of(V, T)`
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TemporalContext {
    /// Point-in-time query for valid_time dimension
    pub valid_time_as_of: Option<Timestamp>,
    /// Point-in-time query for transaction_time dimension
    pub transaction_time_as_of: Option<Timestamp>,
    /// Time range query for valid_time dimension
    pub valid_time_between: Option<TimeRange>,
    /// Time range query for transaction_time dimension
    pub transaction_time_between: Option<TimeRange>,
    /// Include historical versions in results (for history queries)
    pub include_history: bool,
}

impl TemporalContext {
    /// Create a point-in-time context for both dimensions (traditional bi-temporal query).
    ///
    /// # Example
    /// ```ignore
    /// // "What did we know at tx_time about what was valid at valid_time?"
    /// let ctx = TemporalContext::as_of(valid_time, tx_time);
    /// ```
    #[must_use]
    pub fn as_of(valid_time: Timestamp, transaction_time: Timestamp) -> Self {
        TemporalContext {
            valid_time_as_of: Some(valid_time),
            transaction_time_as_of: Some(transaction_time),
            valid_time_between: None,
            transaction_time_between: None,
            include_history: false,
        }
    }

    /// Create a context querying only the valid_time dimension.
    ///
    /// Transaction time defaults to "now" (most recent recorded state).
    ///
    /// # Example
    /// ```ignore
    /// // "What was valid/true at this time?" (using current database state)
    /// let ctx = TemporalContext::as_of_valid_time(timestamp);
    /// ```
    #[must_use]
    pub fn as_of_valid_time(timestamp: Timestamp) -> Self {
        TemporalContext {
            valid_time_as_of: Some(timestamp),
            transaction_time_as_of: None,
            valid_time_between: None,
            transaction_time_between: None,
            include_history: false,
        }
    }

    /// Create a context querying only the transaction_time dimension.
    ///
    /// Valid time defaults to "now" (current validity).
    ///
    /// # Example
    /// ```ignore
    /// // "What did we know/record at this time?" (database state as of tx_time)
    /// let ctx = TemporalContext::as_of_transaction_time(timestamp);
    /// ```
    #[must_use]
    pub fn as_of_transaction_time(timestamp: Timestamp) -> Self {
        TemporalContext {
            valid_time_as_of: None,
            transaction_time_as_of: Some(timestamp),
            valid_time_between: None,
            transaction_time_between: None,
            include_history: false,
        }
    }

    /// Create a context for querying a valid_time range.
    ///
    /// # Example
    /// ```ignore
    /// // "What was valid between start and end?"
    /// let ctx = TemporalContext::valid_time_between(range);
    /// ```
    #[must_use]
    pub fn valid_time_between(range: TimeRange) -> Self {
        TemporalContext {
            valid_time_as_of: None,
            transaction_time_as_of: None,
            valid_time_between: Some(range),
            transaction_time_between: None,
            include_history: false,
        }
    }

    /// Create a context for querying a transaction_time range.
    ///
    /// # Example
    /// ```ignore
    /// // "What did we record between start and end?"
    /// let ctx = TemporalContext::transaction_time_between(range);
    /// ```
    #[must_use]
    pub fn transaction_time_between(range: TimeRange) -> Self {
        TemporalContext {
            valid_time_as_of: None,
            transaction_time_as_of: None,
            valid_time_between: None,
            transaction_time_between: Some(range),
            include_history: false,
        }
    }

    /// Create a time range context (backward compatibility - uses valid_time dimension).
    ///
    /// **Deprecated**: Use `valid_time_between()` or `transaction_time_between()` for clarity.
    /// Sets the temporal context to query data valid between the specified `TimeRange`.
    /// Creates a query step that filters elements valid between two timestamps.
    ///
    /// # Why?
    /// This was the original API for basic temporal filtering. It has been superseded
    /// by more explicit methods that distinguish between valid time and transaction time.
    #[must_use]
    #[deprecated(
        since = "0.1.0",
        note = "Use valid_time_between() or transaction_time_between() instead"
    )]
    pub fn between(range: TimeRange) -> Self {
        Self::valid_time_between(range)
    }

    /// Set whether to include historical versions in results.
    ///
    /// When enabled, queries return all versions within the temporal context
    /// rather than just the current state.
    #[must_use]
    pub fn with_history(mut self, include: bool) -> Self {
        self.include_history = include;
        self
    }

    /// Resolve temporal dimensions by filling missing dimensions with current time.
    ///
    /// Returns `(valid_time, transaction_time)` where:
    /// - Missing `valid_time_as_of` → `time::now()`
    /// - Missing `transaction_time_as_of` → `time::now()`
    ///
    /// # Example
    /// ```ignore
    /// let ctx = TemporalContext::as_of_valid_time(ts);
    /// let (vt, tt) = ctx.resolve_now();
    /// // vt == ts, tt == now()
    /// ```
    #[must_use]
    pub fn resolve_now(&self) -> (Timestamp, Timestamp) {
        use crate::core::temporal::time;

        let now = time::now();
        let valid_time = self.valid_time_as_of.unwrap_or(now);
        let transaction_time = self.transaction_time_as_of.unwrap_or(now);

        (valid_time, transaction_time)
    }

    /// The point in time a cursor scan of a query with this context is pinned
    /// to: the `AS OF` point of the query, with `now` for each dimension it
    /// does not name. `None` for a range (`BETWEEN`), which is no point.
    ///
    /// `now` is [`AletheiaDB::stable_now`](crate::db::AletheiaDB::stable_now).
    /// A later transaction time is lowered to it: commits between two pages
    /// would fall inside a time that is still ahead (Issue #4225). No commit
    /// is after `now` yet, so the first page reads the same rows. A valid time
    /// ahead of now stays, because the transaction time alone decides which
    /// commits a page sees.
    #[cfg_attr(not(feature = "mcp-server"), allow(dead_code))]
    pub(crate) fn snapshot_point(
        &self,
        now: (Timestamp, Timestamp),
    ) -> Option<(Timestamp, Timestamp)> {
        if self.valid_time_between.is_some() || self.transaction_time_between.is_some() {
            return None;
        }
        Some((
            self.valid_time_as_of.unwrap_or(now.0),
            self.transaction_time_as_of.map_or(now.1, |t| t.min(now.1)),
        ))
    }

    /// Set the missing dimension of a one-dimension `AS OF` to the current
    /// time, and the missing transaction time of a valid-time range. Any other
    /// context is returned unchanged.
    ///
    /// The planner calls this once per query, so every operator of the plan
    /// reads the same instant (Issue #4003). A valid-time range keeps its
    /// range: it gets no valid-time point (Issue #4149).
    #[must_use]
    pub(crate) fn pin_missing_to_now(mut self) -> Self {
        if self.valid_time_between.is_some() && self.valid_time_as_of.is_none() {
            let (_, transaction_time) = self.resolve_now();
            self.transaction_time_as_of = Some(transaction_time);
        } else if self.valid_time_as_of.is_some() || self.transaction_time_as_of.is_some() {
            let (valid_time, transaction_time) = self.resolve_now();
            self.valid_time_as_of = Some(valid_time);
            self.transaction_time_as_of = Some(transaction_time);
        }
        self
    }

    /// Whether this context pins either time dimension to a point or a
    /// range, so a scan under it must read history rather than current
    /// storage.
    ///
    /// `include_history` alone does not pin a time. This is the same test
    /// the planner applies before it lowers a label scan to
    /// `TemporalNodeScan` or `TemporalNodeRangeScan`.
    #[must_use]
    pub fn pins_time(&self) -> bool {
        self.valid_time_as_of.is_some()
            || self.transaction_time_as_of.is_some()
            || self.valid_time_between.is_some()
            || self.transaction_time_between.is_some()
    }

    // =========================================================================
    // Backward Compatibility Helpers
    // =========================================================================

    /// Get point-in-time timestamps as a tuple (backward compatibility).
    ///
    /// Returns `Some((valid_time, transaction_time))` only if both dimensions
    /// are set as point-in-time queries.
    #[must_use]
    pub fn as_of_tuple(&self) -> Option<(Timestamp, Timestamp)> {
        match (self.valid_time_as_of, self.transaction_time_as_of) {
            (Some(vt), Some(tt)) => Some((vt, tt)),
            _ => None,
        }
    }

    /// Check if this context has any temporal constraints.
    #[must_use]
    pub fn is_temporal(&self) -> bool {
        self.valid_time_as_of.is_some()
            || self.transaction_time_as_of.is_some()
            || self.valid_time_between.is_some()
            || self.transaction_time_between.is_some()
    }
}

/// Hints for query optimization.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryHints {
    /// User-provided cardinality estimate
    pub estimated_cardinality: Option<usize>,
    /// Force specific index usage
    pub force_index: Option<IndexHint>,
    /// Disabled optimizations
    pub disabled_optimizations: Vec<String>,
    /// Enable parallel execution
    pub parallel: bool,
    /// Include provenance metadata (timestamps, paths, version info) in results
    pub include_provenance: bool,
}

/// Index hint for forcing specific index usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexHint {
    /// Use the HNSW vector index
    UseVectorIndex,
    /// Use the temporal index
    UseTemporalIndex,
    /// Use current storage (fast path)
    UseCurrentStorage,
    /// Use historical storage
    UseHistoricalStorage,
    /// Force brute-force vector search (skip HNSW)
    UseBruteForce,
}

#[cfg(test)]
mod tests;
