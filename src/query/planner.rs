//! Query Planner
//!
//! Transforms logical plans into optimized physical plans for execution.
//! The planner applies optimization rules and uses a cost model to choose
//! the best execution strategy.
//!
//! # Life of a Query
//!
//! 1. **Logical Planning**: The `Query` struct (IR) is converted into a `LogicalPlan`.
//!    This represents *what* to compute without specifying *how*.
//!    - Example: `Scan(Person) -> Filter(age > 30)`
//!
//! 2. **Optimization**: The planner applies a series of `OptimizationRule`s to the logical plan.
//!    - **Filter Pushdown**: Moves filters closer to the data source.
//!    - **Join Reordering**: Reorders joins to minimize intermediate result sizes.
//!    - **Cost-Based Decisions**: Uses `Statistics` and a `CostModel` to estimate the cost of different plans.
//!
//! 3. **Physical Planning**: The optimized logical plan is converted into a `PhysicalPlan`.
//!    This represents the actual execution strategy (e.g., "Index Scan" vs "Full Scan").
//!    - Example: `IndexScan(Person, age > 30)`
//!
//! 4. **Execution**: The `PhysicalPlan` is handed off to the `Executor` (not part of this module).
//!
//! # Example
//!
//! ```rust
//! use std::sync::Arc;
//! use aletheiadb::query::planner::{QueryPlanner, Statistics};
//! use aletheiadb::storage::CurrentStorage;
//! use aletheiadb::query::builder::QueryBuilder;
//! use aletheiadb::core::NodeId;
//!
//! // 1. Setup dependencies
//! let storage = Arc::new(CurrentStorage::new());
//! let stats = Arc::new(Statistics::default());
//! let planner = QueryPlanner::new(stats, storage);
//!
//! // 2. Build a query
//! let query = QueryBuilder::new()
//!     .start(NodeId::new(1).unwrap())
//!     .traverse("KNOWS")
//!     .filter(aletheiadb::query::ir::Predicate::eq("name", "Alice"))
//!     .build();
//!
//! // 3. Plan the query
//! match planner.plan(query) {
//!     Ok(physical_plan) => {
//!         println!("Plan created with cost: {:?}", physical_plan.estimated_cost);
//!         // Pass physical_plan to Executor...
//!     }
//!     Err(e) => eprintln!("Planning failed: {}", e),
//! }
//! ```

pub mod cost;
mod index_choice;
mod index_range;
mod index_values;
mod pattern_end;
pub mod physical;
pub mod rules;
pub mod stats;

#[cfg(feature = "cypher")]
pub(crate) use index_range::MIN_SELECTIVITY;

use std::sync::Arc;

#[cfg(feature = "observability")]
use tracing;

use crate::core::error::{Error, QueryError, Result, VectorError};
use crate::core::vector::DistanceMetric as VectorMetric;
use crate::core::vector::validation::validate_vector;
use crate::index::vector::{DistanceMetric, HnswConfig};
use crate::storage::CurrentStorage;

use super::builder::Query;
use super::ir::QueryOp;
use super::metric::{exact_metric, index_metric};
use super::plan::{LogicalOp, LogicalPlan, OptionalStep, ScanOp, TemporalContext, UnaryOp};

pub use cost::{Cost, CostModel};
pub use physical::{PhysicalOp, PhysicalPlan, ReadTime};
pub use rules::OptimizationRule;
pub use stats::Statistics;

// ── Planner defaults ─────────────────────────────────────────────────────────

/// Default estimated row count for a full node scan when no statistics are available.
const DEFAULT_SCAN_ESTIMATED_ROWS: usize = 1000;

/// Default estimated row count for a fused property-equality scan.
const DEFAULT_PROPERTY_SCAN_ROWS: usize = 100;

/// Fallback maximum traversal depth when the query specifies unbounded (`Variable`) depth.
const DEFAULT_MAX_TRAVERSAL_DEPTH: usize = 10;

/// The point or valid-time range at which node lookups, label scans and
/// traversals read history, or `None` for the current state.
///
/// `to_logical_plan` has already set a missing dimension to "now" (see
/// `TemporalContext::pin_missing_to_now`).
///
/// # Errors
///
/// Returns `UnsupportedFeature` for a transaction-time range
/// (`FOR SYSTEM_TIME BETWEEN`, reachable through the SQL:2011 parser and
/// `QueryBuilder`). It has no lowering, and the current state would be a wrong
/// answer.
fn read_time(temporal: Option<&TemporalContext>) -> Result<Option<ReadTime>> {
    let Some(ctx) = temporal else {
        return Ok(None);
    };
    if let Some((valid_time, transaction_time)) = ctx.as_of_tuple() {
        return Ok(Some(ReadTime::At {
            valid_time,
            transaction_time,
        }));
    }
    if let Some(valid_range) = ctx.valid_time_between {
        return Ok(Some(ReadTime::During {
            valid_range,
            transaction_time: ctx
                .transaction_time_as_of
                .unwrap_or_else(crate::core::temporal::time::now),
        }));
    }
    if ctx.transaction_time_between.is_some() {
        return Err(Error::Query(QueryError::UnsupportedFeature {
            feature: "transaction-time range (FOR SYSTEM_TIME BETWEEN) is not supported; use \
                      AS OF SYSTEM_TIME for a point-in-time transaction-time query"
                .to_string(),
        }));
    }
    Ok(None)
}

/// Resolve the effective maximum traversal depth for a [`TraversalDepth`],
/// clamping the unbounded upper cases to [`DEFAULT_MAX_TRAVERSAL_DEPTH`].
///
/// Both `Variable` (`*`) and the `*N..` / `Min` form (which the converter
/// models as `Range { min, max: usize::MAX }`) are unbounded above and must be
/// capped so BFS terminates; finite bounds (`Exact`, `Max`, closed `Range`)
/// pass through unchanged. Configurable caps are a noted follow-up.
fn cap_traversal_depth(depth: &super::ir::TraversalDepth) -> usize {
    match depth.max_depth() {
        Some(max) if max == usize::MAX => DEFAULT_MAX_TRAVERSAL_DEPTH,
        Some(max) => max,
        None => DEFAULT_MAX_TRAVERSAL_DEPTH,
    }
}

