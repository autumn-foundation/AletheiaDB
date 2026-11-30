//! Secondary equality index for `find_nodes_by_property` (opt-in, node-only).
//!
//! # What this is
//!
//! An **opt-in, node-only, current-state, rebuilt-on-load** secondary index that
//! replaces the O(nodes-per-label) equality scan in
//! [`CurrentStorage::find_nodes_by_property`](crate::storage::current::CurrentStorage::find_nodes_by_property)
//! with an O(matches) map probe. It mirrors the namespace membership index
//! (Issue #3349) and the vector index (Issue #389): a derived DashMap living on
//! [`CurrentIndexes`](crate::index::current::CurrentIndexes), maintained inside
//! the `insert_node` / `remove_node` choke points so every write path — create,
//! update, delete, cascade, retract, WAL replay, index-persistence load — keeps
//! it consistent for free.
//!
//! # Deliberate scope boundaries
//!
//! - **Current-state only.** Point-in-time / historical reads
//!   (`find_nodes_by_property_at`) keep using the historical scan; this index is
//!   never consulted for a temporal query.
//! - **Node-only.** There is no `find_edges_by_property` today; an edge index is
//!   a clean follow-up via `insert_edge` / `remove_edge`.
//! - **Indexable value types are `String`, `Int`, `Bool` only.** A lookup whose
//!   value is any other variant — notably [`PropertyValue::Float`] — transparently
//!   falls back to the existing scan and returns byte-identical results.
//! - **Rebuilt-on-load, never persisted.** The index is a pure function of
//!   current node state and is reconstructed from the live interner at load, so it
//!   can never diverge from the WAL / `.albk` and needs no format change. This
//!   also sidesteps the persisted-interner-id remap hazard (Issues #3490/#3506).
//!
//! # Why `Float` is excluded (correctness, not laziness)
//!
//! [`PropertyValue`]'s equality compares `Float` **bitwise** (`a == b` on `f64`):
//! `NaN != NaN` and `-0.0 == 0.0`. A hash index keyed on the raw bits would make
//! `NaN` unfindable and split `-0.0`/`0.0` into separate buckets, so the index
//! would *disagree* with the scan's `==`. Rather than risk a silent
//! index-vs-scan divergence, `Float` (and `Bytes`/`Array`/`Vector`/`SparseVector`)
//! fall back to the scan. A canonicalizing float index with an explicit NaN
//! policy is a deferred follow-up.
//!
//! # Namespace fail-closed
//!
//! The index key intentionally does **not** fold in the namespace. Scoped reads
//! stay fail-closed by reusing the existing O(1) `node_in_namespace_id` retain
//! over the (now tiny) index hit set — exactly the post-filter the scan-based
//! scoped path already ran, but over O(matches) instead of O(N).
//!
//! # Lock discipline
//!
//! Like `ns_nodes`, the backing maps are a **leaf** in the lock-acquisition order:
//! sharded `DashMap`s mutated only inside `insert_node` / `remove_node`, never
//! calling back into `historical`, `wal`, or `current_timestamp`.
//!
//! `DashMap::iter()` allocates one guard for each shard. For this reason, each
//! value bucket is a plain `HashSet` under the outer shard lock, not a
//! `DashSet`. An indexed read allocates only its result `Vec` (Issue #3821).
//! A remove takes the outer shard write lock, so removes from buckets in one
//! shard occur one at a time.
//!
//! The registry of enabled pairs is an `ArcSwap`. Only enable and disable
//! change it, through `rcu` (Issue #3830).
//!
//! The index's write-write correctness relies on an **external per-node
//! serialization invariant** it does not itself enforce: `insert_node` reads a
//! node's prior `(label, properties)` and then overwrites it, so two writes to
//! the *same* node must not interleave. The commit path guarantees this — every
//! mutator holds `snapshot_lock.read()` and same-node writes are serialized by
//! the `historical.write()` commit guard — and `enable`/`disable` take
//! `snapshot_lock.write()` to exclude all mutators while (re)building the index.

use crate::core::property::PropertyValue;
use std::sync::Arc;

