//! Issue #4261: `FROM edges` honours `FOR SYSTEM_TIME` and `FOR VALID_TIME`.

#![cfg(feature = "sql")]

use aletheiadb::core::error::{Error, QueryError};
use aletheiadb::core::property::{PropertyMap, PropertyMapBuilder};
use aletheiadb::core::temporal::{Timestamp, time};
use aletheiadb::query::executor::EntityResult;
use aletheiadb::sql::parse_sql;
use aletheiadb::{AletheiaDB, EdgeId, NodeId, Result, WriteOps};
use proptest::prelude::*;

/// A time after every write made so far and before every later one.
fn instant() -> Timestamp {
    std::thread::sleep(std::time::Duration::from_millis(2));
    let t = time::now();
    std::thread::sleep(std::time::Duration::from_millis(2));
    t
}

/// `t` as a SQL literal.
fn literal(t: Timestamp) -> String {
    let t = chrono::DateTime::from_timestamp_micros(t.wallclock()).expect("timestamp");
    format!("TIMESTAMP '{}'", t.format("%Y-%m-%d %H:%M:%S%.6f"))
}

fn weight(w: i64) -> PropertyMap {
    PropertyMapBuilder::new().insert("w", w).build()
}

/// The `(type, w)` of each row, in row order.
fn edges(db: &AletheiaDB, sql: &str) -> Result<Vec<(String, i64)>> {
    let query = parse_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let rows = db.execute_query(query)?.collect_all()?;
    Ok(rows
        .into_iter()
        .map(|row| match row.entity {
            EntityResult::Edge(e) => (
                aletheiadb::core::GLOBAL_INTERNER
                    .resolve_with(e.label, str::to_string)
                    .expect("label"),
                e.properties.get("w").and_then(|v| v.as_int()).unwrap_or(-1),
            ),
            other => panic!("{sql}: not an edge: {other:?}"),
        })
        .collect())
}

