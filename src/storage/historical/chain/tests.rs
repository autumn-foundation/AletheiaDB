use super::*;
use crate::core::id::NodeId;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::{BiTemporalInterval, TIMESTAMP_MAX};
use crate::core::version::{EntityVersion, NodeVersion, TemporalVersion};

fn vid(n: u64) -> VersionId {
    VersionId::new(n).unwrap()
}

#[test]
fn pick_first_version_is_anchor_with_zero_count() {
    assert_eq!(ChainSlot::pick(None, 7, 10), (ChainSlot::First, 0));
}

#[test]
fn pick_below_interval_is_delta_and_counts_up() {
    assert_eq!(
        ChainSlot::pick(Some(vid(1)), 0, 10),
        (ChainSlot::Delta(vid(1)), 1)
    );
    assert_eq!(
        ChainSlot::pick(Some(vid(1)), 8, 10),
        (ChainSlot::Delta(vid(1)), 9)
    );
}

#[test]
fn pick_at_interval_is_anchor_and_resets() {
    assert_eq!(
        ChainSlot::pick(Some(vid(4)), 9, 10),
        (ChainSlot::Anchor(vid(4)), 0)
    );
}

#[test]
fn pick_interval_one_always_anchors() {
    assert_eq!(
        ChainSlot::pick(Some(vid(2)), 0, 1),
        (ChainSlot::Anchor(vid(2)), 0)
    );
}

#[test]
fn slot_prev_returns_the_link() {
    assert_eq!(ChainSlot::First.prev(), None);
    assert_eq!(ChainSlot::Anchor(vid(3)).prev(), Some(vid(3)));
    assert_eq!(ChainSlot::Delta(vid(5)).prev(), Some(vid(5)));
}

/// A node version with no chain links (as a legacy file restores it).
fn node(version: u64, tx_start: i64, anchor: bool) -> NodeVersion {
    let label = GLOBAL_INTERNER.intern("T").unwrap();
    let props = PropertyMapBuilder::new().insert("n", tx_start).build();
    let temporal = BiTemporalInterval::current(tx_start.into());
    let id = NodeId::new(1).unwrap();
    if anchor {
        return NodeVersion::new_anchor(vid(version), id, temporal, label, props);
    }
    let empty = PropertyMapBuilder::new().build();
    let mut delta =
        NodeVersion::new_delta(vid(version), id, temporal, label, &empty, &props, vid(1));
    delta.prev_version = None;
    delta
}

fn versions(list: Vec<NodeVersion>) -> VersionMap<NodeVersion> {
    let mut map = VersionMap::default();
    for version in list {
        map.insert(version.version_id(), version);
    }
    map
}

#[test]
fn rebuild_legacy_chain_links_closes_and_heads() {
    // Legacy file: no links, every tx interval open.
    let mut map = versions(vec![
        node(30, 300, false),
        node(10, 100, true),
        node(20, 200, false),
    ]);
    let mut heads = FastHashMap::default();
    let mut since_anchor = FastHashMap::default();
    let id = NodeId::new(1).unwrap();
    let ids = vec![vid(30), vid(10), vid(20)];

    rebuild_chain(&mut map, &mut heads, &mut since_anchor, id, ids);

    assert_eq!(map[&vid(10)].prev_version(), None);
    assert_eq!(map[&vid(10)].next_version(), Some(vid(20)));
    assert_eq!(map[&vid(20)].prev_version(), Some(vid(10)));
    assert_eq!(map[&vid(20)].next_version(), Some(vid(30)));
    assert_eq!(map[&vid(30)].next_version(), None);
    assert_eq!(
        map[&vid(10)].temporal().transaction_time().end(),
        200.into()
    );
    assert_eq!(
        map[&vid(20)].temporal().transaction_time().end(),
        300.into()
    );
    assert_eq!(
        map[&vid(30)].temporal().transaction_time().end(),
        TIMESTAMP_MAX
    );
    assert_eq!(heads[&id], vid(30));
    assert_eq!(since_anchor[&id], 2);
}

#[test]
fn rebuild_persisted_chain_keeps_links_and_follows_next() {
    // Persisted links. Version 20 stands in for a structural slice: with
    // equal tx starts, the version-id tie-break sorts it after its successor
    // 15, so the head is found by `next`.
    let mut a = node(10, 100, true);
    let mut b = node(20, 200, false);
    let mut c = node(15, 200, false);
    a.next_version = Some(vid(20));
    b.prev_version = Some(vid(10));
    b.next_version = Some(vid(15));
    c.prev_version = Some(vid(20));
    let mut map = versions(vec![a, b, c]);
    let mut heads = FastHashMap::default();
    let mut since_anchor = FastHashMap::default();
    let id = NodeId::new(1).unwrap();

    rebuild_chain(
        &mut map,
        &mut heads,
        &mut since_anchor,
        id,
        vec![vid(10), vid(20), vid(15)],
    );

    // Sorted by (tx_start, id): 10, 15, 20. The head follows `next` from 20.
    assert_eq!(heads[&id], vid(15));
    assert_eq!(map[&vid(15)].next_version(), None);
    // No heuristic tx close on persisted chains.
    assert_eq!(
        map[&vid(10)].temporal().transaction_time().end(),
        TIMESTAMP_MAX
    );
    assert_eq!(since_anchor[&id], 2);
}

