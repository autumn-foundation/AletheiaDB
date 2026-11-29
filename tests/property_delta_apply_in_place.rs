//! Tests for `PropertyDelta::apply_in_place` and cache-miss reconstruction (Issue #3883).
//!
//! `reference_apply` below is the old `PropertyDelta::apply` algorithm. It
//! builds a new map from scratch. `apply` and `apply_in_place` must give the
//! same map and a correct `serialized_size`.

use aletheiadb::core::id::{EdgeId, NodeId, VersionId};
use aletheiadb::core::interning::GLOBAL_INTERNER;
use aletheiadb::core::property::{PropertyKey, PropertyMap, PropertyMapBuilder, PropertyValue};
use aletheiadb::core::temporal::time;
use aletheiadb::storage::historical::HistoricalStorage;
use aletheiadb::storage::redb_cold_storage::{RedbColdStorage, RedbConfig};
use aletheiadb::storage::tiered_storage::{TieredStorage, TieredStorageConfig};
use aletheiadb::storage::version::{AnchorConfig, PropertyDelta, VectorDelta};
use proptest::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;

const DIM: usize = 8;

fn key(name: &str) -> PropertyKey {
    GLOBAL_INTERNER.intern(name).expect("intern")
}

/// Real serialized length. This is independent of the `cached_size` code.
fn fresh_size(props: &PropertyMap) -> usize {
    props.serialize().expect("serialize").len()
}

/// The old `PropertyDelta::apply` (before Issue #3883). Test oracle only.
fn reference_apply(delta: &PropertyDelta, base: &PropertyMap) -> PropertyMap {
    if delta.is_empty() {
        return base.clone();
    }
    let mut result: HashMap<PropertyKey, PropertyValue> = HashMap::new();
    for (key, value) in base.iter() {
        if !delta.removed.contains(key) && !delta.changed.contains_key(key) {
            result.insert(*key, value.clone());
        }
    }
    for (key, value) in &delta.changed {
        result.insert(*key, value.clone());
    }
    for (key, vec_delta) in &delta.vector_deltas {
        match vec_delta {
            VectorDelta::Full(vec) => {
                result.insert(*key, PropertyValue::Vector(vec.clone()));
            }
            VectorDelta::Sparse { .. } => {
                if let Some(base_vec) = base
                    .get_by_interned_key(key)
                    .and_then(PropertyValue::as_vector)
                {
                    result.insert(*key, vec_delta.apply(base_vec).into());
                }
            }
        }
    }
    result.into_iter().collect()
}

/// Check `apply` and `apply_in_place` against `reference_apply`.
fn assert_same_as_apply(base: &PropertyMap, delta: &PropertyDelta) -> PropertyMap {
    let expected = reference_apply(delta, base);
    assert_eq!(delta.apply(base), expected, "apply differs from reference");
    let mut actual = base.clone();
    delta.apply_in_place(&mut actual);
    assert_eq!(actual, expected, "apply_in_place differs from reference");
    assert_eq!(
        actual.serialized_size(),
        fresh_size(&actual),
        "cached size is not correct"
    );
    actual
}

fn sparse(changes: Vec<(u32, f32)>) -> VectorDelta {
    VectorDelta::Sparse {
        dimension: DIM,
        changes: Arc::new(changes),
    }
}

#[test]
fn changed_and_removed_keys() {
    let base = PropertyMapBuilder::new()
        .insert("a", 1)
        .insert("b", "two")
        .insert("c", true)
        .build();
    let mut delta = PropertyDelta::new();
    delta.changed.insert(key("a"), PropertyValue::Int(10));
    delta.changed.insert(key("d"), PropertyValue::string("new"));
    delta.removed.insert(key("b"));

    let out = assert_same_as_apply(&base, &delta);
    assert_eq!(out.get("a").and_then(PropertyValue::as_int), Some(10));
    assert!(out.get("b").is_none());
    assert_eq!(out.get("c").and_then(PropertyValue::as_bool), Some(true));
    assert_eq!(out.get("d").and_then(PropertyValue::as_str), Some("new"));
}

#[test]
fn empty_delta_is_no_op() {
    let base = PropertyMapBuilder::new().insert("a", 1).build();
    let out = assert_same_as_apply(&base, &PropertyDelta::new());
    assert_eq!(out, base);
}

