//! Use of property indexes for a list of values: `IN [..]`, and `OR` chains of
//! equalities on one property.
//!
//! # Invariant
//!
//! A values scan returns every node of the label for which the chosen conjunct
//! can be true, by ascending id, as the label scan does. The whole predicate
//! stays in the filter above it, so the rows and their order do not change.

use crate::core::property::PropertyValue;
use crate::query::executor::iterators::predicate_to_property_value;
use crate::query::ir::{Predicate, PredicateValue};
use crate::storage::current::CurrentStorage;

/// A list of values that an equality index answers.
#[derive(Debug)]
pub(super) struct ValuesChoice {
    pub(super) key: String,
    pub(super) values: Vec<PropertyValue>,
    pub(super) rows: usize,
}

/// The property and the values for which `predicate` can be true, if it is an
/// `IN`, or an `OR` of `IN`s and equalities on one property. Keys that start
/// with `_` are internal filters.
fn value_list(predicate: &Predicate) -> Option<(&str, Vec<PropertyValue>)> {
    fn collect<'p>(
        predicate: &'p Predicate,
        key: &mut Option<&'p str>,
        values: &mut Vec<PropertyValue>,
    ) -> Option<()> {
        let (this, list) = match predicate {
            Predicate::Or(arms) => {
                return arms.iter().try_for_each(|arm| collect(arm, key, values));
            }
            // `= null` is the lowered `IS NULL`: true on a stored null, which
            // no index bucket holds.
            Predicate::Eq {
                value: PredicateValue::Null,
                ..
            } => return None,
            Predicate::Eq { key, value } => (key, std::slice::from_ref(value)),
            Predicate::In { key, values } => (key, values.as_slice()),
            _ => return None,
        };
        if *key.get_or_insert(this) != this.as_str() {
            return None;
        }
        // A null in the list makes a row null at most, never true.
        let not_null = list.iter().filter(|v| !matches!(v, PredicateValue::Null));
        values.extend(not_null.map(predicate_to_property_value));
        Some(())
    }

    let mut key = None;
    let mut values = Vec::new();
    collect(predicate, &mut key, &mut values)?;
    let key = key.filter(|key| !key.starts_with('_'))?;
    Some((key, values))
}

/// The top-level conjunct of `predicate` whose list of values keeps the fewest
/// nodes of `label`, if an index answers one with fewer rows than `below`.
pub(super) fn best_value_list(
    storage: &CurrentStorage,
    label: &str,
    predicate: &Predicate,
    below: usize,
) -> Option<ValuesChoice> {
    let conjuncts = match predicate {
        Predicate::And(conjuncts) => conjuncts.as_slice(),
        single => std::slice::from_ref(single),
    };
    let mut best: Option<ValuesChoice> = None;
    for (key, values) in conjuncts.iter().filter_map(value_list) {
        let limit = best.as_ref().map_or(below, |best| best.rows);
        if !storage.has_property_index(label, key) {
            continue;
        }
        // A value that the list repeats counts again: this is an estimate.
        let rows = values.iter().try_fold(0_usize, |rows, value| {
            Some(rows.saturating_add(storage.indexed_property_match_count(label, key, value)?))
        });
        if let Some(rows) = rows.filter(|rows| *rows < limit) {
            best = Some(ValuesChoice {
                key: key.to_owned(),
                values,
                rows,
            });
        }
    }
    best
}

#[cfg(test)]
mod tests;
