//! Start of a pattern from the index of a later node.
//!
//! `MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE c.name = 'X'` starts at each
//! `Person`, although an index leads to the company and its incoming edges lead
//! to the people. This rewrite puts a [`PhysicalOp::PatternEndScan`] in the place
//! of the scan of the first node.
//!
//! # Invariant
//!
//! The new scan returns every first node that can reach a node the index returns,
//! by ascending id, as the label scan does. It can return more: the hops and the
//! filters stay above it and run as before. So the rows and their order do not
//! change.

use super::index_choice;
use super::index_range::{self, MIN_SELECTIVITY};
use super::index_values;
use crate::query::executor::iterators::predicate_to_property_value;
use crate::query::ir::{Predicate, VariableOp};
use crate::query::planner::physical::{PatternHop, PhysicalOp};
use crate::storage::current::CurrentStorage;

/// What an operator above the scan of the first node means for the rewrite.
enum Step {
    Filter(Predicate),
    Hop(PatternHop),
    /// Passes each row on with the same node.
    Pass,
    /// Rows above it do not each come from one path from the first node.
    Stop,
}

fn step(op: &PhysicalOp) -> Step {
    match op {
        PhysicalOp::Filter { predicate, .. } => Step::Filter(predicate.clone()),
        PhysicalOp::IndexedTraversal {
            direction,
            labels,
            min_depth,
            depth,
            temporal_context: None,
            ..
        } => Step::Hop(PatternHop {
            direction: *direction,
            labels: labels.clone(),
            min_depth: *min_depth,
            depth: *depth,
        }),
        PhysicalOp::Variables {
            op: VariableOp::Save(_) | VariableOp::SaveEdge(_),
            ..
        } => Step::Pass,
        _ => Step::Stop,
    }
}

/// The most rows `op` pulls from its input when at most `limit` rows are pulled
/// from `op` and no filter drops any.
fn pulled(op: &PhysicalOp, limit: Option<usize>) -> Option<usize> {
    match op {
        PhysicalOp::Limit { count, offset, .. } => {
            let count = limit.map_or(*count, |limit| limit.min(*count));
            Some(count.saturating_add(*offset))
        }
        PhysicalOp::Sort { .. }
        | PhysicalOp::Aggregate { .. }
        | PhysicalOp::Count { .. }
        | PhysicalOp::VectorRerank { .. }
        | PhysicalOp::ExactVectorSearch { .. } => None,
        _ => limit,
    }
}

fn input_mut(op: &mut PhysicalOp) -> Option<&mut PhysicalOp> {
    match op {
        PhysicalOp::Limit { input, .. }
        | PhysicalOp::Sort { input, .. }
        | PhysicalOp::Aggregate { input, .. }
        | PhysicalOp::Count { input }
        | PhysicalOp::Distinct { input }
        | PhysicalOp::Project { input, .. }
        | PhysicalOp::ProjectProvenance { input, .. }
        | PhysicalOp::Variables { input, .. }
        | PhysicalOp::VectorScore { input, .. }
        | PhysicalOp::VectorRerank { input, .. }
        | PhysicalOp::ExactVectorSearch { input, .. }
        | PhysicalOp::OptionalApply { input, .. }
        | PhysicalOp::Filter { input, .. }
        | PhysicalOp::IndexedTraversal { input, .. } => Some(input),
        _ => None,
    }
}

/// Start the pattern under `root` from the index of a later node, if that reads
/// far fewer nodes.
pub(super) fn start_from_a_later_node(storage: &CurrentStorage, root: &mut PhysicalOp) {
    let mut above = Vec::new();
    let mut limit = None;
    let mut op = root;
    let first_rows = loop {
        if let Some(rows) = first_node_rows(storage, op) {
            break rows;
        }
        limit = pulled(op, limit);
        above.push(step(op));
        let Some(input) = input_mut(op) else {
            return;
        };
        op = input;
    };

    // A scan that streams stops when a limit has its rows. It reads about
    // `limit * first_rows / found` nodes, and this one reads `found`.
    let streamed = limit.map_or(usize::MAX, |limit| limit.saturating_mul(first_rows).isqrt());
    let max_edges = (first_rows / MIN_SELECTIVITY).min(streamed);
    let Some((hops, end, estimated_rows)) = best_end(storage, above, max_edges) else {
        return;
    };
    let scan = |label| PhysicalOp::PatternEndScan {
        label,
        hops,
        end: Box::new(end),
        max_edges,
        estimated_rows,
    };
    *op = match std::mem::replace(op, PhysicalOp::Empty) {
        PhysicalOp::NodeScan { label, .. } => scan(label),
        PhysicalOp::PropertyScan {
            label, key, value, ..
        } => PhysicalOp::Filter {
            input: Box::new(scan(Some(label))),
            // The new scan does not check the equality.
            predicate: Predicate::Eq { key, value },
        },
        // The whole `WHERE` is in the filter above these.
        PhysicalOp::PropertyRangeScan { label, .. }
        | PhysicalOp::PropertyValuesScan { label, .. } => scan(Some(label)),
        other => other,
    };
}

