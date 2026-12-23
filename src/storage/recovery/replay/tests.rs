//! Unit tests for the lookups of the apply step (Issue #4072).

use super::*;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;

fn vid(raw: u64) -> VersionId {
    VersionId::new(raw).unwrap()
}

fn logged(label: &str, valid_from: i64, k: i64) -> Logged {
    Logged::new(
        GLOBAL_INTERNER.intern(label).unwrap(),
        PropertyMapBuilder::new().insert("k", k).build(),
        valid_from.into(),
        None,
    )
}

/// History of node 1 and edge 1: a create at 1000, then an update at 2000
/// (id 2), then a structural and an ordinary version at 3000.
fn history() -> (HistoricalStorage, NodeId, EdgeId) {
    let node = NodeId::new(1).unwrap();
    let edge = EdgeId::new(1).unwrap();
    let mut h = HistoricalStorage::new();
    let versions = [
        (vid(1), 1000, 100, 1),
        (vid(2), 2000, 200, 2),
        (VersionId::structural(3).unwrap(), 3000, 300, 3),
        (vid(4), 3000, 400, 4),
    ];
    for (id, ts, valid_from, k) in versions {
        let v = logged("Found", valid_from, k);
        let ts = Timestamp::from(ts);
        h.add_node_version(
            node,
            id,
            v.valid_from,
            ts,
            v.label,
            v.properties.clone(),
            false,
        )
        .unwrap();
        h.add_edge_version(
            edge,
            id,
            v.valid_from,
            ts,
            v.label,
            node,
            node,
            v.properties,
            false,
        )
        .unwrap();
    }
    (h, node, edge)
}

#[test]
fn find_update_needs_every_field_to_match() {
    let (h, node, edge) = history();
    let cases = [
        (logged("Found", 200, 2), 2000, Some(vid(2))),
        (logged("Found", 400, 4), 3000, Some(vid(4))),
        (logged("Other", 200, 2), 2000, None),
        (logged("Found", 201, 2), 2000, None),
        (logged("Found", 200, 3), 2000, None),
        (logged("Found", 200, 2), 2001, None),
        (logged("Found", 200, 2), 1999, None),
        // A structural version is never a logged update.
        (logged("Found", 300, 3), 3000, None),
    ];
    for (i, (update, ts, expected)) in cases.into_iter().enumerate() {
        let ts = Timestamp::from(ts);
        let found = find_node_update(&h, node, &update, ts).unwrap();
        assert_eq!(found, expected, "node case {i}");
        let found = find_edge_update(&h, edge, &update, ts).unwrap();
        assert_eq!(found, expected, "edge case {i}");
    }
}

/// The logged id alone proves that an update is applied. NaN is not equal to
/// itself, so a search by content would record this update again.
#[test]
fn a_repeated_update_is_found_by_its_logged_id() {
    let node = NodeId::new(1).unwrap();
    let edge = EdgeId::new(1).unwrap();
    let update = || {
        let mut update = logged("Found", 1000, 1);
        update.properties = PropertyMapBuilder::new().insert("x", f64::NAN).build();
        update
    };
    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    let mut replayer = Replayer::new(&current, &mut historical, 0, HashSet::new(), None);
    let created = Timestamp::from(1000);
    let ts = Timestamp::from(2000);
    replayer
        .create_node(node, None, logged("Found", 1000, 1), created)
        .unwrap();
    replayer
        .create_edge(edge, None, node, node, logged("Found", 1000, 1), created)
        .unwrap();
    for _ in 0..2 {
        replayer.update_node(node, vid(10), update(), ts).unwrap();
        replayer.update_edge(edge, vid(11), update(), ts).unwrap();
    }
    assert_eq!(historical.get_current_node_version(node), Some(vid(10)));
    assert_eq!(historical.get_current_edge_version(edge), Some(vid(11)));
    let stats = historical.stats();
    assert_eq!(
        (stats.total_node_versions, stats.total_edge_versions),
        (2, 2)
    );
}

