//! Query Executor
//!
//! Executes physical query plans using a pull-based iterator model.
//! The executor transforms physical operators into iterators that
//! lazily produce results.

pub(crate) mod instants;
pub(crate) mod iterators;
// Only the MCP server pages queries.
#[cfg_attr(not(feature = "mcp-server"), allow(dead_code))]
mod page;
#[cfg(not(target_arch = "wasm32"))]
mod parallel;
pub(crate) mod pattern_end;
mod profiling;
mod results;

use parking_lot::RwLock;
use std::sync::Arc;

use crate::core::error::Result;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::namespace::{NamespaceScope, ResolvedScope};
use crate::query::limits::{LimitCounters, QueryResourceLimits};
use crate::query::metric::{exact_metric, index_metric};
use crate::storage::current::CurrentStorage;
use crate::storage::historical::HistoricalStorage;

use super::planner::DEFAULT_EMBEDDING_PROPERTY;
use super::planner::physical::{PhysicalOp, PhysicalPlan, ReadTime};

pub use iterators::EdgeScanIterator;
#[doc(hidden)]
pub use iterators::NodeScanIterator;
pub use iterators::ResourceGuardIterator;
pub use iterators::ResultIterator;
#[doc(hidden)]
pub use iterators::ScanStrategy;
pub use iterators::TemporalNodeScanIterator;
pub use iterators::{
    AggregateIterator, BatchTemporalNodeIterator, CountIterator, DistinctIterator, FilterIterator,
    LimitIterator, ProjectIterator, ProvenanceFilterIterator, SortIterator, TemporalNodeIterator,
    TemporalNodeRangeScanIterator, VectorRerankIterator, VectorResultIterator,
};
pub(crate) use page::{PagePosition, QueryPage, is_splittable};
pub use profiling::{OpProfile, ProfileRegistry, ProfilingIterator};
pub use results::{EntityId, EntityResult, QueryResults, QueryRow};

/// Configuration for query execution.
///
/// # Examples
///
/// ```rust
/// use aletheiadb::query::executor::ExecutionConfig;
///
/// let config = ExecutionConfig {
///     max_buffer_size: 5000,
///     parallel: true,
///     timeout_ms: 1000,
///     ..ExecutionConfig::default()
/// };
/// assert_eq!(config.max_buffer_size, 5000);
/// ```
#[derive(Debug, Clone)]
pub struct ExecutionConfig {
    /// Maximum number of results to buffer before backpressure is applied.
    /// Default is 10,000.
    pub max_buffer_size: usize,
    /// Run the row-by-row part of a large scan on several cores. The rows and
    /// their order do not change. Default is false here; a database sets it
    /// from [`AletheiaDBConfig::query_parallelism`](crate::config::AletheiaDBConfig::query_parallelism).
    pub parallel: bool,
    /// Execution timeout in milliseconds.
    /// 0 means no timeout. Default is 0.
    ///
    /// This is a *legacy*, unenforced field kept for backward compatibility;
    /// it is not read by [`QueryExecutor::execute`]. The enforced per-query
    /// wall-clock budget lives on [`limits`](Self::limits) (Issue #3368
    /// engine lane).
    pub timeout_ms: u64,
    /// Resolved per-query resource limits enforced by a
    /// [`ResourceGuardIterator`](super::executor::ResourceGuardIterator)
    /// wrapped around the result stream (Issue #3368 engine lane). Defaults
    /// to [`QueryResourceLimits::unlimited`], in which case `execute` skips
    /// installing the guard entirely (zero-cost fast path).
    pub limits: QueryResourceLimits,
    /// Optional shared counters incremented when [`limits`](Self::limits)
    /// terminates a query (Issue #3368 engine lane observability). `None`
    /// disables recording.
    pub counters: Option<Arc<LimitCounters>>,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        ExecutionConfig {
            max_buffer_size: 10_000,
            parallel: false,
            timeout_ms: 0,
            limits: QueryResourceLimits::unlimited(),
            counters: None,
        }
    }
}

/// Query executor that runs physical plans against storage.
///
/// The executor converts a `PhysicalPlan` into a pipeline of iterators (`ResultIterator`).
/// It manages access to both `CurrentStorage` (for recent data) and `HistoricalStorage`
/// (for temporal data).
///
/// # Example
///
/// ```rust
/// use std::sync::Arc;
/// use parking_lot::RwLock;
/// use aletheiadb::storage::current::CurrentStorage;
/// use aletheiadb::storage::historical::HistoricalStorage;
/// use aletheiadb::query::{QueryExecutor, PhysicalPlan};
/// use aletheiadb::query::planner::PhysicalOp;
///
/// # fn run() -> Result<(), Box<dyn std::error::Error>> {
/// // 1. Setup storage
/// let current = Arc::new(CurrentStorage::new());
/// let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
///
/// // 2. Create executor
/// let executor = QueryExecutor::new(current, historical);
///
/// // 3. Define a plan (e.g., scan all Person nodes)
/// let plan = PhysicalPlan {
///     root: PhysicalOp::NodeScan {
///         label: Some("Person".to_string()),
///         estimated_rows: 100,
///     },
///     estimated_cost: Default::default(),
///     temporal_context: None,
///     parallel: false,
///     include_provenance: true,
/// };
///
/// // 4. Execute
/// let results = executor.execute(plan)?;
///
/// // 5. Iterate results
/// for row in results {
///     let row = row?;
///     println!("Found entity: {:?}", row.entity);
/// }
/// # Ok(())
/// # }
/// ```
pub struct QueryExecutor {
    /// Reference to current storage
    current: Arc<CurrentStorage>,
    /// Reference to historical storage
    historical: Arc<RwLock<HistoricalStorage>>,
    /// Execution configuration, including the resolved per-query resource
    /// limits (Issue #3368 engine lane) consulted by [`Self::execute`] /
    /// [`Self::execute_profiled`] to decide whether to install a
    /// [`ResourceGuardIterator`](iterators::ResourceGuardIterator).
    config: ExecutionConfig,
    /// Optional namespace scope (Issue #3349, PR2). When set, the executor
    /// filters produced entities to those whose namespace ∈ scope and threads
    /// the boundary into graph traversal. `Arc` so it can be cheaply shared into
    /// the traversal iterator. `None` ⇒ prior namespace-agnostic behavior.
    scope: Option<Arc<NamespaceScope>>,
    /// The attached `scope` resolved to interned ids **once** (Issue #3349, PR2
    /// hoist), computed in [`with_namespace_scope`](Self::with_namespace_scope)
    /// and cheaply cloned into every source-leaf filter and the traversal
    /// boundary so no per-source/per-hop probe re-derives ids or allocates.
    /// [`ResolvedScope::All`] when no restricting scope is attached.
    resolved_scope: ResolvedScope,
    /// Set for one page of a cursor scan: the node scan starts at the page's
    /// position and reports how far it got. See [`Self::execute_page`].
    page: Option<page::PageScan>,
    /// Set for one chunk of a parallel scan: the only start nodes it reads.
    #[cfg(not(target_arch = "wasm32"))]
    start_ids: Option<parallel::StartIds>,
}