/// A hashable, totally-comparable projection of the indexable subset of
/// [`PropertyValue`] used as the value component of a property-index key.
///
/// Only `String`, `Int`, and `Bool` are representable; every other variant maps
/// to `None` via [`value_key`] and forces a scan fallback. `Str` shares the
/// `Arc<str>` of the value, so [`value_key`] does not allocate (Issue #3830).
/// `Arc<str>` hashes and compares by value, so two distinct `Arc<str>` "Alice"s
/// key identically.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ValueKey {
    /// A boolean property value.
    Bool(bool),
    /// A 64-bit signed integer property value.
    Int(i64),
    /// A UTF-8 string property value (shared, compared by bytes).
    Str(Arc<str>),
}

/// Project a [`PropertyValue`] onto a [`ValueKey`], or `None` when the variant is
/// not indexable (and the caller must fall back to the equality scan).
///
/// Indexable: `Bool`, `Int`, `String`. Non-indexable (returns `None`): `Null`,
/// `Float` (bitwise/NaN hazard — see the module docs), `Bytes`, `Array`,
/// `Vector`, `SparseVector`.
#[inline]
#[must_use]
pub fn value_key(value: &PropertyValue) -> Option<ValueKey> {
    match value {
        PropertyValue::Bool(b) => Some(ValueKey::Bool(*b)),
        PropertyValue::Int(i) => Some(ValueKey::Int(*i)),
        PropertyValue::String(s) => Some(ValueKey::Str(Arc::clone(s))),
        // Deliberately not indexable — see module docs.
        PropertyValue::Null
        | PropertyValue::Float(_)
        | PropertyValue::Bytes(_)
        | PropertyValue::Array(_)
        | PropertyValue::Vector(_)
        | PropertyValue::SparseVector(_) => None,
    }
}

/// Return `true` if `a` and `b` give the same [`value_key`]. A missing or
/// non-indexable value gives `None`.
///
/// This does not allocate. Use it to skip index maintenance when an update
/// does not change the value (Issue #3830).
#[inline]
#[must_use]
pub(crate) fn same_value_key(a: Option<&PropertyValue>, b: Option<&PropertyValue>) -> bool {
    match (a, b) {
        (Some(PropertyValue::Bool(x)), Some(PropertyValue::Bool(y))) => x == y,
        (Some(PropertyValue::Int(x)), Some(PropertyValue::Int(y))) => x == y,
        (Some(PropertyValue::String(x)), Some(PropertyValue::String(y))) => x == y,
        (a, b) => !a.is_some_and(is_indexable) && !b.is_some_and(is_indexable),
    }
}

/// Return `true` if [`value_key`] gives `Some` for `value`. The match is
/// exhaustive, so a new variant must be added here and in [`value_key`].
#[inline]
fn is_indexable(value: &PropertyValue) -> bool {
    match value {
        PropertyValue::Bool(_) | PropertyValue::Int(_) | PropertyValue::String(_) => true,
        PropertyValue::Null
        | PropertyValue::Float(_)
        | PropertyValue::Bytes(_)
        | PropertyValue::Array(_)
        | PropertyValue::Vector(_)
        | PropertyValue::SparseVector(_) => false,
    }
}

/// Public descriptor of one enabled property index, returned by
/// [`AletheiaDB::list_property_indexes`](crate::db::AletheiaDB::list_property_indexes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropertyIndexInfo {
    /// The node label the index is scoped to.
    pub label: String,
    /// The property key the index covers.
    pub property: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn any_value() -> impl Strategy<Value = Option<PropertyValue>> {
        prop_oneof![
            Just(None),
            Just(Some(PropertyValue::Null)),
            any::<bool>().prop_map(|b| Some(PropertyValue::Bool(b))),
            (0i64..3).prop_map(|i| Some(PropertyValue::Int(i))),
            prop_oneof![Just(0.0f64), Just(-0.0), Just(f64::NAN), Just(1.0)]
                .prop_map(|f| Some(PropertyValue::Float(f))),
            "[ab]{0,2}".prop_map(|s| Some(PropertyValue::from(s.as_str()))),
            Just(Some(PropertyValue::Bytes(Arc::from(&b"a"[..])))),
        ]
    }

    proptest! {
        /// `same_value_key` agrees with a compare of `value_key` results.
        #[test]
        fn same_value_key_matches_value_key(a in any_value(), b in any_value()) {
            let want = a.as_ref().and_then(value_key) == b.as_ref().and_then(value_key);
            prop_assert_eq!(same_value_key(a.as_ref(), b.as_ref()), want);
        }
    }

    #[test]
    fn same_value_key_is_true_for_one_shared_string() {
        let v = PropertyValue::from("x");
        assert!(same_value_key(Some(&v), Some(&v.clone())));
    }
}