/// Default `top_k` for vector re-rank when the caller does not provide one.
const DEFAULT_VECTOR_TOP_K: usize = 10;

/// The property an operator reads its embedding from when the query names none.
pub(crate) const DEFAULT_EMBEDDING_PROPERTY: &str = "embedding";

/// Query planner that transforms queries into executable physical plans.
///
/// The planner is responsible for:
/// - converting the high-level `Query` IR into a `LogicalPlan`
/// - applying optimization rules to the `LogicalPlan`
/// - selecting the most efficient `PhysicalPlan` based on a cost model
pub struct QueryPlanner {
    /// Statistics for cardinality estimation (e.g., node counts, property histograms).
    stats: Arc<Statistics>,
    /// Cost model used to compare different execution plans.
    cost_model: CostModel,
    /// Ordered list of optimization rules to apply.
    rules: Vec<Box<dyn OptimizationRule>>,
    /// Reference to current storage, used to validate index existence during planning.
    storage: Arc<CurrentStorage>,
}

impl QueryPlanner {
    /// Create a new query planner with the given statistics and storage.
    ///
    /// The storage reference is used to validate that required indexes exist during
    /// query planning, providing earlier and more informative error messages.
    #[must_use]
    pub fn new(stats: Arc<Statistics>, storage: Arc<CurrentStorage>) -> Self {
        QueryPlanner {
            stats,
            cost_model: CostModel::default(),
            rules: rules::default_rules(),
            storage,
        }
    }

    /// Create a planner with custom cost model.
    ///
    /// The cost model is used to estimate the cost of different execution plans,
    /// enabling the planner to choose the most efficient strategy.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use std::sync::Arc;
    /// # use aletheiadb::query::planner::{QueryPlanner, Statistics, CostModel};
    /// # use aletheiadb::storage::CurrentStorage;
    /// let storage = Arc::new(CurrentStorage::new());
    /// let stats = Arc::new(Statistics::default());
    /// let custom_cost = CostModel::default();
    ///
    /// let planner = QueryPlanner::new(stats, storage)
    ///     .with_cost_model(custom_cost);
    /// ```
    #[must_use]
    pub fn with_cost_model(mut self, cost_model: CostModel) -> Self {
        self.cost_model = cost_model;
        self
    }

    /// Create a planner with custom optimization rules.
    ///
    /// Optimization rules are applied to the logical plan before physical planning.
    /// They can simplify the query, push down filters, or reorder operations.
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use std::sync::Arc;
    /// # use aletheiadb::query::planner::{QueryPlanner, Statistics, OptimizationRule};
    /// # use aletheiadb::storage::CurrentStorage;
    /// let storage = Arc::new(CurrentStorage::new());
    /// let stats = Arc::new(Statistics::default());
    /// let custom_rules: Vec<Box<dyn OptimizationRule>> = vec![];
    ///
    /// let planner = QueryPlanner::new(stats, storage)
    ///     .with_rules(custom_rules);
    /// ```
    #[must_use]
    pub fn with_rules(mut self, rules: Vec<Box<dyn OptimizationRule>>) -> Self {
        self.rules = rules;
        self
    }

    /// Plan a query, returning an executable physical plan.
    ///
    /// This method orchestrates the entire planning process:
    /// 1. **Logical Planning**: Converts the `Query` IR into a `LogicalPlan`.
    /// 2. **Optimization**: Applies registered `OptimizationRule`s to improve the plan.
    /// 3. **Physical Planning**: Converts the optimized logical plan into a `PhysicalPlan`.
    ///
    /// # Example
    ///
    /// ```rust
    /// use std::sync::Arc;
    /// use aletheiadb::query::planner::{QueryPlanner, Statistics};
    /// use aletheiadb::storage::CurrentStorage;
    /// use aletheiadb::query::builder::QueryBuilder;
    /// use aletheiadb::core::NodeId;
    ///
    /// // 1. Setup dependencies
    /// let storage = Arc::new(CurrentStorage::new());
    /// let stats = Arc::new(Statistics::default());
    /// let planner = QueryPlanner::new(stats, storage);
    ///
    /// // 2. Build a query
    /// let query = QueryBuilder::new()
    ///     .start(NodeId::new(1).unwrap())
    ///     .traverse("KNOWS")
    ///     .filter(aletheiadb::query::ir::Predicate::eq("name", "Alice"))
    ///     .build();
    ///
    /// // 3. Plan the query
    /// match planner.plan(query) {
    ///     Ok(physical_plan) => {
    ///         println!("Plan created with cost: {:?}", physical_plan.estimated_cost);
    ///         // Pass physical_plan to Executor...
    ///     }
    ///     Err(e) => eprintln!("Planning failed: {}", e),
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The query is invalid (e.g., empty, syntax error).
    /// - A required index is missing (e.g., vector search without enabled index).
    /// - The query has an invalid time range (`Error::Temporal`, Issue #3961).
    /// - An internal planning error occurs.
    pub fn plan(&self, query: Query) -> Result<PhysicalPlan> {
        if let Some(e) = query.time_range_error {
            return Err(Error::Temporal(e));
        }

        // 1. Convert query to logical plan
        let logical = self.to_logical_plan(&query)?;

        // 2. Apply optimization rules
        let optimized = self.optimize(logical)?;

        // 3. Generate physical plan
        let physical = self.to_physical_plan(&optimized)?;

        Ok(physical)
    }

    /// Convert a Query to a LogicalPlan
    fn to_logical_plan(&self, query: &Query) -> Result<LogicalPlan> {
        if query.ops.is_empty() {
            return Err(Error::Query(QueryError::SyntaxError {
                message: "Query has no operations".to_string(),
            }));
        }

        // Build the logical plan tree from operations
        let mut current: Option<LogicalOp> = None;

        for op in &query.ops {
            current = Some(self.apply_query_op(current, op)?);
        }

        let root = current.ok_or_else(|| {
            Error::Query(QueryError::SyntaxError {
                message: "Empty query".to_string(),
            })
        })?;

        let mut plan = LogicalPlan::new(root);

        if let Some(ref temporal) = query.temporal_context {
            plan = plan.with_temporal_context(temporal.clone().pin_missing_to_now());
        }

        plan = plan.with_hints(query.hints.clone());

        Ok(plan)
    }