#[test]
fn shared_base_map_does_not_change() {
    let base = PropertyMapBuilder::new()
        .insert("a", 1)
        .insert("b", 2)
        .build();
    let snapshot: Vec<_> = base.iter().map(|(k, v)| (*k, v.clone())).collect();
    let mut delta = PropertyDelta::new();
    delta.changed.insert(key("a"), PropertyValue::Int(99));
    delta.removed.insert(key("b"));

    let mut shared = base.clone();
    delta.apply_in_place(&mut shared);

    let after: Vec<_> = base.iter().map(|(k, v)| (*k, v.clone())).collect();
    assert_eq!(after.len(), snapshot.len());
    for (k, v) in snapshot {
        assert_eq!(base.get_by_interned_key(&k), Some(&v));
    }
    assert_eq!(shared.get("a").and_then(PropertyValue::as_int), Some(99));
}

#[test]
fn removed_key_not_in_base() {
    let base = PropertyMapBuilder::new().insert("a", 1).build();
    let mut delta = PropertyDelta::new();
    delta.removed.insert(key("missing_key_3883"));
    assert_same_as_apply(&base, &delta);
}

#[test]
fn removed_and_changed_same_key_keeps_changed() {
    let base = PropertyMapBuilder::new().insert("a", 1).build();
    let mut delta = PropertyDelta::new();
    delta.removed.insert(key("a"));
    delta.changed.insert(key("a"), PropertyValue::Int(2));
    let out = assert_same_as_apply(&base, &delta);
    assert_eq!(out.get("a").and_then(PropertyValue::as_int), Some(2));
}

#[test]
fn sparse_uses_base_vector_not_changed_value() {
    let base = PropertyMapBuilder::new()
        .insert_vector("v", &[0.0; DIM])
        .build();
    let mut delta = PropertyDelta::new();
    delta.changed.insert(key("v"), PropertyValue::Int(7));
    delta.vector_deltas.insert(key("v"), sparse(vec![(1, 1.5)]));
    let out = assert_same_as_apply(&base, &delta);
    let v = out
        .get("v")
        .and_then(PropertyValue::as_vector)
        .expect("vector");
    assert!((v[1] - 1.5).abs() < f32::EPSILON);
}

#[test]
fn sparse_on_removed_vector_key_is_applied() {
    let base = PropertyMapBuilder::new()
        .insert_vector("v", &[0.0; DIM])
        .build();
    let mut delta = PropertyDelta::new();
    delta.removed.insert(key("v"));
    delta.vector_deltas.insert(key("v"), sparse(vec![(0, 2.0)]));
    let out = assert_same_as_apply(&base, &delta);
    let v = out
        .get("v")
        .and_then(PropertyValue::as_vector)
        .expect("vector");
    assert!((v[0] - 2.0).abs() < f32::EPSILON);
}

#[test]
fn sparse_fail_open_cases() {
    // Base is missing: the key stays absent.
    let mut delta = PropertyDelta::new();
    delta.vector_deltas.insert(key("v"), sparse(vec![(0, 2.0)]));
    assert_same_as_apply(&PropertyMap::new(), &delta);

    // Base is not a vector: the base value stays.
    let base = PropertyMapBuilder::new().insert("v", 5).build();
    let out = assert_same_as_apply(&base, &delta);
    assert_eq!(out.get("v").and_then(PropertyValue::as_int), Some(5));

    // Base is not a vector and the key is in `changed`: the result has the changed value.
    let mut with_changed = delta.clone();
    with_changed.changed.insert(key("v"), PropertyValue::Int(6));
    let out = assert_same_as_apply(&base, &with_changed);
    assert_eq!(out.get("v").and_then(PropertyValue::as_int), Some(6));

    // Base is not a vector and the key is in `removed`: the result does not have the key.
    let mut with_removed = delta;
    with_removed.removed.insert(key("v"));
    let out = assert_same_as_apply(&base, &with_removed);
    assert!(out.get("v").is_none());
}

#[test]
fn full_vector_delta_replaces_any_base() {
    let base = PropertyMapBuilder::new().insert("v", "text").build();
    let mut delta = PropertyDelta::new();
    delta.removed.insert(key("v"));
    delta.changed.insert(key("v"), PropertyValue::Int(1));
    delta
        .vector_deltas
        .insert(key("v"), VectorDelta::Full(Arc::from(vec![1.0f32; DIM])));
    let out = assert_same_as_apply(&base, &delta);
    assert_eq!(
        out.get("v")
            .and_then(PropertyValue::as_vector)
            .map(<[f32]>::len),
        Some(DIM)
    );
}

// ---------------------------------------------------------------------------
// Property tests: random bases and deltas over a small key pool, so that
// keys overlap between `changed`, `removed`, and `vector_deltas`.
// ---------------------------------------------------------------------------

const POOL: usize = 6;

fn pool_key(i: usize) -> PropertyKey {
    key(&format!("pt3883_k{i}"))
}

