//! Tests for reconstruction from a cached ancestor (Issue #3960).
//!
//! Invariants S1 to S4 are in
//! `docs/plans/2026-12-08-3960-reconstruct-cached-base.md`.

use super::*;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;
use crate::storage::tiered_storage::TieredStorage;
use proptest::prelude::*;

fn vid(n: u64) -> VersionId {
    VersionId::new(n).unwrap()
}

fn props(n: i64) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert("n", n)
        .insert("fixed", "same")
        .build()
}

fn n_of(map: &PropertyMap) -> Option<i64> {
    map.get("n").and_then(|v| v.as_int())
}

/// Adds versions `1..=count` of one node. Version `k` has `n = k`.
fn add_node_chain(storage: &mut HistoricalStorage, count: u64) {
    let node = NodeId::new(1).unwrap();
    let label = GLOBAL_INTERNER.intern("Item").unwrap();
    for k in 1..=count {
        let t = Timestamp::from(1000 * k as i64);
        storage
            .add_node_version(node, vid(k), t, t, label, props(k as i64), false)
            .unwrap();
    }
}

/// Adds versions `1..=count` of one edge. Version `k` has `n = k`.
fn add_edge_chain(storage: &mut HistoricalStorage, count: u64) {
    let edge = EdgeId::new(1).unwrap();
    let label = GLOBAL_INTERNER.intern("LINKS").unwrap();
    let (src, dst) = (NodeId::new(1).unwrap(), NodeId::new(2).unwrap());
    for k in 1..=count {
        let t = Timestamp::from(1000 * k as i64);
        storage
            .add_edge_version(edge, vid(k), t, t, label, src, dst, props(k as i64), false)
            .unwrap();
    }
}

#[test]
fn node_read_starts_from_cached_predecessor() {
    let mut storage = HistoricalStorage::new();
    add_node_chain(&mut storage, 5);
    storage.__test_clear_property_cache();

    // v3 is not cached, so the walk goes to the anchor.
    let v3 = storage.reconstruct_node_properties(vid(3)).unwrap();
    assert_eq!(n_of(&v3), Some(3));
    assert_eq!(storage.cache_metrics().partial_cache_hits, 0);

    // v4 starts from the cached v3.
    let v4 = storage.reconstruct_node_properties(vid(4)).unwrap();
    assert_eq!(n_of(&v4), Some(4));
    assert_eq!(v4.get("fixed").and_then(|v| v.as_str()), Some("same"));
    let metrics = storage.cache_metrics();
    assert_eq!(metrics.partial_cache_hits, 1);
    assert_eq!(metrics.full_reconstructions, 2);
}

#[test]
fn edge_read_starts_from_cached_predecessor() {
    let mut storage = HistoricalStorage::new();
    add_edge_chain(&mut storage, 5);
    storage.__test_clear_edge_property_cache();

    let v3 = storage.reconstruct_edge_properties(vid(3)).unwrap();
    assert_eq!(n_of(&v3), Some(3));
    assert_eq!(storage.cache_metrics().partial_cache_hits, 0);

    let v4 = storage.reconstruct_edge_properties(vid(4)).unwrap();
    assert_eq!(n_of(&v4), Some(4));
    let metrics = storage.cache_metrics();
    assert_eq!(metrics.partial_cache_hits, 1);
    assert_eq!(metrics.full_reconstructions, 2);
}

/// A cached ancestor is a correct start value. The walk does not read the
/// versions older than it, so a missing anchor is not an error.
#[test]
fn node_cached_ancestor_serves_read_when_anchor_is_gone() {
    let mut storage = HistoricalStorage::new();
    add_node_chain(&mut storage, 3);
    storage.__test_clear_property_cache();
    storage.reconstruct_node_properties(vid(2)).unwrap();
    storage.__test_remove_node_version(vid(1));

    let v3 = storage.reconstruct_node_properties(vid(3)).unwrap();
    assert_eq!(n_of(&v3), Some(3));
}

#[test]
fn edge_cached_ancestor_serves_read_when_anchor_is_gone() {
    let mut storage = HistoricalStorage::new();
    add_edge_chain(&mut storage, 3);
    storage.__test_clear_edge_property_cache();
    storage.reconstruct_edge_properties(vid(2)).unwrap();
    storage.__test_remove_edge_version(vid(1));

    let v3 = storage.reconstruct_edge_properties(vid(3)).unwrap();
    assert_eq!(n_of(&v3), Some(3));
}