#[warn(clippy::too_many_lines)]
impl QueryExecutor {
    /// Create a new query executor
    pub fn new(current: Arc<CurrentStorage>, historical: Arc<RwLock<HistoricalStorage>>) -> Self {
        QueryExecutor {
            current,
            historical,
            config: ExecutionConfig::default(),
            scope: None,
            resolved_scope: ResolvedScope::All,
            page: None,
            #[cfg(not(target_arch = "wasm32"))]
            start_ids: None,
        }
    }

    /// Create an executor with custom configuration
    pub fn with_config(
        current: Arc<CurrentStorage>,
        historical: Arc<RwLock<HistoricalStorage>>,
        config: ExecutionConfig,
    ) -> Self {
        QueryExecutor {
            current,
            historical,
            config,
            scope: None,
            resolved_scope: ResolvedScope::All,
            page: None,
            #[cfg(not(target_arch = "wasm32"))]
            start_ids: None,
        }
    }

    /// Attach a namespace scope (Issue #3349, PR2). Produced entities are
    /// filtered to those in scope and graph traversal honors the scope boundary
    /// (an out-of-scope edge or node is never crossed). [`NamespaceScope::All`]
    /// is a no-op filter. See [`QueryBuilder::in_namespace`](crate::query::QueryBuilder::in_namespace).
    #[must_use]
    pub fn with_namespace_scope(mut self, scope: NamespaceScope) -> Self {
        // Resolve the scope to interned ids ONCE here (Issue #3349, PR2 hoist),
        // then thread cheap clones into each source-leaf filter and the traversal
        // boundary, rather than re-resolving per source/per traversal.
        self.resolved_scope = scope.resolve();
        self.scope = Some(Arc::new(scope));
        self
    }

    /// Whether the attached scope actually restricts results (i.e. is present and
    /// not [`NamespaceScope::All`]).
    fn scope_is_restricting(&self) -> bool {
        matches!(&self.scope, Some(s) if !matches!(s.as_ref(), NamespaceScope::All))
    }

    /// Execute a physical plan and return results.
    ///
    /// This method recursively transforms the operator tree starting at `plan.root`
    /// into a chain of iterators. The execution is lazy: no data is fetched until
    /// the returned `QueryResults` iterator is consumed.
    ///
    /// # Arguments
    ///
    /// * `plan` - The physical query plan to execute.
    ///
    /// # Returns
    ///
    /// Returns a `QueryResults` iterator that produces `Result<QueryRow>`.
    ///
    /// # Example
    ///
    /// ```rust
    /// use std::sync::Arc;
    /// use parking_lot::RwLock;
    /// use aletheiadb::storage::current::CurrentStorage;
    /// use aletheiadb::storage::historical::HistoricalStorage;
    /// use aletheiadb::query::{QueryExecutor, PhysicalPlan};
    /// use aletheiadb::query::planner::PhysicalOp;
    ///
    /// // 1. Setup storage and executor
    /// let current = Arc::new(CurrentStorage::new());
    /// let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    /// let executor = QueryExecutor::new(current, historical);
    ///
    /// // 2. Create a physical plan (usually done by planner)
    /// let plan = PhysicalPlan {
    ///     root: PhysicalOp::Empty, // Using Empty for example simplicity
    ///     estimated_cost: Default::default(),
    ///     temporal_context: None,
    ///     parallel: false,
    ///     include_provenance: true,
    /// };
    ///
    /// // 3. Execute
    /// let results = executor.execute(plan).unwrap();
    ///
    /// // 4. Iterate
    /// for row in results {
    ///     println!("Got row: {:?}", row);
    /// }
    /// ```
    pub fn execute(&self, plan: PhysicalPlan) -> Result<QueryResults> {
        let iterator = {
            let needs = RowNeeds::of(&plan);
            self.build_op(&plan.root, &mut None, 0, needs)?
        };
        // Namespace scope (Issue #3349, PR2) is enforced at the source operators
        // during `build_op` (see `maybe_scope_source`), so everything downstream --
        // LIMIT/SKIP, ORDER BY, aggregation, COUNT -- already sees only in-scope
        // rows. No outermost post-filter is applied here.
        // Wrap with provenance filter to conditionally strip metadata
        let filtered: Box<dyn ResultIterator> = Box::new(iterators::ProvenanceFilterIterator::new(
            iterator,
            plan.include_provenance,
        ));
        // Per-query resource limits (Issue #3368 engine lane). The unlimited
        // case (the default, and the overwhelming common case) is a pure
        // pass-through: no guard is allocated and no per-row check is paid.
        let results = if self.config.limits.is_unlimited() {
            QueryResults::new(filtered)
        } else {
            let guarded = Box::new(iterators::ResourceGuardIterator::new(
                filtered,
                self.config.limits.clone(),
                self.config.counters.clone(),
            ));
            QueryResults::new(guarded)
        };
        Ok(results.with_temporal_context(plan.temporal_context))
    }

    /// Execute a physical plan with per-operator profiling instrumentation
    /// (Issue #562, the `PROFILE` entry point).
    ///
    /// Builds the same iterator pipeline as [`Self::execute`], but wraps every
    /// operator in a [`ProfilingIterator`] that records the rows it emits and
    /// the cumulative wall-clock time spent in its `next()`. The returned
    /// [`ProfileRegistry`] is ordered in plan-tree **pre-order**, aligning by
    /// index with `PhysicalPlan::explain`'s traversal so the caller can annotate
    /// each plan line with its executed stats.
    ///
    /// Stats are only meaningful **after** the returned [`QueryResults`] stream
    /// is fully drained (an iterator is lazy). The caller
    /// (`AletheiaDB::execute_cypher` for `PROFILE`) drains the stream, then reads
    /// the registry.
    pub fn execute_profiled(&self, plan: &PhysicalPlan) -> Result<(QueryResults, ProfileRegistry)> {
        let mut registry: Option<ProfileRegistry> = Some(Vec::new());
        let iterator = {
            let needs = RowNeeds::of(plan);
            self.build_op(&plan.root, &mut registry, 0, needs)?
        };
        // Scope is applied at the source operators (see `maybe_scope_source`).
        let filtered: Box<dyn ResultIterator> = Box::new(iterators::ProvenanceFilterIterator::new(
            iterator,
            plan.include_provenance,
        ));
        // `registry` was seeded `Some` above and is never taken, so the unwrap
        // is infallible.
        let registry = registry.unwrap_or_default();
        // Per-query resource limits (Issue #3368 engine lane); see `execute`.
        if self.config.limits.is_unlimited() {
            Ok((QueryResults::new(filtered), registry))
        } else {
            let guarded = Box::new(iterators::ResourceGuardIterator::new(
                filtered,
                self.config.limits.clone(),
                self.config.counters.clone(),
            ));
            Ok((QueryResults::new(guarded), registry))
        }
    }

