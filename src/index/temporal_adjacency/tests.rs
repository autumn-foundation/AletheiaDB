use super::*;
use crate::core::temporal::time;

fn ts(t: i64) -> Timestamp {
    time::from_secs(t)
}

#[test]
fn test_entry_is_valid_at() {
    let t0 = ts(10);
    let t1 = ts(20);
    let t2 = ts(30);

    let entry = TemporalAdjacencyEntry {
        edge_id: EdgeId::new(1).unwrap(),
        neighbor: NodeId::new(100).unwrap(),
        label: InternedString::from_raw(1),
        valid_from: t0,
        valid_to: t2,
        tx_from: t0,
        tx_to: TIMESTAMP_MAX,
    };

    // Valid at t1 (between t0 and t2)
    assert!(entry.is_valid_at(t1, t1));

    // Not valid at or after t2
    assert!(!entry.is_valid_at(t2, t1));
}

#[test]
fn test_insert_and_retrieve_outgoing() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let edge = EdgeId::new(100).unwrap();
    let label = InternedString::from_raw(1);

    index
        .insert_edge(
            edge,
            source,
            target,
            label,
            ts(10),
            ts(20), // valid range [10, 20)
            ts(5),
            TIMESTAMP_MAX, // tx range [5, MAX)
        )
        .unwrap();

    // Valid query
    let result = index.get_outgoing_at_time(source, ts(15), ts(10));
    assert_eq!(result.len(), 1);
    assert_eq!(result[0], edge);

    // Invalid query (time before valid_from)
    let result = index.get_outgoing_at_time(source, ts(5), ts(10));
    assert!(result.is_empty());

    // Invalid query (time after valid_to)
    let result = index.get_outgoing_at_time(source, ts(25), ts(10));
    assert!(result.is_empty());
}

#[test]
fn test_insert_and_retrieve_incoming() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let edge = EdgeId::new(100).unwrap();
    let label = InternedString::from_raw(1);

    index
        .insert_edge(
            edge,
            source,
            target,
            label,
            ts(10),
            ts(20),
            ts(5),
            TIMESTAMP_MAX,
        )
        .unwrap();

    // Incoming to target
    let result = index.get_incoming_at_time(target, ts(15), ts(10));
    assert_eq!(result.len(), 1);
    assert_eq!(result[0], edge);

    // Incoming to source (should be empty)
    let result = index.get_incoming_at_time(source, ts(15), ts(10));
    assert!(result.is_empty());
}

#[test]
fn test_temporal_validity() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let edge = EdgeId::new(100).unwrap();
    let label = InternedString::from_raw(1);

    index
        .insert_edge(
            edge,
            source,
            target,
            label,
            ts(100),
            ts(200),
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();

    // Valid boundary (inclusive start)
    assert_eq!(index.get_outgoing_at_time(source, ts(100), ts(10)).len(), 1);

    // Invalid boundary (exclusive end)
    assert_eq!(index.get_outgoing_at_time(source, ts(200), ts(10)).len(), 0);

    // Just before end
    assert_eq!(index.get_outgoing_at_time(source, ts(199), ts(10)).len(), 1);
}

#[test]
fn test_transaction_visibility() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let edge = EdgeId::new(100).unwrap();
    let label = InternedString::from_raw(1);

    index
        .insert_edge(
            edge,
            source,
            target,
            label,
            ts(10),
            ts(20),
            ts(100),
            ts(200), // Recorded between 100 and 200
        )
        .unwrap();

    // Query at valid time 15, tx time 150 (visible)
    assert_eq!(index.get_outgoing_at_time(source, ts(15), ts(150)).len(), 1);

    // Query at valid time 15, tx time 50 (before recorded)
    assert_eq!(index.get_outgoing_at_time(source, ts(15), ts(50)).len(), 0);

    // Query at valid time 15, tx time 250 (after superseded/deleted)
    assert_eq!(index.get_outgoing_at_time(source, ts(15), ts(250)).len(), 0);
}

