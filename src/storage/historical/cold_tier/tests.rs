use super::*;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::{PropertyMap, PropertyMapBuilder};
use crate::index::temporal::TemporalIndexes;
use crate::storage::redb_cold_storage::RedbColdStorage;
use crate::storage::tiered_storage::TieredStorage;
use std::sync::Arc;
use tempfile::TempDir;

fn ts(t: i64) -> Timestamp {
    Timestamp::from(t)
}

fn vid(v: u64) -> VersionId {
    VersionId::new(v).unwrap()
}

fn nid(v: u64) -> NodeId {
    NodeId::new(v).unwrap()
}

fn label() -> InternedString {
    GLOBAL_INTERNER.intern("ColdTier").unwrap()
}

fn rev(rev: i64) -> PropertyMap {
    PropertyMapBuilder::new().insert("rev", rev).build()
}

/// Record version `id` of `node` at transaction time `at`, and close the head.
fn record(h: &mut HistoricalStorage, node: u64, id: u64, at: i64) {
    let node = nid(node);
    if let Some(head) = h.get_current_node_version(node) {
        h.close_node_version_transaction_time(head, ts(at)).unwrap();
    }
    let version = h.add_node_version(node, vid(id), ts(at), ts(at), label(), rev(at), false);
    version.unwrap();
}

/// Record version `id` of edge 1 (node 1 to node 2) at transaction time `at`.
fn record_edge(h: &mut HistoricalStorage, id: u64, at: i64) {
    let edge = EdgeId::new(1).unwrap();
    if let Some(head) = h.get_current_edge_version(edge) {
        h.close_edge_version_transaction_time(head, ts(at)).unwrap();
    }
    let (from, to) = (nid(1), nid(2));
    h.add_edge_version(
        edge,
        vid(id),
        ts(at),
        ts(at),
        label(),
        from,
        to,
        rev(at),
        false,
    )
    .unwrap();
}

/// A storage with a cold tier. The directory must live as long as it.
fn tiered() -> (HistoricalStorage, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut h = HistoricalStorage::new();
    attach(&mut h, &dir);
    (h, dir)
}

fn attach(h: &mut HistoricalStorage, dir: &TempDir) {
    let cold = RedbColdStorage::with_default_config(dir.path().join("cold.redb")).unwrap();
    h.set_tiered_storage(Arc::new(TieredStorage::with_default_config(Arc::new(cold))));
}

fn ids(plan: &[FlushCandidate]) -> Vec<u64> {
    plan.iter().map(|c| c.version.as_u64()).collect()
}

/// Flush what `rules` select, as `HistoryFlusher` does.
fn flush(h: &mut HistoricalStorage, rules: &FlushRules) -> (usize, usize, u64) {
    let (nodes, edges) = h.copy_for_flush(&h.plan_flush(rules));
    let tiered = h.tiered_storage_arc().unwrap();
    tiered.cold_storage().store_batch(&nodes, &edges).unwrap();
    h.finish_flush(&nodes, &edges)
}

#[test]
fn no_limit_selects_nothing_and_all_selects_everything() {
    assert!(!FlushRules::default().selects(ts(0), 1_000));
    assert!(FlushRules::ALL.selects(ts(i64::MAX - 1), 1));
}

#[test]
fn one_limit_is_enough_unless_both_are_required() {
    let any = FlushRules {
        recorded_until: Some(ts(10)),
        max_per_entity: Some(3),
        ..FlushRules::default()
    };
    let both = FlushRules {
        require_both: true,
        ..any
    };
    for (recorded, rank, by_any, by_both) in [
        (10, 2, true, false),
        (11, 2, false, false),
        (11, 3, true, false),
        (10, 3, true, true),
    ] {
        assert_eq!(any.selects(ts(recorded), rank), by_any, "{recorded} {rank}");
        let selected = both.selects(ts(recorded), rank);
        assert_eq!(selected, by_both, "{recorded} {rank}");
    }
    let only_age = FlushRules {
        max_per_entity: None,
        ..both
    };
    assert!(only_age.selects(ts(10), 1) && !only_age.selects(ts(11), 9));
}

#[test]
fn a_plan_has_the_oldest_first_and_never_a_head() {
    let mut h = HistoricalStorage::new();
    record(&mut h, 1, 1, 10);
    record(&mut h, 2, 2, 20);
    record(&mut h, 1, 3, 30);
    record(&mut h, 2, 4, 40);
    record(&mut h, 1, 5, 50);
    // Edge 1 shares its number with node 1, but not its count.
    record_edge(&mut h, 6, 60);
    record_edge(&mut h, 7, 70);

    assert_eq!(h.movable_version_count(), 4);
    assert_eq!(ids(&h.plan_flush(&FlushRules::ALL)), [1, 2, 3, 6]);
    let keep_two = FlushRules {
        max_per_entity: Some(2),
        ..FlushRules::default()
    };
    assert_eq!(ids(&h.plan_flush(&keep_two)), [1]);
    let old = FlushRules {
        recorded_until: Some(ts(20)),
        ..FlushRules::default()
    };
    assert_eq!(ids(&h.plan_flush(&old)), [1, 2]);
}

