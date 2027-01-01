//! Physical Query Plan
//!
//! The physical query plan represents the explicit strategy the query engine will use
//! to fulfill a request. It maps directly to execution primitives.
//!
//! # Logical vs Physical
//!
//! While a *Logical Plan* describes **what** data to retrieve (e.g., "Join these two tables"),
//! the *Physical Plan* describes **how** to execute it (e.g., "Use a HashJoin, building the table on the smaller side").
//!
//! The optimizer in the query planner converts a logical plan into a physical plan by:
//! 1. Choosing the right algorithm (e.g., `NodeScan` vs `PropertyScan`).
//! 2. Evaluating costs (`EstimatedCost`).
//! 3. Utilizing indexes where available.
//!
//! Each `PhysicalOp` implementation typically defines an exact execution flow over the underlying
//! graph data and indexes.
//!
//! # Examples
//!
//! To see how physical plans are structured, you can call `.explain()` on a plan:
//!
//! ```rust,ignore
//! let plan = planner.plan(&db, query)?;
//! println!("{}", plan.explain());
//! ```

use std::sync::Arc;

use crate::core::NodeId;
use crate::core::property::PropertyValue;
use crate::core::temporal::{TimeRange, Timestamp};
use crate::core::vector::DistanceMetric as VectorMetric;
use crate::index::ordered_property_index::ValueRange;

use super::super::ir::{Direction, Predicate, ScoreThreshold};
use super::super::plan::{SortKey, TemporalContext};
use super::cost::Cost;

/// A physical query plan ready for execution.
///
/// This structure represents a compiled, optimized query plan that maps
/// directly to execution operators. It contains the root operator tree,
/// cost estimates, and execution context.
///
/// ## Examples
///
/// ```rust
/// # use aletheiadb::core::NodeId;
/// # use aletheiadb::query::planner::physical::{PhysicalPlan, PhysicalOp};
/// # use aletheiadb::query::planner::cost::Cost;
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// // Create a simple plan that looks up a node by ID
/// let plan = PhysicalPlan {
///     root: PhysicalOp::NodeLookup { node_ids: vec![NodeId::new(1)?] },
///     estimated_cost: Cost { cpu: 0.5, io: 1.0, memory: 1024, network: 0.0 },
///     temporal_context: None,
///     parallel: false,
///     include_provenance: false,
/// };
///
/// assert!(!plan.is_temporal());
/// assert_eq!(plan.cpu_cost(), 0.5);
/// assert_eq!(plan.memory_cost(), 1024);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct PhysicalPlan {
    /// Root physical operator
    pub root: PhysicalOp,
    /// Estimated execution cost
    pub estimated_cost: Cost,
    /// Temporal context (if any)
    pub temporal_context: Option<TemporalContext>,
    /// Enable parallel execution
    pub parallel: bool,
    /// Include provenance metadata (timestamps, paths) in results
    pub include_provenance: bool,
}

impl PhysicalPlan {
    /// Check if this plan requires temporal storage access
    #[must_use]
    pub fn is_temporal(&self) -> bool {
        self.temporal_context.is_some()
    }

    /// Get the estimated CPU cost
    #[must_use]
    pub fn cpu_cost(&self) -> f64 {
        self.estimated_cost.cpu
    }

    /// Get the estimated memory usage
    #[must_use]
    pub fn memory_cost(&self) -> usize {
        self.estimated_cost.memory
    }

    /// Generate a human-readable explanation of the query execution plan.
    ///
    /// This method produces a tree-like visualization showing:
    /// - Physical operators and their nesting
    /// - Estimated costs (CPU, I/O, memory)
    /// - Estimated cardinalities (row counts)
    /// - Temporal context if applicable
    ///
    /// # Example Output
    ///
    /// ```text
    /// Physical Plan (cost: cpu=10.5µs, io=2, mem=1.0KB)
    /// Filter (rows: ~100, cost: cpu=5.0µs)
    ///   └─ IndexedTraversal (rows: ~1000, cost: cpu=5.0µs)
    ///      └─ NodeLookup (rows: 1, cost: cpu=0.5µs)
    /// ```
    #[must_use]
    pub fn explain(&self) -> String {
        self.explain_with(None)
    }

    /// Generate the plan explanation, appending a per-operator annotation to
    /// each operator's line (Issue #562, the `PROFILE` entry point).
    ///
    /// `annotations` is indexed by the plan tree's **pre-order** operator
    /// position -- the same order this renderer walks the tree and the same
    /// order [`crate::query::executor::QueryExecutor::execute_profiled`]
    /// registers its per-operator profiles -- so `annotations[i]` decorates the
    /// i-th operator. A shorter slice leaves later operators unannotated rather
    /// than panicking.
    #[must_use]
    pub fn explain_annotated(&self, annotations: &[String]) -> String {
        self.explain_with(Some(annotations))
    }

    fn explain_with(&self, annotations: Option<&[String]>) -> String {
        let mut output = String::new();

        // Header with overall plan info
        output.push_str(&format!(
            "Physical Plan (cost: cpu={:.1}µs, io={:.1}, mem={})\n",
            self.estimated_cost.cpu,
            self.estimated_cost.io,
            format_memory(self.estimated_cost.memory)
        ));

        if let Some(ref ctx) = self.temporal_context {
            if let Some((valid, tx)) = ctx.as_of_tuple() {
                output.push_str(&format!(
                    "  Temporal Context: as_of(valid={valid}, tx={tx})\n"
                ));
            }
            if let Some(ref range) = ctx.valid_time_between {
                output.push_str(&format!(
                    "  Temporal Context: valid_time between({}, {})\n",
                    range.start(),
                    range.end()
                ));
            }
            if let Some(ref range) = ctx.transaction_time_between {
                output.push_str(&format!(
                    "  Temporal Context: transaction_time between({}, {})\n",
                    range.start(),
                    range.end()
                ));
            }
        }

        if self.parallel {
            output.push_str("  Parallel execution enabled\n");
        }

        // Explain the operator tree. `idx` tracks the pre-order operator
        // position so PROFILE annotations line up with the executor's registry.
        let mut idx = 0usize;
        self.explain_op(&self.root, &mut output, 0, "", annotations, &mut idx);

        output
    }

