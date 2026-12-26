//! Limit Pushdown Optimization
//!
//! Propagates LIMIT operations down through the plan tree where safe,
//! enabling early termination and reducing work.

use crate::core::error::Result;
use crate::query::plan::{LogicalOp, LogicalPlan, UnaryOp};

use super::{OptimizationRule, Statistics, over_new_input, over_new_inputs, with_root};

/// Limit pushdown optimization rule.
///
/// This rule propagates LIMIT operations through certain operators
/// to enable early termination. This is particularly useful for
/// vector search and top-k queries.
///
/// # Example Transformation
///
/// Before:
/// ```text
/// Limit(10)
///   Sort(score DESC)
///     Traverse(KNOWS)
///       NodeLookup([1])
/// ```
///
/// After:
/// ```text
/// Limit(10)
///   Sort(score DESC, limit: 10)  // Top-K sort
///     Traverse(KNOWS)
///       NodeLookup([1])
/// ```
///
/// ## Examples
///
/// ```rust
/// use aletheiadb::query::planner::rules::{OptimizationRule, LimitPushdown};
/// use aletheiadb::query::planner::stats::Statistics;
/// use aletheiadb::query::plan::{LogicalPlan, LogicalOp, UnaryOp, ScanOp, SortKey};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// // 1. Construct a plan where LIMIT is separated from VectorRank
/// let scan = LogicalOp::Scan(ScanOp::NodeScan {
///     label: Some("Person".into()),
///     estimated_rows: Some(100),
/// });
/// let rank = LogicalOp::unary(
///     UnaryOp::VectorRank {
///         embedding: vec![0.1, 0.2].into(),
///         top_k: None, // Missing limit!
///         property_key: None,
///         metric: Some(aletheiadb::core::vector::DistanceMetric::Cosine),
///         threshold: None,
///         score_alias: None,
///     },
///     scan
/// );
/// let limit = LogicalOp::unary(UnaryOp::Limit(10), rank);
///
/// let plan = LogicalPlan { root: limit, temporal_context: None, hints: Default::default() };
///
/// // 2. Apply the rule
/// let rule = LimitPushdown;
/// let stats = Statistics::new();
/// let optimized_plan = rule.apply(&plan, &stats)?.unwrap(); // unwraps if `changed == true`
///
/// // 3. The rule preserves the outer Limit but ALSO pushes it down to VectorRank
/// if let LogicalOp::Unary { op: UnaryOp::Limit(10), input } = optimized_plan.root {
///     assert!(matches!(
///         *input,
///         LogicalOp::Unary { op: UnaryOp::VectorRank { top_k: Some(10), .. }, .. }
///     ));
/// } else {
///     panic!("Expected Limit operator at root");
/// }
/// # Ok(())
/// # }
/// ```
pub struct LimitPushdown;

impl OptimizationRule for LimitPushdown {
    fn name(&self) -> &'static str {
        "limit-pushdown"
    }

    fn apply(&self, plan: &LogicalPlan, _stats: &Statistics) -> Result<Option<LogicalPlan>> {
        Ok(self
            .push_down(&plan.root, None)
            .map(|root| with_root(plan, root)))
    }
}

impl LimitPushdown {
    /// Recursively push down limit information where possible.
    ///
    /// `limit` is Some(n) if there's a LIMIT above that we might propagate.
    /// Returns the rewritten tree, or `None` when no limit changes it.
    fn push_down(&self, op: &LogicalOp, limit: Option<usize>) -> Option<LogicalOp> {
        match op {
            // Limit operation: propagate limit value down
            LogicalOp::Unary {
                op: UnaryOp::Limit(n),
                input,
            } => {
                // Use the smaller of the two limits
                let effective_limit = limit.map_or(*n, |l| l.min(*n));
                let new_input = self.push_down(input, Some(effective_limit));

                // If the child is also a Limit, we can combine them
                if let LogicalOp::Unary {
                    op: UnaryOp::Limit(child_limit),
                    input: child_input,
                } = new_input.as_ref().unwrap_or(input)
                {
                    let combined_limit = effective_limit.min(*child_limit);
                    return Some(LogicalOp::unary(
                        UnaryOp::Limit(combined_limit),
                        (**child_input).clone(),
                    ));
                }

                if new_input.is_none() && effective_limit == *n {
                    return None;
                }
                Some(LogicalOp::unary(
                    UnaryOp::Limit(effective_limit),
                    new_input.unwrap_or_else(|| (**input).clone()),
                ))
            }

            // VectorRank: can use limit hint for top-k optimization
            LogicalOp::Unary {
                op: rank @ UnaryOp::VectorRank { top_k, .. },
                input,
            } => {
                let new_input = self.push_down(input, None);

                // If there's a limit and it's smaller than current top_k, use it
                let new_top_k = match (limit, *top_k) {
                    (Some(l), Some(k)) => Some(l.min(k)),
                    (Some(l), None) => Some(l),
                    (None, k) => k,
                };
                if new_top_k == *top_k {
                    return over_new_input(rank, new_input);
                }

                let mut new_rank = rank.clone();
                if let UnaryOp::VectorRank { top_k, .. } = &mut new_rank {
                    *top_k = new_top_k;
                }
                Some(LogicalOp::unary(
                    new_rank,
                    new_input.unwrap_or_else(|| (**input).clone()),
                ))
            }

            // Project: propagate limit through (projection doesn't change row count)
            LogicalOp::Unary {
                op: project @ UnaryOp::Project(_),
                input,
            } => over_new_input(project, self.push_down(input, limit)),

            // Other unary ops: recursively optimize, without the limit. A
            // filter reduces the row count, so a strict limit cannot pass it. A
            // sort needs every row; its top-k is chosen at the physical level.
            LogicalOp::Unary { op, input } => over_new_input(op, self.push_down(input, None)),

            // Binary: recursively optimize both branches (don't propagate limit)
            LogicalOp::Binary { op, left, right } => over_new_inputs(
                op,
                (left, self.push_down(left, None)),
                (right, self.push_down(right, None)),
            ),

            // Leaf nodes: no change
            LogicalOp::Scan(_) | LogicalOp::Empty => None,
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sentry_tests;
