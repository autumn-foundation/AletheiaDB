//! Issue #3964: an `AS OF` traversal follows an edge that existed at the
//! `AS OF` time and was deleted later.
//!
//! The fixture is `a:Src -[:KNOWS]-> b:Dst -[:KNOWS]-> c:Far`. The fixture
//! records `then` after all writes. Next, it deletes `a -> b`. Each query sets
//! the valid time and the transaction time to `then`, unless it says otherwise.

use std::thread;
use std::time::Duration;

use aletheiadb::AletheiaDB;
use aletheiadb::PropertyMapBuilder;
use aletheiadb::api::transaction::WriteOps;
use aletheiadb::core::id::{EdgeId, NodeId};
use aletheiadb::core::namespace::{Namespace, NamespaceScope};
use aletheiadb::core::property::PropertyValue;
use aletheiadb::core::temporal::{Timestamp, time};

struct Fixture {
    db: AletheiaDB,
    /// A point before the delete of `a -> b`.
    then: i64,
    /// The deleted edge.
    edge_ab: EdgeId,
    a: NodeId,
    b: NodeId,
}

fn name(n: &str) -> aletheiadb::core::property::PropertyMap {
    PropertyMapBuilder::new().insert("name", n).build()
}

/// Wait until the wall clock passes `t`, so later commits get a later time.
fn after(t: i64) {
    while time::now().wallclock() <= t {
        thread::sleep(Duration::from_millis(1));
    }
}

/// The fixture before the delete.
fn fixture_before_delete() -> Fixture {
    let db = AletheiaDB::new().expect("db");
    let a = db.create_node("Src", name("a")).expect("a");
    let b = db.create_node("Dst", name("b")).expect("b");
    let c = db.create_node("Far", name("c")).expect("c");
    let knows = || PropertyMapBuilder::new().insert("w", 1i64).build();
    let edge_ab = db.create_edge(a, b, "KNOWS", knows()).expect("a->b");
    db.create_edge(b, c, "KNOWS", knows()).expect("b->c");
    // Two commits in one microsecond get one wall-clock time. Wait, so that
    // `then` is after the logical time of the last write.
    after(time::now().wallclock());
    let then = time::now().wallclock();
    after(then);
    Fixture {
        db,
        then,
        edge_ab,
        a,
        b,
    }
}

fn fixture() -> Fixture {
    let f = fixture_before_delete();
    // The call from the issue.
    f.db.delete_edge_with_valid_time(f.edge_ab, None)
        .expect("delete a->b");
    after(time::now().wallclock());
    f
}

/// The sorted `name` values of the rows of an AQL query.
fn names(db: &AletheiaDB, q: &str) -> Vec<String> {
    let rows = match db.execute_aql(q).and_then(|r| r.collect_all()) {
        Ok(rows) => rows,
        Err(e) => panic!("AQL failed [{q}]: {e:?}"),
    };
    let mut out: Vec<String> = rows
        .iter()
        .filter_map(|row| match row.entity.as_node()?.get_property("name")? {
            PropertyValue::String(s) => Some(s.to_string()),
            _ => None,
        })
        .collect();
    out.sort();
    out
}

fn as_of(then: i64, pattern: &str) -> String {
    format!("AS OF {then}, {then} MATCH {pattern} RETURN m")
}

#[test]
fn outgoing_typed_follows_deleted_edge() {
    let f = fixture();
    let q = as_of(f.then, "(n:Src)-[:KNOWS]->(m)");
    assert_eq!(names(&f.db, &q), ["b"]);
}

#[test]
fn outgoing_untyped_follows_deleted_edge() {
    let f = fixture();
    let q = as_of(f.then, "(n:Src)-[]->(m)");
    assert_eq!(names(&f.db, &q), ["b"]);
}

#[test]
fn incoming_typed_follows_deleted_edge() {
    let f = fixture();
    let q = as_of(f.then, "(n:Dst)<-[:KNOWS]-(m)");
    assert_eq!(names(&f.db, &q), ["a"]);
}

#[test]
fn incoming_untyped_follows_deleted_edge() {
    let f = fixture();
    let q = as_of(f.then, "(n:Dst)<-[]-(m)");
    assert_eq!(names(&f.db, &q), ["a"]);
}

#[test]
fn both_typed_follows_deleted_edge() {
    let f = fixture();
    assert_eq!(
        names(&f.db, &as_of(f.then, "(n:Dst)-[:KNOWS]-(m)")),
        ["a", "c"]
    );
    assert_eq!(names(&f.db, &as_of(f.then, "(n:Src)-[:KNOWS]-(m)")), ["b"]);
}

#[test]
fn both_untyped_follows_deleted_edge() {
    let f = fixture();
    assert_eq!(names(&f.db, &as_of(f.then, "(n:Dst)-[]-(m)")), ["a", "c"]);
    assert_eq!(names(&f.db, &as_of(f.then, "(n:Src)-[]-(m)")), ["b"]);
}

#[test]
fn variable_length_crosses_deleted_edge() {
    let f = fixture();
    let q = as_of(f.then, "(n:Src)-[:KNOWS*1..2]->(m)");
    assert_eq!(names(&f.db, &q), ["b", "c"]);
}