    /// Recursively explain an operator with indentation.
    ///
    /// `annotations`/`idx` support the `PROFILE` path: when present, the
    /// annotation for this operator's pre-order position is appended to its
    /// line. `idx` is advanced once per operator, matching the executor's
    /// pre-order profile registration.
    fn explain_op(
        &self,
        op: &PhysicalOp,
        output: &mut String,
        indent: usize,
        prefix: &str,
        annotations: Option<&[String]>,
        idx: &mut usize,
    ) {
        let my_idx = *idx;
        *idx += 1;
        let indent_str = "  ".repeat(indent);
        let op_name = op.name();

        // Build the line for this operator
        let mut line = format!("{indent_str}{prefix}{op_name}");

        // Add operator-specific details
        match op {
            PhysicalOp::NodeLookup { node_ids } => {
                line.push_str(&format!(" (rows: {})", node_ids.len()));
            }
            PhysicalOp::NodeScan {
                label,
                estimated_rows,
            } => {
                line.push_str(&format!(" (rows: ~{estimated_rows})"));
                if let Some(l) = label {
                    line.push_str(&format!(" [label={l}]"));
                }
            }
            PhysicalOp::EdgeScan {
                edge_type,
                estimated_rows,
            } => {
                line.push_str(&format!(" (rows: ~{estimated_rows})"));
                if let Some(t) = edge_type {
                    line.push_str(&format!(" [type={t}]"));
                }
            }
            PhysicalOp::HnswSearch {
                k,
                label_filter,
                property_key,
                ..
            } => {
                line.push_str(&format!(" (k={k})"));
                if let Some(l) = label_filter {
                    line.push_str(&format!(" [label={l}]"));
                }
                if let Some(prop) = property_key {
                    line.push_str(&format!(" [property={prop}]"));
                }
            }
            PhysicalOp::TemporalNodeLookup {
                node_ids,
                use_batch,
                ..
            } => {
                line.push_str(&format!(" (rows: {}, batch={})", node_ids.len(), use_batch));
            }
            PhysicalOp::TemporalVectorSearch {
                k,
                timestamp,
                property_key,
                ..
            } => {
                line.push_str(&format!(" (k={k}, ts={timestamp})"));
                if let Some(prop) = property_key {
                    line.push_str(&format!(" [property={prop}]"));
                }
            }
            PhysicalOp::TemporalNodeScan {
                label,
                valid_time,
                transaction_time,
            } => {
                line.push_str(&format!(" (vt={valid_time}, tt={transaction_time})"));
                if let Some(l) = label {
                    line.push_str(&format!(" [label={l}]"));
                }
            }
            PhysicalOp::TemporalNodeRangeScan {
                label,
                valid_from,
                valid_to,
                transaction_time,
            } => {
                line.push_str(&format!(
                    " (valid=[{valid_from}, {valid_to}), tt={transaction_time})"
                ));
                if let Some(l) = label {
                    line.push_str(&format!(" [label={l}]"));
                }
            }
            PhysicalOp::TemporalEdgeScan {
                edge_type,
                read_time,
            } => {
                line.push_str(&format!(" ({read_time})"));
                if let Some(t) = edge_type {
                    line.push_str(&format!(" [type={t}]"));
                }
            }
            PhysicalOp::TemporalNodeRangeLookup {
                node_ids,
                valid_range,
                transaction_time,
            } => {
                line.push_str(&format!(
                    " (rows: {}, valid=[{}, {}), tt={transaction_time})",
                    node_ids.len(),
                    valid_range.start(),
                    valid_range.end()
                ));
            }
            PhysicalOp::SimilarToNode {
                k,
                label_filter,
                property_key,
                ..
            } => {
                line.push_str(&format!(" (k={k})"));
                if let Some(l) = label_filter {
                    line.push_str(&format!(" [label={l}]"));
                }
                line.push_str(&format!(" [property={property_key}]"));
            }
            PhysicalOp::PropertyScan {
                label,
                key,
                estimated_rows,
                ..
            } => {
                line.push_str(&format!(
                    " (rows: ~{estimated_rows}) [label={label}, key={key}]"
                ));
            }
            PhysicalOp::PropertyRangeScan {
                label,
                key,
                range,
                estimated_rows,
            } => {
                line.push_str(&format!(
                    " (rows: ~{estimated_rows}) [label={label}, key={key}, range={range}]"
                ));
            }
            PhysicalOp::PropertyValuesScan {
                label,
                key,
                values,
                estimated_rows,
            } => {
                line.push_str(&format!(
                    " (rows: ~{estimated_rows}) [label={label}, key={key}, values={}]",
                    values.len()
                ));
            }
            PhysicalOp::PatternEndScan {
                label,
                hops,
                end,
                estimated_rows,
                ..
            } => {
                line.push_str(&format!(" (rows: ~{estimated_rows})"));
                if let Some(l) = label {
                    line.push_str(&format!(" [label={l}]"));
                }
                line.push_str(&format!(" [hops={}, end={}", hops.len(), end.name()));
                if let PhysicalOp::PropertyScan { label, key, .. }
                | PhysicalOp::PropertyRangeScan { label, key, .. }
                | PhysicalOp::PropertyValuesScan { label, key, .. } = &**end
                {
                    line.push_str(&format!(" label={label} key={key}"));
                }
                line.push(']');
            }
            PhysicalOp::PropertyOrderScan {
                label,
                key,
                descending,
                range,
                estimated_rows,
            } => {
                let order = if *descending { "desc" } else { "asc" };
                line.push_str(&format!(
                    " (rows: ~{estimated_rows}) [label={label}, key={key}, order={order}"
                ));
                if let Some(range) = range {
                    line.push_str(&format!(", range={range}"));
                }
                line.push(']');
            }
            PhysicalOp::IndexedTraversal {
                direction,
                labels,
                depth,
                ..
            } => {
                line.push_str(&format!(" (depth={depth}, dir={direction:?})"));
                if let Some(l) = display_edge_labels(labels) {
                    line.push_str(&format!(" [label={l}]"));
                }
            }
            PhysicalOp::Filter { predicate, .. } => {
                line.push_str(&format!(" [{predicate:?}]"));
            }
            PhysicalOp::Limit { count, offset, .. } => {
                line.push_str(&format!(" (count={count}, offset={offset})"));
            }
            PhysicalOp::ExactVectorSearch {
                k,
                property_key,
                metric,
                ..
            } => {
                line.push_str(&format!(
                    " (k={k}, metric={metric}) [property={property_key}]"
                ));
            }
            PhysicalOp::VectorRerank { k, .. } => {
                line.push_str(&format!(" (k={k})"));
            }
            PhysicalOp::VectorScore {
                property_key,
                metric,
                ..
            } => {
                line.push_str(&format!(" (property={property_key}, metric={metric:?})"));
            }
            PhysicalOp::Sort { keys, .. } => {
                line.push_str(&format!(" (keys={keys:?})"));
            }
            PhysicalOp::HashJoin {
                left_key,
                right_key,
                ..
            } => {
                line.push_str(&format!(" ({left_key}={right_key})"));
            }
            PhysicalOp::Project { properties, .. } => {
                line.push_str(&format!(" ({})", properties.join(", ")));
            }
            PhysicalOp::Variables { op, .. } => {
                line.push_str(&format!(" ({op:?})"));
            }
            _ => {} // Other operators don't need extra details
        }

        // Append this operator's PROFILE annotation (executed stats), if any.
        if let Some(anns) = annotations
            && let Some(annotation) = anns.get(my_idx)
        {
            line.push_str(annotation);
        }

        output.push_str(&line);
        output.push('\n');

        // Recursively explain children
        match op {
            // Unary operators
            PhysicalOp::Filter { input, .. }
            | PhysicalOp::VectorRerank { input, .. }
            | PhysicalOp::ExactVectorSearch { input, .. }
            | PhysicalOp::Sort { input, .. }
            | PhysicalOp::Limit { input, .. }
            | PhysicalOp::Project { input, .. }
            | PhysicalOp::ProjectProvenance { input, .. }
            | PhysicalOp::VectorScore { input, .. }
            | PhysicalOp::Variables { input, .. }
            | PhysicalOp::Distinct { input, .. }
            | PhysicalOp::Count { input, .. }
            | PhysicalOp::Aggregate { input, .. }
            | PhysicalOp::TemporalWindowAggregate { input, .. }
            | PhysicalOp::TemporalAlign { input, .. }
            | PhysicalOp::Materialize { input, .. }
            | PhysicalOp::TemporalTrack { input, .. }
            | PhysicalOp::IndexedTraversal { input, .. }
            | PhysicalOp::OptionalApply { input, .. } => {
                self.explain_op(input, output, indent + 1, "└─ ", annotations, idx);
            }

            // Binary operators
            PhysicalOp::HashJoin { left, right, .. }
            | PhysicalOp::Union { left, right }
            | PhysicalOp::Intersect { left, right }
            | PhysicalOp::Except { left, right } => {
                self.explain_op(left, output, indent + 1, "├─ ", annotations, idx);
                self.explain_op(right, output, indent + 1, "└─ ", annotations, idx);
            }

            // Leaf operators (no children)
            _ => {}
        }
    }
}

