//! Ordered property index: the nodes of one label, sorted by one property.
//!
//! The equality index ([`property_index`](super::property_index)) is a hash
//! map, so it answers `=` only. This index is a sorted set of
//! `(value, node id)` entries. It answers:
//!
//! - range predicates: `<`, `<=`, `>`, `>=` and `STARTS WITH`;
//! - `ORDER BY property LIMIT k`, by a walk that stops after `k` rows.
//!
//! It has the scope of the equality index: opt-in, nodes only, current state
//! only, and built from the nodes at open.
//!
//! # Order
//!
//! Entries sort by [`PropertyValue::total_order`], the order of `ORDER BY`,
//! then by node id. A label scan returns nodes by id and `ORDER BY` is a
//! stable sort, so the entry order is the row order of the query.
//!
//! # Every node of the label has an entry
//!
//! A node without the property has a null entry. `ORDER BY` returns such nodes
//! too, so an index without them could not answer it. Range predicates are
//! never true for null, and a [`ValueRange`] never contains it.
//!
//! # Concurrency
//!
//! One `RwLock` guards the set of each index. It is a leaf lock: the code that
//! holds it takes no other lock. A value change replaces the entry under one
//! write guard, so a range read sees a moving node exactly once.
//! As for the equality index, the commit path makes sure that two writes of
//! one node do not run at the same time.

use crate::core::id::NodeId;
use crate::core::interning::InternedString;
use crate::core::property::{PropertyMap, PropertyValue};
use parking_lot::RwLock;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::Arc;

/// The lowest and highest id an entry bound can have.
const MIN_ID: NodeId = NodeId::new_unchecked(0);
const MAX_ID: NodeId = NodeId::new_unchecked(u64::MAX);

/// A property value and a node that has it.
#[derive(Debug, Clone)]
pub(crate) struct OrderedEntry {
    pub(crate) value: PropertyValue,
    pub(crate) id: NodeId,
}

impl OrderedEntry {
    /// The entry of a node. A missing property is null.
    fn of(value: Option<&PropertyValue>, id: NodeId) -> Self {
        Self {
            value: value.cloned().unwrap_or(PropertyValue::Null),
            id,
        }
    }
}

impl Ord for OrderedEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.value
            .total_order(&other.value)
            .then_with(|| self.id.cmp(&other.id))
    }
}

impl PartialOrd for OrderedEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for OrderedEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for OrderedEntry {}

/// A range of property values of one type.
///
/// It holds the values for which a range predicate can be true. A comparison
/// between two types is null in `WHERE`, so a range never crosses types:
/// `x > 5` is the numbers above 5, not also the values that sort after them.
/// `NaN` and null are in no range.
#[derive(Debug, Clone)]
pub struct ValueRange {
    lower: Bound<PropertyValue>,
    upper: Bound<PropertyValue>,
}

impl ValueRange {
    /// The values that `x > value` (`x >= value` if `inclusive`) keeps.
    /// `None` if the comparison is null for every `x`.
    #[must_use]
    pub fn above(value: PropertyValue, inclusive: bool) -> Option<Self> {
        let (_, upper) = type_limits(&value)?;
        Some(Self {
            lower: bound(value, inclusive),
            upper,
        })
    }

    /// The values that `x < value` (`x <= value` if `inclusive`) keeps.
    /// `None` if the comparison is null for every `x`.
    #[must_use]
    pub fn below(value: PropertyValue, inclusive: bool) -> Option<Self> {
        let (lower, _) = type_limits(&value)?;
        Some(Self {
            lower,
            upper: bound(value, inclusive),
        })
    }

    /// The strings that start with `prefix`.
    #[must_use]
    pub fn prefix(prefix: &str) -> Self {
        let upper = match prefix_successor(prefix) {
            Some(next) => Bound::Excluded(PropertyValue::from(next.as_str())),
            None => STRINGS_END,
        };
        Self {
            lower: Bound::Included(PropertyValue::from(prefix)),
            upper,
        }
    }