#[test]
fn rebuild_skips_zero_width_tx_close() {
    let mut map = versions(vec![node(10, 100, true), node(20, 100, false)]);
    let mut heads = FastHashMap::default();
    let mut since_anchor = FastHashMap::default();
    let id = NodeId::new(1).unwrap();

    rebuild_chain(
        &mut map,
        &mut heads,
        &mut since_anchor,
        id,
        vec![vid(20), vid(10)],
    );

    assert_eq!(
        map[&vid(10)].temporal().transaction_time().end(),
        TIMESTAMP_MAX
    );
    assert_eq!(heads[&id], vid(20));
}

#[test]
fn group_by_entity_groups_version_ids() {
    let mut other = node(40, 400, true);
    other.node_id = NodeId::new(2).unwrap();
    let map = versions(vec![node(10, 100, true), node(20, 200, false), other]);
    let groups = group_by_entity(&map, |v| v.node_id);
    let mut first = groups[&NodeId::new(1).unwrap()].clone();
    first.sort_unstable();
    assert_eq!(first, vec![vid(10), vid(20)]);
    assert_eq!(groups[&NodeId::new(2).unwrap()], vec![vid(40)]);
}

#[test]
fn pick_slot_rejects_missing_prev() {
    let map = versions(vec![node(10, 100, true)]);
    let since: FastHashMap<NodeId, usize> = FastHashMap::default();
    let id = NodeId::new(1).unwrap();
    assert!(pick_slot(&map, &since, id, Some(vid(99)), 10).is_err());
    assert_eq!(
        pick_slot(&map, &since, id, Some(vid(10)), 10).unwrap(),
        (ChainSlot::Delta(vid(10)), 1)
    );
    assert_eq!(
        pick_slot(&map, &since, id, None, 10).unwrap(),
        (ChainSlot::First, 0)
    );
}

#[test]
fn supersede_missing_prev_is_none() {
    let mut map = versions(vec![node(10, 100, true)]);
    let new = BiTemporalInterval::current(200.into());
    assert_eq!(supersede(&mut map, vid(99), vid(20), &new).unwrap(), None);
}

#[test]
fn supersede_closes_tx_time_and_keeps_valid_time_open() {
    let mut map = versions(vec![node(10, 100, true)]);
    let new = BiTemporalInterval::current(200.into());
    let (old, closed) = supersede(&mut map, vid(10), vid(20), &new)
        .unwrap()
        .unwrap();
    assert_eq!(old.transaction_time().end(), TIMESTAMP_MAX);
    assert_eq!(closed.transaction_time().end(), 200.into());
    assert_eq!(closed.valid_time().end(), old.valid_time().end());
    let prev = &map[&vid(10)];
    assert_eq!(prev.next_version(), Some(vid(20)));
    assert_eq!(*prev.temporal(), closed);
}

#[test]
fn supersede_same_tx_start_links_but_does_not_close() {
    let mut map = versions(vec![node(10, 100, true)]);
    let new = BiTemporalInterval::current(100.into());
    let (old, closed) = supersede(&mut map, vid(10), vid(20), &new)
        .unwrap()
        .unwrap();
    assert_eq!(old, closed);
    assert_eq!(map[&vid(10)].next_version(), Some(vid(20)));
}

#[test]
fn supersede_leaves_closed_prev_unchanged() {
    let mut first = node(10, 100, true);
    first.temporal = first.temporal.close_transaction_time(150.into()).unwrap();
    let mut map = versions(vec![first]);
    let new = BiTemporalInterval::current(200.into());
    let (old, closed) = supersede(&mut map, vid(10), vid(20), &new)
        .unwrap()
        .unwrap();
    assert_eq!(old, closed);
    assert_eq!(closed.transaction_time().end(), 150.into());
}

struct Tables {
    versions: VersionMap<NodeVersion>,
    heads: FastHashMap<NodeId, VersionId>,
    counts: FastHashMap<NodeId, usize>,
    structural: FastHashMap<NodeId, usize>,
    anchors: usize,
    deltas: usize,
    props: Cache<VersionId, Arc<PropertyMap>>,
    anchor_props: Cache<VersionId, Arc<PropertyMap>>,
}

impl Tables {
    fn new() -> Self {
        Self {
            versions: VersionMap::default(),
            heads: FastHashMap::default(),
            counts: FastHashMap::default(),
            structural: FastHashMap::default(),
            anchors: 0,
            deltas: 0,
            props: Cache::new(16),
            anchor_props: Cache::new(16),
        }
    }