    /// Apply a QueryOp to the current logical plan
    fn apply_query_op(&self, current: Option<LogicalOp>, op: &QueryOp) -> Result<LogicalOp> {
        // Optional (OPTIONAL MATCH) can appear both in source position (as a
        // leading clause with its own scan) and as a per-row apply operator.
        if let QueryOp::Optional { ops } = op {
            let source_position = current.is_none();
            let steps = self.convert_optional_steps(ops, source_position)?;
            let input = current.unwrap_or(LogicalOp::Empty);
            return Ok(LogicalOp::unary(UnaryOp::OptionalApply { steps }, input));
        }

        // Check if it is a source operation (starts a new pipeline)
        if let Some(mut source_op) = self.apply_source_op(op)? {
            // A vector search right after a label scan searches that label
            // (Issue #4168).
            if let LogicalOp::Scan(ScanOp::VectorSearch { label_filter, .. }) = &mut source_op
                && let Some(LogicalOp::Scan(ScanOp::NodeScan { label, .. })) = current
            {
                *label_filter = label;
            }
            return Ok(source_op);
        }

        // If not a source op, we must have a current input
        let input = current.ok_or_else(|| self.missing_source_error(op))?;

        self.apply_unary_op(input, op)
    }

    /// Convert the sub-operations of a [`QueryOp::Optional`] into
    /// [`OptionalStep`]s for the logical plan.
    ///
    /// In source position (a leading `OPTIONAL MATCH`) the first sub-op must
    /// be a `ScanNodes` source; otherwise only traversals and filters are
    /// allowed.
    fn convert_optional_steps(
        &self,
        ops: &[QueryOp],
        source_position: bool,
    ) -> Result<Vec<OptionalStep>> {
        let mut steps = Vec::with_capacity(ops.len());
        for (i, op) in ops.iter().enumerate() {
            let step = match op {
                QueryOp::ScanNodes { label } if source_position && i == 0 => OptionalStep::Scan {
                    label: label.clone(),
                },
                QueryOp::TraverseOut { label, depth } => OptionalStep::Traverse {
                    direction: super::ir::Direction::Outgoing,
                    labels: label.iter().cloned().collect(),
                    depth: *depth,
                },
                QueryOp::TraverseIn { label, depth } => OptionalStep::Traverse {
                    direction: super::ir::Direction::Incoming,
                    labels: label.iter().cloned().collect(),
                    depth: *depth,
                },
                QueryOp::TraverseBoth { label, depth } => OptionalStep::Traverse {
                    direction: super::ir::Direction::Both,
                    labels: label.iter().cloned().collect(),
                    depth: *depth,
                },
                QueryOp::TraverseAnyOf {
                    direction,
                    labels,
                    depth,
                } => OptionalStep::Traverse {
                    direction: *direction,
                    labels: labels.clone(),
                    depth: *depth,
                },
                QueryOp::Filter(predicate) => OptionalStep::Filter(predicate.clone()),
                QueryOp::FilterLabel(label) => {
                    OptionalStep::Filter(super::ir::Predicate::HasLabel(label.clone()))
                }
                other => {
                    return Err(Error::Query(QueryError::SyntaxError {
                        message: format!("unsupported operation inside OPTIONAL MATCH: {other:?}"),
                    }));
                }
            };
            steps.push(step);
        }
        if source_position && !matches!(steps.first(), Some(OptionalStep::Scan { .. })) {
            return Err(Error::Query(QueryError::SyntaxError {
                message: "a leading OPTIONAL MATCH must begin with a node scan".to_string(),
            }));
        }
        Ok(steps)
    }

    /// Try to apply a source operation. Returns Ok(Some(op)) if successful,
    /// Ok(None) if it's not a source operation.
    fn apply_source_op(&self, op: &QueryOp) -> Result<Option<LogicalOp>> {
        match op {
            QueryOp::StartNode(id) => Ok(Some(LogicalOp::Scan(ScanOp::NodeLookup(vec![*id])))),

            QueryOp::StartNodes(ids) => Ok(Some(LogicalOp::Scan(ScanOp::NodeLookup(ids.clone())))),

            QueryOp::ScanNodes { label } => Ok(Some(LogicalOp::Scan(ScanOp::NodeScan {
                label: label.clone(),
                estimated_rows: None,
            }))),

            QueryOp::ScanEdges { edge_type } => Ok(Some(LogicalOp::Scan(ScanOp::EdgeScan {
                edge_type: edge_type.clone(),
                estimated_rows: None,
            }))),

            QueryOp::VectorSearch {
                embedding,
                k,
                metric,
                property_key,
            } => Ok(Some(LogicalOp::Scan(ScanOp::VectorSearch {
                embedding: embedding.clone(),
                k: *k,
                label_filter: None,
                metric: *metric,
                property_key: property_key.clone(),
            }))),

            QueryOp::SimilarTo {
                source_node,
                k,
                property_key,
                label_filter,
            } => {
                // SimilarTo is a scan operation that looks up a node, extracts its embedding,
                // and performs k-NN search - all handled by the executor
                Ok(Some(LogicalOp::Scan(ScanOp::SimilarToNode {
                    source_node: *source_node,
                    property_key: property_key
                        .as_deref()
                        .unwrap_or(DEFAULT_EMBEDDING_PROPERTY)
                        .to_string(),
                    k: *k,
                    label_filter: label_filter.clone(),
                })))
            }

            _ => Ok(None),
        }
    }