#[test]
fn bound_edge_variable_follows_deleted_edge() {
    let f = fixture();
    let q = format!(
        "AS OF {t}, {t} MATCH (n:Src)-[r:KNOWS]->(m) WHERE r.w = 1 RETURN m",
        t = f.then
    );
    assert_eq!(names(&f.db, &q), ["b"]);
}

#[test]
fn wrong_label_does_not_follow_deleted_edge() {
    let f = fixture();
    assert!(names(&f.db, &as_of(f.then, "(n:Src)-[:LIKES]->(m)")).is_empty());
    assert!(names(&f.db, &as_of(f.then, "(n:Dst)<-[:LIKES]-(m)")).is_empty());
    assert!(names(&f.db, &as_of(f.then, "(n:Dst)-[:LIKES]-(m)")).is_empty());
}

#[test]
fn current_state_does_not_follow_deleted_edge() {
    let f = fixture();
    assert!(names(&f.db, "MATCH (n:Src)-[:KNOWS]->(m) RETURN m").is_empty());
    assert!(names(&f.db, "MATCH (n:Dst)<-[]-(m) RETURN m").is_empty());
    assert_eq!(names(&f.db, "MATCH (n:Dst)-[]-(m) RETURN m"), ["c"]);
}

#[test]
fn as_of_after_delete_does_not_follow_deleted_edge() {
    let f = fixture();
    let now = time::now().wallclock();
    assert!(names(&f.db, &as_of(now, "(n:Src)-[:KNOWS]->(m)")).is_empty());
    assert!(names(&f.db, &as_of(now, "(n:Dst)<-[:KNOWS]-(m)")).is_empty());
}

#[test]
fn fixture_edge_visible_at_then() {
    let f = fixture();
    let then = Timestamp::from(f.then);
    let edge = f.db.get_edge_at_time(f.edge_ab, then, then).expect("edge");
    assert_eq!(edge.id, f.edge_ab);
}

/// An edge made after `then` is not in the `AS OF then` result.
#[test]
fn edge_created_after_then_is_not_followed() {
    let f = fixture();
    let d = f.db.create_node("Dst", name("d")).expect("d");
    f.db.create_edge(f.a, d, "KNOWS", PropertyMapBuilder::new().build())
        .expect("a->d");
    assert_eq!(names(&f.db, &as_of(f.then, "(n:Src)-[:KNOWS]->(m)")), ["b"]);
    assert_eq!(names(&f.db, "MATCH (n:Src)-[:KNOWS]->(m) RETURN m"), ["d"]);
}

/// The transaction time decides which record the query reads.
#[test]
fn mixed_times_follow_the_transaction_time() {
    let f = fixture();
    let now = time::now().wallclock();
    // Valid time before the delete, transaction time after it: the delete is
    // recorded, so the edge is gone.
    let q = format!(
        "AS OF {then}, {now} MATCH (n:Src)-[:KNOWS]->(m) RETURN m",
        then = f.then
    );
    assert!(names(&f.db, &q).is_empty());
    // Valid time after the delete, transaction time before it: the record at
    // `then` has an open valid interval, so the edge is there.
    let q = format!(
        "AS OF {now}, {then} MATCH (n:Src)-[:KNOWS]->(m) RETURN m",
        then = f.then
    );
    assert_eq!(names(&f.db, &q), ["b"]);
}

/// The query reads the edge version that is visible at its time.
#[test]
fn updated_then_deleted_edge_uses_version_at_time() {
    let f = fixture_before_delete();
    f.db.write(|tx| {
        tx.update_edge(
            f.edge_ab,
            PropertyMapBuilder::new().insert("w", 2i64).build(),
        )
    })
    .expect("update a->b");
    after(time::now().wallclock());
    let updated = time::now().wallclock();
    after(updated);
    f.db.delete_edge_with_valid_time(f.edge_ab, None)
        .expect("delete a->b");
    after(time::now().wallclock());

    let at = |t: i64, w: i64| {
        format!("AS OF {t}, {t} MATCH (n:Src)-[r:KNOWS]->(m) WHERE r.w = {w} RETURN m")
    };
    assert_eq!(names(&f.db, &at(f.then, 1)), ["b"]);
    assert!(names(&f.db, &at(f.then, 2)).is_empty());
    assert_eq!(names(&f.db, &at(updated, 2)), ["b"]);
    assert!(names(&f.db, &at(updated, 1)).is_empty());
    let q = as_of(updated, "(n:Src)-[:KNOWS]->(m)");
    assert_eq!(names(&f.db, &q), ["b"], "one row per edge");
}