#[test]
fn the_byte_limit_moves_the_oldest_until_the_rest_fits() {
    let mut h = HistoricalStorage::new();
    for i in 1..=5 {
        record(&mut h, 1, i, i as i64 * 10);
    }
    let sizes: Vec<usize> = (1..=5)
        .map(|i| h.get_node_version(vid(i)).unwrap().estimated_size())
        .collect();
    let limit = |max_bytes: usize| FlushRules {
        max_bytes: Some(max_bytes),
        ..FlushRules::default()
    };
    let total: usize = sizes.iter().sum();
    assert_eq!(ids(&h.plan_flush(&limit(total))), Vec::<u64>::new());
    assert_eq!(ids(&h.plan_flush(&limit(total - 1))), [1]);
    assert_eq!(ids(&h.plan_flush(&limit(sizes[2..].iter().sum()))), [1, 2]);
    assert_eq!(ids(&h.plan_flush(&limit(0))), [1, 2, 3, 4]);
}

#[test]
fn a_flush_moves_versions_and_reads_still_find_them() {
    let (mut h, _dir) = tiered();
    for i in 1..=4 {
        record(&mut h, 1, i, i as i64 * 10);
        record_edge(&mut h, i + 10, i as i64 * 10);
    }
    let before = format!("{:?}", h.get_node_history(nid(1)).unwrap());
    let (nodes, edges, bytes) = flush(&mut h, &FlushRules::ALL);
    assert_eq!((nodes, edges), (3, 3));
    assert!(bytes > 0);
    assert_eq!(h.hot_version_count(), 2);
    assert_eq!(h.cold_version_count(), 6);
    let stats = h.stats();
    assert_eq!(stats.node_anchor_count + stats.node_delta_count, 1);
    assert_eq!(stats.edge_anchor_count + stats.edge_delta_count, 1);

    assert_eq!(format!("{:?}", h.get_node_history(nid(1)).unwrap()), before);
    assert_eq!(h.node_creation_time(nid(1)), Some(ts(10)));
    assert_eq!(h.edge_creation_time(EdgeId::new(1).unwrap()), Some(ts(10)));
    let then = h.get_node_at_time(nid(1), ts(25), ts(25)).unwrap();
    assert_eq!(then.properties, rev(20));
    let mut hull = None;
    h.visit_cold_node_labels(|l, seen| hull = Some((l, *seen)));
    let (found, seen) = hull.unwrap();
    assert_eq!(found, label());
    assert_eq!(
        seen.transaction_time(),
        TimeRange::new(ts(10), ts(40)).unwrap()
    );
}

#[test]
fn a_version_that_changed_since_the_copy_stays_in_memory() {
    let (mut h, _dir) = tiered();
    record(&mut h, 1, 1, 10);
    let head = h.get_node_version(vid(1)).unwrap().clone();
    record(&mut h, 1, 2, 20);
    // The copy is from before the update closed version 1.
    assert_eq!(h.finish_flush(&[head], &[]), (0, 0, 0));
    // A head does not move.
    let head = h.get_node_version(vid(2)).unwrap().clone();
    assert_eq!(h.finish_flush(&[head], &[]), (0, 0, 0));
    assert_eq!(h.hot_version_count(), 2);
}

#[test]
fn a_recalled_version_counts_again_and_a_new_flush_replaces_every_copy() {
    let (mut h, _dir) = tiered();
    for i in 1..=3 {
        record(&mut h, 1, i, i as i64 * 10);
    }
    flush(&mut h, &FlushRules::ALL);
    // This read fills the warm cache.
    assert!(h.node_version_any_tier(vid(1)).is_some());

    h.recall_node_version(vid(1)).unwrap();
    h.recall_node_version(vid(1)).unwrap();
    assert_eq!(h.hot_version_count(), 2);
    let stats = h.stats();
    assert_eq!(stats.node_anchor_count + stats.node_delta_count, 2);

    let closed = BiTemporalInterval::new(
        TimeRange::new(ts(10), ts(15)).unwrap(),
        TimeRange::new(ts(10), ts(20)).unwrap(),
    );
    h.node_versions.get_mut(&vid(1)).unwrap().temporal = closed;
    assert_eq!(flush(&mut h, &FlushRules::ALL).0, 1);
    assert_eq!(h.node_version_any_tier(vid(1)).unwrap().temporal, closed);
}