    /// The values in both ranges.
    #[must_use]
    pub fn intersect(self, other: Self) -> Self {
        Self {
            lower: tighter(self.lower, other.lower, Ordering::Greater),
            upper: tighter(self.upper, other.upper, Ordering::Less),
        }
    }

    /// The range as entry bounds, or `None` if it is empty.
    /// `BTreeSet::range` panics on a start above its end.
    fn entry_bounds(&self) -> Option<(Bound<OrderedEntry>, Bound<OrderedEntry>)> {
        let at = |value: &PropertyValue, id| OrderedEntry {
            value: value.clone(),
            id,
        };
        let start = match &self.lower {
            Bound::Included(v) => Bound::Included(at(v, MIN_ID)),
            Bound::Excluded(v) => Bound::Excluded(at(v, MAX_ID)),
            Bound::Unbounded => Bound::Unbounded,
        };
        let end = match &self.upper {
            Bound::Included(v) => Bound::Included(at(v, MAX_ID)),
            Bound::Excluded(v) => Bound::Excluded(at(v, MIN_ID)),
            Bound::Unbounded => Bound::Unbounded,
        };
        nonempty(start, end)
    }
}

impl std::fmt::Display for ValueRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.lower {
            Bound::Included(v) => write!(f, "[{v:?}")?,
            Bound::Excluded(v) => write!(f, "({v:?}")?,
            Bound::Unbounded => write!(f, "(")?,
        }
        match &self.upper {
            Bound::Included(v) => write!(f, ", {v:?}]"),
            Bound::Excluded(v) => write!(f, ", {v:?})"),
            Bound::Unbounded => write!(f, ", )"),
        }
    }
}

/// The end of the strings: `false` is the first value after them.
const STRINGS_END: Bound<PropertyValue> = Bound::Excluded(PropertyValue::Bool(false));

/// The bounds of the values that compare with `value`, or `None` if none do.
fn type_limits(value: &PropertyValue) -> Option<(Bound<PropertyValue>, Bound<PropertyValue>)> {
    use Bound::{Excluded, Included};
    match value {
        PropertyValue::String(_) => Some((Included(PropertyValue::from("")), STRINGS_END)),
        PropertyValue::Bool(_) => Some((
            Included(PropertyValue::Bool(false)),
            Included(PropertyValue::Bool(true)),
        )),
        PropertyValue::Float(f) if f.is_nan() => None,
        // NaN sorts above every other number and compares with none.
        PropertyValue::Int(_) | PropertyValue::Float(_) => Some((
            Included(PropertyValue::Float(f64::NEG_INFINITY)),
            Excluded(PropertyValue::Float(f64::NAN)),
        )),
        PropertyValue::Null
        | PropertyValue::Bytes(_)
        | PropertyValue::Array(_)
        | PropertyValue::Vector(_)
        | PropertyValue::SparseVector(_) => None,
    }
}

fn bound(value: PropertyValue, inclusive: bool) -> Bound<PropertyValue> {
    if inclusive {
        Bound::Included(value)
    } else {
        Bound::Excluded(value)
    }
}

/// The tighter of two bounds of one side. `inner` is how the tighter value
/// compares with the other: `Greater` for lower bounds, `Less` for upper.
fn tighter(
    a: Bound<PropertyValue>,
    b: Bound<PropertyValue>,
    inner: Ordering,
) -> Bound<PropertyValue> {
    let take_a = match (&a, &b) {
        (Bound::Unbounded, _) => false,
        (_, Bound::Unbounded) => true,
        (Bound::Included(x) | Bound::Excluded(x), Bound::Included(y) | Bound::Excluded(y)) => {
            match x.total_order(y) {
                Ordering::Equal => matches!(a, Bound::Excluded(_)),
                order => order == inner,
            }
        }
    };
    if take_a { a } else { b }
}