    /// Apply a unary operation to an input logical op.
    fn apply_unary_op(&self, input: LogicalOp, op: &QueryOp) -> Result<LogicalOp> {
        match op {
            // Graph operations
            QueryOp::TraverseOut { label, depth } => Ok(LogicalOp::unary(
                UnaryOp::Traverse {
                    direction: super::ir::Direction::Outgoing,
                    labels: label.iter().cloned().collect(),
                    depth: *depth,
                },
                input,
            )),

            QueryOp::TraverseIn { label, depth } => Ok(LogicalOp::unary(
                UnaryOp::Traverse {
                    direction: super::ir::Direction::Incoming,
                    labels: label.iter().cloned().collect(),
                    depth: *depth,
                },
                input,
            )),

            QueryOp::TraverseBoth { label, depth } => Ok(LogicalOp::unary(
                UnaryOp::Traverse {
                    direction: super::ir::Direction::Both,
                    labels: label.iter().cloned().collect(),
                    depth: *depth,
                },
                input,
            )),

            QueryOp::TraverseAnyOf {
                direction,
                labels,
                depth,
            } => Ok(LogicalOp::unary(
                UnaryOp::Traverse {
                    direction: *direction,
                    labels: labels.clone(),
                    depth: *depth,
                },
                input,
            )),

            // Vector operations
            QueryOp::RankBySimilarity {
                embedding,
                top_k,
                property_key,
                metric,
                threshold,
                score_alias,
            } => Ok(LogicalOp::unary(
                UnaryOp::VectorRank {
                    embedding: embedding.clone(),
                    top_k: *top_k,
                    property_key: property_key.clone(),
                    metric: *metric,
                    threshold: *threshold,
                    score_alias: score_alias.clone(),
                },
                input,
            )),

            QueryOp::ScoreBySimilarity {
                embedding,
                property_key,
                metric,
                score_alias,
            } => Ok(LogicalOp::unary(
                UnaryOp::VectorScore {
                    embedding: embedding.clone(),
                    property_key: property_key.clone(),
                    metric: *metric,
                    score_alias: score_alias.clone(),
                },
                input,
            )),

            // Filter operations
            QueryOp::Filter(predicate) => {
                Ok(LogicalOp::unary(UnaryOp::Filter(predicate.clone()), input))
            }

            QueryOp::FilterLabel(label) => Ok(LogicalOp::unary(
                UnaryOp::Filter(super::ir::Predicate::HasLabel(label.clone())),
                input,
            )),

            QueryOp::Limit(n) => Ok(LogicalOp::unary(UnaryOp::Limit(*n), input)),

            QueryOp::Skip(n) => Ok(LogicalOp::unary(UnaryOp::Skip(*n), input)),

            // Aggregation operations
            QueryOp::Count => Ok(LogicalOp::unary(UnaryOp::Count, input)),

            QueryOp::Aggregate {
                group_keys,
                aggregates,
            } => Ok(LogicalOp::unary(
                UnaryOp::Aggregate {
                    group_keys: group_keys.clone(),
                    aggregates: aggregates.clone(),
                },
                input,
            )),

            QueryOp::TemporalWindowAggregate(spec) => Ok(LogicalOp::unary(
                UnaryOp::TemporalWindowAggregate(spec.clone()),
                input,
            )),

            QueryOp::TemporalAlign(spec) => Ok(LogicalOp::unary(
                UnaryOp::TemporalAlign(spec.clone()),
                input,
            )),

            QueryOp::Distinct => Ok(LogicalOp::unary(UnaryOp::Distinct, input)),

            QueryOp::Project(props) => Ok(LogicalOp::unary(UnaryOp::Project(props.clone()), input)),

            QueryOp::ProjectProvenance(projection) => Ok(LogicalOp::unary(
                UnaryOp::ProjectProvenance(projection.clone()),
                input,
            )),

            QueryOp::Variables(op) => Ok(LogicalOp::unary(UnaryOp::Variables(op.clone()), input)),

            QueryOp::Sort { key, descending } => Ok(LogicalOp::unary(
                UnaryOp::Sort {
                    key: key.clone(),
                    descending: *descending,
                },
                input,
            )),

            QueryOp::GetEdges { direction: _ } => {
                // Handle get edges - for now, just pass through
                Ok(input)
            }

            // Temporal operations are handled at plan level, not as operators
            QueryOp::AsOf { .. } | QueryOp::Between { .. } | QueryOp::TrackChanges { .. } => {
                // Pass through the input unchanged (original behavior)
                Ok(input)
            }

            // Should have been handled by apply_source_op
            _ => Err(Error::Query(QueryError::SyntaxError {
                message: format!("Unexpected source operation in unary context: {op:?}"),
            })),
        }
    }

    /// Generate an appropriate error message for missing source.
    fn missing_source_error(&self, op: &QueryOp) -> Error {
        let op_name = match op {
            QueryOp::TraverseOut { .. }
            | QueryOp::TraverseIn { .. }
            | QueryOp::TraverseBoth { .. }
            | QueryOp::TraverseAnyOf { .. } => "Traverse",
            QueryOp::Filter(_) => "Filter",
            QueryOp::FilterLabel(_) => "FilterLabel",
            QueryOp::Limit(_) => "Limit",
            QueryOp::Skip(_) => "Skip",
            QueryOp::Count => "Count",
            QueryOp::Aggregate { .. } => "Aggregate",
            QueryOp::TemporalWindowAggregate(_) => "TemporalWindowAggregate",
            QueryOp::TemporalAlign(_) => "TemporalAlign",
            QueryOp::Distinct => "Distinct",
            QueryOp::Project(_) => "Project",
            QueryOp::ProjectProvenance(_) => "ProjectProvenance",
            QueryOp::Variables(_) => "Variables",
            QueryOp::Sort { .. } => "Sort",
            QueryOp::RankBySimilarity { .. } => "RankBySimilarity",
            QueryOp::ScoreBySimilarity { .. } => "ScoreBySimilarity",
            QueryOp::GetEdges { .. } => "GetEdges",
            _ => "Operation",
        };

        Error::Query(QueryError::SyntaxError {
            message: format!("{op_name} requires a source"),
        })
    }

    /// Apply optimization rules iteratively until no more changes
    fn optimize(&self, plan: LogicalPlan) -> Result<LogicalPlan> {
        let mut current = plan;
        let mut changed = true;
        let mut iterations = 0;
        const MAX_ITERATIONS: usize = 100;

        while changed && iterations < MAX_ITERATIONS {
            changed = false;
            for rule in &self.rules {
                if let Some(optimized) = rule.apply(&current, &self.stats)? {
                    current = optimized;
                    changed = true;
                }
            }
            iterations += 1;
        }

        // Warn if optimization didn't converge - may indicate cyclic rules
        if iterations >= MAX_ITERATIONS && changed {
            #[cfg(feature = "observability")]
            tracing::warn!(
                "Query optimization reached maximum iterations ({}), \
                 optimization may be incomplete - check for cyclic rules",
                MAX_ITERATIONS
            );
        }

        Ok(current)
    }