#[test]
fn test_edge_updates() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let edge = EdgeId::new(100).unwrap();
    let label = InternedString::from_raw(1);

    // Insert open-ended edge
    index
        .insert_edge(
            edge,
            source,
            target,
            label,
            ts(10),
            ts(100), // Initially valid until 100
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();

    assert_eq!(index.get_outgoing_at_time(source, ts(50), ts(10)).len(), 1);

    // Close valid time at 40
    index.close_edge_valid_time(edge, source, target, ts(40));

    // Should be valid at 30
    assert_eq!(index.get_outgoing_at_time(source, ts(30), ts(10)).len(), 1);

    // Should NOT be valid at 50 anymore
    assert_eq!(index.get_outgoing_at_time(source, ts(50), ts(10)).len(), 0);
}

#[test]
fn test_capacity_limit() {
    let config = TemporalAdjacencyConfig {
        max_entries_per_node: 2,
    };
    let index = TemporalAdjacencyIndex::new(config);
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label = InternedString::from_raw(1);

    // Insert 2 edges (limit reached)
    index
        .insert_edge(
            EdgeId::new(1).unwrap(),
            source,
            target,
            label,
            ts(10),
            ts(20),
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();
    index
        .insert_edge(
            EdgeId::new(2).unwrap(),
            source,
            target,
            label,
            ts(20),
            ts(30),
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();

    // Insert 3rd edge (should fail)
    let result = index.insert_edge(
        EdgeId::new(3).unwrap(),
        source,
        target,
        label,
        ts(30),
        ts(40),
        ts(0),
        TIMESTAMP_MAX,
    );
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        StorageError::CapacityExceeded { .. }
    ));
}

#[test]
fn test_self_loop() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let node = NodeId::new(1).unwrap();
    let edge = EdgeId::new(100).unwrap();
    let label = InternedString::from_raw(1);

    // Insert self-loop
    index
        .insert_edge(
            edge,
            node,
            node,
            label,
            ts(10),
            ts(20),
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();

    // Should be outgoing from node
    let out_res = index.get_outgoing_at_time(node, ts(15), ts(10));
    assert_eq!(out_res.len(), 1);
    assert_eq!(out_res[0], edge);

    // Should be incoming to node
    let in_res = index.get_incoming_at_time(node, ts(15), ts(10));
    assert_eq!(in_res.len(), 1);
    assert_eq!(in_res[0], edge);
}