/// Format memory size in human-readable form
fn format_memory(bytes: usize) -> String {
    const KB: usize = 1024;
    const MB: usize = 1024 * KB;
    const GB: usize = 1024 * MB;

    if bytes >= GB {
        format!("{:.1}GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1}MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1}KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes}B")
    }
}

/// One hop of a pattern, from the first node to the last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternHop {
    /// Traversal direction
    pub direction: Direction,
    /// Edge labels to follow. Empty means every edge
    pub labels: Vec<String>,
    /// Minimum depth (inclusive)
    pub min_depth: usize,
    /// Maximum depth (inclusive)
    pub depth: usize,
}

/// Physical operators that execute against storage.
///
/// Unlike `LogicalOp`s which describe the intent of the query, `PhysicalOp`s
/// specify exactly how the data will be accessed and processed. They map 1:1
/// with the iterators in `src/query/executor/iterators.rs`.
///
/// ## Examples
///
/// ```rust
/// use aletheiadb::core::NodeId;
/// use aletheiadb::query::planner::physical::PhysicalOp;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// // A node lookup operator directly fetches specific nodes by ID.
/// let op = PhysicalOp::NodeLookup {
///     node_ids: vec![NodeId::new(42)?],
/// };
///
/// assert_eq!(op.name(), "NodeLookup");
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub enum PhysicalOp {
    // === Scan Operators ===
    /// Direct node lookup by ID(s) - O(1) per node
    NodeLookup {
        /// Node IDs to look up
        node_ids: Vec<NodeId>,
    },

    /// Full node scan with optional label filter
    NodeScan {
        /// Optional label filter
        label: Option<String>,
        /// Estimated number of rows
        estimated_rows: usize,
    },

    /// Full edge scan with optional edge type filter
    EdgeScan {
        /// Optional edge type filter (e.g., "KNOWS", "FOLLOWS")
        edge_type: Option<String>,
        /// Estimated number of rows
        estimated_rows: usize,
    },

    /// HNSW vector k-NN search
    HnswSearch {
        /// Query embedding
        embedding: Arc<[f32]>,
        /// Number of results
        k: usize,
        /// Optional label filter
        label_filter: Option<String>,
        /// Property key for multi-property vector indexes.
        /// If None, uses "embedding".
        property_key: Option<String>,
    },

    /// Temporal node lookup (historical)
    TemporalNodeLookup {
        /// Node IDs to look up
        node_ids: Vec<NodeId>,
        /// Valid time for the query
        valid_time: Timestamp,
        /// Transaction time for the query
        transaction_time: Timestamp,
        /// Whether to use batch iterator (holds lock across all lookups)
        use_batch: bool,
    },

    /// Temporal vector search using historical snapshots
    TemporalVectorSearch {
        /// Query embedding
        embedding: Arc<[f32]>,
        /// Number of results
        k: usize,
        /// Timestamp for the historical query
        timestamp: Timestamp,
        /// Property key for multi-property temporal vector indexes.
        /// If None, uses "embedding".
        property_key: Option<String>,
    },

    /// Point-in-time label scan (`AS OF`).
    ///
    /// The temporal analogue of [`NodeScan`](PhysicalOp::NodeScan): instead of
    /// scanning current storage it reconstructs every historically-versioned
    /// node **as it existed** at `(valid_time, transaction_time)`, keeping only
    /// those matching the optional `label`. Nodes that did not exist at that
    /// bi-temporal point are skipped (not errors). Produced by the planner when
    /// a label scan carries a point-in-time `TemporalContext` (Issues #550,
    /// #551).
    TemporalNodeScan {
        /// Optional label filter
        label: Option<String>,
        /// Valid time for the reconstruction
        valid_time: Timestamp,
        /// Transaction time for the reconstruction
        transaction_time: Timestamp,
    },

    /// Valid-time range label scan (`BETWEEN ... AND ...`).
    ///
    /// An **as-of-`transaction_time` snapshot across a valid-time range**: emits
    /// every node version believed at `transaction_time` (its transaction
    /// interval contains it -- the same predicate a point `AS OF` uses) whose
    /// valid-time interval **overlaps** `[valid_from, valid_to)`, keeping only
    /// those matching the optional `label`. Equals the union, over every valid
    /// instant in the range, of `AS OF (v, transaction_time)`, deduplicated by
    /// version -- so versions superseded in transaction time (later writes /
    /// retractions) are excluded, consistent with `AS OF`, with no stale or
    /// duplicate rows. Because each forward write supersedes the prior version
    /// in transaction time, at most one version per node is believed at a fixed
    /// `transaction_time`, so a node contributes at most one row. Produced by
    /// the planner when a label scan carries a `valid_time_between` range
    /// (Issue #552).
    TemporalNodeRangeScan {
        /// Optional label filter
        label: Option<String>,
        /// Inclusive start of the valid-time range
        valid_from: Timestamp,
        /// Exclusive end of the valid-time range
        valid_to: Timestamp,
        /// Transaction time the range is observed at
        transaction_time: Timestamp,
    },

    /// Edge scan over a past time (`AS OF`, `BETWEEN`): the temporal analogue
    /// of [`EdgeScan`](PhysicalOp::EdgeScan). It gives the edges as they were at
    /// `read_time`, with those that are deleted now and without those that came
    /// later (Issue #4261).
    TemporalEdgeScan {
        /// Optional edge type filter
        edge_type: Option<String>,
        /// The point or valid-time range the scan reads
        read_time: ReadTime,
    },

    /// Node lookup by id over a valid-time range (`BETWEEN ... AND ...`,
    /// Issue #4149): the versions [`PhysicalOp::TemporalNodeRangeScan`] gives
    /// for these nodes. A node with no version in the range gives no row.
    TemporalNodeRangeLookup {
        /// Node ids to look up
        node_ids: Vec<NodeId>,
        /// The valid-time range, `[start, end)`
        valid_range: TimeRange,
        /// Transaction time the range is observed at
        transaction_time: Timestamp,
    },

    /// Find nodes similar to a specific node by extracting its embedding
    /// and performing k-NN search. This is a compound operation that:
    /// 1. Looks up the source node
    /// 2. Extracts the embedding from the specified property
    /// 3. Performs HNSW k-NN search with that embedding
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

    /// Property-based node scan: finds nodes with label where property == value.
    /// Produced by FilterScanFusion rule. Delegates to `CurrentStorage::find_nodes_by_property`.
    PropertyScan {
        /// Label to filter by
        label: String,
        /// Property key to match
        key: String,
        /// Expected property value
        value: crate::query::ir::PredicateValue,
        /// Estimated number of matching rows
        estimated_rows: usize,
    },

    /// The nodes of a label with a property value in a range, by ascending
    /// id, from an ordered property index. The filter above it checks the
    /// whole `WHERE`.
    PropertyRangeScan {
        /// Label to filter by
        label: String,
        /// The indexed property
        key: String,
        /// The values to read
        range: ValueRange,
        /// Estimated number of rows
        estimated_rows: usize,
    },

    /// The nodes of a label that hold one of several values of a property, by
    /// ascending id, from an equality index. The filter above it checks the
    /// whole `WHERE`.
    PropertyValuesScan {
        /// Label to filter by
        label: String,
        /// The indexed property
        key: String,
        /// The values to read
        values: Vec<PropertyValue>,
        /// Estimated number of rows
        estimated_rows: usize,
    },

    /// The first nodes of a pattern, by ascending id, found from the index of a
    /// later node by a walk back over the edges. The hops and the filters of the
    /// pattern stay above it, so it can return nodes that match no row.
    PatternEndScan {
        /// Label of the first node. `None` means any label
        label: Option<String>,
        /// The hops from the first node to the later one
        hops: Vec<PatternHop>,
        /// The index scan, or the lookup by id, that gives the later nodes
        end: Box<PhysicalOp>,
        /// A walk that needs more edges than this stops, and all nodes with the
        /// label are read instead
        max_edges: usize,
        /// How many nodes the index gives
        estimated_rows: usize,
    },

    /// The nodes of a label in the order of one property, from an ordered
    /// property index. It feeds the `Sort` of an `ORDER BY ... LIMIT`, which
    /// stops reading when it has its rows.
    PropertyOrderScan {
        /// Label to filter by
        label: String,
        /// The indexed property
        key: String,
        /// Highest value first
        descending: bool,
        /// The values to read. `None` reads every node of the label
        range: Option<ValueRange>,
        /// How many rows the limit needs
        estimated_rows: usize,
    },

    // === Traversal Operators ===
    /// Graph traversal using adjacency index
    IndexedTraversal {
        /// Input operator providing source nodes
        input: Box<PhysicalOp>,
        /// Traversal direction
        direction: Direction,
        /// Edge labels to follow: an edge with any of them matches. Empty
        /// means every edge.
        labels: Vec<String>,
        /// Minimum depth (inclusive). A target is bound iff
        /// `min_depth <= shortestDepth <= depth` -- node-distinct /
        /// shortest-path reachability, a deliberate v1 simplification of
        /// openCypher's `*min..max` trail semantics (see `TraversalIterator`
        /// docs; full trail semantics is a tracked follow-up).
        min_depth: usize,
        /// Maximum depth (inclusive).
        depth: usize,
        /// The point or valid-time range the traversal reads. `None` follows
        /// the current edges.
        temporal_context: Option<ReadTime>,
    },

    // === Join Operators ===
    /// Hash join for set operations
    HashJoin {
        /// Left input
        left: Box<PhysicalOp>,
        /// Right input
        right: Box<PhysicalOp>,
        /// Join key from left
        left_key: String,
        /// Join key from right
        right_key: String,
    },

    /// Set union
    Union {
        /// Left input
        left: Box<PhysicalOp>,
        /// Right input
        right: Box<PhysicalOp>,
    },

    /// Set intersection
    Intersect {
        /// Left input
        left: Box<PhysicalOp>,
        /// Right input
        right: Box<PhysicalOp>,
    },

    /// Set difference
    Except {
        /// Left input
        left: Box<PhysicalOp>,
        /// Right input
        right: Box<PhysicalOp>,
    },

    // === Transform Operators ===
    /// Filter by predicate
    Filter {
        /// Input operator
        input: Box<PhysicalOp>,
        /// Filter predicate
        predicate: Predicate,
    },

    /// Vector reranking (compute similarities and sort)
    VectorRerank {
        /// Input operator
        input: Box<PhysicalOp>,
        /// Target embedding for similarity
        embedding: Arc<[f32]>,
        /// Number of top results to keep
        k: usize,
        /// Property key for multi-property vector indexes.
        /// If None, uses "embedding".
        property_key: Option<String>,
        /// Distance/similarity metric used to score each candidate.
        metric: VectorMetric,
        /// Optional similarity-score threshold (keeps only passing rows).
        threshold: Option<ScoreThreshold>,
        /// Optional output-column alias for the materialized similarity score.
        score_alias: Option<String>,
    },

    /// Score each row, and keep every row in its order. A row whose node has no
    /// usable vector gets a null score.
    VectorScore {
        /// Input operator
        input: Box<PhysicalOp>,
        /// Query embedding
        embedding: Arc<[f32]>,
        /// Property that holds the vectors
        property_key: String,
        /// Metric that scores each row
        metric: VectorMetric,
        /// Column that also gets the score, if any
        score_alias: Option<String>,
    },

    /// Exact k-NN: score every input row and keep the `k` nearest.
    ///
    /// Answers a vector search whose metric the vector index does not have.
    /// The scores are on the scale an index with `metric` gives.
    ExactVectorSearch {
        /// Input operator (a node scan)
        input: Box<PhysicalOp>,
        /// Query embedding
        embedding: Arc<[f32]>,
        /// Number of results
        k: usize,
        /// Property that holds the vectors
        property_key: String,
        /// Metric that scores each row
        metric: VectorMetric,
    },

    /// Sort by one or more keys (stable, multi-key).
    ///
    /// `keys` lists `(key, descending)` pairs in **precedence order**: the
    /// first entry is the primary sort key, the second breaks ties, and so on.
    /// A folded chain of `ORDER BY a, b, c` produces a single `Sort` with
    /// `keys = [(a, ..), (b, ..), (c, ..)]` (Issue #558 fold), so the primary
    /// key is never inverted by stable-sort composition.
    Sort {
        /// Input operator
        input: Box<PhysicalOp>,
        /// Sort keys in precedence order (first = primary), each with its own
        /// descending flag.
        keys: Vec<(SortKey, bool)>,
    },

    /// Limit with optional offset
    Limit {
        /// Input operator
        input: Box<PhysicalOp>,
        /// Maximum number of results
        count: usize,
        /// Number of results to skip
        offset: usize,
    },

    /// Project specific properties
    Project {
        /// Input operator
        input: Box<PhysicalOp>,
        /// Properties to project
        properties: Vec<String>,
    },

    /// Project provenance accessors as output columns (Issue #3354). The
    /// executor resolves each row entity's write-time provenance (via the
    /// historical store handle the executor injects) and attaches one column per
    /// projection, preserving a bare entity via the bindings channel when named.
    ProjectProvenance {
        /// Input operator
        input: Box<PhysicalOp>,
        /// The provenance projection plan.
        projection: crate::query::ir::ProvenanceProjection,
    },

    /// Keep or read a named `MATCH` variable on each row (Issue #4001).
    Variables {
        /// Input operator
        input: Box<PhysicalOp>,
        /// The step to apply to each row.
        op: crate::query::ir::VariableOp,
    },

    /// Distinct/deduplicate
    Distinct {
        /// Input operator
        input: Box<PhysicalOp>,
    },

    /// Count aggregate
    Count {
        /// Input operator
        input: Box<PhysicalOp>,
    },

    /// Grouped aggregation (openCypher implicit grouping).
    ///
    /// Partitions input rows by `group_keys` (empty = one global group) and
    /// computes each entry of `aggregates` per group, emitting one computed
    /// column row per group. Maps 1:1 to the executor's `AggregateIterator`.
    Aggregate {
        /// Input operator providing the rows to aggregate.
        input: Box<PhysicalOp>,
        /// Grouping keys (empty = single global group).
        group_keys: Vec<crate::query::ir::AggregateGroupKey>,
        /// Aggregate expressions computed per group.
        aggregates: Vec<crate::query::ir::AggregateSpec>,
    },

    /// Track temporal changes
    TemporalTrack {
        /// Input operator
        input: Box<PhysicalOp>,
        /// Time range to track
        time_range: TimeRange,
    },

    /// Temporal aggregation window (Issue #3363). Consumes the upstream
    /// matched-entity stream and emits one computed-column row per tumbling
    /// window. Maps 1:1 to the executor's `TemporalWindowAggregateIterator`.
    TemporalWindowAggregate {
        /// Input operator providing the matched entities.
        input: Box<PhysicalOp>,
        /// The resolved window specification.
        spec: crate::query::ir::TemporalWindowSpec,
    },

    /// Temporal join / align (Issue #3379). Consumes the upstream matched
    /// participant stream and emits one computed-column row per alignment
    /// coordinate. Maps 1:1 to the executor's `TemporalJoinIterator`.
    TemporalAlign {
        /// Input operator providing the matched participants.
        input: Box<PhysicalOp>,
        /// The resolved temporal-align specification.
        spec: crate::query::ir::TemporalAlignSpec,
    },

    /// Materialize results into memory
    Materialize {
        /// Input operator
        input: Box<PhysicalOp>,
    },

    /// Left-outer application of an optional sub-pattern (`OPTIONAL MATCH`).
    ///
    /// For each input row the `steps` sub-pipeline is executed seeded from
    /// that row; if it yields nothing, one null-bound row is emitted so the
    /// input row is preserved. When the first step is
    /// [`OptionalPhysicalStep::Scan`] the operator is standalone (leading
    /// `OPTIONAL MATCH`): `input` is the pattern's own node scan, and the
    /// sub-pipeline runs once over all of its rows. No row at all gives one
    /// null-bound row.
    OptionalApply {
        /// Input operator providing seed rows, or the node scan of the
        /// standalone form.
        input: Box<PhysicalOp>,
        /// The optional sub-pipeline, applied per seed row.
        steps: Vec<OptionalPhysicalStep>,
    },

    /// Empty result set
    Empty,
}