fn assert_edges(db: &AletheiaDB, sql: &str, want: &[(&str, i64)]) {
    let found = edges(db, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let found: Vec<_> = found.iter().map(|(t, w)| (t.as_str(), *w)).collect();
    assert_eq!(found, want, "{sql}");
}

/// `OLD` is there at `t` and deleted after it. `NEW` comes after `t`. `KEPT`
/// is there all the time, and its `w` goes from 5 to 50 after `t`.
fn graph() -> (AletheiaDB, Timestamp) {
    let db = AletheiaDB::new().expect("db");
    let a = db.create_node("P", PropertyMap::new()).expect("a");
    let b = db.create_node("P", PropertyMap::new()).expect("b");
    let old = db.create_edge(a, b, "OLD", weight(9)).expect("old");
    let kept = db.create_edge(b, a, "KEPT", weight(5)).expect("kept");
    let t = instant();
    db.write(|tx| tx.delete_edge(old)).expect("delete");
    db.write(|tx| tx.update_edge(kept, weight(50)))
        .expect("update");
    db.create_edge(a, a, "NEW", weight(1)).expect("new");
    (db, t)
}

#[test]
fn as_of_reads_the_edges_of_that_time() {
    let (db, t) = graph();
    let t = literal(t);
    let then = [("OLD", 9), ("KEPT", 5)];
    assert_edges(
        &db,
        &format!("SELECT * FROM edges FOR SYSTEM_TIME AS OF {t}"),
        &then,
    );
    assert_edges(
        &db,
        &format!("SELECT * FROM edges FOR SYSTEM_TIME AS OF {t} FOR VALID_TIME AS OF {t}"),
        &then,
    );
    assert_edges(
        &db,
        "SELECT * FROM edges ORDER BY w",
        &[("NEW", 1), ("KEPT", 50)],
    );
}

/// `FROM edges` gives the edges that `get_edge_at_time` finds.
#[test]
fn valid_time_as_of_reads_what_is_known_now() {
    let (db, t) = graph();
    let want: Vec<_> = (0..4)
        .filter_map(|id| EdgeId::new(id).ok())
        .filter_map(|id| db.get_edge_at_time(id, t, time::now()).ok())
        .map(|e| e.properties.get("w").and_then(|v| v.as_int()).expect("w"))
        .collect();
    let sql = format!("SELECT * FROM edges FOR VALID_TIME AS OF {}", literal(t));
    let found = edges(&db, &sql).expect("rows");
    assert!(found.iter().all(|(label, _)| label != "NEW"), "{found:?}");
    assert_eq!(found.iter().map(|e| e.1).collect::<Vec<_>>(), want);
}

#[test]
fn no_edge_existed_in_2001() {
    let (db, _) = graph();
    for clause in [
        "FOR SYSTEM_TIME AS OF TIMESTAMP '2001-01-01'",
        "FOR VALID_TIME AS OF TIMESTAMP '2001-01-01'",
        "FOR VALID_TIME BETWEEN TIMESTAMP '2001-01-01' AND TIMESTAMP '2001-12-31'",
    ] {
        assert_edges(&db, &format!("SELECT * FROM edges {clause}"), &[]);
    }
}

#[test]
fn a_system_time_range_is_refused() {
    let (db, _) = graph();
    let sql = "SELECT * FROM edges FOR SYSTEM_TIME BETWEEN TIMESTAMP '2001-01-01' \
               AND TIMESTAMP '2001-12-31'";
    let refused = edges(&db, sql);
    assert!(
        matches!(
            refused,
            Err(Error::Query(QueryError::UnsupportedFeature { .. }))
        ),
        "{refused:?}"
    );
}

/// `WHERE`, `ORDER BY` and `LIMIT` read the properties that the edges had then.
#[test]
fn the_other_clauses_read_the_edges_of_that_time() {
    let (db, t) = graph();
    let from = format!("SELECT * FROM edges FOR SYSTEM_TIME AS OF {}", literal(t));
    assert_edges(&db, &format!("{from} WHERE w = 5"), &[("KEPT", 5)]);
    assert_edges(&db, &format!("{from} WHERE w = 50"), &[]);
    assert_edges(
        &db,
        &format!("{from} ORDER BY w"),
        &[("KEPT", 5), ("OLD", 9)],
    );
    assert_edges(
        &db,
        &format!("{from} ORDER BY w DESC LIMIT 1"),
        &[("OLD", 9)],
    );
}

/// The range is half-open, and an edge counts if it was valid at any instant
/// of it.
#[test]
fn valid_time_between_reads_the_edges_valid_in_the_range() {
    let db = AletheiaDB::new().expect("db");
    let hour = 3_600_000_000;
    let start = time::now().wallclock() - 10 * hour;
    let at = |h: i64| Timestamp::from(start + h * hour);
    let node = |h| {
        db.create_node_with_valid_time("P", PropertyMap::new(), Some(at(h)))
            .expect("node")
    };
    let (a, b) = (node(0), node(0));
    for (label, w, from) in [("EARLY", 1, 1), ("LATE", 2, 5)] {
        db.create_edge_with_valid_time(a, b, label, weight(w), Some(at(from)))
            .expect("edge");
    }
    for (from, to, want) in [
        (0, 1, &[][..]),
        (0, 2, &[("EARLY", 1)]),
        (3, 5, &[("EARLY", 1)]),
        (3, 6, &[("EARLY", 1), ("LATE", 2)]),
    ] {
        let sql = format!(
            "SELECT * FROM edges FOR VALID_TIME BETWEEN {} AND {}",
            literal(at(from)),
            literal(at(to))
        );
        assert_edges(&db, &sql, want);
    }
}

#[derive(Debug, Clone)]
enum Write {
    Create(bool, i64),
    Update(usize, i64),
    Delete(usize),
}

fn write() -> impl Strategy<Value = Write> {
    prop_oneof![
        3 => (any::<bool>(), 0..5_i64).prop_map(|(k, w)| Write::Create(k, w)),
        2 => (0..8_usize, 0..5_i64).prop_map(|(i, w)| Write::Update(i, w)),
        2 => (0..8_usize).prop_map(Write::Delete),
    ]
}

fn apply(db: &AletheiaDB, node: NodeId, live: &mut Vec<(EdgeId, String, i64)>, write: &Write) {
    match *write {
        Write::Create(knows, w) => {
            let label = if knows { "KNOWS" } else { "LIKES" };
            let id = db
                .create_edge(node, node, label, weight(w))
                .expect("create");
            live.push((id, label.to_string(), w));
        }
        Write::Update(i, w) if !live.is_empty() => {
            let i = i % live.len();
            db.write(|tx| tx.update_edge(live[i].0, weight(w)))
                .expect("update");
            live[i].2 = w;
        }
        Write::Delete(i) if !live.is_empty() => {
            let i = i % live.len();
            let (id, ..) = live.remove(i);
            db.write(|tx| tx.delete_edge(id)).expect("delete");
        }
        _ => {}
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// After any writes, each past instant still gives the edges of a model
    /// that was copied at that instant.
    #[test]
    fn every_past_instant_matches_the_model(writes in prop::collection::vec(write(), 1..10)) {
        let db = AletheiaDB::new().expect("db");
        let node = db.create_node("P", PropertyMap::new()).expect("node");
        let mut live = Vec::new();
        let mut past = vec![(instant(), live.clone())];
        for w in &writes {
            apply(&db, node, &mut live, w);
            past.push((instant(), live.clone()));
        }
        for (t, model) in past {
            let sql = format!("SELECT * FROM edges FOR SYSTEM_TIME AS OF {}", literal(t));
            let want: Vec<_> = model.into_iter().map(|(_, l, w)| (l, w)).collect();
            prop_assert_eq!(edges(&db, &sql).expect("rows"), want, "{}", sql);
        }
    }
}