    /// Candidate node ids for a temporal label scan (`AS OF` / `BETWEEN`).
    ///
    /// Enumerates every node that has ever had a version recorded -- the same
    /// candidate set the AS OF node-find oracle
    /// (`AletheiaDB::find_nodes_at_time`) uses, which stays complete for nodes
    /// deleted from current state. The set is capped at the configured
    /// `max_schema_as_of_entities` limit (lowest ids kept) so a pathological
    /// history can't make a single scan unbounded, then sorted for
    /// deterministic, stable output.
    ///
    /// # Truncation caveat
    ///
    /// When recorded history exceeds `max_schema_as_of_entities` (default
    /// 50,000) the candidate set is **truncated** (lowest ids kept, newest
    /// dropped) and the temporal scan returns an *incomplete* result. This
    /// mirrors the oracle's [`NodesAtTime::sampled`] cap. The query-results
    /// envelope does not yet carry a `truncated`/`sampled` flag, so today
    /// truncation is only surfaced via an `observability` `warn!`; wiring the
    /// flag through the executor result is tracked as a follow-up. Callers with
    /// larger histories should raise `max_schema_as_of_entities`.
    fn temporal_scan_candidates(&self) -> Vec<crate::core::NodeId> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(parallel::StartIds::List(ids)) = &self.start_ids {
            return ids.clone();
        }
        let historical = self.historical.read();
        let mut ids = historical.versioned_node_ids();
        let cap = historical.max_schema_as_of_entities();
        drop(historical);
        // History exceeds the cap => incomplete result (lowest ids kept).
        // Surface it rather than silently dropping the signal.
        let truncated = crate::core::id::cap_ids(&mut ids, cap);
        #[cfg(feature = "observability")]
        if truncated {
            tracing::warn!(
                cap,
                kept = ids.len(),
                "temporal label scan candidate set truncated at max_schema_as_of_entities; \
                 result is incomplete (newest node ids dropped)"
            );
        }
        #[cfg(not(feature = "observability"))]
        let _ = truncated;
        ids.sort_unstable();
        ids
    }

    /// Execute a physical operator, returning an iterator.
    ///
    /// Builds the iterator pipeline for `op`. When `profile` is `Some`, every
    /// operator is instrumented: a shared [`OpProfile`] handle is registered
    /// (in plan-tree **pre-order** -- parent before children, so the registry
    /// index aligns with `PhysicalPlan::explain`'s pre-order render) and this
    /// operator's iterator is wrapped in a [`ProfilingIterator`]. When `profile`
    /// is `None` (the ordinary [`Self::execute`] path) no wrapping occurs and
    /// there is no measurable overhead.
    ///
    /// `needs` is computed once at the plan root (see [`RowNeeds`]): it says
    /// whether `IndexedTraversal` attaches the traversed edge to each row
    /// (Issue #3622) and whether it builds each row's path.
    fn build_op(
        &self,
        op: &PhysicalOp,
        profile: &mut Option<ProfileRegistry>,
        depth: usize,
        needs: RowNeeds,
    ) -> Result<Box<dyn ResultIterator>> {
        // Reserve this slot before the children are built: the registry
        // stays in pre-order.
        let handle = profile.as_mut().map(|registry| {
            let h = Arc::new(OpProfile::new(op.name(), depth));
            registry.push(Arc::clone(&h));
            h
        });

        // `PROFILE` runs on one core, so its times add up.
        #[cfg(not(target_arch = "wasm32"))]
        if handle.is_none()
            && let Some(iter) = self.build_parallel(op, needs)?
        {
            return Ok(iter);
        }

        // A `WHERE` directly over a `BETWEEN` range scan runs inside the scan
        // (unprofiled plans only: `PROFILE` reports both operators). The
        // namespace scope still wraps the scan's output; both are row filters,
        // so their order does not change the rows or their order.
        if handle.is_none()
            && let PhysicalOp::Filter { input, predicate } = op
            && let Some(iter) = self.build_filtered_range_scan(input, predicate)
        {
            return Ok(self.maybe_scope_source(input, iter));
        }

        let iter = match op {
            // Single-input operators. This list must match the arms of
            // `build_pipe`. An unsupported operator is not in it, so its
            // input is not built.
            PhysicalOp::IndexedTraversal { input, .. }
            | PhysicalOp::Filter { input, .. }
            | PhysicalOp::VectorRerank { input, .. }
            | PhysicalOp::ExactVectorSearch { input, .. }
            | PhysicalOp::Limit { input, .. }
            | PhysicalOp::Project { input, .. }
            | PhysicalOp::OptionalApply { input, .. }
            | PhysicalOp::Aggregate { input, .. }
            | PhysicalOp::TemporalWindowAggregate { input, .. }
            | PhysicalOp::TemporalAlign { input, .. }
            | PhysicalOp::Distinct { input }
            | PhysicalOp::Sort { input, .. }
            | PhysicalOp::ProjectProvenance { input, .. }
            | PhysicalOp::VectorScore { input, .. }
            | PhysicalOp::Variables { input, .. }
            | PhysicalOp::Count { input } => {
                let input_iter = self.build_op(input, profile, depth + 1, needs)?;
                let input_iter = self.poll_deadline_between(op, input_iter);
                self.build_pipe(op, input_iter, needs)?
            }
            _ => self.build_source(op)?,
        };

        // Namespace scope (Issue #3349, PR2): the scope filter wraps the
        // SOURCE operators (scans, lookups, property and vector sources), not
        // the plan root. Thus LIMIT/SKIP, ORDER BY, DISTINCT, aggregation, and
        // COUNT see only in-scope rows. `IndexedTraversal` is not wrapped: it
        // enforces the boundary itself, and its input source is wrapped by
        // this recursion (Issue #3349 A4).
        let iter = self.maybe_scope_source(op, iter);

        Ok(match handle {
            Some(h) => Box::new(ProfilingIterator::new(iter, h)),
            None => iter,
        })
    }

    /// Poll the wall-clock deadline on each pull `op` makes from its input.
    ///
    /// The result-stream [`ResourceGuardIterator`](iterators::ResourceGuardIterator)
    /// polls only when a row leaves the plan, so an operator that pulls many
    /// input rows per output row (or none) would otherwise run past the
    /// deadline. Operators that emit at least one row per input row
    /// (`Project`, `ProjectProvenance`, `VectorScore`, `Variables`,
    /// `OptionalApply` over seed rows) return to the guard often enough and
    /// stay unwrapped. `Filter` polls in its own loop (see `build_pipe`). With
    /// no deadline nothing is wrapped.
    fn poll_deadline_between(
        &self,
        op: &PhysicalOp,
        input: Box<dyn ResultIterator>,
    ) -> Box<dyn ResultIterator> {
        use crate::query::planner::physical::OptionalPhysicalStep;

        let returns_often = match op {
            PhysicalOp::Project { .. }
            | PhysicalOp::ProjectProvenance { .. }
            | PhysicalOp::VectorScore { .. }
            | PhysicalOp::Variables { .. }
            | PhysicalOp::Filter { .. } => true,
            // The standalone form can drop every row of its scan.
            PhysicalOp::OptionalApply { steps, .. } => {
                !matches!(steps.first(), Some(OptionalPhysicalStep::Scan))
            }
            _ => false,
        };
        if returns_often {
            return input;
        }
        match self.deadline_poll() {
            Some(poll) => Box::new(iterators::DeadlinePollIterator::new(input, poll)),
            None => input,
        }
    }

    /// A fresh [`DeadlinePoll`](iterators::DeadlinePoll) of this query's
    /// deadline, or `None` when it has none.
    fn deadline_poll(&self) -> Option<iterators::DeadlinePoll> {
        self.config
            .limits
            .deadline
            .map(|deadline| iterators::DeadlinePoll::new(deadline, self.config.counters.clone()))
    }

    /// Build a scan that reads a property index. `None` if the index cannot
    /// answer it now: an index can be dropped after the query was planned, and
    /// writes can keep a values scan from a consistent read.
    ///
    /// The filter and the sort of the query are still above the scan, so a label
    /// scan in its place gives the same rows.
    fn index_scan(&self, op: &PhysicalOp) -> Option<Box<dyn ResultIterator>> {
        Some(match op {
            PhysicalOp::PropertyRangeScan {
                label, key, range, ..
            } => Box::new(iterators::IndexedNodesIterator::in_range(
                label,
                key,
                range,
                &self.current,
            )?),
            PhysicalOp::PropertyValuesScan {
                label, key, values, ..
            } => Box::new(iterators::IndexedNodesIterator::with_values(
                label,
                key,
                values,
                &self.current,
            )?),
            PhysicalOp::PropertyOrderScan {
                label,
                key,
                descending,
                range,
                ..
            } => Box::new(iterators::PropertyOrderScanIterator::new(
                label,
                key,
                range.as_ref(),
                *descending,
                &self.current,
            )?),
            _ => return None,
        })
    }

    /// Build a source operator: an operator with no input.
    ///
    /// # Errors
    ///
    /// Returns a `SyntaxError` for an operator the executor does not support.
    /// The caller sends every single-input operator to [`Self::build_pipe`],
    /// so an unsupported operator gets here before its input is built.
    fn build_source(&self, op: &PhysicalOp) -> Result<Box<dyn ResultIterator>> {
        #[cfg(not(target_arch = "wasm32"))]
        if let (
            PhysicalOp::NodeLookup { .. } | PhysicalOp::PropertyScan { .. },
            Some(parallel::StartIds::List(ids)),
        ) = (op, &self.start_ids)
        {
            return Ok(Box::new(iterators::NodeLookupIterator::new(
                ids.clone(),
                Arc::clone(&self.current),
            )));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let (
            PhysicalOp::PropertyRangeScan { label, .. }
            | PhysicalOp::PropertyValuesScan { label, .. },
            Some(parallel::StartIds::List(ids)),
        ) = (op, &self.start_ids)
        {
            return Ok(Box::new(iterators::IndexedNodesIterator::over_ids(
                label,
                ids.clone(),
                &self.current,
            )));
        }
        Ok(match op {
            PhysicalOp::NodeLookup { node_ids } => Box::new(iterators::NodeLookupIterator::new(
                node_ids.clone(),
                Arc::clone(&self.current),
            )),
            PhysicalOp::NodeScan { label, .. } => Box::new(self.node_scan(label.clone())),
            // Full edge scan (SQL `FROM edges`). It yields `EntityResult::Edge`
            // rows. The node-only `collect_structured` / `collect_nodes`
            // helpers drop them (Issue #3626).
            PhysicalOp::EdgeScan { edge_type, .. } => Box::new(iterators::EdgeScanIterator::new(
                edge_type.clone(),
                Arc::clone(&self.current),
            )),
            PhysicalOp::PropertyScan {
                label, key, value, ..
            } => Box::new(iterators::PropertyScanIterator::new(
                label.clone(),
                key.clone(),
                value,
                Arc::clone(&self.current),
            )),
            PhysicalOp::PropertyRangeScan { label, .. }
            | PhysicalOp::PropertyValuesScan { label, .. }
            | PhysicalOp::PropertyOrderScan { label, .. } => self
                .index_scan(op)
                .unwrap_or_else(|| Box::new(self.node_scan(Some(label.clone())))),
            PhysicalOp::PatternEndScan {
                label,
                hops,
                end,
                max_edges,
                ..
            } => self.pattern_end_scan(label.as_deref(), hops, end, *max_edges)?,
            PhysicalOp::HnswSearch {
                embedding,
                k,
                label_filter,
                property_key,
            } => self.execute_hnsw_search(
                embedding,
                *k,
                label_filter.as_deref(),
                property_key.as_deref(),
            )?,
            PhysicalOp::SimilarToNode {
                source_node,
                property_key,
                k,
                label_filter,
            } => self.execute_similar_to_node(
                *source_node,
                property_key,
                *k,
                label_filter.as_deref(),
            )?,
            PhysicalOp::TemporalNodeLookup { .. }
            | PhysicalOp::TemporalNodeScan { .. }
            | PhysicalOp::TemporalNodeRangeScan { .. }
            | PhysicalOp::TemporalEdgeScan { .. }
            | PhysicalOp::TemporalNodeRangeLookup { .. }
            | PhysicalOp::TemporalVectorSearch { .. } => self.build_temporal_source(op)?,
            PhysicalOp::Empty => Box::new(iterators::EmptyIterator),
            _ => return Err(unsupported_op_error(op)),
        })
    }

    /// A scan of the current nodes with `label`: all of them, or those of one
    /// chunk of a parallel scan.
    fn node_scan(&self, label: Option<String>) -> iterators::NodeScanIterator {
        let current = Arc::clone(&self.current);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(parallel::StartIds::Range(ids)) = &self.start_ids {
            return iterators::NodeScanIterator::over_ids(label, current, ids.clone());
        }
        iterators::NodeScanIterator::new(label, current)
    }

    /// A `TemporalNodeRangeScan` that applies `predicate` to each version
    /// before storing its row, or `None` when `input` is not a range scan or
    /// the predicate reads provenance (which needs the historical lock the
    /// scan holds). It keeps the rows `Filter` over the scan keeps, in the
    /// same order, without materializing the rows `Filter` would drop.
    fn build_filtered_range_scan(
        &self,
        input: &PhysicalOp,
        predicate: &crate::query::ir::Predicate,
    ) -> Option<Box<dyn ResultIterator>> {
        let PhysicalOp::TemporalNodeRangeScan {
            label,
            valid_from,
            valid_to,
            transaction_time,
        } = input
        else {
            return None;
        };
        let filter =
            iterators::FilterIterator::new(Box::new(iterators::EmptyIterator), predicate.clone());
        if filter.reads_history() {
            return None;
        }
        Some(Box::new(
            iterators::TemporalNodeRangeScanIterator::with_row_filter(
                self.temporal_scan_candidates(),
                *valid_from,
                *valid_to,
                *transaction_time,
                Arc::clone(&self.historical),
                label.clone(),
                Some(&filter),
            ),
        ))
    }

    /// Build a temporal source operator (`AS OF`, `BETWEEN`, temporal
    /// lookups, and temporal vector search).
    fn build_temporal_source(&self, op: &PhysicalOp) -> Result<Box<dyn ResultIterator>> {
        Ok(match op {
            PhysicalOp::TemporalNodeLookup {
                node_ids,
                valid_time,
                transaction_time,
                use_batch: true,
            } => {
                // Large lookups: one lock for all nodes.
                Box::new(iterators::BatchTemporalNodeIterator::new(
                    node_ids.clone(),
                    *valid_time,
                    *transaction_time,
                    Arc::clone(&self.historical),
                )?)
            }
            PhysicalOp::TemporalNodeLookup {
                node_ids,
                valid_time,
                transaction_time,
                use_batch: false,
            } => {
                // Small lookups: one lock for each node.
                Box::new(iterators::TemporalNodeIterator::new(
                    node_ids.clone(),
                    *valid_time,
                    *transaction_time,
                    Arc::clone(&self.historical),
                ))
            }
            // Point-in-time label scan (`AS OF`, Issues #550/#551). The scan
            // reads every node that has a version, like the AS OF oracle
            // `AletheiaDB::find_nodes_at_time`. It skips a node that did not
            // exist at that instant.
            PhysicalOp::TemporalNodeScan {
                label,
                valid_time,
                transaction_time,
            } => {
                let scan = |candidates| {
                    iterators::TemporalNodeScanIterator::new(
                        candidates,
                        *valid_time,
                        *transaction_time,
                        Arc::clone(&self.historical),
                        label.clone(),
                    )
                    .skipping_missing()
                };
                match &self.page {
                    // A cursor page looks its candidates up as it needs them.
                    Some(page) => Box::new(page::PageScanIterator::new(
                        scan(Vec::new()),
                        Arc::clone(&self.historical),
                        page,
                    )),
                    None => Box::new(scan(self.temporal_scan_candidates())),
                }
            }
            // Valid-time range label scan (`BETWEEN`, Issue #552). It gives at
            // most one row for each node: the version known at
            // `transaction_time` whose valid interval overlaps the range.
            PhysicalOp::TemporalNodeRangeScan {
                label,
                valid_from,
                valid_to,
                transaction_time,
            } => Box::new(iterators::TemporalNodeRangeScanIterator::new(
                self.temporal_scan_candidates(),
                *valid_from,
                *valid_to,
                *transaction_time,
                Arc::clone(&self.historical),
                label.clone(),
            )),
            // Lookup by id over a valid-time range (Issue #4149): the same
            // versions as the label scan, for these nodes only.
            PhysicalOp::TemporalNodeRangeLookup {
                node_ids,
                valid_range,
                transaction_time,
            } => Box::new(iterators::TemporalNodeRangeScanIterator::new(
                node_ids.clone(),
                valid_range.start(),
                valid_range.end(),
                *transaction_time,
                Arc::clone(&self.historical),
                None,
            )),
            PhysicalOp::TemporalEdgeScan {
                edge_type,
                read_time,
            } => Box::new(self.temporal_edge_scan(edge_type.as_deref(), *read_time)),
            PhysicalOp::TemporalVectorSearch {
                embedding,
                k,
                timestamp,
                property_key,
            } => {
                let prop = embedding_property(property_key.as_deref());
                let results = self
                    .current
                    .find_similar_as_of_in(prop, embedding, *k, *timestamp)?;
                Box::new(iterators::VectorResultIterator::new(
                    results,
                    Arc::clone(&self.current),
                ))
            }
            _ => return Err(unsupported_op_error(op)),
        })
    }

    /// A scan of the edges at a past time (SQL `FROM edges` with a time clause,
    /// Issue #4261).
    fn temporal_edge_scan(
        &self,
        edge_type: Option<&str>,
        read_time: ReadTime,
    ) -> iterators::TemporalEdgeScanIterator {
        iterators::TemporalEdgeScanIterator::new(edge_type, read_time, Arc::clone(&self.historical))
    }

    /// Build a single-input operator over its built input `input_iter`.
    fn build_pipe(
        &self,
        op: &PhysicalOp,
        input_iter: Box<dyn ResultIterator>,
        needs: RowNeeds,
    ) -> Result<Box<dyn ResultIterator>> {
        Ok(match op {
            PhysicalOp::IndexedTraversal { .. } => self.build_traversal(op, input_iter, needs)?,
            PhysicalOp::OptionalApply { steps, .. } => self.build_optional_apply(input_iter, steps),
            PhysicalOp::Filter { input, predicate } => {
                // Edge-property WHERE (Issue #3622): over an `EdgeScan`
                // stream (SQL `FROM edges`), property leaves read each edge's
                // own properties. AQL/Cypher never emit `EdgeScan`. The
                // historical storage resolves `Predicate::Provenance`
                // (Issue #3354a).
                Box::new(
                    iterators::FilterIterator::with_historical(
                        input_iter,
                        predicate.clone(),
                        Arc::clone(&self.historical),
                    )
                    .evaluate_edge_properties(subtree_yields_edges(input))
                    .with_deadline_poll(self.deadline_poll()),
                )
            }
            PhysicalOp::Sort { input, keys } => {
                // Edge-property ORDER BY (Issue #3622): same rule as `Filter`.
                // The historical storage resolves `SortKey::Provenance`
                // (Issue #3354).
                Box::new(
                    iterators::SortIterator::with_historical(
                        input_iter,
                        keys.clone(),
                        Arc::clone(&self.historical),
                    )
                    .order_by_edge_properties(subtree_yields_edges(input)),
                )
            }
            PhysicalOp::VectorRerank { .. }
            | PhysicalOp::VectorScore { .. }
            | PhysicalOp::ExactVectorSearch { .. } => self.build_vector_pipe(op, input_iter)?,
            PhysicalOp::Limit { count, offset, .. } => {
                Box::new(iterators::LimitIterator::new(input_iter, *offset, *count))
            }
            PhysicalOp::Project { properties, .. } => Box::new(iterators::ProjectIterator::new(
                input_iter,
                properties.clone(),
            )),
            PhysicalOp::Aggregate {
                group_keys,
                aggregates,
                ..
            } => Box::new(iterators::AggregateIterator::new(
                input_iter,
                group_keys.clone(),
                aggregates.clone(),
            )),
            PhysicalOp::TemporalWindowAggregate { .. } | PhysicalOp::TemporalAlign { .. } => {
                self.build_temporal_pipe(op, input_iter)?
            }
            PhysicalOp::Distinct { .. } => Box::new(iterators::DistinctIterator::new(input_iter)),
            PhysicalOp::ProjectProvenance { projection, .. } => {
                Box::new(iterators::ProvenanceProjectIterator::new(
                    input_iter,
                    projection.clone(),
                    Arc::clone(&self.historical),
                ))
            }
            PhysicalOp::Variables { op, .. } => {
                Box::new(iterators::VariableIterator::new(input_iter, op.clone()))
            }
            PhysicalOp::Count { .. } => Box::new(iterators::CountIterator::new(input_iter)),
            _ => return Err(unsupported_op_error(op)),
        })
    }

    /// Build an operator that scores its input rows against a vector.
    fn build_vector_pipe(
        &self,
        op: &PhysicalOp,
        input_iter: Box<dyn ResultIterator>,
    ) -> Result<Box<dyn ResultIterator>> {
        Ok(match op {
            PhysicalOp::VectorRerank {
                embedding,
                k,
                property_key,
                metric,
                threshold,
                score_alias,
                ..
            } => Box::new(iterators::VectorRerankIterator::with_options(
                input_iter,
                embedding.clone(),
                *k,
                Arc::clone(&self.current),
                Some(embedding_property(property_key.as_deref()).to_owned()),
                *metric,
                *threshold,
                score_alias.clone(),
            )),
            PhysicalOp::VectorScore {
                embedding,
                property_key,
                metric,
                score_alias,
                ..
            } => Box::new(iterators::VectorScoreIterator::new(
                input_iter,
                embedding.clone(),
                property_key.clone(),
                *metric,
                score_alias.clone(),
            )),
            PhysicalOp::ExactVectorSearch {
                embedding,
                k,
                property_key,
                metric,
                ..
            } => Box::new(iterators::VectorRerankIterator::exact_search(
                input_iter,
                embedding.clone(),
                *k,
                Arc::clone(&self.current),
                property_key.clone(),
                *metric,
            )),
            _ => return Err(unsupported_op_error(op)),
        })
    }

    /// Build a temporal window/align operator. Both reconstruct valid-time
    /// history from the historical storage, and both poll the query deadline
    /// inside the drain so a timed-out query drops the `historical` read lock
    /// instead of starving writers (Issue #3363, Issue #3379).
    fn build_temporal_pipe(
        &self,
        op: &PhysicalOp,
        input_iter: Box<dyn ResultIterator>,
    ) -> Result<Box<dyn ResultIterator>> {
        Ok(match op {
            // The historical storage gives each entity's valid-time history
            // for each window (Issue #3363).
            PhysicalOp::TemporalWindowAggregate { spec, .. } => Box::new(
                iterators::TemporalWindowAggregateIterator::new(
                    input_iter,
                    spec.clone(),
                    Arc::clone(&self.historical),
                )
                .with_deadline_poll(self.deadline_poll()),
            ),
            // The historical storage gives each participant's valid-time
            // history and edge validity at the alignment points (Issue #3379).
            PhysicalOp::TemporalAlign { spec, .. } => Box::new(
                iterators::TemporalJoinIterator::new(
                    input_iter,
                    spec.clone(),
                    Arc::clone(&self.historical),
                )
                .with_deadline_poll(self.deadline_poll()),
            ),
            _ => return Err(unsupported_op_error(op)),
        })
    }

    /// Build an `IndexedTraversal` over its built input.
    ///
    /// With a restricting namespace scope (Issue #3349, PR2), the traversal
    /// does not cross an out-of-scope edge or node.
    fn build_traversal(
        &self,
        op: &PhysicalOp,
        input_iter: Box<dyn ResultIterator>,
        needs: RowNeeds,
    ) -> Result<Box<dyn ResultIterator>> {
        let PhysicalOp::IndexedTraversal {
            direction,
            labels,
            min_depth,
            depth,
            temporal_context,
            ..
        } = op
        else {
            return Err(unsupported_op_error(op));
        };
        let as_of = match *temporal_context {
            None => None,
            Some(ReadTime::At {
                valid_time,
                transaction_time,
            }) => Some((valid_time, transaction_time)),
            Some(ReadTime::During {
                valid_range,
                transaction_time,
            }) => {
                let hops = iterators::RangeHops {
                    direction: *direction,
                    labels: labels.clone(),
                    min_depth: *min_depth,
                    max_depth: *depth,
                    valid_range,
                    transaction_time,
                };
                let mut traversal = iterators::RangeTraversalIterator::new(
                    input_iter,
                    hops,
                    Arc::clone(&self.current),
                    Arc::clone(&self.historical),
                )
                .bind_edges(needs.bind_edge)
                .record_crossed(needs.crossed)
                .emit_paths(needs.paths)
                .with_deadline_poll(self.deadline_poll());
                if self.scope_is_restricting() {
                    traversal = traversal.with_namespace_scope(self.resolved_scope.clone());
                }
                return Ok(Box::new(traversal));
            }
        };
        let mut traversal = iterators::TraversalIterator::new(
            input_iter,
            *direction,
            labels.clone(),
            *min_depth,
            *depth,
            Arc::clone(&self.current),
            Arc::clone(&self.historical),
            as_of,
        )
        .bind_edges(needs.bind_edge)
        .record_crossed(needs.crossed)
        .emit_paths(needs.paths);
        if self.scope_is_restricting()
            && let Some(scope) = &self.scope
        {
            traversal =
                traversal.with_namespace_scope(Arc::clone(scope), self.resolved_scope.clone());
        }
        Ok(Box::new(traversal))
    }

    /// Build an `OptionalApply` (OPTIONAL MATCH) over its built input.
    ///
    /// With a restricting namespace scope (Issue #3349, PR2), the
    /// sub-pipeline's hops are scope-bounded, as in the main pipeline. The
    /// scope already bounds `input_iter`. The unscoped path uses the plain constructor.
    fn build_optional_apply(
        &self,
        input_iter: Box<dyn ResultIterator>,
        steps: &[crate::query::planner::physical::OptionalPhysicalStep],
    ) -> Box<dyn ResultIterator> {
        match (self.scope_is_restricting(), &self.scope) {
            (true, Some(scope)) => {
                Box::new(iterators::OptionalApplyIterator::with_namespace_scope(
                    input_iter,
                    steps.to_vec(),
                    Arc::clone(&self.current),
                    Arc::clone(&self.historical),
                    Some(Arc::clone(scope)),
                    self.resolved_scope.clone(),
                ))
            }
            _ => Box::new(iterators::OptionalApplyIterator::new(
                input_iter,
                steps.to_vec(),
                Arc::clone(&self.current),
                Arc::clone(&self.historical),
            )),
        }
    }

    /// Wrap a **source-leaf** operator's iterator in the namespace-scope entity
    /// filter (Issue #3349, PR2) when a restricting scope is attached; otherwise
    /// return it unchanged so the namespace-agnostic path pays nothing.
    ///
    /// Only leaf operators that *produce* entities are wrapped (scans, id
    /// lookups, property scans, and vector/temporal sources). Intermediate and
    /// combining operators are never wrapped: their entity rows always originate
    /// at a wrapped source (or at an already-boundary-filtered traversal), so
    /// double-filtering is avoided. See [`is_scoped_source_leaf`].
    fn maybe_scope_source(
        &self,
        op: &PhysicalOp,
        iter: Box<dyn ResultIterator>,
    ) -> Box<dyn ResultIterator> {
        match &self.scope {
            Some(scope) if self.scope_is_restricting() && is_scoped_source_leaf(op) => {
                Box::new(iterators::ScopeFilterIterator::new(
                    iter,
                    Arc::clone(scope),
                    self.resolved_scope.clone(),
                    Arc::clone(&self.current),
                ))
            }
            _ => iter,
        }
    }

    /// The `k` nodes nearest to `embedding`, all with the label
    /// `label_filter` if there is one.
    fn execute_hnsw_search(
        &self,
        embedding: &Arc<[f32]>,
        k: usize,
        label_filter: Option<&str>,
        property_key: Option<&str>,
    ) -> Result<Box<dyn ResultIterator>> {
        let prop = embedding_property(property_key);
        let results = match label_filter {
            None => self
                .current
                .find_similar_by_embedding_in(prop, embedding, k)?,
            Some(label) => {
                // One index search, which looks at a limited number of
                // candidates of any label.
                let found = self
                    .current
                    .find_similar_by_embedding_in_with_label(prop, embedding, label, k)?;
                if found.len() < k {
                    // The label is small or rare, so score its nodes one by one.
                    return self.label_vector_search(embedding, k, label, prop);
                }
                found
            }
        };

        Ok(Box::new(iterators::VectorResultIterator::new(
            results,
            Arc::clone(&self.current),
        )))
    }

    /// The `k` nodes with `label` nearest to `embedding`, found without the
    /// limited candidate count of a labelled index search.
    fn label_vector_search(
        &self,
        embedding: &Arc<[f32]>,
        k: usize,
        label: &str,
        property: &str,
    ) -> Result<Box<dyn ResultIterator>> {
        let metric = self
            .current
            .vector_index_config(property)
            .and_then(|config| index_metric(&config))
            .and_then(exact_metric);
        if let Some(metric) = metric {
            return Ok(Box::new(iterators::VectorRerankIterator::exact_search(
                Box::new(iterators::NodeScanIterator::new(
                    Some(label.to_owned()),
                    Arc::clone(&self.current),
                )),
                Arc::clone(embedding),
                k,
                Arc::clone(&self.current),
                property.to_owned(),
                metric,
            )));
        }
        // Only the index can compute its metric: widen its search until it
        // finds `k` nodes with the label.
        let results = match GLOBAL_INTERNER.get_id(label) {
            None => Vec::new(),
            Some(label) => {
                self.current
                    .find_similar_with_predicate(property, embedding, k, |id| {
                        self.current.node_has_label_ungated(*id, label)
                    })?
            }
        };
        Ok(Box::new(iterators::VectorResultIterator::new(
            results,
            Arc::clone(&self.current),
        )))
    }

    fn execute_similar_to_node(
        &self,
        source_node: crate::core::NodeId,
        property_key: &str,
        k: usize,
        label_filter: Option<&str>,
    ) -> Result<Box<dyn ResultIterator>> {
        // 1. The property must have an index
        if !self.current.is_vector_index_enabled_for(property_key) {
            return Err(crate::core::error::Error::Query(
                crate::core::error::QueryError::ExecutionError {
                    message: format!(
                        "No vector index is enabled for property '{property_key}'. Call \
                         db.vector_index(\"{property_key}\").hnsw(...).enable() first."
                    ),
                },
            ));
        }

        // 2. Look up the source node
        let node = self.current.get_node(source_node).map_err(|_| {
            crate::core::error::Error::Query(crate::core::error::QueryError::ExecutionError {
                message: format!("Source node {source_node:?} not found"),
            })
        })?;

        // 3. Extract the embedding from the specified property
        let embedding = node
            .properties
            .get(property_key)
            .and_then(|v: &crate::core::PropertyValue| v.as_vector())
            .ok_or_else(|| {
                crate::core::error::Error::Query(crate::core::error::QueryError::ExecutionError {
                    message: format!(
                        "Node {source_node:?} does not have a vector property '{property_key}'"
                    ),
                })
            })?;

        // 4. Perform HNSW search with the extracted embedding.
        // Request k+1 results to account for filtering out the source node.
        // Use checked_add to prevent overflow (though k=usize::MAX is extremely unlikely).
        let k_with_source = k.checked_add(1).unwrap_or(k);
        let mut results = if let Some(label) = label_filter {
            self.current.find_similar_by_embedding_in_with_label(
                property_key,
                embedding,
                label,
                k_with_source,
            )?
        } else {
            self.current
                .find_similar_by_embedding_in(property_key, embedding, k_with_source)?
        };

        // Remove source node from results. In vector similarity with cosine distance,
        // a node has similarity 1.0 with itself, so it's always the first result.
        // Filtering it out ensures we return k truly *different* nodes.
        results.retain(|(node_id, _)| node_id != &source_node);

        // Trim to requested k results after filtering
        results.truncate(k);

        Ok(Box::new(iterators::VectorResultIterator::new(
            results,
            Arc::clone(&self.current),
        )))
    }
}