    /// Convert logical plan to physical plan
    fn to_physical_plan(&self, logical: &LogicalPlan) -> Result<PhysicalPlan> {
        let mut physical_op = self.to_physical_op(&logical.root, &logical.temporal_context)?;
        if self.storage.has_ordered_property_indexes() {
            index_range::use_index_order(&self.storage, &mut physical_op);
        }
        index_range::keep_early_limits(&self.storage, &mut physical_op);
        pattern_end::start_from_a_later_node(&self.storage, &mut physical_op);
        let cost = self.cost_model.estimate(&physical_op, &self.stats);

        Ok(PhysicalPlan {
            root: physical_op,
            estimated_cost: cost,
            temporal_context: logical.temporal_context.clone(),
            parallel: logical.hints.parallel,
            include_provenance: logical.hints.include_provenance,
        })
    }

    /// Convert a logical operator to a physical operator
    fn to_physical_op(
        &self,
        logical: &LogicalOp,
        temporal: &Option<TemporalContext>,
    ) -> Result<PhysicalOp> {
        match logical {
            LogicalOp::Scan(scan) => self.scan_to_physical(scan, temporal),

            LogicalOp::Unary { op, input } => {
                // Fold a chain of consecutive Sort ops (from a multi-key
                // `ORDER BY a, b, c`) into ONE multi-key PhysicalOp::Sort so the
                // FIRST-emitted key is primary. Emitting one stable Sort per key
                // would otherwise invert precedence (the last-applied stable
                // sort dominates). Fixes both Cypher and AQL (Issue #558).
                if matches!(op, UnaryOp::Sort { .. }) {
                    return self.fold_sort_chain(logical, temporal);
                }
                if let Some(ranged) = self.index_scan(op, input, temporal)? {
                    return Ok(ranged);
                }
                if let Some(fused) = self.reselect_fused_scan(op, input, temporal)? {
                    return Ok(fused);
                }
                let physical_input = self.to_physical_op(input, temporal)?;
                self.unary_to_physical(op, physical_input, temporal)
            }

            LogicalOp::Binary { op, left, right } => {
                let physical_left = self.to_physical_op(left, temporal)?;
                let physical_right = self.to_physical_op(right, temporal)?;
                self.binary_to_physical(op, physical_left, physical_right)
            }

            LogicalOp::Empty => Ok(PhysicalOp::Empty),
        }
    }

    /// Fold a chain of consecutive [`UnaryOp::Sort`] operators into a single
    /// multi-key [`PhysicalOp::Sort`].
    ///
    /// The logical chain nests outermost = last-emitted `ORDER BY` key,
    /// innermost = first-emitted key. openCypher wants the first key to be
    /// primary, so we collect from the outside in, then reverse: the resulting
    /// `keys` vector is in precedence order (first = primary). The base (first
    /// non-Sort operator) is converted once.
    fn fold_sort_chain(
        &self,
        logical: &LogicalOp,
        temporal: &Option<TemporalContext>,
    ) -> Result<PhysicalOp> {
        use super::plan::SortKey;

        let mut keys: Vec<(SortKey, bool)> = Vec::new();
        let mut cursor = logical;
        let base = loop {
            match cursor {
                LogicalOp::Unary {
                    op: UnaryOp::Sort { key, descending },
                    input,
                } => {
                    keys.push((key.clone(), *descending));
                    cursor = input;
                }
                other => break other,
            }
        };

        let physical_input = self.to_physical_op(base, temporal)?;
        // Reverse so the first-emitted (innermost) key becomes primary.
        keys.reverse();

        Ok(PhysicalOp::Sort {
            input: Box::new(physical_input),
            keys,
        })
    }

    /// Helper to validate vector index existence
    fn validate_vector_index(&self, property_key: Option<&str>) -> Result<String> {
        let effective_property = property_key
            .unwrap_or(DEFAULT_EMBEDDING_PROPERTY)
            .to_string();

        if !self.storage.has_vector_index(&effective_property) {
            return Err(Error::Query(QueryError::IndexNotFound {
                index_type: "vector".to_string(),
                property_name: effective_property.clone(),
                hint: Some(format!(
                    "Call db.vector_index(\"{effective_property}\").hnsw(...).enable() first"
                )),
            }));
        }
        Ok(effective_property)
    }

    /// Config of the index a vector search on `property` reads: the temporal
    /// vector index for an `AS OF` search, else the current one.
    fn search_index_config(&self, property: &str, as_of: bool) -> Option<HnswConfig> {
        if as_of {
            self.storage
                .get_temporal_vector_config_for(property)
                .and_then(|config| config.hnsw_config)
        } else {
            self.storage.vector_index_config(property)
        }
    }

    /// Metric for a rank that names none: the metric of the property's index.
    ///
    /// # Errors
    ///
    /// Returns `UnsupportedFeature` when the index has a metric that the rank
    /// cannot compute. Another metric would give a wrong order.
    fn index_rank_metric(&self, property: &str) -> Result<VectorMetric> {
        let metric = self
            .storage
            .vector_index_config(property)
            .and_then(|config| index_metric(&config));
        metric.and_then(exact_metric).ok_or_else(|| {
            let name = metric.map_or_else(|| "a custom metric".to_string(), |m| format!("{m:?}"));
            Error::Query(QueryError::UnsupportedFeature {
                feature: format!(
                    "ranking by the metric of the vector index on '{property}' ({name}); name \
                     cosine, euclidean or dot product in the query"
                ),
            })
        })
    }