/// S2: with no cached ancestor, a missing anchor is still `MissingAnchor`.
#[test]
fn missing_anchor_kept_when_no_ancestor_is_cached() {
    let mut storage = HistoricalStorage::new();
    add_node_chain(&mut storage, 3);
    storage.__test_remove_node_version(vid(1));
    storage.__test_clear_property_cache();

    let err = storage.reconstruct_node_properties(vid(3)).unwrap_err();
    assert!(
        matches!(
            err,
            crate::core::error::Error::Temporal(TemporalError::MissingAnchor { .. })
        ),
        "expected MissingAnchor, got {err:?}"
    );
    assert_eq!(storage.cache_metrics().partial_cache_hits, 0);
}

/// The anchor cache is read when the hot tier misses, before the cold tier.
/// The primary cache is disabled (capacity 0), so only the anchor cache
/// holds the anchor.
#[test]
fn node_anchor_cache_replaces_missing_hot_anchor() {
    let mut storage = HistoricalStorage::with_config_retention_and_cache_size(
        AnchorConfig::default(),
        RetentionPolicy::default(),
        0,
    );
    add_node_chain(&mut storage, 3);
    storage.__test_remove_node_version(vid(1));

    let v3 = storage.reconstruct_node_properties(vid(3)).unwrap();
    assert_eq!(n_of(&v3), Some(3));
    assert_eq!(storage.cache_metrics().partial_cache_hits, 1);
}

#[test]
fn edge_anchor_cache_replaces_missing_hot_anchor() {
    let mut storage = HistoricalStorage::with_config_retention_and_cache_size(
        AnchorConfig::default(),
        RetentionPolicy::default(),
        0,
    );
    add_edge_chain(&mut storage, 3);
    storage.__test_remove_edge_version(vid(1));

    let v3 = storage.reconstruct_edge_properties(vid(3)).unwrap();
    assert_eq!(n_of(&v3), Some(3));
    assert_eq!(storage.cache_metrics().partial_cache_hits, 1);
}

/// With the anchor in the hot tier, the anchor cache is not used as a base:
/// a disabled primary cache gives no partial hit.
#[test]
fn hot_anchor_does_not_count_as_partial_hit() {
    let mut storage = HistoricalStorage::with_config_retention_and_cache_size(
        AnchorConfig::default(),
        RetentionPolicy::default(),
        0,
    );
    add_node_chain(&mut storage, 3);

    let v3 = storage.reconstruct_node_properties(vid(3)).unwrap();
    assert_eq!(n_of(&v3), Some(3));
    assert_eq!(storage.cache_metrics().partial_cache_hits, 0);
}

/// S3: the depth check comes before the cache lookup. With a limit of 2,
/// the walk looks at the cached predecessor. With a limit of 1, it stops
/// before the lookup.
#[test]
fn depth_limit_applies_before_cache_lookup() {
    let config = AnchorConfig {
        anchor_interval: 50,
        max_delta_chain: 100,
    };
    for (limit, expect_ok) in [(2, true), (1, false)] {
        let mut storage = HistoricalStorage::with_config(config.clone());
        add_node_chain(&mut storage, 10);
        storage.__test_clear_property_cache();
        storage.reconstruct_node_properties(vid(9)).unwrap();
        storage.max_reconstruction_depth = limit;

        let result = storage.reconstruct_node_properties(vid(10));
        if expect_ok {
            assert_eq!(n_of(&result.unwrap()), Some(10));
        } else {
            let err = result.unwrap_err();
            assert!(
                matches!(
                    err,
                    crate::core::error::Error::Temporal(TemporalError::MaxDepthExceeded { .. })
                ),
                "expected MaxDepthExceeded, got {err:?}"
            );
        }
    }
}

/// A hot ancestor that is not the predecessor is not looked up: the lookup
/// costs about as much as the step it saves.
#[test]
fn hot_ancestor_past_predecessor_is_not_looked_up() {
    let mut storage = HistoricalStorage::new();
    add_node_chain(&mut storage, 5);
    storage.__test_clear_property_cache();
    storage.reconstruct_node_properties(vid(3)).unwrap();

    let v5 = storage.reconstruct_node_properties(vid(5)).unwrap();
    assert_eq!(n_of(&v5), Some(5));
    assert_eq!(storage.cache_metrics().partial_cache_hits, 0);
}

