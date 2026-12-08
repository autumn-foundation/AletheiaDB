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

fn versions(list: Vec<NodeVersion>) -> FastHashMap<VersionId, NodeVersion> {
    list.into_iter().map(|v| (v.id, v)).collect()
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
    // Persisted links: 20 is a structural slice that sorts after its
    // successor 15 by tx time tie, so the head is found by `next`.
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