    /// Lower a vector search that the index cannot answer: the index has
    /// another metric, or the search is `AS OF` a time within one label.
    ///
    /// An HNSW index finds neighbors for its own metric only, so a re-score of
    /// its candidates can miss the nearest ones. The temporal vector index does
    /// not know labels. The search scans the nodes and scores each one instead.
    fn exact_vector_search(
        &self,
        scan: &ScanOp,
        metric: Option<DistanceMetric>,
        config: &HnswConfig,
        property_key: String,
        temporal: &Option<TemporalContext>,
    ) -> Result<PhysicalOp> {
        let ScanOp::VectorSearch {
            embedding,
            k,
            label_filter,
            ..
        } = scan
        else {
            return Err(Error::Query(QueryError::ExecutionError {
                message: "exact vector search needs a vector search".to_string(),
            }));
        };
        let Some(metric) = metric.and_then(exact_metric) else {
            let name = metric.map_or_else(|| "custom metric".to_string(), |m| format!("{m:?}"));
            return Err(Error::Query(QueryError::UnsupportedFeature {
                feature: format!(
                    "{name} search on '{property_key}', which its vector index cannot answer; \
                     exact search supports cosine, euclidean and dot product"
                ),
            }));
        };
        // The checks the index makes on a query vector.
        validate_vector(embedding)?;
        if embedding.len() != config.dimensions {
            return Err(Error::Vector(VectorError::DimensionMismatch {
                expected: config.dimensions,
                actual: embedding.len(),
            }));
        }
        let input = self.scan_to_physical(
            &ScanOp::NodeScan {
                label: label_filter.clone(),
                estimated_rows: Some(self.storage.node_count()),
            },
            temporal,
        )?;
        Ok(PhysicalOp::ExactVectorSearch {
            input: Box::new(input),
            embedding: embedding.clone(),
            k: *k,
            property_key,
            metric,
        })
    }

    /// Convert a scan operation to physical
    ///
    /// # Index Validation
    ///
    /// This function validates that required indexes exist before generating physical
    /// operations. If a vector index is required but not enabled, it returns an
    /// `IndexNotFound` error with a helpful hint on how to enable the index.
    fn scan_to_physical(
        &self,
        scan: &ScanOp,
        temporal: &Option<TemporalContext>,
    ) -> Result<PhysicalOp> {
        match scan {
            ScanOp::NodeLookup(ids) => Ok(match read_time(temporal.as_ref())? {
                None => PhysicalOp::NodeLookup {
                    node_ids: ids.clone(),
                },
                Some(ReadTime::At {
                    valid_time,
                    transaction_time,
                }) => PhysicalOp::TemporalNodeLookup {
                    node_ids: ids.clone(),
                    valid_time,
                    transaction_time,
                    use_batch: self.cost_model.should_use_batch_temporal_lookup(ids.len()),
                },
                Some(ReadTime::During {
                    valid_range,
                    transaction_time,
                }) => PhysicalOp::TemporalNodeRangeLookup {
                    node_ids: ids.clone(),
                    valid_range,
                    transaction_time,
                },
            }),

            // Bi-temporal label scans (Issues #550/#551/#552). A label scan
            // under a temporal context must reconstruct history instead of
            // reading current storage -- otherwise
            // `MATCH (n:Label) AS OF T RETURN n` silently returns present-day
            // data.
            ScanOp::NodeScan {
                label,
                estimated_rows,
            } => Ok(match read_time(temporal.as_ref())? {
                None => PhysicalOp::NodeScan {
                    label: label.clone(),
                    estimated_rows: estimated_rows.unwrap_or(DEFAULT_SCAN_ESTIMATED_ROWS),
                },
                Some(ReadTime::At {
                    valid_time,
                    transaction_time,
                }) => PhysicalOp::TemporalNodeScan {
                    label: label.clone(),
                    valid_time,
                    transaction_time,
                },
                // Every version whose valid interval overlaps the range.
                Some(ReadTime::During {
                    valid_range,
                    transaction_time,
                }) => PhysicalOp::TemporalNodeRangeScan {
                    label: label.clone(),
                    valid_from: valid_range.start(),
                    valid_to: valid_range.end(),
                    transaction_time,
                },
            }),

            ScanOp::EdgeScan {
                edge_type,
                estimated_rows,
            } => Ok(match read_time(temporal.as_ref())? {
                None => PhysicalOp::EdgeScan {
                    edge_type: edge_type.clone(),
                    estimated_rows: estimated_rows.unwrap_or(DEFAULT_SCAN_ESTIMATED_ROWS),
                },
                Some(read_time) => PhysicalOp::TemporalEdgeScan {
                    edge_type: edge_type.clone(),
                    read_time,
                },
            }),

            ScanOp::VectorSearch {
                embedding,
                k,
                label_filter,
                metric,
                property_key,
            } => {
                let property = self.validate_vector_index(property_key.as_deref())?;
                let as_of = temporal.as_ref().and_then(|ctx| ctx.as_of_tuple());

                if let Some(metric) = *metric
                    && let Some(config) = self.search_index_config(&property, as_of.is_some())
                    && index_metric(&config) != Some(metric)
                {
                    return self.exact_vector_search(
                        scan,
                        Some(metric),
                        &config,
                        property,
                        temporal,
                    );
                }

                // The temporal vector index would count nodes of other labels
                // toward `k`.
                if label_filter.is_some()
                    && as_of.is_some()
                    && let Some(config) = self
                        .search_index_config(&property, true)
                        .or_else(|| self.search_index_config(&property, false))
                {
                    let metric = metric.or_else(|| index_metric(&config));
                    return self.exact_vector_search(scan, metric, &config, property, temporal);
                }

                if let Some((_, tx_time)) = as_of {
                    return Ok(PhysicalOp::TemporalVectorSearch {
                        embedding: embedding.clone(),
                        k: *k,
                        timestamp: tx_time,
                        property_key: property_key.clone(),
                    });
                }
                Ok(PhysicalOp::HnswSearch {
                    embedding: embedding.clone(),
                    k: *k,
                    label_filter: label_filter.clone(),
                    property_key: Some(property),
                })
            }

            ScanOp::TemporalNodeLookup {
                node_ids,
                valid_time,
                transaction_time,
            } => {
                let use_batch = self
                    .cost_model
                    .should_use_batch_temporal_lookup(node_ids.len());
                Ok(PhysicalOp::TemporalNodeLookup {
                    node_ids: node_ids.clone(),
                    valid_time: *valid_time,
                    transaction_time: *transaction_time,
                    use_batch,
                })
            }

            ScanOp::TemporalVectorSearch {
                embedding,
                k,
                timestamp,
                property_key,
            } => {
                self.validate_vector_index(property_key.as_deref())?;

                Ok(PhysicalOp::TemporalVectorSearch {
                    embedding: embedding.clone(),
                    k: *k,
                    timestamp: *timestamp,
                    property_key: property_key.clone(),
                })
            }
            ScanOp::SimilarToNode {
                source_node,
                property_key,
                k,
                label_filter,
            } => {
                self.validate_vector_index(Some(property_key))?;

                Ok(PhysicalOp::SimilarToNode {
                    source_node: *source_node,
                    property_key: property_key.clone(),
                    k: *k,
                    label_filter: label_filter.clone(),
                })
            }

            ScanOp::PropertyScan { label, key, value } => Ok(PhysicalOp::PropertyScan {
                label: label.clone(),
                key: key.clone(),
                value: value.clone(),
                // Property scans are selective - assume a small fraction of label's rows
                estimated_rows: DEFAULT_PROPERTY_SCAN_ROWS,
            }),
        }
    }

