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
//! - **Indexable values are `String`, `Int`, `Bool`, and every `Float` except
//!   NaN.** A lookup for any other value transparently falls back to the
//!   existing scan and returns byte-identical results.
//! - **Equality only.** Ranges and `ORDER BY` need
//!   [`ordered_property_index`](super::ordered_property_index).
//! - **Rebuilt-on-load; only the definition is persisted.** The database
//!   records which indexes are enabled and builds them again at open. The
//!   index data is never on disk: it is a pure function of
//!   current node state and is reconstructed from the live interner at load, so it
//!   can never diverge from the WAL / `.albk` and needs no format change. This
//!   also sidesteps the persisted-interner-id remap hazard (Issues #3490/#3506).
//!
//! # How `Float` is keyed
//!
//! [`PropertyValue`]'s equality is IEEE 754 on `Float`: `NaN != NaN` and
//! `-0.0 == 0.0`. The key must agree with that, so it is the bit pattern with
//! `-0.0` stored as `0.0`. Every other pair of equal floats has equal bits. NaN
//! equals nothing, so it has no key: a stored NaN is in no bucket, and a lookup
//! for NaN scans and finds nothing.
//!
//! `Int(30)` and `Float(30.0)` have different keys, because `==` tells them
//! apart. The query languages do not (`30 = 30.0`), so a query probes both the
//! key and its `ValueKey::numeric_twin` (Issue #4068).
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
use crate::core::property::numeric::{float_to_int, int_to_float};
use std::sync::Arc;

/// A hashable, totally-comparable projection of the indexable subset of
/// [`PropertyValue`] used as the value component of a property-index key.
///
/// Only `String`, `Int`, `Bool`, and non-NaN `Float` are representable; every
/// other value maps to `None` via [`value_key`] and forces a scan fallback. `Str` shares the
/// `Arc<str>` of the value, so [`value_key`] does not allocate (Issue #3830).
/// `Arc<str>` hashes and compares by value, so two distinct `Arc<str>` "Alice"s
/// key identically.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ValueKey {
    /// A boolean property value.
    Bool(bool),
    /// A 64-bit signed integer property value.
    Int(i64),
    /// The bits of a float property value. Never NaN, and `-0.0` is stored as
    /// `0.0`, so equal floats have equal keys.
    Float(u64),
    /// A UTF-8 string property value (shared, compared by bytes).
    Str(Arc<str>),
}

impl ValueKey {
    /// The key of the same number in the other numeric type: `Int(30)` and the
    /// key of `30.0` are twins. `None` if the other type cannot hold the exact
    /// value (`0.5`, `2^53 + 1`), or if this key is not a number.
    pub(crate) fn numeric_twin(&self) -> Option<Self> {
        match self {
            Self::Int(i) => int_to_float(*i).and_then(float_key),
            Self::Float(bits) => float_to_int(f64::from_bits(*bits)).map(Self::Int),
            Self::Bool(_) | Self::Str(_) => None,
        }
    }
}

/// The key of a float, or `None` for NaN.
#[inline]
fn float_key(f: f64) -> Option<ValueKey> {
    if f.is_nan() {
        return None;
    }
    Some(ValueKey::Float(if f == 0.0 { 0 } else { f.to_bits() }))
}

/// Project a [`PropertyValue`] onto a [`ValueKey`], or `None` when the value is
/// not indexable (and the caller must fall back to the equality scan).
///
/// Indexable: `Bool`, `Int`, `String`, `Float` other than NaN (see the module
/// docs). Non-indexable (returns `None`): NaN, `Null`, `Bytes`, `Array`,
/// `Vector`, `SparseVector`.
#[inline]
#[must_use]
pub fn value_key(value: &PropertyValue) -> Option<ValueKey> {
    match value {
        PropertyValue::Bool(b) => Some(ValueKey::Bool(*b)),
        PropertyValue::Int(i) => Some(ValueKey::Int(*i)),
        PropertyValue::Float(f) => float_key(*f),
        PropertyValue::String(s) => Some(ValueKey::Str(Arc::clone(s))),
        // Deliberately not indexable — see module docs.
        PropertyValue::Null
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
        // NaN has no key, so two NaNs agree even though `NaN != NaN`.
        (Some(PropertyValue::Float(x)), Some(PropertyValue::Float(y))) => {
            x == y || (x.is_nan() && y.is_nan())
        }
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
        PropertyValue::Float(f) => !f.is_nan(),
        PropertyValue::Null
        | PropertyValue::Bytes(_)
        | PropertyValue::Array(_)
        | PropertyValue::Vector(_)
        | PropertyValue::SparseVector(_) => false,
    }
}

/// What a property index can answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PropertyIndexKind {
    /// Equality: `=`.
    Equality,
    /// Equality, ranges (`<`, `<=`, `>`, `>=`, `STARTS WITH`) and
    /// `ORDER BY ... LIMIT`.
    Ordered,
}

impl PropertyIndexKind {
    /// The name of the kind in tools and plans.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Equality => "equality",
            Self::Ordered => "ordered",
        }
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
    /// What the index can answer.
    pub kind: PropertyIndexKind,
}

#[cfg(test)]
mod tests;