fn arb_value() -> impl Strategy<Value = PropertyValue> {
    prop_oneof![
        any::<i64>().prop_map(PropertyValue::Int),
        any::<bool>().prop_map(PropertyValue::Bool),
        "[a-z]{0,12}".prop_map(|s| PropertyValue::string(s.as_str())),
        Just(PropertyValue::Null),
        // Finite only: NaN is not equal to itself.
        (-1.0e6f64..1.0e6).prop_map(PropertyValue::Float),
        proptest::collection::vec(any::<u8>(), 0..16)
            .prop_map(|b| PropertyValue::Bytes(Arc::from(b))),
        proptest::collection::vec(any::<i64>().prop_map(PropertyValue::Int), 0..4)
            .prop_map(|a| PropertyValue::Array(Arc::new(a))),
        proptest::collection::vec(-100.0f32..100.0, DIM).prop_map(|v| PropertyValue::vector(&v)),
    ]
}

fn arb_map() -> impl Strategy<Value = PropertyMap> {
    proptest::collection::vec(proptest::option::of(arb_value()), POOL).prop_map(|slots| {
        slots
            .into_iter()
            .enumerate()
            .filter_map(|(i, v)| v.map(|v| (pool_key(i), v)))
            .collect()
    })
}

/// Sparse deltas always have dimension `DIM`. A wrong dimension trips a
/// `debug_assert` in `VectorDelta::apply`, so the tests do not make one.
fn arb_vector_delta() -> impl Strategy<Value = VectorDelta> {
    prop_oneof![
        proptest::collection::vec((0u32..DIM as u32, -10.0f32..10.0), 1..3).prop_map(sparse),
        proptest::collection::vec(-10.0f32..10.0, DIM)
            .prop_map(|v| VectorDelta::Full(Arc::from(v))),
    ]
}

