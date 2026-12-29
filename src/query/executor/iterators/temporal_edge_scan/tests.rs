use super::*;
use crate::core::property::{PropertyMap, PropertyMapBuilder};
use crate::core::temporal::{TimeRange, time};
use crate::{AletheiaDB, WriteOps};

/// The edges of a scan as `(w, time of the row)`.
fn drain(mut scan: TemporalEdgeScanIterator) -> Vec<(i64, Timestamp)> {
    std::iter::from_fn(|| scan.next())
        .map(|row| {
            let row = row.expect("row");
            let edge = row.entity.as_edge().expect("edge");
            let w = edge.properties.get("w").and_then(|w| w.as_int());
            (w.expect("w"), row.timestamp.expect("time"))
        })
        .collect()
}

fn weight(w: i64) -> PropertyMap {
    PropertyMapBuilder::new().insert("w", w).build()
}

fn hours_ago(h: i64) -> Timestamp {
    Timestamp::from(time::now().wallclock() - h * 3_600_000_000)
}

/// `KNOWS` 1 since 8 h ago, `LIKES` 2 since 4 h ago, `KNOWS` 3 since 2 h ago.
/// The last one is deleted now.
fn graph() -> (AletheiaDB, [Timestamp; 3]) {
    let db = AletheiaDB::new().expect("db");
    let node = db
        .create_node_with_valid_time("P", PropertyMap::new(), Some(hours_ago(10)))
        .expect("node");
    let starts = [hours_ago(8), hours_ago(4), hours_ago(2)];
    let edges = ["KNOWS", "LIKES", "KNOWS"];
    let mut last = None;
    for ((label, start), w) in edges.into_iter().zip(starts).zip(1..) {
        let edge = db.create_edge_with_valid_time(node, node, label, weight(w), Some(start));
        last = Some(edge.expect("edge"));
    }
    let last = last.expect("three edges");
    db.write(|tx| tx.delete_edge(last)).expect("delete");
    (db, starts)
}

fn scan(db: &AletheiaDB, edge_type: Option<&str>, read_time: ReadTime) -> TemporalEdgeScanIterator {
    TemporalEdgeScanIterator::new(edge_type, read_time, Arc::clone(&db.historical))
}

fn at(valid_time: Timestamp) -> ReadTime {
    ReadTime::At {
        valid_time,
        transaction_time: time::now(),
    }
}

#[test]
fn a_point_gives_the_edges_valid_then_and_stamps_them() {
    let (db, _) = graph();
    let t = hours_ago(3);
    assert_eq!(drain(scan(&db, None, at(t))), [(1, t), (2, t)]);
    assert_eq!(drain(scan(&db, None, at(hours_ago(9)))), []);
}

#[test]
fn an_edge_type_keeps_only_its_edges() {
    let (db, _) = graph();
    let t = hours_ago(3);
    assert_eq!(drain(scan(&db, Some("LIKES"), at(t))), [(2, t)]);
    assert_eq!(drain(scan(&db, Some("NoSuchEdgeType4261"), at(t))), []);
}

#[test]
fn a_range_stamps_each_row_with_the_start_of_its_version() {
    let (db, starts) = graph();
    let during = |from, to| ReadTime::During {
        valid_range: TimeRange::new(hours_ago(from), hours_ago(to)).expect("range"),
        transaction_time: time::now(),
    };
    assert_eq!(drain(scan(&db, None, during(7, 6))), [(1, starts[0])]);
    assert_eq!(
        drain(scan(&db, None, during(7, 3))),
        [(1, starts[0]), (2, starts[1])]
    );
    assert_eq!(
        drain(scan(&db, Some("LIKES"), during(7, 3))),
        [(2, starts[1])]
    );
}

#[test]
fn the_size_hint_bounds_the_rows_of_a_point_only() {
    let (db, _) = graph();
    let mut point = scan(&db, None, at(hours_ago(3)));
    assert_eq!(point.size_hint(), (0, Some(3)));
    assert!(point.next().is_some());
    assert_eq!(point.size_hint(), (0, Some(2)));

    let range = ReadTime::During {
        valid_range: TimeRange::new(hours_ago(7), hours_ago(3)).expect("range"),
        transaction_time: time::now(),
    };
    assert_eq!(scan(&db, None, range).size_hint(), (0, None));
}