    /// Read a filtered label scan or equality scan through a property index, if
    /// one answers a range (see [`index_range`]) or a list of values (see
    /// [`index_values`]) of the `WHERE` with fewer rows.
    fn index_scan(
        &self,
        op: &UnaryOp,
        input: &LogicalOp,
        temporal: &Option<TemporalContext>,
    ) -> Result<Option<PhysicalOp>> {
        let UnaryOp::Filter(predicate) = op else {
            return Ok(None);
        };
        let (label, equality) = match input {
            LogicalOp::Scan(ScanOp::NodeScan {
                label: Some(label), ..
            }) => (label, None),
            LogicalOp::Scan(ScanOp::PropertyScan { label, key, value }) => {
                (label, Some((key, value)))
            }
            _ => return Ok(None),
        };
        // The indexes hold current values only.
        if read_time(temporal.as_ref())?.is_some() {
            return Ok(None);
        }
        // The best equality of the `WHERE`, and what its index returns.
        let equality_rows = equality.and_then(|first| {
            std::iter::once(first)
                .chain(index_choice::equalities(predicate))
                .filter_map(|(key, value)| self.indexed_rows(label, key, value))
                .min()
        });

        let range = if !self.storage.has_ordered_property_indexes() {
            None
        } else if equality.is_some() {
            index_range::range_for_equality_scan(&self.storage, label, predicate, equality_rows)
        } else {
            index_range::range_for_label_scan(&self.storage, label, predicate)
        };
        let below = range
            .as_ref()
            .map(|range| range.rows)
            .or(equality_rows)
            .unwrap_or_else(|| {
                let nodes = self.storage.label_node_count(label);
                match equality {
                    Some(_) => nodes / index_range::MIN_SELECTIVITY,
                    None => nodes,
                }
            });
        let scan = if let Some(choice) =
            index_values::best_value_list(&self.storage, label, predicate, below)
        {
            PhysicalOp::PropertyValuesScan {
                label: label.clone(),
                key: choice.key,
                values: choice.values,
                estimated_rows: choice.rows,
            }
        } else if let Some(choice) = range {
            PhysicalOp::PropertyRangeScan {
                label: label.clone(),
                key: choice.key,
                range: choice.range,
                estimated_rows: choice.rows,
            }
        } else {
            return Ok(None);
        };
        Ok(Some(PhysicalOp::Filter {
            input: Box::new(scan),
            // The index scan does not check the equality.
            predicate: match equality {
                Some((key, value)) => index_choice::with_equality(key, value, predicate),
                None => predicate.clone(),
            },
        }))
    }

    /// How many nodes the equality index returns for `key = value`, or `None`
    /// if no index answers it.
    fn indexed_rows(
        &self,
        label: &str,
        key: &str,
        value: &super::ir::PredicateValue,
    ) -> Option<usize> {
        self.storage.indexed_property_match_count(
            label,
            key,
            &crate::query::executor::iterators::predicate_to_property_value(value),
        )
    }

    /// Re-pick the equality a fused `PropertyScan` answers, by what the
    /// equality indexes hold (see [`index_choice`]).
    ///
    /// `FilterScanFusion` fuses the first equality of a `WHERE`; when a later
    /// one has an index that returns fewer rows (or the first has no index at
    /// all), the scan answers that one instead and the first moves into the
    /// filter. Returns `None` for any other shape, or when the fused equality
    /// is already the cheapest.
    fn reselect_fused_scan(
        &self,
        op: &UnaryOp,
        input: &LogicalOp,
        temporal: &Option<TemporalContext>,
    ) -> Result<Option<PhysicalOp>> {
        let (
            UnaryOp::Filter(predicate),
            LogicalOp::Scan(ScanOp::PropertyScan { label, key, value }),
        ) = (op, input)
        else {
            return Ok(None);
        };
        let Some(choice) =
            index_choice::reselect_scan_conjunct(key, value, predicate, |key, value| {
                self.indexed_rows(label, key, value)
            })
        else {
            return Ok(None);
        };
        let scan = self.scan_to_physical(
            &ScanOp::PropertyScan {
                label: label.clone(),
                key: choice.key,
                value: choice.value,
            },
            temporal,
        )?;
        Ok(Some(PhysicalOp::Filter {
            input: Box::new(scan),
            predicate: choice.predicate,
        }))
    }