/// A deleted self-loop gives the same rows as the live self-loop did. Without
/// an edge variable, the traversal does not bind its start node again. With
/// an edge variable, it gives one row for each edge.
#[test]
fn deleted_self_loop_matches_live_self_loop() {
    let db = AletheiaDB::new().expect("db");
    let s = db.create_node("Loop", name("s")).expect("s");
    let edge = db
        .create_edge(
            s,
            s,
            "KNOWS",
            PropertyMapBuilder::new().insert("w", 1i64).build(),
        )
        .expect("s->s");
    let patterns = [
        "(n:Loop)-[]-(m)",
        "(n:Loop)-[:KNOWS]->(m)",
        "(n:Loop)<-[:KNOWS]-(m)",
        "(n:Loop)-[r:KNOWS]->(m) WHERE r.w = 1",
        "(n:Loop)<-[r:KNOWS]-(m) WHERE r.w = 1",
        "(n:Loop)-[r:KNOWS]-(m) WHERE r.w = 1",
    ];
    let live: Vec<Vec<String>> = patterns
        .iter()
        .map(|p| names(&db, &format!("MATCH {p} RETURN m")))
        .collect();
    assert_eq!(live[3], ["s"], "a bound edge emits the start node");
    after(time::now().wallclock());
    let then = time::now().wallclock();
    after(then);
    db.delete_edge_with_valid_time(edge, None).expect("delete");
    after(time::now().wallclock());
    for (pattern, rows) in patterns.iter().zip(&live) {
        assert_eq!(&names(&db, &as_of(then, pattern)), rows, "{pattern}");
    }
}

/// A cascade delete of the target removes the node and the edge.
#[test]
fn cascade_deleted_target_is_followed() {
    let f = fixture_before_delete();
    f.db.write(|tx| tx.delete_node_cascade(f.b))
        .expect("delete b");
    after(time::now().wallclock());
    assert_eq!(names(&f.db, &as_of(f.then, "(n:Src)-[:KNOWS]->(m)")), ["b"]);
    assert!(names(&f.db, "MATCH (n:Src)-[:KNOWS]->(m) RETURN m").is_empty());
}

/// A namespace scope reads the edge and the target at the query time.
#[test]
fn scoped_traversal_follows_deleted_edge() {
    let f = fixture();
    let q = as_of(f.then, "(n:Src)-[:KNOWS]->(m)");
    let default = NamespaceScope::Single(Namespace::new("default").expect("namespace"));
    let rows =
        f.db.execute_aql_scoped(&q, default)
            .and_then(|r| r.collect_all())
            .expect("scoped query");
    let ids: Vec<NodeId> = rows.iter().filter_map(|r| r.entity.node_id()).collect();
    assert_eq!(ids, [f.b]);
}

/// `ALIGN` binds its pattern under the outer `AS OF`. So it binds the deleted
/// edge too.
#[test]
fn align_binds_deleted_edge_under_outer_as_of() {
    let f = fixture();
    let q = format!(
        "AS OF {t}, {t} MATCH (n:Src)-[:KNOWS]->(m:Dst) \
         ALIGN OVERLAP OVER VALID_TIME FROM {from} TO {to} \
         RETURN m.name AS name",
        t = f.then,
        from = f.then - 1,
        to = f.then + 1
    );
    let rows =
        f.db.execute_aql(&q)
            .and_then(|r| r.collect_all())
            .expect("ALIGN");
    assert_eq!(rows.len(), 1);
    let name = rows[0]
        .columns
        .as_ref()
        .and_then(|cols| cols.iter().find(|(k, _)| k == "name"))
        .map(|(_, v)| v.clone());
    assert_eq!(name, Some(PropertyValue::from("b")));
}

/// The sorted `name` values of the rows of a Cypher query.
#[cfg(feature = "cypher")]
fn cypher_names(db: &AletheiaDB, q: &str) -> Vec<String> {
    let rows = match db.execute_cypher(q).and_then(|r| r.collect_all()) {
        Ok(rows) => rows,
        Err(e) => panic!("Cypher failed [{q}]: {e:?}"),
    };
    let mut out: Vec<String> = rows
        .iter()
        .filter_map(|row| match row.entity.as_node()?.get_property("name")? {
            PropertyValue::String(s) => Some(s.to_string()),
            _ => None,
        })
        .collect();
    out.sort();
    out
}

/// The Cypher clause that sets both time dimensions to `micros`.
#[cfg(feature = "cypher")]
fn cypher_as_of(micros: i64) -> String {
    let at = chrono::DateTime::from_timestamp_micros(micros)
        .expect("timestamp")
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    format!("AS OF VALID_TIME '{at}' AS OF SYSTEM_TIME '{at}'")
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_traversal_follows_deleted_edge() {
    let f = fixture();
    let at = cypher_as_of(f.then);
    let q = format!("MATCH (n:Src)-[:KNOWS]->(m) {at} RETURN m");
    assert_eq!(cypher_names(&f.db, &q), ["b"]);
    let q = format!("MATCH (n:Dst)<-[]-(m) {at} RETURN m");
    assert_eq!(cypher_names(&f.db, &q), ["a"]);
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_optional_match_follows_deleted_edge() {
    let f = fixture();
    let at = cypher_as_of(f.then);
    let q = format!("MATCH (n:Src) {at} OPTIONAL MATCH (n)-[:KNOWS]->(m) RETURN m");
    assert_eq!(cypher_names(&f.db, &q), ["b"]);
}
