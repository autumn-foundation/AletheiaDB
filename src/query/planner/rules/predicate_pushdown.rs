//! Predicate Pushdown Optimization
//!
//! Moves filter operations as close to data sources as possible,
//! reducing the number of rows processed by expensive operations
//! like traversals and joins.
//!
//! # Theory: Filter Early
//!
//! The "Filter Early" principle is fundamental to query optimization. By applying
//! predicates (filters) as early as possible in the query pipeline, we reduce the
//! cardinality (number of rows) that subsequent operators must process.
//!
//! For example, if a `VectorRank` operation is O(N log k) (with limit k) and a filter
//! removes 90% of the rows, pushing the filter before the rank significantly reduces
//! the workload.
//!
//! # Optimization Strategy
//!
//! This rule recursively traverses the logical plan and attempts to "bubble down"
//! `Filter` operators through other unary operators where safe.
//!
//! ## Capabilities
//!
//! Currently, this rule supports pushing filters through:
//! - **VectorRank (without limit)**: Safe because ranking all items then filtering produces the same result as filtering then ranking.
//! - **Sort**: Sorting is commutative with filtering.
//!
//! ## Limitations
//!
//! - **VectorRank (with limit)**: Cannot push filter past a Top-K operation. Filtering *after* finding top-K is semantically different from finding top-K *after* filtering.
//! - **Traversals**: We conservatively do *not* push filters through traversals yet.
//! - **Scans**: Filters cannot be pushed below scans (they are the leaves).
//! - **Joins**: Filter pushdown through joins is handled by separate logic (future work).
//!
//! # Safety
//!
//! Pushdown is safe when:
//! 1. **No Side Effects**: The operator being swapped doesn't produce side effects that the filter depends on.
//! 2. **Semantic Equivalence**: The result set remains identical.
//!    - **CRITICAL**: Filters must NOT be pushed past `Limit` or `Top-K` operations, as this changes the result set.

use crate::core::error::Result;
use crate::query::plan::{LogicalOp, LogicalPlan, UnaryOp};

use super::{OptimizationRule, Statistics, over_new_input, over_new_inputs, with_root};

/// Predicate pushdown optimization rule.
///
/// This rule moves Filter operations below Traverse and other operations
/// when possible, reducing intermediate result sizes.
///
/// # Example Transformation
///
/// **Before**: Filter is applied *after* sorting (expensive).
/// ```text
/// Filter(name = "Alice")
///   Sort(score DESC)
///     VectorSearch(...)
/// ```
///
/// **After**: Filter is applied *before* sorting (cheaper).
/// ```text
/// Sort(score DESC)
///   Filter(name = "Alice")
///     VectorSearch(...)
/// ```
///
/// # Complex Example
///
/// Pushing through multiple layers:
///
/// ```text
/// Filter(active = true)
///   Sort(created DESC)
///     VectorRank(top_k=None)
///       Scan(...)
/// ```
///
/// Becomes:
///
/// ```text
/// Sort(created DESC)
///   VectorRank(top_k=None)
///     Filter(active = true)  <-- Pushed down
///       Scan(...)
/// ```
///
/// ## Examples
///
/// ```rust
/// use aletheiadb::query::planner::rules::{OptimizationRule, PredicatePushdown};
/// use aletheiadb::query::planner::stats::Statistics;
/// use aletheiadb::query::plan::{LogicalPlan, LogicalOp, UnaryOp, ScanOp, SortKey};
/// use aletheiadb::query::ir::{Predicate, PredicateValue};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// // 1. Construct a sub-optimal plan: Filter is applied AFTER sorting
/// let scan = LogicalOp::Scan(ScanOp::NodeScan {
///     label: Some("Person".into()),
///     estimated_rows: Some(100),
/// });
/// let sort = LogicalOp::unary(
///     UnaryOp::Sort { key: SortKey::Score, descending: true },
///     scan
/// );
/// let filter = LogicalOp::unary(
///     UnaryOp::Filter(Predicate::Eq { key: "active".into(), value: PredicateValue::Bool(true) }),
///     sort
/// );
///
/// let plan = LogicalPlan::new(filter);
///
/// // 2. Apply the rule
/// let rule = PredicatePushdown;
/// let stats = Statistics::new();
/// let optimized_plan = rule.apply(&plan, &stats)?.unwrap();
///
/// // 3. The rule pushed the Filter BELOW the Sort
/// let expected_plan = LogicalPlan::new(
///     LogicalOp::unary(
///         UnaryOp::Sort { key: SortKey::Score, descending: true },
///         LogicalOp::unary(
///             UnaryOp::Filter(Predicate::Eq { key: "active".into(), value: PredicateValue::Bool(true) }),
///             LogicalOp::Scan(ScanOp::NodeScan { label: Some("Person".into()), estimated_rows: Some(100) })
///         )
///     )
/// );
/// assert_eq!(optimized_plan, expected_plan);
/// # Ok(())
/// # }
/// ```
pub struct PredicatePushdown;

impl OptimizationRule for PredicatePushdown {
    fn name(&self) -> &'static str {
        "predicate-pushdown"
    }

    fn apply(&self, plan: &LogicalPlan, _stats: &Statistics) -> Result<Option<LogicalPlan>> {
        Ok(self.push_down(&plan.root).map(|root| with_root(plan, root)))
    }
}

impl PredicatePushdown {
    /// Recursively push down filters where possible.
    ///
    /// This method traverses the plan tree. When it encounters a `Filter` operator,
    /// it attempts to move it below its input operator if that operator type allows it.
    /// Returns the rewritten tree, or `None` when no filter moves.
    fn push_down(&self, op: &LogicalOp) -> Option<LogicalOp> {
        match op {
            // Filter operation: this is what we want to push down
            LogicalOp::Unary {
                op: filter @ UnaryOp::Filter(_),
                input,
            } => {
                // First, recursively optimize the input (bottom-up approach)
                let new_input = self.push_down(input);

                // Check if we can push the filter below the optimized input operator
                match new_input.as_ref().unwrap_or(input) {
                    // PUSH: VectorRank
                    // Only safe if top_k is None (pure re-scoring).
                    // If top_k is set, pushing filter changes semantics (Top-K then Filter != Filter then Top-K).
                    //
                    // PUSH: Sort
                    // Filter(Sort(Input)) -> Sort(Filter(Input))
                    // Safe because sorting is purely a reordering operation.
                    LogicalOp::Unary {
                        op: below @ (UnaryOp::VectorRank { top_k: None, .. } | UnaryOp::Sort { .. }),
                        input: below_input,
                    } => Some(LogicalOp::unary(
                        below.clone(),
                        LogicalOp::unary(filter.clone(), (**below_input).clone()),
                    )),

                    // STOP: keep the filter where it is. Scans are the source.
                    // For a traversal we would need to know if the predicate
                    // applies to the source or the target.
                    _ => over_new_input(filter, new_input),
                }
            }

            // Not a filter: just recurse down (pass-through)
            LogicalOp::Unary { op, input } => over_new_input(op, self.push_down(input)),

            // Binary op: recurse down both branches
            LogicalOp::Binary { op, left, right } => over_new_inputs(
                op,
                (left, self.push_down(left)),
                (right, self.push_down(right)),
            ),

            // Leaf nodes: no change possible
            LogicalOp::Scan(_) | LogicalOp::Empty => None,
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sentry_tests;