/// Replays one node create and one edge create and returns the ids of the new
/// history heads and of the current states.
fn replay_creates(
    current: &CurrentStorage,
    historical: &mut HistoricalStorage,
    node_id: Option<VersionId>,
    edge_id: Option<VersionId>,
) -> ([VersionId; 2], [VersionId; 2]) {
    let node = NodeId::new(7).unwrap();
    let edge = EdgeId::new(7).unwrap();
    let ts = Timestamp::from(5000);
    let logged_ids = node_id.into_iter().chain(edge_id).collect();
    let mut replayer = Replayer::new(current, historical, 0, logged_ids, None);
    replayer
        .create_node(node, node_id, logged("Made", 5000, 1), ts)
        .unwrap();
    replayer
        .create_edge(edge, edge_id, node, node, logged("Made", 5000, 1), ts)
        .unwrap();
    let heads = [
        historical.get_current_node_version(node).unwrap(),
        historical.get_current_edge_version(edge).unwrap(),
    ];
    let states = [
        current.get_node(node).unwrap().current_version,
        current.get_edge(edge).unwrap().current_version,
    ];
    (heads, states)
}

/// A create gets its logged id, and the next id goes past it (Issue #4143).
#[test]
fn a_create_gets_its_logged_id() {
    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    // A second pass finds both creates applied and changes nothing.
    for _ in 0..2 {
        let (heads, states) =
            replay_creates(&current, &mut historical, Some(vid(20)), Some(vid(10)));
        assert_eq!(heads, [vid(20), vid(10)]);
        assert_eq!(states, heads);
    }
    let mut replayer = Replayer::new(&current, &mut historical, 0, HashSet::new(), None);
    replayer
        .create_node(
            NodeId::new(8).unwrap(),
            Some(vid(30)),
            logged("Made", 6000, 1),
            Timestamp::from(6000),
        )
        .unwrap();
    assert_eq!(replayer.finish().2, 31);
}

/// A create whose logged id belongs to another entity gets a new id. A create
/// of an old segment logs no id and gets a new one too.
#[test]
fn a_create_without_a_free_logged_id_gets_a_new_id() {
    // `history` holds the ids 1, 2 and 4 for node 1 and edge 1.
    for logged_id in [Some(vid(1)), None] {
        let current = CurrentStorage::new();
        let (mut historical, node, edge) = history();
        let (heads, states) = replay_creates(&current, &mut historical, logged_id, logged_id);
        assert_eq!(states, heads);
        assert!(heads.iter().all(|id| ![1, 2, 4].contains(&id.as_u64())));
        assert_eq!(
            historical.get_node_version(vid(1)).map(|v| v.node_id),
            Some(node)
        );
        assert_eq!(
            historical.get_edge_version(vid(1)).map(|v| v.edge_id),
            Some(edge)
        );
    }
}

/// Current storage was saved after an update, history before the create. The
/// create must get its own id, not the id of the update in current storage.
#[test]
fn a_create_does_not_take_the_id_of_a_later_update_in_current() {
    let node = NodeId::new(7).unwrap();
    let edge = EdgeId::new(7).unwrap();
    let ts = Timestamp::from(6000);
    let metadata = VersionMetadata::new(TxId::new(RECOVERY_TX_ID), ts);
    let label = GLOBAL_INTERNER.intern("Made").unwrap();
    let props = || logged("Made", 6000, 2).properties;
    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    current
        .insert_node_direct(
            Node::with_metadata(node, label, props(), vid(12), metadata),
            ts,
        )
        .unwrap();
    current
        .insert_edge_direct(Edge::with_metadata(
            edge,
            label,
            node,
            node,
            props(),
            vid(13),
            metadata,
        ))
        .unwrap();

    let (heads, _) = replay_creates(&current, &mut historical, Some(vid(10)), Some(vid(11)));
    assert_eq!(heads, [vid(10), vid(11)]);

    let mut replayer = Replayer::new(&current, &mut historical, 0, HashSet::new(), None);
    replayer
        .update_node(node, vid(12), logged("Made", 6000, 2), ts)
        .unwrap();
    replayer
        .update_edge(edge, vid(13), logged("Made", 6000, 2), ts)
        .unwrap();
    assert_eq!(historical.get_current_node_version(node), Some(vid(12)));
    assert_eq!(historical.get_current_edge_version(edge), Some(vid(13)));
}