/// The property a vector operator reads. The storage default is the
/// alphabetically first index, which is wrong when there are many vector
/// indexes, so an operator always names its property.
fn embedding_property(property_key: Option<&str>) -> &str {
    property_key.unwrap_or(DEFAULT_EMBEDDING_PROPERTY)
}

/// The error for an operator the executor does not support.
fn unsupported_op_error(op: &PhysicalOp) -> crate::core::error::Error {
    crate::core::error::Error::Query(crate::core::error::QueryError::SyntaxError {
        message: format!("Unsupported physical operator: {:?}", op.name()),
    })
}

/// Returns `true` when the row stream produced by `op` is composed of edge rows,
/// i.e. the subtree is rooted at an [`PhysicalOp::EdgeScan`] or a
/// [`PhysicalOp::TemporalEdgeScan`] reached through only row-preserving unary
/// operators (Issue #3622).
///
/// Used to decide whether a `Filter`/`Sort` above the subtree should evaluate
/// property predicates / sort keys against the edge's own properties. Both scans
/// are emitted **only** by the SQL `FROM edges` lane (AQL/Cypher traverse edges
/// via `TraversalIterator`, which yields target *nodes*), so this is a
/// zero-false-positive proxy for "pure edge stream where every bare property key
/// unambiguously refers to the edge". The walked unary ops preserve edge rows
/// unchanged (`ProjectIterator` rewrites only node rows). Any other operator --
/// including binary set ops, aggregation, and node scans -- is treated
/// as not edge-typed, so the conservative default is the existing pass-through /
/// node-only behavior.
/// Whether `op` is a **source leaf** that produces entity rows directly from
/// storage and therefore must have the namespace scope filter applied to it
/// (Issue #3349, PR2). These are the scans, id lookups, property scans, and
/// vector/temporal sources. Every entity row in a plan originates at one of
/// these leaves (or at a boundary-filtered [`PhysicalOp::IndexedTraversal`],
/// which is handled separately and is intentionally excluded here), so wrapping
/// exactly these leaves pushes the scope filter below LIMIT/SKIP/ORDER BY/COUNT
/// without any double-filtering.
///
/// `Empty` produces no rows, so it is not wrapped. `IndexedTraversal` is
/// excluded (it enforces the boundary at build time and its own input source is
/// wrapped by the recursion). Combining/intermediate operators are excluded
/// because their inputs are already scoped.
fn is_scoped_source_leaf(op: &PhysicalOp) -> bool {
    matches!(
        op,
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
    )
}