/// How many nodes `op` reads, if it is a scan of the first node that the rewrite
/// can replace.
fn first_node_rows(storage: &CurrentStorage, op: &PhysicalOp) -> Option<usize> {
    match op {
        PhysicalOp::NodeScan { label: None, .. } => Some(storage.node_count()),
        PhysicalOp::NodeScan {
            label: Some(label), ..
        } => Some(storage.label_node_count(label)),
        PhysicalOp::PropertyScan {
            label, key, value, ..
        } => Some(
            storage
                .indexed_property_match_count(label, key, &predicate_to_property_value(value))
                .unwrap_or_else(|| storage.label_node_count(label)),
        ),
        PhysicalOp::PropertyRangeScan { estimated_rows, .. }
        | PhysicalOp::PropertyValuesScan { estimated_rows, .. } => Some(*estimated_rows),
        _ => None,
    }
}

/// The later node whose index returns the fewest nodes, and at most `max_rows`:
/// the hops to it, the scan of its index, and the rows of that scan. `above` has
/// the steps from the root down.
fn best_end(
    storage: &CurrentStorage,
    above: Vec<Step>,
    max_rows: usize,
) -> Option<(Vec<PatternHop>, PhysicalOp, usize)> {
    let mut hops: Vec<PatternHop> = Vec::new();
    // The conditions on the node that `hops` reach.
    let mut conjuncts = Vec::new();
    let mut best: Option<(usize, PhysicalOp, usize)> = None;
    let mut steps = above.into_iter().rev();
    loop {
        let step = steps.next().unwrap_or(Step::Stop);
        match step {
            Step::Pass => {}
            Step::Filter(predicate) => push_conjuncts(predicate, &mut conjuncts),
            Step::Hop(_) | Step::Stop => {
                let conditions = Predicate::And(std::mem::take(&mut conjuncts));
                // On a tie, the end with fewer hops.
                let below = best
                    .as_ref()
                    .map_or(max_rows.saturating_add(1), |(_, _, rows)| *rows);
                if !hops.is_empty()
                    && let Some((end, rows)) = index_scan(storage, &conditions, below)
                {
                    best = Some((hops.len(), end, rows));
                }
                let Step::Hop(hop) = step else { break };
                hops.push(hop);
            }
        }
    }
    let (count, end, rows) = best?;
    hops.truncate(count);
    Some((hops, end, rows))
}

fn push_conjuncts(predicate: Predicate, out: &mut Vec<Predicate>) {
    match predicate {
        Predicate::And(all) => all.into_iter().for_each(|one| push_conjuncts(one, out)),
        one => out.push(one),
    }
}

/// The index scan with the fewest rows, and fewer than `below`, that returns
/// every node for which `conditions` can be true.
fn index_scan(
    storage: &CurrentStorage,
    conditions: &Predicate,
    below: usize,
) -> Option<(PhysicalOp, usize)> {
    let Predicate::And(conjuncts) = conditions else {
        return None;
    };
    let id = conjuncts.iter().find_map(|conjunct| match conjunct {
        Predicate::HasNodeId(id) => Some(*id),
        _ => None,
    });
    if let Some(id) = id {
        let scan = PhysicalOp::NodeLookup { node_ids: vec![id] };
        return (below > 1).then_some((scan, 1));
    }
    let label = conjuncts.iter().find_map(|conjunct| match conjunct {
        Predicate::HasLabel(label) => Some(label),
        _ => None,
    })?;

    let mut best = None;
    let mut below = below;
    // A key that no node ever had counts as zero rows, also without an index.
    let indexed = |key: &str| storage.has_property_index(label, key);
    for (key, value) in index_choice::equalities(conditions).filter(|(key, _)| indexed(key)) {
        let rows =
            storage.indexed_property_match_count(label, key, &predicate_to_property_value(value));
        if let Some(rows) = rows.filter(|rows| *rows < below) {
            below = rows;
            best = Some(PhysicalOp::PropertyScan {
                label: label.clone(),
                key: key.clone(),
                value: value.clone(),
                estimated_rows: rows,
            });
        }
    }
    if let Some(choice) = index_values::best_value_list(storage, label, conditions, below)
        && indexed(&choice.key)
    {
        below = choice.rows;
        best = Some(PhysicalOp::PropertyValuesScan {
            label: label.clone(),
            key: choice.key,
            values: choice.values,
            estimated_rows: choice.rows,
        });
    }
    if let Some(choice) =
        index_range::range_for_equality_scan(storage, label, conditions, Some(below))
    {
        below = choice.rows;
        best = Some(PhysicalOp::PropertyRangeScan {
            label: label.clone(),
            key: choice.key,
            range: choice.range,
            estimated_rows: choice.rows,
        });
    }
    best.map(|scan| (scan, below))
}

#[cfg(test)]
mod tests;