fn arb_delta() -> impl Strategy<Value = PropertyDelta> {
    (
        proptest::collection::vec(proptest::option::of(arb_value()), POOL),
        proptest::collection::vec(any::<bool>(), POOL),
        proptest::collection::vec(proptest::option::of(arb_vector_delta()), POOL),
    )
        .prop_map(|(changed, removed, vectors)| {
            let mut delta = PropertyDelta::new();
            for (i, v) in changed.into_iter().enumerate() {
                if let Some(v) = v {
                    delta.changed.insert(pool_key(i), v);
                }
            }
            for (i, r) in removed.into_iter().enumerate() {
                if r {
                    delta.removed.insert(pool_key(i));
                }
            }
            for (i, v) in vectors.into_iter().enumerate() {
                if let Some(v) = v {
                    delta.vector_deltas.insert(pool_key(i), v);
                }
            }
            delta
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn prop_apply_in_place_matches_apply(base in arb_map(), delta in arb_delta()) {
        assert_same_as_apply(&base, &delta);
    }

    #[test]
    fn prop_chain_matches_apply(
        base in arb_map(),
        deltas in proptest::collection::vec(arb_delta(), 1..10),
    ) {
        let mut expected = base.clone();
        let mut actual = base;
        for delta in &deltas {
            expected = reference_apply(delta, &expected);
            delta.apply_in_place(&mut actual);
        }
        prop_assert_eq!(&actual, &expected);
        prop_assert_eq!(actual.serialized_size(), fresh_size(&actual));
    }
}

// ---------------------------------------------------------------------------
// Cache-miss reconstruction regression tests.
// ---------------------------------------------------------------------------

/// Property map for version `v` of a chain. Each version changes a key and
/// a vector, and adds or removes a key. The proptests cover key overlap.
fn chain_props(v: u64) -> PropertyMap {
    let mut b = PropertyMapBuilder::new()
        .insert("stable", "same")
        .insert("counter", v as i64);
    if v.is_multiple_of(2) {
        b = b.insert("even", true);
    }
    let mut vec = vec![0.0f32; 64];
    vec[(v as usize) % 64] = v as f32 + 1.0;
    b.insert_vector("embedding", &vec).build()
}

fn chain_storage() -> HistoricalStorage {
    HistoricalStorage::with_config(AnchorConfig {
        anchor_interval: 10,
        max_delta_chain: 100,
    })
}

#[test]
fn node_cache_miss_reconstruction_matches_writes() {
    let mut storage = chain_storage();
    let node_id = NodeId::new(1).unwrap();
    let label = key("Node3883");
    for v in 1..=25u64 {
        storage
            .add_node_version(
                node_id,
                VersionId::new(v).unwrap(),
                (1000 + v as i64 * 100).into(),
                time::now(),
                label,
                chain_props(v),
                false,
            )
            .unwrap();
    }

    // Read the newest version first, so a bug that writes into a shared
    // anchor map causes a later read to fail.
    for v in (1..=25u64).rev() {
        storage.__test_clear_property_cache();
        let got = storage
            .reconstruct_node_properties(VersionId::new(v).unwrap())
            .unwrap();
        assert_eq!(got, chain_props(v), "node version {v}");
        assert_eq!(got.serialized_size(), fresh_size(&got), "node version {v}");
    }
}

#[test]
fn edge_cache_miss_reconstruction_matches_writes() {
    let mut storage = chain_storage();
    let edge_id = EdgeId::new(1).unwrap();
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label = key("EDGE3883");
    for v in 1..=25u64 {
        storage
            .add_edge_version(
                edge_id,
                VersionId::new(v).unwrap(),
                (1000 + v as i64 * 100).into(),
                time::now(),
                label,
                source,
                target,
                chain_props(v),
                false,
            )
            .unwrap();
    }

    for v in (1..=25u64).rev() {
        storage.__test_clear_edge_property_cache();
        let got = storage
            .reconstruct_edge_properties(VersionId::new(v).unwrap())
            .unwrap();
        assert_eq!(got, chain_props(v), "edge version {v}");
        assert_eq!(got.serialized_size(), fresh_size(&got), "edge version {v}");
    }
}

// ---------------------------------------------------------------------------
// Cold-tier reconstruction. A cold version comes from the warm cache as a
// shared `Arc`. The edit must copy the anchor map and not change the cache.
// ---------------------------------------------------------------------------

/// Property map for version `v` of a cold chain. No vectors: cold storage
/// does not keep sparse vector deltas.
fn cold_props(v: u64) -> PropertyMap {
    let mut b = PropertyMapBuilder::new()
        .insert("stable", "same")
        .insert("counter", v as i64);
    if v.is_multiple_of(2) {
        b = b.insert("even", true);
    }
    b.build()
}

fn cold_storage(dir: &TempDir) -> HistoricalStorage {
    let cold = RedbColdStorage::new(dir.path().join("cold.redb"), RedbConfig::new()).unwrap();
    let tiered = Arc::new(TieredStorage::new(
        TieredStorageConfig::default(),
        Arc::new(cold),
    ));
    let mut storage = chain_storage();
    storage.set_tiered_storage(tiered);
    storage
}

#[test]
fn node_cold_anchor_reconstruction_does_not_change_warm_cache() {
    let dir = TempDir::new().unwrap();
    let mut storage = cold_storage(&dir);
    let node_id = NodeId::new(1).unwrap();
    let label = key("ColdNode3883");
    for v in 1..=6u64 {
        storage
            .add_node_version(
                node_id,
                VersionId::new(v).unwrap(),
                (1000 + v as i64 * 100).into(),
                time::now(),
                label,
                cold_props(v),
                false,
            )
            .unwrap();
    }
    // Move the anchor and the first deltas to the cold tier.
    for v in 1..=4u64 {
        let id = VersionId::new(v).unwrap();
        let version = storage.get_node_version(id).unwrap().clone();
        storage
            .tiered_storage()
            .unwrap()
            .cold_storage()
            .store_node_version(&version)
            .unwrap();
        storage.__test_remove_node_version(id);
    }

    // The second pass reads the anchor from the warm cache.
    for pass in 0..2 {
        for v in (1..=6u64).rev() {
            storage.__test_clear_property_cache();
            let got = storage
                .reconstruct_node_properties(VersionId::new(v).unwrap())
                .unwrap();
            assert_eq!(got, cold_props(v), "pass {pass}, node version {v}");
        }
    }
}

#[test]
fn edge_cold_anchor_reconstruction_does_not_change_warm_cache() {
    let dir = TempDir::new().unwrap();
    let mut storage = cold_storage(&dir);
    let edge_id = EdgeId::new(1).unwrap();
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label = key("COLD_EDGE3883");
    for v in 1..=6u64 {
        storage
            .add_edge_version(
                edge_id,
                VersionId::new(v).unwrap(),
                (1000 + v as i64 * 100).into(),
                time::now(),
                label,
                source,
                target,
                cold_props(v),
                false,
            )
            .unwrap();
    }
    for v in 1..=4u64 {
        let id = VersionId::new(v).unwrap();
        let version = storage.get_edge_version(id).unwrap().clone();
        storage
            .tiered_storage()
            .unwrap()
            .cold_storage()
            .store_edge_version(&version)
            .unwrap();
        storage.__test_remove_edge_version(id);
    }

    for pass in 0..2 {
        for v in (1..=6u64).rev() {
            storage.__test_clear_edge_property_cache();
            let got = storage
                .reconstruct_edge_properties(VersionId::new(v).unwrap())
                .unwrap();
            assert_eq!(got, cold_props(v), "pass {pass}, edge version {v}");
        }
    }
}