    fn store(&mut self, version: NodeVersion) -> Result<bool> {
        let id = version.node_id;
        let props = PropertyMapBuilder::new().insert("v", 1i64).build();
        ChainTables {
            versions: &mut self.versions,
            heads: &mut self.heads,
            counts: &mut self.counts,
            structural_counts: &mut self.structural,
            anchor_count: &mut self.anchors,
            delta_count: &mut self.deltas,
            property_cache: &self.props,
            anchor_cache: &self.anchor_props,
        }
        .store(id, version, props)
    }
}

#[test]
fn store_updates_head_counts_and_caches() {
    let mut t = Tables::new();
    let id = NodeId::new(1).unwrap();

    assert!(t.store(node(10, 100, true)).unwrap());
    assert!(!t.store(node(20, 200, false)).unwrap());

    assert_eq!(t.heads[&id], vid(20));
    assert_eq!(t.counts[&id], 2);
    assert!(!t.structural.contains_key(&id));
    assert_eq!((t.anchors, t.deltas), (1, 1));
    assert!(t.props.get(&vid(10)).is_some());
    assert!(t.props.get(&vid(20)).is_some());
    assert!(t.anchor_props.get(&vid(10)).is_some());
    assert!(t.anchor_props.get(&vid(20)).is_none());
}

#[test]
fn store_counts_structural_versions() {
    let mut t = Tables::new();
    let id = NodeId::new(1).unwrap();
    let structural = VersionId::structural(30).unwrap();
    let mut version = node(30, 300, false);
    version.id = structural;

    t.store(version).unwrap();

    assert_eq!(t.structural[&id], 1);
    assert_eq!(t.counts[&id], 1);
    assert_eq!(t.heads[&id], structural);
}

#[test]
fn store_refuses_a_version_id_in_use() {
    let mut t = Tables::new();
    let id = NodeId::new(1).unwrap();
    t.store(node(10, 100, true)).unwrap();
    t.store(node(20, 200, false)).unwrap();

    for anchor in [true, false] {
        let error = t.store(node(10, 300, anchor)).unwrap_err();
        assert!(matches!(
            error,
            Error::Storage(StorageError::InconsistentState { .. })
        ));
    }

    assert_eq!(
        t.versions[&vid(10)].temporal.transaction_time().start(),
        100.into()
    );
    assert_eq!(t.heads[&id], vid(20));
    assert_eq!(t.counts[&id], 2);
    assert_eq!((t.anchors, t.deltas), (1, 1));
}

#[test]
fn follow_next_stops_on_a_link_cycle() {
    let mut a = node(10, 100, true);
    let mut b = node(20, 200, false);
    a.next_version = Some(vid(20));
    b.next_version = Some(vid(10));
    let map = versions(vec![a, b]);
    // The limit bounds the walk; the result is wherever it stops.
    let head = follow_next(&map, vid(10), 3);
    assert!(head == vid(10) || head == vid(20));
}

#[test]
fn count_since_anchor_stops_on_a_link_cycle() {
    let mut a = node(10, 100, false);
    a.prev_version = Some(vid(10));
    let map = versions(vec![a, node(20, 200, true)]);
    assert_eq!(count_since_anchor(&map, vid(10)), 2);
}

#[test]
fn follow_next_stops_at_a_missing_link() {
    let mut a = node(10, 100, true);
    a.next_version = Some(vid(99));
    let map = versions(vec![a]);
    assert_eq!(follow_next(&map, vid(10), 5), vid(10));
}

/// Versions 0, 1, 2 and 9 of one entity. 9, 1 and 2 are from one transaction,
/// in that chain order, and 9 has the highest id.
fn same_transaction_chain() -> VersionMap<NodeVersion> {
    let mut list = vec![
        node(0, 10, true),
        node(9, 20, true),
        node(1, 20, true),
        node(2, 20, true),
    ];
    for i in 1..list.len() {
        list[i].prev_version = Some(list[i - 1].id);
        list[i - 1].next_version = Some(list[i].id);
    }
    versions(list)
}

fn rebuilt_head(mut map: VersionMap<NodeVersion>) -> VersionId {
    let (mut heads, mut since) = (FastHashMap::default(), FastHashMap::default());
    let ids = map.keys().copied().collect();
    rebuild_chain(&mut map, &mut heads, &mut since, 7u64, ids);
    heads[&7]
}

#[test]
fn rebuild_finds_the_head_behind_a_version_in_the_cold_tier() {
    assert_eq!(rebuilt_head(same_transaction_chain()), vid(2));
    for cold in [&[1][..], &[0, 1], &[0], &[9], &[0, 1, 9]] {
        let mut map = same_transaction_chain();
        for id in cold {
            map.remove(&vid(*id));
        }
        assert_eq!(rebuilt_head(map), vid(2), "without {cold:?}");
    }
}

#[test]
fn rebuild_keeps_the_end_of_the_links_if_every_version_has_a_next() {
    let mut map = same_transaction_chain();
    map.remove(&vid(1));
    map.remove(&vid(2));
    assert_eq!(rebuilt_head(map), vid(9));
}