fn subtree_yields_edges(op: &PhysicalOp) -> bool {
    match op {
        PhysicalOp::EdgeScan { .. } | PhysicalOp::TemporalEdgeScan { .. } => true,
        PhysicalOp::Filter { input, .. }
        | PhysicalOp::Sort { input, .. }
        | PhysicalOp::Limit { input, .. }
        | PhysicalOp::Project { input, .. }
        | PhysicalOp::Distinct { input, .. }
        | PhysicalOp::VectorRerank { input, .. }
        | PhysicalOp::ExactVectorSearch { input, .. } => subtree_yields_edges(input),
        _ => false,
    }
}

/// What the rows of a plan must carry, computed once at the plan root.
#[derive(Debug, Clone, Copy)]
struct RowNeeds {
    /// The plan references an edge variable (see [`plan_needs_edge_binding`]).
    bind_edge: bool,
    /// Some reader sees `QueryRow::path` (see [`plan_reads_paths`]). When
    /// `false`, `IndexedTraversal` does not build a path for each row.
    paths: bool,
    /// The plan has more than one hop, so a hop must skip the edges that the
    /// earlier hops crossed (Issue #4100).
    crossed: bool,
    /// The query asks to run on several cores, also when the database does
    /// not.
    parallel: bool,
}

impl RowNeeds {
    fn of(plan: &PhysicalPlan) -> Self {
        Self {
            bind_edge: plan_needs_edge_binding(&plan.root),
            paths: plan.include_provenance || plan_reads_paths(&plan.root),
            crossed: plan_hop_count(&plan.root) > 1,
            parallel: plan.parallel,
        }
    }
}

