//! Use of ordered property indexes: ranges of a `WHERE`, and `ORDER BY` with a
//! `LIMIT`.
//!
//! # Invariants
//!
//! - A range scan returns every node of the label for which the range
//!   conjuncts can be true, by ascending id, as the label scan does. The
//!   whole predicate stays in the filter above it, so the rows and their order
//!   do not change.
//! - An order scan returns the nodes of the label in the order of the sort
//!   above it. The sort stays in the plan. It stops after the rows its limit
//!   needs, because the later rows cannot come before them.

use crate::index::ordered_property_index::ValueRange;
use crate::query::executor::iterators::predicate_to_property_value;
use crate::query::ir::{Predicate, SortKey, VariableOp};
use crate::query::planner::physical::PhysicalOp;
use crate::storage::current::CurrentStorage;

/// The most index entries that planning counts. A larger range counts as this
/// many rows.
const COUNT_CAP: usize = 100_000;

/// The scan of an equality without an index reads the property in place, but
/// a range scan loads each node. So a range replaces it only if it keeps less
/// than one node in this many.
const MIN_SELECTIVITY: usize = 4;

/// A range that an ordered index answers.
#[derive(Debug)]
pub(super) struct RangeChoice {
    pub(super) key: String,
    pub(super) range: ValueRange,
    pub(super) rows: usize,
}

/// The values of a property for which `predicate` can be true, if it is a
/// range predicate. Keys that start with `_` are internal filters.
fn predicate_range(predicate: &Predicate) -> Option<(&str, ValueRange)> {
    let (key, range) = match predicate {
        Predicate::Gt { key, value } => (
            key,
            ValueRange::above(predicate_to_property_value(value), false),
        ),
        Predicate::Gte { key, value } => (
            key,
            ValueRange::above(predicate_to_property_value(value), true),
        ),
        Predicate::Lt { key, value } => (
            key,
            ValueRange::below(predicate_to_property_value(value), false),
        ),
        Predicate::Lte { key, value } => (
            key,
            ValueRange::below(predicate_to_property_value(value), true),
        ),
        Predicate::StartsWith { key, prefix } => (key, Some(ValueRange::prefix(prefix))),
        _ => return None,
    };
    (!key.starts_with('_')).then_some((key.as_str(), range?))
}

/// The ranges of the top-level conjuncts, one for each property.
fn conjunct_ranges(predicate: &Predicate) -> Vec<(&str, ValueRange)> {
    let conjuncts = match predicate {
        Predicate::And(conjuncts) => conjuncts.as_slice(),
        single => std::slice::from_ref(single),
    };
    let mut ranges: Vec<(&str, ValueRange)> = Vec::new();
    for (key, range) in conjuncts.iter().filter_map(predicate_range) {
        match ranges.iter_mut().find(|(k, _)| *k == key) {
            Some((_, merged)) => *merged = merged.clone().intersect(range),
            None => ranges.push((key, range)),
        }
    }
    ranges
}

/// The range of `predicate` that keeps the fewest nodes of `label`, if an
/// ordered index answers one with fewer rows than `below` gives for a label
/// of that many nodes.
fn best_range(
    storage: &CurrentStorage,
    label: &str,
    predicate: &Predicate,
    below: impl Fn(usize) -> Option<usize>,
) -> Option<RangeChoice> {
    let mut best: Option<RangeChoice> = None;
    for (key, range) in conjunct_ranges(predicate) {
        let Some(index) = storage.ordered_property_index(label, key) else {
            continue;
        };
        let limit = best
            .as_ref()
            .map(|b| b.rows)
            .or_else(|| below(index.len()))
            .map(|limit| limit.min(COUNT_CAP));
        let rows = index.count_in(&range, limit.unwrap_or(COUNT_CAP));
        if limit.is_none_or(|limit| rows < limit) {
            best = Some(RangeChoice {
                key: key.to_owned(),
                range,
                rows,
            });
        }
    }
    best
}

/// The range that replaces a label scan below `predicate`.
pub(super) fn range_for_label_scan(
    storage: &CurrentStorage,
    label: &str,
    predicate: &Predicate,
) -> Option<RangeChoice> {
    best_range(storage, label, predicate, |_| None)
}

/// The range that replaces an equality scan below `predicate`.
/// `equality_rows` is what the index of the equality returns, or `None` if the
/// equality has no index and its scan reads the whole label.
pub(super) fn range_for_equality_scan(
    storage: &CurrentStorage,
    label: &str,
    predicate: &Predicate,
    equality_rows: Option<usize>,
) -> Option<RangeChoice> {
    best_range(storage, label, predicate, |nodes| {
        Some(equality_rows.unwrap_or(nodes / MIN_SELECTIVITY))
    })
}

/// Read a label scan in index order where that lets a sort with a limit stop
/// early.
pub(super) fn use_index_order(storage: &CurrentStorage, op: &mut PhysicalOp) {
    apply_index_order(storage, op, None);
}

/// `limit` is how many rows the operators above pull from `op`, if they
/// pull a limited number.
fn apply_index_order(storage: &CurrentStorage, op: &mut PhysicalOp, limit: Option<usize>) {
    match op {
        PhysicalOp::Limit {
            input,
            count,
            offset,
        } => {
            let count = limit.map_or(*count, |limit| limit.min(*count));
            let pulled = count.saturating_add(*offset);
            apply_index_order(storage, input, (pulled != usize::MAX).then_some(pulled));
        }
        // The operators whose iterators pass `limit_hint` on.
        PhysicalOp::Variables { input, .. } | PhysicalOp::VectorScore { input, .. } => {
            apply_index_order(storage, input, limit);
        }
        // They read all their input, so no limit goes below them.
        PhysicalOp::Project { input, .. }
        | PhysicalOp::ProjectProvenance { input, .. }
        | PhysicalOp::Distinct { input }
        | PhysicalOp::Filter { input, .. }
        | PhysicalOp::Aggregate { input, .. }
        | PhysicalOp::Count { input }
        | PhysicalOp::IndexedTraversal { input, .. } => apply_index_order(storage, input, None),
        PhysicalOp::Sort { input, keys } => {
            if let (Some(limit), [(SortKey::Property(key), descending)]) = (limit, keys.as_slice())
            {
                order_source(storage, input, key, *descending, limit);
            }
        }
        _ => {}
    }
}

/// Replace the label scan below a sort by a scan in the order of the sort, if
/// there is an index for it. Only operators that keep the order of the rows
/// can be between the two.
fn order_source(
    storage: &CurrentStorage,
    op: &mut PhysicalOp,
    sort_key: &str,
    descending: bool,
    limit: usize,
) {
    let (label, range) = match op {
        PhysicalOp::Filter { input, .. }
        | PhysicalOp::Variables {
            input,
            op: VariableOp::Save(_) | VariableOp::Select(_),
        } => return order_source(storage, input, sort_key, descending, limit),
        PhysicalOp::NodeScan {
            label: Some(label), ..
        } => (label, None),
        PhysicalOp::PropertyRangeScan {
            label, key, range, ..
        } if key == sort_key => (label, Some(range.clone())),
        _ => return,
    };
    if storage.ordered_property_index(label, sort_key).is_none() {
        return;
    }
    *op = PhysicalOp::PropertyOrderScan {
        label: std::mem::take(label),
        key: sort_key.to_owned(),
        descending,
        range,
        estimated_rows: limit,
    };
}

#[cfg(test)]
mod tests;