#[test]
fn test_multiple_versions_deduplication() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let edge = EdgeId::new(100).unwrap(); // Same edge ID
    let label = InternedString::from_raw(1);

    // Version 1: [10, 20)
    index
        .insert_edge(
            edge,
            source,
            target,
            label,
            ts(10),
            ts(20),
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();

    // Version 2: [30, 40)
    index
        .insert_edge(
            edge,
            source,
            target,
            label,
            ts(30),
            ts(40),
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();

    // Query at 15 -> find V1
    assert_eq!(index.get_outgoing_at_time(source, ts(15), ts(10)).len(), 1);

    // Query at 35 -> find V2 (same edge ID)
    assert_eq!(index.get_outgoing_at_time(source, ts(35), ts(10)).len(), 1);

    // Query at 25 -> no version valid
    assert_eq!(index.get_outgoing_at_time(source, ts(25), ts(10)).len(), 0);
}

#[test]
fn test_lock_ordering_deadlock_prevention() {
    // This test ensures that the insertion logic handles node ID ordering correctly.
    // While we can't easily detect deadlocks in a unit test, we can verify that insertions work
    // regardless of node ID order (source < target vs source > target).

    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let small_id = NodeId::new(10).unwrap();
    let large_id = NodeId::new(20).unwrap();
    let label = InternedString::from_raw(1);

    // Case 1: source < target
    index
        .insert_edge(
            EdgeId::new(1).unwrap(),
            small_id,
            large_id,
            label,
            ts(10),
            ts(20),
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();

    // Case 2: source > target
    index
        .insert_edge(
            EdgeId::new(2).unwrap(),
            large_id,
            small_id,
            label,
            ts(10),
            ts(20),
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();

    // Verify both were inserted
    assert_eq!(
        index.get_outgoing_at_time(small_id, ts(15), ts(10)).len(),
        1
    );
    assert_eq!(
        index.get_outgoing_at_time(large_id, ts(15), ts(10)).len(),
        1
    );
}

#[test]
fn test_get_outgoing_with_label() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label1 = InternedString::from_raw(1);
    let label2 = InternedString::from_raw(2);

    index
        .insert_edge(
            EdgeId::new(1).unwrap(),
            source,
            target,
            label1,
            ts(10),
            ts(20),
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();
    index
        .insert_edge(
            EdgeId::new(2).unwrap(),
            source,
            target,
            label2,
            ts(10),
            ts(20),
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();

    let res1 = index.get_outgoing_with_label_at_time(source, label1, ts(15), ts(10));
    assert_eq!(res1.len(), 1);
    assert_eq!(res1[0], EdgeId::new(1).unwrap());

    let res2 = index.get_outgoing_with_label_at_time(source, label2, ts(15), ts(10));
    assert_eq!(res2.len(), 1);
    assert_eq!(res2[0], EdgeId::new(2).unwrap());

    // Issue #3964: the incoming twin filters on the same label.
    let in1 = index.get_incoming_with_label_at_time(target, label1, ts(15), ts(10));
    assert_eq!(in1, [EdgeId::new(1).unwrap()]);
    let in2 = index.get_incoming_with_label_at_time(target, label2, ts(15), ts(10));
    assert_eq!(in2, [EdgeId::new(2).unwrap()]);
    let none = index.get_incoming_with_label_at_time(target, label1, ts(25), ts(10));
    assert!(none.is_empty());
}

/// Two edges from `source` to `target`: edge 1 open since t=10, then edge 2
/// valid only over [12, 14). Edge 2 sorts after edge 1 by `valid_from`, but
/// ends before t=20.
fn index_with_closed_later_entry() -> (TemporalAdjacencyIndex, NodeId, NodeId) {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label = InternedString::from_raw(1);
    index
        .insert_edge(
            EdgeId::new(1).unwrap(),
            source,
            target,
            label,
            ts(10),
            TIMESTAMP_MAX,
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();
    index
        .insert_edge(
            EdgeId::new(2).unwrap(),
            source,
            target,
            label,
            ts(12),
            ts(14),
            ts(0),
            TIMESTAMP_MAX,
        )
        .unwrap();
    (index, source, target)
}

#[test]
fn closed_later_entry_does_not_hide_open_earlier_entry() {
    let (index, source, target) = index_with_closed_later_entry();
    let one = vec![EdgeId::new(1).unwrap()];
    assert_eq!(index.get_outgoing_at_time(source, ts(20), ts(5)), one);
    assert_eq!(index.get_incoming_at_time(target, ts(20), ts(5)), one);
    assert_eq!(
        index.get_outgoing_with_label_at_time(source, InternedString::from_raw(1), ts(20), ts(5)),
        one
    );
    // Inside edge 2's slice both are visible.
    let mut both = index.get_outgoing_at_time(source, ts(13), ts(5));
    both.sort();
    assert_eq!(both, vec![EdgeId::new(1).unwrap(), EdgeId::new(2).unwrap()]);
}

#[test]
fn entries_by_source_lists_each_entry_once() {
    let (index, source, target) = index_with_closed_later_entry();
    let mut entries = index.entries_by_source();
    entries.sort_by_key(|(_, e)| e.edge_id);
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .all(|(s, e)| *s == source && e.neighbor == target)
    );
    assert_eq!(entries[1].1.valid_to, ts(14));
}

/// Issue #4149: an entry is found if its half-open valid time shares an instant
/// with the half-open range, and it is recorded at the transaction time.
#[test]
fn during_finds_the_entries_that_overlap_the_range() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let (source, target) = (NodeId::new(1).unwrap(), NodeId::new(2).unwrap());
    let id = |id| EdgeId::new(id).unwrap();
    let (known, other) = (InternedString::from_raw(1), InternedString::from_raw(2));
    let insert = |edge, label, valid: (i64, i64), tx: (i64, i64)| {
        let ((from, to), (tx_from, tx_to)) = (valid, tx);
        index
            .insert_edge(
                id(edge),
                source,
                target,
                label,
                ts(from),
                ts(to),
                ts(tx_from),
                ts(tx_to),
            )
            .unwrap();
    };
    // Edge 9 has two entries, edge 7 starts later but has a smaller id.
    insert(9, known, (10, 20), (100, 200));
    insert(9, known, (20, 30), (100, 200));
    insert(7, other, (20, 40), (100, 200));
    // Empty valid time.
    insert(5, known, (15, 15), (100, 200));

    let during = |label, (from, to): (i64, i64), tx| {
        let range = TimeRange::new(ts(from), ts(to)).unwrap();
        let outgoing = index.get_outgoing_during(source, label, &range, ts(tx));
        assert_eq!(
            outgoing,
            index.get_incoming_during(target, label, &range, ts(tx))
        );
        assert!(
            index
                .get_outgoing_during(target, label, &range, ts(tx))
                .is_empty()
        );
        outgoing
    };
    assert_eq!(during(None, (1, 50), 150), [id(7), id(9)]);
    assert_eq!(during(Some(known), (1, 50), 150), [id(9)]);
    assert_eq!(during(Some(other), (1, 50), 150), [id(7)]);
    // The range ends where the entry starts, and starts where it ends.
    assert!(during(None, (1, 10), 150).is_empty());
    assert_eq!(during(None, (1, 11), 150), [id(9)]);
    assert_eq!(during(None, (30, 50), 150), [id(7)]);
    assert!(during(None, (40, 50), 150).is_empty());
    // Transaction time is half-open too.
    assert!(during(None, (1, 50), 99).is_empty());
    assert_eq!(during(None, (1, 50), 100).len(), 2);
    assert!(during(None, (1, 50), 200).is_empty());
}

/// Most nodes have few edges, so their lists keep no unused space.
#[test]
fn entry_lists_keep_no_slack_after_a_bulk_build() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    let node = |id| NodeId::new(id).unwrap();
    let label = InternedString::from_raw(0);
    let insert = |edge, source, target| {
        index
            .insert_edge(
                EdgeId::new(edge).unwrap(),
                node(source),
                node(target),
                label,
                1.into(),
                9.into(),
                1.into(),
                9.into(),
            )
            .unwrap();
    };
    insert(0, 1, 2);
    assert_eq!(index.outgoing.get(&node(1)).unwrap().capacity(), 1);
    insert(1, 1, 3);
    insert(2, 1, 4);
    index.shrink_to_fit();
    assert_eq!(index.outgoing.get(&node(1)).unwrap().capacity(), 3);
    assert_eq!(
        index
            .get_outgoing_at_time(node(1), 5.into(), 5.into())
            .len(),
        3
    );
}

/// One version of an edge at `(valid_from, tx_from)`, open in both times.
fn insert_open(index: &TemporalAdjacencyIndex, edge: u64, valid_from: i64, tx_from: i64) {
    index
        .insert_edge(
            EdgeId::new(edge).unwrap(),
            NodeId::new(1).unwrap(),
            NodeId::new(2).unwrap(),
            InternedString::from_raw(0),
            valid_from.into(),
            TIMESTAMP_MAX,
            tx_from.into(),
            TIMESTAMP_MAX,
        )
        .unwrap();
}

fn close(index: &TemporalAdjacencyIndex, edge: u64, valid_from: i64, tx_from: i64, tx_end: i64) {
    index.close_edge_transaction_time_of(
        EdgeId::new(edge).unwrap(),
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        valid_from.into(),
        tx_from.into(),
        tx_end.into(),
    );
}

/// `(edge, valid_from, tx_from, tx_to)` of each entry, in list order. Checks
/// that both directions hold the same.
fn listed(index: &TemporalAdjacencyIndex) -> Vec<(u64, Timestamp, Timestamp, Timestamp)> {
    let list = |entries: &[TemporalAdjacencyEntry]| {
        entries
            .iter()
            .map(|e| (e.edge_id.as_u64(), e.valid_from, e.tx_from, e.tx_to))
            .collect::<Vec<_>>()
    };
    let outgoing = list(&index.outgoing.get(&NodeId::new(1).unwrap()).unwrap());
    let incoming = list(&index.incoming.get(&NodeId::new(2).unwrap()).unwrap());
    assert_eq!(outgoing, incoming);
    outgoing
}

/// The close of a version searches this order (Issue #4290). The edges of a
/// hub that one transaction wrote all have the same `valid_from`.
#[test]
fn entries_with_the_same_valid_from_are_in_edge_and_transaction_order() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    for (edge, valid_from, tx_from) in [
        (3, 5, 5),
        (1, 5, 9),
        (4, 5, 5),
        (1, 5, 5),
        (9, 2, 5),
        (2, 5, 5),
        (0, 7, 5),
        (1, 5, 7),
    ] {
        insert_open(&index, edge, valid_from, tx_from);
    }
    let order: Vec<_> = listed(&index)
        .into_iter()
        .map(|(edge, valid_from, tx_from, _)| (edge, valid_from, tx_from))
        .collect();
    let at = |edge, valid_from: i64, tx_from: i64| (edge, valid_from.into(), tx_from.into());
    assert_eq!(
        order,
        [
            at(9, 2, 5),
            at(1, 5, 5),
            at(1, 5, 7),
            at(1, 5, 9),
            at(2, 5, 5),
            at(3, 5, 5),
            at(4, 5, 5),
            at(0, 7, 5),
        ]
    );
}

#[test]
fn close_without_an_exact_entry_closes_the_latest_open_one() {
    let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
    insert_open(&index, 1, 5, 5);
    insert_open(&index, 1, 8, 8);
    insert_open(&index, 2, 9, 9);
    let ends = |index: &TemporalAdjacencyIndex| -> Vec<Timestamp> {
        listed(index).into_iter().map(|e| e.3).collect()
    };

    close(&index, 1, 6, 6, 20);
    assert_eq!(
        ends(&index),
        [TIMESTAMP_MAX, 20.into(), TIMESTAMP_MAX],
        "no entry at (6, 6): the latest open entry of edge 1"
    );
    close(&index, 1, 8, 8, 30);
    assert_eq!(
        ends(&index),
        [30.into(), 20.into(), TIMESTAMP_MAX],
        "the entry at (8, 8) is closed already"
    );
    close(&index, 1, 5, 5, 40);
    assert_eq!(ends(&index), [30.into(), 20.into(), TIMESTAMP_MAX]);
}

proptest::proptest! {
    /// The binary search closes the same entry as a scan of the whole list.
    #[test]
    fn close_agrees_with_a_full_scan(
        inserts in proptest::collection::vec((0u64..6, 0i64..4, 0i64..4), 1..60),
        closes in proptest::collection::vec((0u64..7, 0i64..5, 0i64..5), 0..60),
    ) {
        let index = TemporalAdjacencyIndex::new(TemporalAdjacencyConfig::default());
        for (edge, valid_from, tx_from) in inserts {
            insert_open(&index, edge, valid_from, tx_from);
        }
        let mut model = listed(&index);
        for (i, (edge, valid_from, tx_from)) in closes.into_iter().enumerate() {
            let tx_end = 100 + i as i64;
            let open = |e: &(u64, Timestamp, Timestamp, Timestamp)| {
                e.0 == edge && e.3 == TIMESTAMP_MAX
            };
            let pos = model
                .iter()
                .rposition(|e| open(e) && e.1 == valid_from.into() && e.2 == tx_from.into())
                .or_else(|| model.iter().rposition(open));
            if let Some(pos) = pos {
                model[pos].3 = tx_end.into();
            }
            close(&index, edge, valid_from, tx_from, tx_end);
            proptest::prop_assert_eq!(&listed(&index), &model);
        }
    }
}
