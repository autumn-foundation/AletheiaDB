//! Issue #3964: an `AS OF` traversal follows an edge that existed at the
//! `AS OF` time and was deleted later.
//!
//! The fixture is `a:Src -[:KNOWS]-> b:Dst -[:KNOWS]-> c:Far`. The test takes
//! `then` after all writes, then deletes `a -> b`. Each query anchors both time
//! dimensions at `then`, before the delete.

use std::thread;
use std::time::Duration;

use aletheiadb::AletheiaDB;
use aletheiadb::PropertyMapBuilder;
use aletheiadb::core::id::EdgeId;
use aletheiadb::core::property::PropertyValue;
use aletheiadb::core::temporal::{Timestamp, time};

struct Fixture {
    db: AletheiaDB,
    /// A point before the delete of `a -> b`.
    then: i64,
    /// The deleted edge.
    edge_ab: EdgeId,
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

fn fixture() -> Fixture {
    let db = AletheiaDB::new().expect("db");
    let a = db.create_node("Src", name("a")).expect("a");
    let b = db.create_node("Dst", name("b")).expect("b");
    let c = db.create_node("Far", name("c")).expect("c");
    let knows = || PropertyMapBuilder::new().insert("w", 1i64).build();
    let edge_ab = db.create_edge(a, b, "KNOWS", knows()).expect("a->b");
    db.create_edge(b, c, "KNOWS", knows()).expect("b->c");
    let then = time::now().wallclock();
    after(then);
    db.delete_edge_with_valid_time(edge_ab, None)
        .expect("delete a->b");
    after(time::now().wallclock());
    Fixture { db, then, edge_ab }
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

/// The edge history still holds the deleted edge at `then`.
#[test]
fn historical_read_agrees_at_then() {
    let f = fixture();
    let then = Timestamp::from(f.then);
    let edge = f.db.get_edge_at_time(f.edge_ab, then, then).expect("edge");
    assert_eq!(edge.id, f.edge_ab);
}

/// An edge made after `then` is not in the `AS OF then` result.
#[test]
fn edge_created_after_then_is_not_followed() {
    let f = fixture();
    let a = names(&f.db, "MATCH (n:Src) RETURN n");
    assert_eq!(a, ["a"]);
    let src =
        f.db.execute_aql("MATCH (n:Src) RETURN n")
            .and_then(|r| r.collect_all())
            .expect("src")[0]
            .entity
            .as_node()
            .expect("node")
            .id;
    let d = f.db.create_node("Dst", name("d")).expect("d");
    f.db.create_edge(src, d, "KNOWS", PropertyMapBuilder::new().build())
        .expect("a->d");
    assert_eq!(names(&f.db, &as_of(f.then, "(n:Src)-[:KNOWS]->(m)")), ["b"]);
    assert_eq!(names(&f.db, "MATCH (n:Src)-[:KNOWS]->(m) RETURN m"), ["d"]);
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
