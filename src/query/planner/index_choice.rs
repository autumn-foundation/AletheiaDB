//! Index-aware choice of the equality conjunct a fused `PropertyScan` answers.
//!
//! [`FilterScanFusion`](super::rules::FilterScanFusion) is a logical rule: it
//! sees [`Statistics`](super::Statistics) but not which equality indexes are
//! enabled, so for `WHERE a = x AND b = y` it fuses the *first* equality into
//! the scan. When `a` has no index and `b` has one, the scan then walks every
//! node of the label to find `a = x`, and the filter throws almost all of them
//! away. Physical planning can ask storage, so it re-picks the conjunct here.
//!
//! # Invariant
//!
//! The rewrite only moves an equality between the scan and the filter above
//! it: `Filter(P) over Scan(k = v)` becomes `Filter(P') over Scan(k' = v')`
//! where `k' = v'` is a conjunct of `P` and `P'` is `P` with that conjunct
//! replaced by `k = v`. The set of equalities and other conjuncts is the same,
//! and a fused scan returns exactly the nodes its `Eq` filter keeps (the
//! premise `FilterScanFusion` already rests on), so the rows are the same.
//! Filter truth is pure three-valued logic, so conjunct order does not change
//! it either.

use crate::query::ir::{Predicate, PredicateValue};

/// A re-chosen scan: the equality the scan answers, and the filter left above
/// it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ScanChoice {
    /// Property key the scan matches.
    pub(super) key: String,
    /// Value the scan matches.
    pub(super) value: PredicateValue,
    /// The filter above the scan, holding every other conjunct.
    pub(super) predicate: Predicate,
}

/// Re-pick the equality that a `PropertyScan` over `scan_key = scan_value`,
/// with `predicate` filtered above it, should answer.
///
/// `indexed_rows(key, value)` is how many nodes an index probe returns for
/// `key = value`, or `None` when no index answers it and the scan would walk
/// the label. A candidate is an `Eq` on a real property (keys starting with
/// `_` are internal filters) that is the whole `predicate` or one of its
/// top-level `And` conjuncts.
///
/// Returns `None` to keep the plan: no candidate is indexed, or none returns
/// fewer rows than the current scan. Ties keep the current scan, then the
/// earliest conjunct.
pub(super) fn reselect_scan_conjunct(
    scan_key: &str,
    scan_value: &PredicateValue,
    predicate: &Predicate,
    mut indexed_rows: impl FnMut(&str, &PredicateValue) -> Option<usize>,
) -> Option<ScanChoice> {
    let conjuncts = match predicate {
        Predicate::And(conjuncts) => conjuncts.as_slice(),
        Predicate::Eq { .. } => std::slice::from_ref(predicate),
        _ => return None,
    };
    // The smallest indexed candidate, earliest on a tie.
    let mut best: Option<(usize, usize)> = None;
    for (pos, conjunct) in conjuncts.iter().enumerate() {
        let Predicate::Eq { key, value } = conjunct else {
            continue;
        };
        if !fusable(key) {
            continue;
        }
        let Some(rows) = indexed_rows(key, value) else {
            continue;
        };
        if best.is_none_or(|(_, best_rows)| rows < best_rows) {
            best = Some((pos, rows));
        }
    }
    // Only probe the current scan once some candidate could replace it: the
    // common shape (no other indexed equality) costs no extra lookup.
    let (pos, rows) = best?;
    if indexed_rows(scan_key, scan_value).is_some_and(|current| current <= rows) {
        return None;
    }
    let Some(Predicate::Eq { key, value }) = conjuncts.get(pos) else {
        return None;
    };
    let scan_eq = Predicate::Eq {
        key: scan_key.to_owned(),
        value: scan_value.clone(),
    };
    let predicate = if let Predicate::And(_) = predicate {
        let mut rest = conjuncts.to_vec();
        if let Some(slot) = rest.get_mut(pos) {
            *slot = scan_eq;
        }
        Predicate::And(rest)
    } else {
        scan_eq
    };
    Some(ScanChoice {
        key: key.clone(),
        value: value.clone(),
        predicate,
    })
}

/// The equalities of `predicate` that a `PropertyScan` may answer: the whole
/// predicate, or its top-level `And` conjuncts.
pub(super) fn equalities(
    predicate: &Predicate,
) -> impl Iterator<Item = (&String, &PredicateValue)> {
    let conjuncts = match predicate {
        Predicate::And(conjuncts) => conjuncts.as_slice(),
        single => std::slice::from_ref(single),
    };
    conjuncts.iter().filter_map(|conjunct| match conjunct {
        Predicate::Eq { key, value } if fusable(key) => Some((key, value)),
        _ => None,
    })
}

/// `key = value AND predicate`.
pub(super) fn with_equality(key: &str, value: &PredicateValue, predicate: &Predicate) -> Predicate {
    let mut conjuncts = vec![Predicate::Eq {
        key: key.to_owned(),
        value: value.clone(),
    }];
    match predicate {
        Predicate::And(rest) => conjuncts.extend(rest.iter().cloned()),
        single => conjuncts.push(single.clone()),
    }
    Predicate::And(conjuncts)
}

/// An `Eq` key a `PropertyScan` may answer. Keys that start with `_` stay in
/// the filter, as in `FilterScanFusion`.
fn fusable(key: &str) -> bool {
    !key.starts_with('_')
}

#[cfg(test)]
mod tests;