/// Whether an operator inside the plan reads `QueryRow::path`.
///
/// Without `include_provenance`, [`iterators::ProvenanceFilterIterator`]
/// drops every path at the top of the plan, so a path is seen only by an
/// operator in the plan that reads it: `TemporalAlign` (its participants and
/// gating edges can name path positions). `IndexedTraversal`'s own bound-edge
/// lookup also reads the path; the traversal keeps the path when it binds an
/// edge. Every other operator ignores the path or passes it on unchanged.
fn plan_reads_paths(op: &PhysicalOp) -> bool {
    match op {
        PhysicalOp::TemporalAlign { .. } => true,
        PhysicalOp::IndexedTraversal { input, .. }
        | PhysicalOp::Filter { input, .. }
        | PhysicalOp::Sort { input, .. }
        | PhysicalOp::Limit { input, .. }
        | PhysicalOp::Project { input, .. }
        | PhysicalOp::ProjectProvenance { input, .. }
        | PhysicalOp::VectorScore { input, .. }
        | PhysicalOp::Variables { input, .. }
        | PhysicalOp::Distinct { input, .. }
        | PhysicalOp::Count { input, .. }
        | PhysicalOp::Aggregate { input, .. }
        | PhysicalOp::VectorRerank { input, .. }
        | PhysicalOp::ExactVectorSearch { input, .. }
        | PhysicalOp::TemporalTrack { input, .. }
        | PhysicalOp::TemporalWindowAggregate { input, .. }
        | PhysicalOp::Materialize { input, .. }
        | PhysicalOp::OptionalApply { input, .. } => plan_reads_paths(input),
        PhysicalOp::HashJoin { left, right, .. }
        | PhysicalOp::Union { left, right, .. }
        | PhysicalOp::Intersect { left, right, .. }
        | PhysicalOp::Except { left, right, .. } => {
            plan_reads_paths(left) || plan_reads_paths(right)
        }
        // Leaf sources build no path from an input. Keep this list
        // exhaustive with the enum, as in `plan_needs_edge_binding`: a new
        // input-bearing operator must decide here whether it reads paths.
        PhysicalOp::Empty
        | PhysicalOp::NodeLookup { .. }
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
        | PhysicalOp::PropertyOrderScan { .. } => false,
    }
}