/// The first string after every string that starts with `prefix`, or `None` if
/// no string is. UTF-8 bytes sort as code points do.
fn prefix_successor(prefix: &str) -> Option<String> {
    let mut next = prefix.to_owned();
    while let Some(last) = next.pop() {
        // A char range skips the surrogates.
        if let Some(after) = (last..=char::MAX).nth(1) {
            next.push(after);
            return Some(next);
        }
    }
    None
}

/// `(start, end)`, or `None` if no entry can be between them.
fn nonempty(
    start: Bound<OrderedEntry>,
    end: Bound<OrderedEntry>,
) -> Option<(Bound<OrderedEntry>, Bound<OrderedEntry>)> {
    let empty = match (&start, &end) {
        (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
        (Bound::Included(s), Bound::Included(e)) => s > e,
        (Bound::Included(s) | Bound::Excluded(s), Bound::Included(e) | Bound::Excluded(e)) => {
            s >= e
        }
    };
    (!empty).then_some((start, end))
}

/// The ordered index of one `(label, property)` pair.
#[derive(Debug, Default)]
pub(crate) struct OrderedPropertyIndex {
    entries: RwLock<BTreeSet<OrderedEntry>>,
}

impl OrderedPropertyIndex {
    /// Build the index of the given nodes.
    pub(crate) fn build(nodes: impl Iterator<Item = (NodeId, Option<PropertyValue>)>) -> Self {
        Self {
            entries: RwLock::new(
                nodes
                    .map(|(id, value)| OrderedEntry::of(value.as_ref(), id))
                    .collect(),
            ),
        }
    }

    /// Add a node.
    fn insert(&self, id: NodeId, value: Option<&PropertyValue>) {
        let entry = OrderedEntry::of(value, id);
        self.entries.write().insert(entry);
    }

    /// Remove a node that has `value`.
    fn remove(&self, id: NodeId, value: Option<&PropertyValue>) {
        let entry = OrderedEntry::of(value, id);
        self.entries.write().remove(&entry);
    }

    /// Move a node from `old` to `new`. Readers see one entry at all times.
    fn replace(&self, id: NodeId, old: Option<&PropertyValue>, new: Option<&PropertyValue>) {
        let (old, new) = (OrderedEntry::of(old, id), OrderedEntry::of(new, id));
        if old == new {
            // The common update changes another property.
            return;
        }
        let mut entries = self.entries.write();
        entries.remove(&old);
        entries.insert(new);
    }

    /// How many nodes the label has. Each has one entry.
    pub(crate) fn len(&self) -> usize {
        self.entries.read().len()
    }

    /// The nodes with a value in `range`, sorted by id.
    pub(crate) fn ids_in(&self, range: &ValueRange) -> Vec<NodeId> {
        let Some(bounds) = range.entry_bounds() else {
            return Vec::new();
        };
        let mut ids: Vec<NodeId> = self.entries.read().range(bounds).map(|e| e.id).collect();
        ids.sort_unstable();
        ids
    }

    /// How many nodes have a value in `range`, counted up to `cap`.
    pub(crate) fn count_in(&self, range: &ValueRange, cap: usize) -> usize {
        range.entry_bounds().map_or(0, |bounds| {
            self.entries.read().range(bounds).take(cap).count()
        })
    }

    /// Up to `limit` entries after `after` in `ORDER BY` order, inside
    /// `range` if there is one.
    ///
    /// Ids ascend within one value in both directions, as a stable descending
    /// sort of a label scan gives them.
    pub(crate) fn page(
        &self,
        range: Option<&ValueRange>,
        after: Option<&OrderedEntry>,
        descending: bool,
        limit: usize,
    ) -> Vec<OrderedEntry> {
        let (start, end) = match range.map(ValueRange::entry_bounds) {
            None => (Bound::Unbounded, Bound::Unbounded),
            Some(Some(bounds)) => bounds,
            Some(None) => return Vec::new(),
        };
        let entries = self.entries.read();
        if !descending {
            let start = after.map_or(start, |last| Bound::Excluded(last.clone()));
            return nonempty(start, end).map_or_else(Vec::new, |bounds| {
                entries.range(bounds).take(limit).cloned().collect()
            });
        }

        let mut page = Vec::new();
        let mut last = after.cloned();
        while page.len() < limit {
            if let Some(last) = &last {
                // The rest of the nodes with the same value.
                let same_value = (
                    Bound::Excluded(last.clone()),
                    Bound::Included(OrderedEntry {
                        value: last.value.clone(),
                        id: MAX_ID,
                    }),
                );
                page.extend(entries.range(same_value).take(limit - page.len()).cloned());
                if page.len() >= limit {
                    break;
                }
            }
            // The first node of the next lower value.
            let below = last.take().map_or_else(
                || end.clone(),
                |last| {
                    Bound::Excluded(OrderedEntry {
                        value: last.value,
                        id: MIN_ID,
                    })
                },
            );
            let Some(bounds) = nonempty(start.clone(), below) else {
                break;
            };
            let Some(highest) = entries.range(bounds).next_back() else {
                break;
            };
            let first = OrderedEntry {
                value: highest.value.clone(),
                id: MIN_ID,
            };
            let Some(first) = entries.range(first..).next() else {
                break;
            };
            page.push(first.clone());
            last = Some(first.clone());
        }
        page
    }
}

/// The enabled ordered indexes, grouped by label. Copy-on-write, as the
/// registry of the equality index.
#[derive(Debug, Default, Clone)]
pub(crate) struct OrderedIndexRegistry {
    by_label: HashMap<InternedString, Vec<(InternedString, Arc<OrderedPropertyIndex>)>>,
}

impl OrderedIndexRegistry {
    pub(crate) fn is_empty(&self) -> bool {
        self.by_label.is_empty()
    }

    fn of_label(&self, label: InternedString) -> &[(InternedString, Arc<OrderedPropertyIndex>)] {
        self.by_label.get(&label).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn get(
        &self,
        label: InternedString,
        key: InternedString,
    ) -> Option<&Arc<OrderedPropertyIndex>> {
        self.of_label(label)
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, index)| index)
    }

    /// A copy with `index` for the pair.
    pub(crate) fn with(
        &self,
        label: InternedString,
        key: InternedString,
        index: &Arc<OrderedPropertyIndex>,
    ) -> Self {
        let mut next = self.without(label, key);
        next.by_label
            .entry(label)
            .or_default()
            .push((key, Arc::clone(index)));
        next
    }

    /// A copy without the pair.
    pub(crate) fn without(&self, label: InternedString, key: InternedString) -> Self {
        let mut next = self.clone();
        if let Some(indexes) = next.by_label.get_mut(&label) {
            indexes.retain(|(k, _)| *k != key);
            if indexes.is_empty() {
                next.by_label.remove(&label);
            }
        }
        next
    }

    /// Record the write of a node. `old` is its label and properties before
    /// the write, or `None` for a new node.
    pub(crate) fn write_node(
        &self,
        id: NodeId,
        old: Option<(InternedString, &PropertyMap)>,
        label: InternedString,
        properties: &PropertyMap,
    ) {
        let same_label = old.filter(|(old_label, _)| *old_label == label);
        if let (Some((old_label, old_properties)), None) = (old, same_label) {
            self.remove_node(id, old_label, old_properties);
        }
        for (key, index) in self.of_label(label) {
            let new = properties.get_by_interned_key(key);
            match same_label {
                Some((_, old)) => index.replace(id, old.get_by_interned_key(key), new),
                None => index.insert(id, new),
            }
        }
    }

    /// Record the removal of a node.
    pub(crate) fn remove_node(&self, id: NodeId, label: InternedString, properties: &PropertyMap) {
        for (key, index) in self.of_label(label) {
            index.remove(id, properties.get_by_interned_key(key));
        }
    }
}

#[cfg(test)]
mod tests;