/// Adds a node chain shaped like ordinary updates (ADR-0061): writes
/// `1, 3, 5, ...` with a structural carry-forward between each pair. The
/// carry-forward before write `k` restates write `k - 2`.
fn add_node_chain_with_carry_forwards(storage: &mut HistoricalStorage, writes: u64) {
    let node = NodeId::new(1).unwrap();
    let label = GLOBAL_INTERNER.intern("Item").unwrap();
    for w in 0..writes {
        let seq = 2 * w + 1;
        if w > 0 {
            let t = Timestamp::from(1000 * (seq as i64 - 1));
            let id = VersionId::structural(seq - 1).unwrap();
            storage
                .add_node_version(node, id, t, t, label, props(seq as i64 - 2), false)
                .unwrap();
        }
        let t = Timestamp::from(1000 * seq as i64);
        storage
            .add_node_version(node, vid(seq), t, t, label, props(seq as i64), false)
            .unwrap();
    }
}

/// A history scan skips structural carry-forwards, so the cached version is
/// the previous write, behind the carry-forward. The walk looks past
/// structural versions to it.
#[test]
fn predecessor_behind_structural_carry_forward_is_looked_up() {
    let config = AnchorConfig {
        anchor_interval: 50,
        max_delta_chain: 100,
    };
    let mut storage = HistoricalStorage::with_config(config);
    add_node_chain_with_carry_forwards(&mut storage, 5);
    storage.__test_clear_property_cache();
    storage.reconstruct_node_properties(vid(7)).unwrap();

    let v9 = storage.reconstruct_node_properties(vid(9)).unwrap();
    assert_eq!(n_of(&v9), Some(9));
    let metrics = storage.cache_metrics();
    assert_eq!(metrics.partial_cache_hits, 1);
    assert_eq!(metrics.full_reconstructions, 2);
}

/// The window ends at the first write: a cached write two writes back is
/// not looked up, as for a chain without carry-forwards.
#[test]
fn write_past_structural_window_is_not_looked_up() {
    let config = AnchorConfig {
        anchor_interval: 50,
        max_delta_chain: 100,
    };
    let mut storage = HistoricalStorage::with_config(config);
    add_node_chain_with_carry_forwards(&mut storage, 5);
    storage.__test_clear_property_cache();
    storage.reconstruct_node_properties(vid(5)).unwrap();

    let v9 = storage.reconstruct_node_properties(vid(9)).unwrap();
    assert_eq!(n_of(&v9), Some(9));
    assert_eq!(storage.cache_metrics().partial_cache_hits, 0);
}

/// A hot anchor predecessor is not looked up: the walk reads its record in
/// the next step, at the same cost.
#[test]
fn hot_anchor_predecessor_is_not_looked_up() {
    let mut storage = HistoricalStorage::new();
    add_node_chain(&mut storage, 2);
    storage.__test_clear_property_cache();
    storage.reconstruct_node_properties(vid(1)).unwrap();

    let v2 = storage.reconstruct_node_properties(vid(2)).unwrap();
    assert_eq!(n_of(&v2), Some(2));
    assert_eq!(storage.cache_metrics().partial_cache_hits, 0);
}

/// An ancestor that is not in the hot tier is looked up in the primary
/// cache before a cold read, also past the predecessor.
#[test]
fn ancestor_not_in_hot_tier_is_looked_up() {
    let mut storage = HistoricalStorage::new();
    add_node_chain(&mut storage, 5);
    storage.__test_clear_property_cache();
    storage.reconstruct_node_properties(vid(3)).unwrap();
    storage.__test_remove_node_version(vid(3));

    let v5 = storage.reconstruct_node_properties(vid(5)).unwrap();
    assert_eq!(n_of(&v5), Some(5));
    assert_eq!(storage.cache_metrics().partial_cache_hits, 1);
}

/// A cached base, then a delta that removes a key: the key is gone.
#[test]
fn delta_after_cached_base_removes_key() {
    let mut storage = HistoricalStorage::new();
    let node = NodeId::new(1).unwrap();
    let label = GLOBAL_INTERNER.intern("Item").unwrap();
    let maps = [
        PropertyMapBuilder::new().insert("a", 1i64).build(),
        PropertyMapBuilder::new()
            .insert("a", 1i64)
            .insert("b", 2i64)
            .build(),
        PropertyMapBuilder::new().insert("b", 3i64).build(),
    ];
    for (k, map) in maps.iter().enumerate() {
        let t = Timestamp::from(1000 * (k as i64 + 1));
        storage
            .add_node_version(node, vid(k as u64 + 1), t, t, label, map.clone(), false)
            .unwrap();
    }
    storage.__test_clear_property_cache();
    storage.reconstruct_node_properties(vid(2)).unwrap();

    let v3 = storage.reconstruct_node_properties(vid(3)).unwrap();
    assert_eq!(v3, maps[2]);
    assert!(v3.get("a").is_none());
    assert_eq!(storage.cache_metrics().partial_cache_hits, 1);
}

