//! Filter-Scan Fusion Optimization
//!
//! When a `Filter(Eq { key, value })` sits directly above a `Scan(NodeScan { label: Some(l) })`,
//! fuse them into a single `Scan(PropertyScan { label, key, value })`. This avoids the full
//! scan + per-node predicate evaluation by delegating to `CurrentStorage::find_nodes_by_property`.
//!
//! A `Filter(And([..]))` with an equality conjunct fuses the same way: the
//! first such conjunct becomes the `PropertyScan`, and the other conjuncts
//! stay in a `Filter` above it. A row passes `WHERE` only when every conjunct
//! is TRUE (openCypher three-valued `AND`), and each conjunct is evaluated on
//! the row alone, so checking one conjunct in the scan and the rest in the
//! filter keeps the same rows.
//!
//! `PropertyScan` reads current storage only. A plan whose temporal context
//! pins a time (`AS OF`, `BETWEEN`) is left unfused, so the label scan lowers
//! to `TemporalNodeScan` / `TemporalNodeRangeScan` and the filter runs on the
//! properties each node had at that time.

use crate::core::error::Result;
use crate::query::ir::Predicate;
use crate::query::plan::{LogicalOp, LogicalPlan, ScanOp, UnaryOp};

use super::{OptimizationRule, Statistics, over_new_input, over_new_inputs, with_root};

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
/// An `And` whose conjuncts include an `Eq` fuses that `Eq` and keeps the
/// rest as a filter:
///
/// ```text
/// Filter(And([Eq { key: "city", .. }, Gt { key: "age", .. }]))
///   NodeScan { label: Some("Person") }
/// ```
///
/// becomes
///
/// ```text
/// Filter(Gt { key: "age", .. })
///   PropertyScan { label: "Person", key: "city", .. }
/// ```
///
/// Other predicates and scans without a label are left unchanged, and so is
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
    fn name(&self) -> &'static str {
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

        Ok(self.fuse(&plan.root).map(|root| with_root(plan, root)))
    }
}

impl FilterScanFusion {
    /// Returns the rewritten tree, or `None` when nothing fuses.
    fn fuse(&self, op: &LogicalOp) -> Option<LogicalOp> {
        match op {
            // Pattern: Filter(Eq { key, value }) over NodeScan { label: Some(l) }
            // Skip pseudo-keys like "__aletheia_label" which are internal label filters, not properties.
            LogicalOp::Unary {
                op: filter @ UnaryOp::Filter(Predicate::Eq { key, value }),
                input,
            } if !key.starts_with('_') => {
                // First, recursively optimize the input
                let new_input = self.fuse(input);

                // Check if the (possibly optimized) input is a labeled NodeScan
                if let LogicalOp::Scan(ScanOp::NodeScan {
                    label: Some(label), ..
                }) = new_input.as_ref().unwrap_or(input)
                {
                    // Fuse into PropertyScan
                    return Some(LogicalOp::Scan(ScanOp::PropertyScan {
                        label: label.clone(),
                        key: key.clone(),
                        value: value.clone(),
                    }));
                }

                // Can't fuse - keep the filter
                over_new_input(filter, new_input)
            }

            // Pattern: Filter(And([.., Eq { key, value }, ..])) over
            // NodeScan { label: Some(l) }: fuse the first equality conjunct.
            LogicalOp::Unary {
                op: filter @ UnaryOp::Filter(Predicate::And(conjuncts)),
                input,
            } => {
                let new_input = self.fuse(input);
                if let LogicalOp::Scan(ScanOp::NodeScan {
                    label: Some(label), ..
                }) = new_input.as_ref().unwrap_or(input)
                    && let Some((pos, key, value)) = first_fusable_eq(conjuncts)
                {
                    let scan = LogicalOp::Scan(ScanOp::PropertyScan {
                        label: label.clone(),
                        key: key.clone(),
                        value: value.clone(),
                    });
                    let mut rest: Vec<Predicate> = Vec::with_capacity(conjuncts.len() - 1);
                    rest.extend(conjuncts[..pos].iter().cloned());
                    rest.extend(conjuncts[pos + 1..].iter().cloned());
                    let fused = match rest.len() {
                        0 => scan,
                        1 => LogicalOp::unary(UnaryOp::Filter(rest.swap_remove(0)), scan),
                        _ => LogicalOp::unary(UnaryOp::Filter(Predicate::And(rest)), scan),
                    };
                    return Some(fused);
                }
                over_new_input(filter, new_input)
            }

            // Non-filter unary: recurse
            LogicalOp::Unary { op, input } => over_new_input(op, self.fuse(input)),

            // Binary: recurse both branches
            LogicalOp::Binary { op, left, right } => {
                over_new_inputs(op, (left, self.fuse(left)), (right, self.fuse(right)))
            }

            // Leaf nodes: no change
            LogicalOp::Scan(_) | LogicalOp::Empty => None,
        }
    }
}

/// The first conjunct that a `PropertyScan` can answer: an `Eq` on a real
/// property (keys starting with `_`, such as `_label`, are internal filters).
/// Returns its position, key and value. This rule cannot see which keys are
/// indexed; physical planning may move the scan to a later conjunct whose
/// equality index holds fewer nodes (`super::super::index_choice`).
fn first_fusable_eq(
    conjuncts: &[Predicate],
) -> Option<(usize, &String, &crate::query::ir::PredicateValue)> {
    conjuncts
        .iter()
        .enumerate()
        .find_map(|(pos, conjunct)| match conjunct {
            Predicate::Eq { key, value } if !key.starts_with('_') => Some((pos, key, value)),
            _ => None,
        })
}

#[cfg(test)]
mod tests;
