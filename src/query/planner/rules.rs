//! Query Optimization Rules
//!
//! Defines optimization rules that transform logical plans to more
//! efficient forms. Rules are applied iteratively until no more
//! transformations are possible.
//!
//! # Architecture
//!
//! Each rule implements [`OptimizationRule`] and is a stateless, zero-size
//! struct.  The rule engine (in `planner/mod.rs`) applies rules in a fixed
//! order, repeating until a full pass produces no changes (fixpoint).
//!
//! # Available Rules
//!
//! | Rule | Module | Purpose |
//! |------|--------|---------|
//! | [`PredicatePushdown`] | `predicate_pushdown` | Moves `Filter` nodes as close to data sources as possible, reducing row count early. |
//! | [`FilterScanFusion`] | `filter_scan_fusion` | Merges `Filter(Eq)` + `NodeScan` into a single `PropertyScan`, delegating to the storage index. A `Filter(And)` fuses its first `Eq` conjunct and keeps the rest as a filter; physical planning then moves the scan to the conjunct with the smallest equality-index bucket (`index_choice`). |
//! | [`LimitPushdown`] | `limit_pushdown` | Propagates `Limit` through safe operators to enable early termination (top-k). |
//! | [`OperationReordering`] | `operation_reordering` | Reorders filters and joins by cost/selectivity to minimise total work. |
//!
//! # Rule Ordering
//!
//! Rules run in the order returned by [`default_rules`]:
//!
//! 1. **`PredicatePushdown`** – runs first so that subsequent rules see
//!    filters already as close to scan nodes as possible.
//! 2. **`FilterScanFusion`** – depends on predicate pushdown having placed
//!    `Filter` nodes directly above `Scan` nodes.
//! 3. **`LimitPushdown`** – runs after fusion so it can push limits through
//!    the fused `PropertyScan`.
//! 4. **`OperationReordering`** – runs last with full cost information so it
//!    can make globally optimal decisions about join/filter order.

use crate::core::error::Result;
use crate::query::plan::{BinaryOp, LogicalOp, LogicalPlan, UnaryOp};

use super::stats::Statistics;

mod filter_scan_fusion;
mod limit_pushdown;
mod operation_reordering;
mod predicate_pushdown;

pub use filter_scan_fusion::FilterScanFusion;
pub use limit_pushdown::LimitPushdown;
pub use operation_reordering::OperationReordering;
pub use predicate_pushdown::PredicatePushdown;

/// Trait for optimization rules.
///
/// Each rule attempts to transform a logical plan into a more efficient form.
/// Rules should return `Ok(Some(new_plan))` if a transformation was applied,
/// or `Ok(None)` if the rule doesn't apply.
pub trait OptimizationRule: Send + Sync {
    /// Name of this rule (for debugging/tracing)
    fn name(&self) -> &str;

    /// Attempt to apply this rule to a logical plan.
    ///
    /// Returns:
    /// - `Ok(Some(plan))` if the rule was applied
    /// - `Ok(None)` if the rule doesn't apply
    /// - `Err(e)` if an error occurred
    fn apply(&self, plan: &LogicalPlan, stats: &Statistics) -> Result<Option<LogicalPlan>>;
}

/// `plan` with a new operator tree.
fn with_root(plan: &LogicalPlan, root: LogicalOp) -> LogicalPlan {
    LogicalPlan {
        root,
        temporal_context: plan.temporal_context.clone(),
        hints: plan.hints.clone(),
    }
}

/// `op` over its rewritten input, or `None` when the input did not change.
///
/// The rules' tree walks return `None` for an unchanged subtree, so a rule
/// that does not apply copies nothing. Every query runs every rule, and most
/// rules do not apply.
fn over_new_input(op: &UnaryOp, new_input: Option<LogicalOp>) -> Option<LogicalOp> {
    new_input.map(|input| LogicalOp::unary(op.clone(), input))
}

/// `op` over its rewritten inputs, or `None` when neither input changed.
fn over_new_inputs(
    op: &BinaryOp,
    (left, new_left): (&LogicalOp, Option<LogicalOp>),
    (right, new_right): (&LogicalOp, Option<LogicalOp>),
) -> Option<LogicalOp> {
    if new_left.is_none() && new_right.is_none() {
        return None;
    }
    Some(LogicalOp::binary(
        op.clone(),
        new_left.unwrap_or_else(|| left.clone()),
        new_right.unwrap_or_else(|| right.clone()),
    ))
}

/// Create the default set of optimization rules.
#[must_use]
pub fn default_rules() -> Vec<Box<dyn OptimizationRule>> {
    vec![
        Box::new(PredicatePushdown),
        Box::new(FilterScanFusion),
        Box::new(LimitPushdown),
        Box::new(OperationReordering),
    ]
}

#[cfg(test)]
mod tests;