/// `MaxDepthExceeded` names the entity of a hot target, and the version of
/// a target that is not in the hot tier.
#[test]
fn max_depth_error_names_the_entity() {
    let depth_entity = |err: crate::core::error::Error| match err {
        crate::core::error::Error::Temporal(TemporalError::MaxDepthExceeded {
            entity_id, ..
        }) => entity_id,
        other => panic!("expected MaxDepthExceeded, got {other:?}"),
    };

    let mut nodes = HistoricalStorage::new();
    add_node_chain(&mut nodes, 3);
    nodes.__test_clear_property_cache();
    nodes.max_reconstruction_depth = 0;
    let err = nodes.reconstruct_node_properties(vid(3)).unwrap_err();
    assert_eq!(depth_entity(err), NodeId::new(1).unwrap().to_string());

    nodes.__test_remove_node_version(vid(3));
    let err = nodes.reconstruct_node_properties(vid(3)).unwrap_err();
    assert_eq!(depth_entity(err), format!("version {}", vid(3)));

    let mut edges = HistoricalStorage::new();
    add_edge_chain(&mut edges, 3);
    edges.__test_clear_edge_property_cache();
    edges.max_reconstruction_depth = 0;
    let err = edges.reconstruct_edge_properties(vid(3)).unwrap_err();
    assert_eq!(depth_entity(err), EdgeId::new(1).unwrap().to_string());
}

/// Historical storage with a cold tier in `dir`.
fn tiered_storage(dir: &tempfile::TempDir) -> (HistoricalStorage, Arc<TieredStorage>) {
    use crate::storage::redb_cold_storage::{RedbColdStorage, RedbConfig};
    use crate::storage::tiered_storage::TieredStorageConfig;

    let cold = RedbColdStorage::new(dir.path().join("cold.redb"), RedbConfig::new()).unwrap();
    let tiered = Arc::new(TieredStorage::new(
        TieredStorageConfig::default(),
        Arc::new(cold),
    ));
    let mut storage = HistoricalStorage::with_config_retention_and_cache_size(
        AnchorConfig::default(),
        RetentionPolicy::default(),
        0,
    );
    storage.set_tiered_storage(tiered.clone());
    (storage, tiered)
}

/// An edge chain with versions in the cold tier reconstructs. The walk
/// reads the cold versions from the tiered layer.
#[test]
fn edge_chain_reads_cold_versions() {
    let dir = tempfile::TempDir::new().unwrap();
    let (mut storage, tiered) = tiered_storage(&dir);
    add_edge_chain(&mut storage, 4);
    for k in [2, 3] {
        let version = storage.get_edge_version(vid(k)).unwrap().clone();
        tiered.cold_storage().store_edge_version(&version).unwrap();
        storage.__test_remove_edge_version(vid(k));
    }

    let v4 = storage.reconstruct_edge_properties(vid(4)).unwrap();
    assert_eq!(n_of(&v4), Some(4));
}

/// A cold anchor in the anchor cache needs no cold read. The walk reads
/// only the cold delta.
#[test]
fn cold_anchor_in_anchor_cache_skips_cold_read() {
    let dir = tempfile::TempDir::new().unwrap();
    let (mut storage, tiered) = tiered_storage(&dir);
    add_node_chain(&mut storage, 3);
    for k in [1, 2] {
        let version = storage.get_node_version(vid(k)).unwrap().clone();
        tiered.cold_storage().store_node_version(&version).unwrap();
        storage.__test_remove_node_version(vid(k));
    }

    let before = tiered.metrics().cold_hits;
    let v3 = storage.reconstruct_node_properties(vid(3)).unwrap();
    assert_eq!(n_of(&v3), Some(3));
    assert_eq!(
        tiered.metrics().cold_hits - before,
        1,
        "only v2 is read from the cold tier"
    );
    assert_eq!(storage.cache_metrics().partial_cache_hits, 1);
}

/// A failed cold read gives its own error, not `MissingAnchor`.
#[test]
fn cold_read_error_is_returned() {
    let dir = tempfile::TempDir::new().unwrap();
    let (mut storage, tiered) = tiered_storage(&dir);
    add_node_chain(&mut storage, 3);
    storage.__test_remove_node_version(vid(2));
    tiered
        .cold_storage()
        .put_raw_node_value_for_test(vid(2).as_u64(), b"not a version");

    let err = storage.reconstruct_node_properties(vid(3)).unwrap_err();
    assert!(
        !matches!(
            err,
            crate::core::error::Error::Temporal(TemporalError::MissingAnchor { .. })
        ),
        "expected the cold read error, got {err:?}"
    );
}