    /// Convert a unary operation to physical
    fn unary_to_physical(
        &self,
        op: &UnaryOp,
        input: PhysicalOp,
        temporal: &Option<TemporalContext>,
    ) -> Result<PhysicalOp> {
        match op {
            UnaryOp::Filter(predicate) => Ok(PhysicalOp::Filter {
                input: Box::new(input),
                predicate: predicate.clone(),
            }),

            UnaryOp::Limit(n) => Ok(PhysicalOp::Limit {
                input: Box::new(input),
                count: *n,
                offset: 0,
            }),

            UnaryOp::Skip(n) => {
                // Skip is implemented as Limit with offset
                // We need to know the total to implement properly
                // For now, wrap with a marker
                Ok(PhysicalOp::Limit {
                    input: Box::new(input),
                    count: usize::MAX,
                    offset: *n,
                })
            }

            UnaryOp::Traverse {
                direction,
                labels,
                depth,
            } => {
                let temporal_ctx = read_time(temporal.as_ref())?;
                Ok(PhysicalOp::IndexedTraversal {
                    input: Box::new(input),
                    direction: *direction,
                    labels: labels.clone(),
                    min_depth: depth.min_depth(),
                    depth: cap_traversal_depth(depth),
                    temporal_context: temporal_ctx,
                })
            }

            UnaryOp::VectorRank {
                embedding,
                top_k,
                property_key,
                metric,
                threshold,
                score_alias,
            } => {
                let property = self.validate_vector_index(property_key.as_deref())?;
                let metric = match metric {
                    Some(metric) => *metric,
                    None => self.index_rank_metric(&property)?,
                };

                // A pure threshold filter (no explicit top_k) keeps *every*
                // passing row, so leave `k` unbounded rather than clamping to
                // the default top-k; a genuine top_k still bounds the result.
                let k = top_k.unwrap_or(if threshold.is_some() {
                    usize::MAX
                } else {
                    DEFAULT_VECTOR_TOP_K
                });

                Ok(PhysicalOp::VectorRerank {
                    input: Box::new(input),
                    embedding: embedding.clone(),
                    k,
                    property_key: Some(property),
                    metric,
                    threshold: *threshold,
                    score_alias: score_alias.clone(),
                })
            }

            UnaryOp::VectorScore {
                embedding,
                property_key,
                metric,
                score_alias,
            } => Ok(PhysicalOp::VectorScore {
                input: Box::new(input),
                embedding: embedding.clone(),
                property_key: property_key.clone(),
                metric: *metric,
                score_alias: score_alias.clone(),
            }),

            // A lone Sort (not part of a chain intercepted by the fold in
            // `to_physical_op`) lowers to a single-key multi-key Sort.
            UnaryOp::Sort { key, descending } => Ok(PhysicalOp::Sort {
                input: Box::new(input),
                keys: vec![(key.clone(), *descending)],
            }),

            UnaryOp::Project(props) => Ok(PhysicalOp::Project {
                input: Box::new(input),
                properties: props.clone(),
            }),

            UnaryOp::ProjectProvenance(projection) => Ok(PhysicalOp::ProjectProvenance {
                input: Box::new(input),
                projection: projection.clone(),
            }),

            UnaryOp::Variables(op) => Ok(PhysicalOp::Variables {
                input: Box::new(input),
                op: op.clone(),
            }),

            UnaryOp::Distinct => Ok(PhysicalOp::Distinct {
                input: Box::new(input),
            }),

            UnaryOp::Count => Ok(PhysicalOp::Count {
                input: Box::new(input),
            }),

            UnaryOp::Aggregate {
                group_keys,
                aggregates,
            } => Ok(PhysicalOp::Aggregate {
                input: Box::new(input),
                group_keys: group_keys.clone(),
                aggregates: aggregates.clone(),
            }),

            UnaryOp::TemporalTrack { time_range } => Ok(PhysicalOp::TemporalTrack {
                input: Box::new(input),
                time_range: *time_range,
            }),

            UnaryOp::TemporalWindowAggregate(spec) => Ok(PhysicalOp::TemporalWindowAggregate {
                input: Box::new(input),
                spec: spec.clone(),
            }),

            UnaryOp::TemporalAlign(spec) => Ok(PhysicalOp::TemporalAlign {
                input: Box::new(input),
                spec: spec.clone(),
            }),

            UnaryOp::OptionalApply { steps } => {
                // A leading OPTIONAL MATCH has no input rows. Its input is its
                // own node scan, lowered like the scan of a MATCH, so that it
                // honors the temporal clause (Issue #4148).
                let input = match steps.first() {
                    Some(OptionalStep::Scan { label }) => self.scan_to_physical(
                        &ScanOp::NodeScan {
                            label: label.clone(),
                            estimated_rows: None,
                        },
                        temporal,
                    )?,
                    _ => input,
                };
                // Optional hops read the same time as `UnaryOp::Traverse`.
                let temporal_ctx = read_time(temporal.as_ref())?;
                let physical_steps = steps
                    .iter()
                    .map(|step| match step {
                        OptionalStep::Scan { .. } => physical::OptionalPhysicalStep::Scan,
                        OptionalStep::Traverse {
                            direction,
                            labels,
                            depth,
                        } => physical::OptionalPhysicalStep::Traverse {
                            direction: *direction,
                            labels: labels.clone(),
                            min_depth: depth.min_depth(),
                            depth: cap_traversal_depth(depth),
                            temporal_context: temporal_ctx,
                        },
                        OptionalStep::Filter(predicate) => {
                            physical::OptionalPhysicalStep::Filter(predicate.clone())
                        }
                    })
                    .collect();
                Ok(PhysicalOp::OptionalApply {
                    input: Box::new(input),
                    steps: physical_steps,
                })
            }
        }
    }

    /// Convert a binary operation to physical
    fn binary_to_physical(
        &self,
        op: &super::plan::BinaryOp,
        left: PhysicalOp,
        right: PhysicalOp,
    ) -> Result<PhysicalOp> {
        match op {
            super::plan::BinaryOp::Union => Ok(PhysicalOp::Union {
                left: Box::new(left),
                right: Box::new(right),
            }),

            super::plan::BinaryOp::Intersect => Ok(PhysicalOp::Intersect {
                left: Box::new(left),
                right: Box::new(right),
            }),

            super::plan::BinaryOp::Except => Ok(PhysicalOp::Except {
                left: Box::new(left),
                right: Box::new(right),
            }),

            super::plan::BinaryOp::Join {
                left_key,
                right_key,
            } => Ok(PhysicalOp::HashJoin {
                left: Box::new(left),
                right: Box::new(right),
                left_key: left_key.clone(),
                right_key: right_key.clone(),
            }),
        }
    }
}

#[cfg(test)]
mod tests;