/// The largest number of `IndexedTraversal` operators on one root-to-leaf path
/// of the plan.
fn plan_hop_count(op: &PhysicalOp) -> usize {
    match op {
        PhysicalOp::IndexedTraversal { input, .. } => 1 + plan_hop_count(input),
        PhysicalOp::TemporalAlign { input, .. }
        | PhysicalOp::Filter { input, .. }
        | PhysicalOp::Sort { input, .. }
        | PhysicalOp::Limit { input, .. }
        | PhysicalOp::Project { input, .. }
        | PhysicalOp::ProjectProvenance { input, .. }
        | PhysicalOp::VectorScore { input, .. }
        | PhysicalOp::Variables { input, .. }
        | PhysicalOp::Distinct { input, .. }
        | PhysicalOp::Count { input, .. }
        | PhysicalOp::Aggregate { input, .. }
        | PhysicalOp::VectorRerank { input, .. }
        | PhysicalOp::ExactVectorSearch { input, .. }
        | PhysicalOp::TemporalTrack { input, .. }
        | PhysicalOp::TemporalWindowAggregate { input, .. }
        | PhysicalOp::Materialize { input, .. }
        | PhysicalOp::OptionalApply { input, .. } => plan_hop_count(input),
        PhysicalOp::HashJoin { left, right, .. }
        | PhysicalOp::Union { left, right, .. }
        | PhysicalOp::Intersect { left, right, .. }
        | PhysicalOp::Except { left, right, .. } => plan_hop_count(left).max(plan_hop_count(right)),
        // Exhaustive, as in `plan_needs_edge_binding`: a new input-bearing
        // operator must pass its input's hops up.
        PhysicalOp::Empty
        | PhysicalOp::NodeLookup { .. }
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
        | PhysicalOp::PropertyOrderScan { .. } => 0,
    }
}