proptest! {
    /// S1, S2 and S4 for random chains, cache sizes, cache states, and
    /// versions removed from the hot tier. Each read gives the written map,
    /// or `MissingAnchor` / `VersionNotFound` when a version is gone. Each
    /// read adds at most one partial hit, and only on a miss.
    #[test]
    fn reads_match_writes_for_each_cache_state(
        anchor_interval in 1u32..8,
        no_primary_cache in any::<bool>(),
        changes in prop::collection::vec((0usize..4, any::<i64>(), any::<bool>()), 1..30),
        warm in prop::collection::vec(any::<prop::sample::Index>(), 0..10),
        removed in prop::collection::vec(any::<prop::sample::Index>(), 0..4),
        order in prop::collection::vec(any::<prop::sample::Index>(), 1..40),
        structural_mask in any::<u64>(),
    ) {
        // Version `k` (0-based) gets a structural id when bit `k % 64` is set.
        let id_of = |k: usize| {
            let seq = k as u64 + 1;
            if structural_mask & (1 << (k % 64)) != 0 {
                VersionId::structural(seq).unwrap()
            } else {
                vid(seq)
            }
        };
        let config = AnchorConfig { anchor_interval, max_delta_chain: 100 };
        let cache_size = if no_primary_cache { 0 } else { 10_000 };
        let new_storage = || HistoricalStorage::with_config_retention_and_cache_size(
            config.clone(),
            RetentionPolicy::default(),
            cache_size,
        );
        let mut node_storage = new_storage();
        let mut edge_storage = new_storage();
        let node = NodeId::new(1).unwrap();
        let edge = EdgeId::new(1).unwrap();
        let label = GLOBAL_INTERNER.intern("Item").unwrap();
        let (src, dst) = (NodeId::new(1).unwrap(), NodeId::new(2).unwrap());

        // Each change sets or removes one of four keys.
        let mut state: Vec<Option<i64>> = vec![None; 4];
        let mut written = Vec::with_capacity(changes.len());
        for (k, (key, value, remove)) in changes.iter().enumerate() {
            state[*key] = if *remove { None } else { Some(*value) };
            let mut builder = PropertyMapBuilder::new();
            for (i, v) in state.iter().enumerate() {
                if let Some(v) = v {
                    builder = builder.insert(&format!("k{i}"), *v);
                }
            }
            let map = builder.build();
            let id = id_of(k);
            let t = Timestamp::from(1000 * (k as i64 + 1));
            node_storage
                .add_node_version(node, id, t, t, label, map.clone(), false)
                .unwrap();
            edge_storage
                .add_edge_version(edge, id, t, t, label, src, dst, map.clone(), false)
                .unwrap();
            written.push(map);
        }

        node_storage.__test_clear_property_cache();
        edge_storage.__test_clear_edge_property_cache();
        for i in &warm {
            let k = i.index(written.len());
            node_storage.reconstruct_node_properties(id_of(k)).unwrap();
            edge_storage.reconstruct_edge_properties(id_of(k)).unwrap();
        }
        for i in &removed {
            let id = id_of(i.index(written.len()));
            node_storage.__test_remove_node_version(id);
            edge_storage.__test_remove_edge_version(id);
        }

        for i in &order {
            let k = i.index(written.len());
            let id = id_of(k);
            for is_node in [true, false] {
                let storage = if is_node { &node_storage } else { &edge_storage };
                let before = storage.cache_metrics();
                let result = if is_node {
                    storage.reconstruct_node_properties(id)
                } else {
                    storage.reconstruct_edge_properties(id)
                };
                let after = storage.cache_metrics();
                let partial = after.partial_cache_hits - before.partial_cache_hits;
                let full = after.full_reconstructions - before.full_reconstructions;
                prop_assert!(partial <= full && full <= 1);
                match result {
                    Ok(map) => prop_assert_eq!(&map, &written[k]),
                    Err(crate::core::error::Error::Temporal(
                        TemporalError::MissingAnchor { .. },
                    ))
                    | Err(crate::core::error::Error::Storage(
                        StorageError::VersionNotFound(_),
                    )) => prop_assert!(!removed.is_empty()),
                    Err(other) => prop_assert!(false, "unexpected error {other:?}"),
                }
            }
        }
    }
}