/// The time a query reads its nodes and edges at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadTime {
    /// One bi-temporal point (`AS OF`).
    At {
        /// Valid time of the point
        valid_time: Timestamp,
        /// Transaction time of the point
        transaction_time: Timestamp,
    },
    /// Every instant of a valid-time range (`BETWEEN`, Issue #4149). A path
    /// matches if all its nodes and edges are valid together at one instant of
    /// the range or more.
    During {
        /// The valid-time range, `[start, end)`
        valid_range: TimeRange,
        /// Transaction time the range is observed at
        transaction_time: Timestamp,
    },
}

impl std::fmt::Display for ReadTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::At {
                valid_time,
                transaction_time,
            } => write!(f, "vt={valid_time}, tt={transaction_time}"),
            Self::During {
                valid_range,
                transaction_time,
            } => write!(
                f,
                "valid=[{}, {}), tt={transaction_time}",
                valid_range.start(),
                valid_range.end()
            ),
        }
    }
}

/// A single step inside a [`PhysicalOp::OptionalApply`] sub-pipeline.
#[derive(Debug, Clone)]
pub enum OptionalPhysicalStep {
    /// Marks a standalone (first-clause) `OPTIONAL MATCH`: the steps after it
    /// read the rows of the operator's `input`, the pattern's node scan.
    /// Only valid as the first step.
    Scan,

