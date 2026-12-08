//! Filter-Scan Fusion Optimization
//!
//! When a `Filter(Eq { key, value })` sits directly above a `Scan(NodeScan { label: Some(l) })`,
//! fuse them into a single `Scan(PropertyScan { label, key, value })`. This avoids the full
//! scan + per-node predicate evaluation by delegating to `CurrentStorage::find_nodes_by_property`.
//!
//! `PropertyScan` reads current storage only. A plan whose temporal context
//! pins a time (`AS OF`, `BETWEEN`) is left unfused, so the label scan lowers
//! to `TemporalNodeScan` / `TemporalNodeRangeScan` and the filter runs on the
//! properties each node had at that time.

use crate::core::error::Result;
use crate::query::ir::Predicate;
use crate::query::plan::{LogicalOp, LogicalPlan, ScanOp, UnaryOp};

use super::{OptimizationRule, Statistics};

/// Fuses `Filter(Eq)` + `NodeScan(label)` into a single `PropertyScan`.
///
/// # Example Transformation
///
/// **Before**:
/// ```text
/// Filter(Eq { key: "name", value: "Alice" })
///   NodeScan { label: Some("Person") }
/// ```
///
/// **After**:
/// ```text
/// PropertyScan { label: "Person", key: "name", value: "Alice" }
/// ```
///
/// Non-Eq predicates and scans without a label are left unchanged, and so is
/// every plan whose temporal context pins a time
/// ([`TemporalContext::pins_time`](crate::query::plan::TemporalContext::pins_time)).
///
/// ## Examples
///
/// ```rust
/// use aletheiadb::query::planner::rules::{OptimizationRule, FilterScanFusion};
/// use aletheiadb::query::planner::stats::Statistics;
/// use aletheiadb::query::plan::{LogicalPlan, LogicalOp, UnaryOp, ScanOp};
/// use aletheiadb::query::ir::{Predicate, PredicateValue};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// // 1. Construct a sub-optimal plan: Filter on Top of NodeScan
/// let scan = LogicalOp::Scan(ScanOp::NodeScan {
///     label: Some("Person".into()),
///     estimated_rows: Some(100),
/// });
/// let filter = LogicalOp::unary(
///     UnaryOp::Filter(Predicate::Eq {
///         key: "name".into(),
///         value: PredicateValue::String("Alice".into())
///     }),
///     scan
/// );
///
/// let plan = LogicalPlan { root: filter, temporal_context: None, hints: Default::default() };
///
/// // 2. Apply the rule
/// let rule = FilterScanFusion;
/// let stats = Statistics::new();
/// let optimized_plan = rule.apply(&plan, &stats)?.unwrap(); // unwraps if `changed == true`
///
/// // 3. The rule fuses them into a single PropertyScan
/// assert!(matches!(
///     optimized_plan.root,
///     LogicalOp::Scan(ScanOp::PropertyScan { .. })
/// ));
/// # Ok(())
/// # }
/// ```
pub struct FilterScanFusion;

impl OptimizationRule for FilterScanFusion {
    fn name(&self) -> &str {
        "filter-scan-fusion"
    }

    fn apply(&self, plan: &LogicalPlan, _stats: &Statistics) -> Result<Option<LogicalPlan>> {
        // The fused PropertyScan reads current storage. Under AS OF or
        // BETWEEN it would answer from present-day properties.
        if plan
            .temporal_context
            .as_ref()
            .is_some_and(|ctx| ctx.pins_time())
        {
            return Ok(None);
        }

        let (new_root, changed) = self.fuse(&plan.root)?;

        if changed {
            Ok(Some(LogicalPlan {
                root: new_root,
                temporal_context: plan.temporal_context.clone(),
                hints: plan.hints.clone(),
            }))
        } else {
            Ok(None)
        }
    }
}

impl FilterScanFusion {
    fn fuse(&self, op: &LogicalOp) -> Result<(LogicalOp, bool)> {
        match op {
            // Pattern: Filter(Eq { key, value }) over NodeScan { label: Some(l) }
            // Skip pseudo-keys like "_label" which are internal label filters, not properties.
            LogicalOp::Unary {
                op: UnaryOp::Filter(Predicate::Eq { key, value }),
                input,
            } if !key.starts_with('_') => {
                // First, recursively optimize the input
                let (optimized_input, input_changed) = self.fuse(input)?;

                // Check if the (possibly optimized) input is a labeled NodeScan
                if let LogicalOp::Scan(ScanOp::NodeScan {
                    label: Some(label), ..
                }) = &optimized_input
                {
                    // Fuse into PropertyScan
                    return Ok((
                        LogicalOp::Scan(ScanOp::PropertyScan {
                            label: label.clone(),
                            key: key.clone(),
                            value: value.clone(),
                        }),
                        true,
                    ));
                }

                // Can't fuse - keep the filter
                Ok((
                    LogicalOp::unary(
                        UnaryOp::Filter(Predicate::Eq {
                            key: key.clone(),
                            value: value.clone(),
                        }),
                        optimized_input,
                    ),
                    input_changed,
                ))
            }

            // Non-filter unary: recurse
            LogicalOp::Unary { op, input } => {
                let (optimized_input, changed) = self.fuse(input)?;
                Ok((LogicalOp::unary(op.clone(), optimized_input), changed))
            }

            // Binary: recurse both branches
            LogicalOp::Binary { op, left, right } => {
                let (opt_left, left_changed) = self.fuse(left)?;
                let (opt_right, right_changed) = self.fuse(right)?;
                Ok((
                    LogicalOp::binary(op.clone(), opt_left, opt_right),
                    left_changed || right_changed,
                ))
            }

            // Leaf nodes: no change
            LogicalOp::Scan(_) | LogicalOp::Empty => Ok((op.clone(), false)),
        }
    }
}

#[cfg(test)]
mod tests;