/// Whether the physical plan references an edge variable -- i.e. contains a
/// [`Predicate::EdgeScoped`] leaf in any `Filter` or a [`SortKey::EdgeProperty`]
/// key in any `Sort` (Issue #3622), or saves the edge under its variable name
/// ([`VariableOp::SaveEdge`](crate::query::ir::VariableOp::SaveEdge), Issue
/// #4001). Computed once at the plan root so the `IndexedTraversal` iterator
/// only attaches the traversed edge to its rows (an extra reconstruct per row)
/// when a clause actually needs it. It never changes which rows the traversal
/// emits (Issue #4100).
fn plan_needs_edge_binding(op: &PhysicalOp) -> bool {
    use crate::query::ir::{Predicate, SortKey, VariableOp};

    fn predicate_has_edge_scoped(p: &Predicate) -> bool {
        match p {
            Predicate::EdgeScoped(_) => true,
            Predicate::And(v) | Predicate::Or(v) => v.iter().any(predicate_has_edge_scoped),
            Predicate::Not(inner) => predicate_has_edge_scoped(inner),
            _ => false,
        }
    }

    match op {
        PhysicalOp::Filter { input, predicate } => {
            predicate_has_edge_scoped(predicate) || plan_needs_edge_binding(input)
        }
        PhysicalOp::Sort { input, keys } => {
            keys.iter()
                .any(|(k, _)| matches!(k, SortKey::EdgeProperty(_)))
                || plan_needs_edge_binding(input)
        }
        PhysicalOp::Variables { input, op } => {
            matches!(op, VariableOp::SaveEdge(_)) || plan_needs_edge_binding(input)
        }
        // Single-input pass-through operators: recurse into the child.
        PhysicalOp::IndexedTraversal { input, .. }
        | PhysicalOp::Limit { input, .. }
        | PhysicalOp::Project { input, .. }
        | PhysicalOp::ProjectProvenance { input, .. }
        | PhysicalOp::VectorScore { input, .. }
        | PhysicalOp::Distinct { input, .. }
        | PhysicalOp::Count { input, .. }
        | PhysicalOp::Aggregate { input, .. }
        | PhysicalOp::VectorRerank { input, .. }
        | PhysicalOp::ExactVectorSearch { input, .. }
        | PhysicalOp::TemporalTrack { input, .. }
        | PhysicalOp::TemporalWindowAggregate { input, .. }
        | PhysicalOp::TemporalAlign { input, .. }
        | PhysicalOp::Materialize { input, .. }
        | PhysicalOp::OptionalApply { input, .. } => plan_needs_edge_binding(input),
        // Binary set operators: either branch may carry the reference.
        PhysicalOp::HashJoin { left, right, .. }
        | PhysicalOp::Union { left, right, .. }
        | PhysicalOp::Intersect { left, right, .. }
        | PhysicalOp::Except { left, right, .. } => {
            plan_needs_edge_binding(left) || plan_needs_edge_binding(right)
        }
        // Leaf sources (scans, similarity source) carry no edge-scoped
        // reference. Every input-bearing operator is enumerated above, so a
        // future single-input op that could sit over a Filter/Sort will fail to
        // compile-match here rather than silently defaulting to `false`
        // (edge-scoped -> all-false / edge sort-key -> null: a silent-wrong
        // hazard). Keep this list exhaustive with the enum.
        PhysicalOp::Empty
        | PhysicalOp::NodeLookup { .. }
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
        | PhysicalOp::PropertyOrderScan { .. } => false,
    }
}

#[cfg(test)]
mod tests;