#[test]
fn a_recall_of_an_unknown_version_is_an_error() {
    let (mut h, _dir) = tiered();
    for error in [
        h.recall_node_version(vid(9)).unwrap_err(),
        h.recall_edge_version(vid(9)).unwrap_err(),
    ] {
        assert!(error.to_string().contains("ersion"), "{error}");
    }
}

/// The state after a crash: the snapshot has versions 1 and 2, and the cold tier
/// also got version 2, closed by version 3, from a flush after the snapshot.
#[test]
fn a_link_takes_the_chain_and_reopens_what_a_lost_write_closed() {
    let (mut h, dir) = tiered();
    for i in 1..=4 {
        record(&mut h, 1, i, i as i64 * 10);
    }
    record(&mut h, 2, 5, 10);
    record(&mut h, 2, 6, 20);
    flush(&mut h, &FlushRules::ALL);
    drop(h);

    // A snapshot whose head is version 3, with version 2 as the one before.
    let mut old = HistoricalStorage::new();
    record(&mut old, 1, 1, 10);
    record(&mut old, 1, 2, 20);
    record(&mut old, 1, 3, 30);
    old.node_versions.remove(&vid(1));
    old.node_versions.remove(&vid(2));
    attach(&mut old, &dir);
    let indexes = Arc::new(TemporalIndexes::new());
    old.link_cold_history(&indexes).unwrap();

    // Version 3 is hot here, so its cold copy, which version 4 closed, is not
    // used. Versions 1 and 2 are linked. Version 5 has no chain.
    assert!(old.node_version_id_in_use(vid(1)) && old.node_version_id_in_use(vid(2)));
    assert!(!old.node_version_id_in_use(vid(5)) && !old.edge_version_id_in_use(vid(1)));
    assert!(
        old.linked_node_version(vid(3))
            .unwrap()
            .unwrap()
            .temporal
            .is_currently_recorded()
    );
    assert_eq!(old.get_node_history(nid(1)).unwrap().versions.len(), 3);
    assert!(indexes.contains_version(nid(1).into(), vid(2)));
    assert!(!indexes.contains_version(nid(2).into(), vid(5)));
}

#[test]
fn a_cold_version_closed_after_the_newest_hot_one_is_open_again() {
    let mut h = HistoricalStorage::new();
    record(&mut h, 1, 1, 10);
    record(&mut h, 1, 2, 20);
    record(&mut h, 1, 3, 30);
    let version = |id| h.get_node_version(vid(id)).unwrap().clone();
    let (first, mut second, head) = (version(1), version(2), version(3));
    // Version 2 as a slice that stayed open until a write at 40.
    second.temporal = BiTemporalInterval::new(
        second.temporal.valid_time(),
        TimeRange::new(ts(20), ts(40)).unwrap(),
    );
    let mut stranger = first.clone();
    stranger.id = vid(8);

    let cold = vec![first.clone(), second, head.clone(), stranger];
    let linked = linked_cold_versions([&head], cold);
    let linked: Vec<_> = linked
        .iter()
        .map(|v| (v.id, v.temporal.transaction_time()))
        .collect();
    assert_eq!(
        linked,
        [
            (vid(2), TimeRange::from(ts(20))),
            (vid(1), first.temporal.transaction_time()),
        ]
    );
}

#[test]
fn a_chain_does_not_follow_a_link_into_another_entity() {
    let mut h = HistoricalStorage::new();
    record(&mut h, 1, 1, 10);
    record(&mut h, 1, 2, 20);
    let mut first = h.get_node_version(vid(1)).unwrap().clone();
    first.node_id = nid(7);
    let head = h.get_node_version(vid(2)).unwrap().clone();
    assert!(linked_cold_versions([&head], vec![first]).is_empty());
}

#[test]
fn a_commit_event_finds_versions_that_a_flush_moved_first() {
    let (mut h, _dir) = tiered();
    for (id, at) in [(1, 10), (2, 20)] {
        record(&mut h, 1, id, at);
        record_edge(&mut h, id + 10, at);
    }
    let events = |h: &HistoricalStorage| {
        let mut events: Vec<_> = h
            .collect_committed_changes(&[vid(1), vid(2)], &[vid(11), vid(12)])
            .into_iter()
            .map(|change| format!("{:?}", change.into_record()))
            .collect();
        events.sort();
        events
    };
    let before = events(&h);
    assert_eq!(before.len(), 4);
    assert_eq!(flush(&mut h, &FlushRules::ALL).0, 1);
    assert_eq!(events(&h), before);
}

#[test]
fn a_map_gives_memory_back_only_when_most_of_it_is_empty() {
    let mut map: FastHashMap<u64, u64> = (0..10_000).map(|i| (i, i)).collect();
    let full = map.capacity();
    shrink(&mut map);
    assert_eq!(map.capacity(), full);
    map.retain(|k, _| *k < 10);
    shrink(&mut map);
    assert!(map.capacity() < full / 4);
    assert_eq!(map.len(), 10);
}