    /// A traversal hop inside the optional pattern.
    Traverse {
        /// Traversal direction.
        direction: Direction,
        /// Edge labels to follow: an edge with any of them matches. Empty
        /// means every edge.
        labels: Vec<String>,
        /// Minimum depth (inclusive), mirroring [`PhysicalOp::IndexedTraversal`].
        min_depth: usize,
        /// Maximum depth (inclusive).
        depth: usize,
        /// The point or valid-time range the traversal reads, mirroring
        /// [`PhysicalOp::IndexedTraversal`].
        temporal_context: Option<ReadTime>,
    },

    /// A predicate filter inside the optional pattern.
    Filter(Predicate),
}

/// The edge labels of a traversal as a plan shows them (`A|B`), or `None`
/// when the traversal follows every edge.
fn display_edge_labels(labels: &[String]) -> Option<String> {
    (!labels.is_empty()).then(|| labels.join("|"))
}

impl PhysicalOp {
    /// Get a descriptive name for this operator
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            PhysicalOp::NodeLookup { .. } => "NodeLookup",
            PhysicalOp::NodeScan { .. } => "NodeScan",
            PhysicalOp::EdgeScan { .. } => "EdgeScan",
            PhysicalOp::HnswSearch { .. } => "HnswSearch",
            PhysicalOp::TemporalNodeLookup { .. } => "TemporalNodeLookup",
            PhysicalOp::TemporalVectorSearch { .. } => "TemporalVectorSearch",
            PhysicalOp::TemporalNodeScan { .. } => "TemporalNodeScan",
            PhysicalOp::TemporalNodeRangeScan { .. } => "TemporalNodeRangeScan",
            PhysicalOp::TemporalEdgeScan { .. } => "TemporalEdgeScan",
            PhysicalOp::TemporalNodeRangeLookup { .. } => "TemporalNodeRangeLookup",
            PhysicalOp::SimilarToNode { .. } => "SimilarToNode",
            PhysicalOp::PropertyScan { .. } => "PropertyScan",
            PhysicalOp::PropertyRangeScan { .. } => "PropertyRangeScan",
            PhysicalOp::PropertyValuesScan { .. } => "PropertyValuesScan",
            PhysicalOp::PatternEndScan { .. } => "PatternEndScan",
            PhysicalOp::PropertyOrderScan { .. } => "PropertyOrderScan",
            PhysicalOp::IndexedTraversal { .. } => "IndexedTraversal",
            PhysicalOp::HashJoin { .. } => "HashJoin",
            PhysicalOp::Union { .. } => "Union",
            PhysicalOp::Intersect { .. } => "Intersect",
            PhysicalOp::Except { .. } => "Except",
            PhysicalOp::Filter { .. } => "Filter",
            PhysicalOp::VectorRerank { .. } => "VectorRerank",
            PhysicalOp::VectorScore { .. } => "VectorScore",
            PhysicalOp::ExactVectorSearch { .. } => "ExactVectorSearch",
            PhysicalOp::Sort { .. } => "Sort",
            PhysicalOp::Limit { .. } => "Limit",
            PhysicalOp::Project { .. } => "Project",
            PhysicalOp::ProjectProvenance { .. } => "ProjectProvenance",
            PhysicalOp::Variables { .. } => "Variables",
            PhysicalOp::Distinct { .. } => "Distinct",
            PhysicalOp::Count { .. } => "Count",
            PhysicalOp::Aggregate { .. } => "Aggregate",
            PhysicalOp::TemporalWindowAggregate { .. } => "TemporalWindowAggregate",
            PhysicalOp::TemporalAlign { .. } => "TemporalAlign",
            PhysicalOp::TemporalTrack { .. } => "TemporalTrack",
            PhysicalOp::Materialize { .. } => "Materialize",
            PhysicalOp::OptionalApply { .. } => "OptionalApply",
            PhysicalOp::Empty => "Empty",
        }
    }

    /// Check if this is a leaf operator (no input)
    #[must_use]
    pub fn is_leaf(&self) -> bool {
        matches!(
            self,
            PhysicalOp::NodeLookup { .. }
                | PhysicalOp::NodeScan { .. }
                | PhysicalOp::EdgeScan { .. }
                | PhysicalOp::HnswSearch { .. }
                | PhysicalOp::TemporalNodeLookup { .. }
                | PhysicalOp::TemporalVectorSearch { .. }
                | PhysicalOp::TemporalNodeScan { .. }
                | PhysicalOp::TemporalNodeRangeScan { .. }
                | PhysicalOp::TemporalEdgeScan { .. }
                | PhysicalOp::TemporalNodeRangeLookup { .. }
                | PhysicalOp::SimilarToNode { .. }
                | PhysicalOp::PropertyScan { .. }
                | PhysicalOp::PropertyRangeScan { .. }
                | PhysicalOp::PropertyValuesScan { .. }
                | PhysicalOp::PatternEndScan { .. }
                | PhysicalOp::PropertyOrderScan { .. }
                | PhysicalOp::Empty
        )
    }

    /// Get the depth of this operator tree
    #[must_use]
    pub fn depth(&self) -> usize {
        match self {
            PhysicalOp::NodeLookup { .. }
            | PhysicalOp::NodeScan { .. }
            | PhysicalOp::EdgeScan { .. }
            | PhysicalOp::HnswSearch { .. }
            | PhysicalOp::TemporalNodeLookup { .. }
            | PhysicalOp::TemporalVectorSearch { .. }
            | PhysicalOp::TemporalNodeScan { .. }
            | PhysicalOp::TemporalNodeRangeScan { .. }
            | PhysicalOp::TemporalEdgeScan { .. }
            | PhysicalOp::TemporalNodeRangeLookup { .. }
            | PhysicalOp::SimilarToNode { .. }
            | PhysicalOp::PropertyScan { .. }
            | PhysicalOp::PropertyRangeScan { .. }
            | PhysicalOp::PropertyValuesScan { .. }
            | PhysicalOp::PatternEndScan { .. }
            | PhysicalOp::PropertyOrderScan { .. }
            | PhysicalOp::Empty => 1,

            PhysicalOp::IndexedTraversal { input, .. }
            | PhysicalOp::Filter { input, .. }
            | PhysicalOp::VectorRerank { input, .. }
            | PhysicalOp::ExactVectorSearch { input, .. }
            | PhysicalOp::Sort { input, .. }
            | PhysicalOp::Limit { input, .. }
            | PhysicalOp::Project { input, .. }
            | PhysicalOp::ProjectProvenance { input, .. }
            | PhysicalOp::VectorScore { input, .. }
            | PhysicalOp::Variables { input, .. }
            | PhysicalOp::Distinct { input, .. }
            | PhysicalOp::Count { input, .. }
            | PhysicalOp::Aggregate { input, .. }
            | PhysicalOp::TemporalWindowAggregate { input, .. }
            | PhysicalOp::TemporalAlign { input, .. }
            | PhysicalOp::TemporalTrack { input, .. }
            | PhysicalOp::Materialize { input, .. }
            | PhysicalOp::OptionalApply { input, .. } => 1 + input.depth(),

            PhysicalOp::HashJoin { left, right, .. }
            | PhysicalOp::Union { left, right }
            | PhysicalOp::Intersect { left, right }
            | PhysicalOp::Except { left, right } => 1 + left.depth().max(right.depth()),
        }
    }

    /// Format the plan tree as a string for debugging
    #[must_use]
    pub fn explain(&self) -> String {
        self.explain_indent(0)
    }

    fn explain_indent(&self, indent: usize) -> String {
        let prefix = "  ".repeat(indent);
        let name = self.name();

        match self {
            PhysicalOp::NodeLookup { node_ids } => {
                format!("{prefix}{name} (ids: {node_ids:?})")
            }
            PhysicalOp::NodeScan {
                label,
                estimated_rows,
            } => {
                format!("{prefix}{name} (label: {label:?}, est_rows: {estimated_rows})")
            }
            PhysicalOp::EdgeScan {
                edge_type,
                estimated_rows,
            } => {
                format!("{prefix}{name} (edge_type: {edge_type:?}, est_rows: {estimated_rows})")
            }
            PhysicalOp::HnswSearch {
                k,
                label_filter,
                property_key,
                ..
            } => {
                let prop_str = property_key
                    .as_ref()
                    .map(|p| format!(", prop: {p}"))
                    .unwrap_or_default();
                format!("{prefix}{name} (k: {k}, label: {label_filter:?}{prop_str})")
            }
            PhysicalOp::TemporalNodeLookup {
                node_ids,
                valid_time,
                transaction_time,
                use_batch,
            } => {
                format!(
                    "{prefix}{name} (ids: {node_ids:?}, vt: {valid_time}, tt: {transaction_time}, batch: {use_batch})"
                )
            }
            PhysicalOp::TemporalVectorSearch {
                k,
                timestamp,
                property_key,
                ..
            } => {
                let prop_str = property_key
                    .as_ref()
                    .map(|p| format!(", prop: {p}"))
                    .unwrap_or_default();
                format!("{prefix}{name} (k: {k}, ts: {timestamp}{prop_str})")
            }
            PhysicalOp::TemporalNodeScan {
                label,
                valid_time,
                transaction_time,
            } => {
                format!(
                    "{prefix}{name} (label: {label:?}, vt: {valid_time}, tt: {transaction_time})"
                )
            }
            PhysicalOp::TemporalNodeRangeScan {
                label,
                valid_from,
                valid_to,
                transaction_time,
            } => {
                format!(
                    "{prefix}{name} (label: {label:?}, valid: [{valid_from}, {valid_to}), tt: {transaction_time})"
                )
            }
            PhysicalOp::TemporalEdgeScan {
                edge_type,
                read_time,
            } => {
                format!("{prefix}{name} (edge_type: {edge_type:?}, {read_time})")
            }
            PhysicalOp::TemporalNodeRangeLookup {
                node_ids,
                valid_range,
                transaction_time,
            } => {
                format!(
                    "{prefix}{name} (nodes: {}, valid: [{}, {}), tt: {transaction_time})",
                    node_ids.len(),
                    valid_range.start(),
                    valid_range.end()
                )
            }
            PhysicalOp::SimilarToNode {
                source_node,
                property_key,
                k,
                label_filter,
            } => {
                format!(
                    "{prefix}{name} (source: {source_node:?}, prop: {property_key}, k: {k}, label: {label_filter:?})"
                )
            }
            PhysicalOp::IndexedTraversal {
                input,
                direction,
                labels,
                min_depth,
                depth,
                temporal_context,
            } => {
                let temporal_str = match temporal_context {
                    Some(ReadTime::At {
                        valid_time,
                        transaction_time,
                    }) => format!(", as_of: ({valid_time}, {transaction_time})"),
                    Some(ReadTime::During {
                        valid_range,
                        transaction_time,
                    }) => format!(
                        ", valid: [{}, {}), tt: {transaction_time}",
                        valid_range.start(),
                        valid_range.end()
                    ),
                    None => String::new(),
                };
                format!(
                    "{prefix}{name} (dir: {:?}, label: {:?}, depth: {}..{}{})\n{}",
                    direction,
                    display_edge_labels(labels),
                    min_depth,
                    depth,
                    temporal_str,
                    input.explain_indent(indent + 1)
                )
            }
            PhysicalOp::Filter { input, predicate } => {
                format!(
                    "{prefix}{name} ({:?})\n{}",
                    predicate,
                    input.explain_indent(indent + 1)
                )
            }
            PhysicalOp::ExactVectorSearch {
                input,
                k,
                property_key,
                metric,
                ..
            } => {
                format!(
                    "{prefix}{name} (k: {k}, metric: {metric}, prop: {property_key})\n{}",
                    input.explain_indent(indent + 1)
                )
            }
            PhysicalOp::VectorRerank { input, k, .. } => {
                format!(
                    "{prefix}{name} (k: {})\n{}",
                    k,
                    input.explain_indent(indent + 1)
                )
            }
            PhysicalOp::Limit {
                input,
                count,
                offset,
            } => {
                format!(
                    "{prefix}{name} (count: {}, offset: {})\n{}",
                    count,
                    offset,
                    input.explain_indent(indent + 1)
                )
            }
            PhysicalOp::HashJoin {
                left,
                right,
                left_key,
                right_key,
            } => {
                format!(
                    "{prefix}{name} ({} = {})\n{}\n{}",
                    left_key,
                    right_key,
                    left.explain_indent(indent + 1),
                    right.explain_indent(indent + 1)
                )
            }
            PhysicalOp::Union { left, right }
            | PhysicalOp::Intersect { left, right }
            | PhysicalOp::Except { left, right } => {
                format!(
                    "{prefix}{name}\n{}\n{}",
                    left.explain_indent(indent + 1),
                    right.explain_indent(indent + 1)
                )
            }
            _ => {
                // Simple case for other operators
                if let Some(input) = self.get_input() {
                    format!("{prefix}{name}\n{}", input.explain_indent(indent + 1))
                } else {
                    format!("{prefix}{name}")
                }
            }
        }
    }

    /// Get the input operator if this is a unary operator
    fn get_input(&self) -> Option<&PhysicalOp> {
        match self {
            PhysicalOp::IndexedTraversal { input, .. }
            | PhysicalOp::Filter { input, .. }
            | PhysicalOp::VectorRerank { input, .. }
            | PhysicalOp::ExactVectorSearch { input, .. }
            | PhysicalOp::Sort { input, .. }
            | PhysicalOp::Limit { input, .. }
            | PhysicalOp::Project { input, .. }
            | PhysicalOp::ProjectProvenance { input, .. }
            | PhysicalOp::VectorScore { input, .. }
            | PhysicalOp::Variables { input, .. }
            | PhysicalOp::Distinct { input, .. }
            | PhysicalOp::Count { input, .. }
            | PhysicalOp::Aggregate { input, .. }
            | PhysicalOp::TemporalWindowAggregate { input, .. }
            | PhysicalOp::TemporalAlign { input, .. }
            | PhysicalOp::TemporalTrack { input, .. }
            | PhysicalOp::Materialize { input, .. }
            | PhysicalOp::OptionalApply { input, .. } => Some(input),
            _ => None,
        }
    }
}

#[cfg(test)]
mod explain_tests;
#[cfg(test)]
mod tests;
