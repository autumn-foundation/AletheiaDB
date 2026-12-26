//! Issue #3977: an AQL `WHERE` condition is evaluated at the node it names.
//!
//! The converter used to put the whole `WHERE` after the last hop, so a
//! condition on any earlier node of the pattern tested the last node instead.

use aletheiadb::AletheiaDB;
use aletheiadb::api::transaction::{WriteOps, WriteRequestOptions};
use aletheiadb::core::error::{Error, QueryError};
use aletheiadb::core::id::NodeId;
use aletheiadb::core::property::{PropertyMap, PropertyMapBuilder, PropertyValue};
use aletheiadb::core::provenance::Provenance;
use aletheiadb::core::temporal::time;
use aletheiadb::query::executor::EntityResult;
use proptest::prelude::*;

fn person(name: &str, age: i64) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert("name", name)
        .insert("age", age)
        .build()
}

fn knows(db: &AletheiaDB, from: NodeId, to: NodeId, since: i64) {
    let props = PropertyMapBuilder::new().insert("since", since).build();
    db.create_edge(from, to, "KNOWS", props).expect("edge");
}

/// `A(10) -> B(20) -> C(30)`, `A(10) -> D(40)`.
fn graph() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    let node = |name, age| db.create_node("Person", person(name, age)).expect("node");
    let (a, b, c, d) = (node("A", 10), node("B", 20), node("C", 30), node("D", 40));
    knows(&db, a, b, 2020);
    knows(&db, b, c, 2021);
    knows(&db, a, d, 2022);
    db
}

/// The sorted `name` of each returned node.
fn names(db: &AletheiaDB, q: &str) -> Vec<String> {
    let rows = db
        .execute_aql(q)
        .and_then(|r| r.collect_all())
        .unwrap_or_else(|e| panic!("{q}: {e}"));
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| match &r.entity {
            EntityResult::Node(n) => match n.properties.get("name") {
                Some(PropertyValue::String(s)) => s.to_string(),
                other => panic!("{q}: name is {other:?}"),
            },
            other => panic!("{q}: not a node: {other:?}"),
        })
        .collect();
    out.sort_unstable();
    out
}

fn assert_names(db: &AletheiaDB, q: &str, want: &[&str]) {
    assert_eq!(names(db, q), want, "{q}");
}

fn assert_unsupported(db: &AletheiaDB, q: &str) {
    match db.execute_aql(q).map(|_| ()) {
        Err(Error::Query(QueryError::UnsupportedFeature { .. })) => {}
        other => panic!("{q}: expected UnsupportedFeature, got {other:?}"),
    }
}

const HOP: &str = "MATCH (n:Person)-[r:KNOWS]->(f:Person)";

#[test]
fn a_condition_on_the_first_node_filters_the_first_node() {
    let db = graph();
    assert_names(
        &db,
        &format!("{HOP} WHERE n.age = 10 RETURN f.name"),
        &["B", "D"],
    );
    assert_names(
        &db,
        &format!("{HOP} WHERE n.age = 20 RETURN f.name"),
        &["C"],
    );
    assert_names(&db, &format!("{HOP} WHERE n.age = 40 RETURN f.name"), &[]);
}

#[test]
fn every_leaf_form_on_the_first_node_filters_the_first_node() {
    let db = graph();
    for (cond, want) in [
        ("10 = n.age", &["B", "D"][..]),
        ("n.age IN [20, 30]", &["C"]),
        ("n.name STARTS WITH 'A'", &["B", "D"]),
        ("n.name ENDS WITH 'B'", &["C"]),
        ("n.name CONTAINS 'B'", &["C"]),
        ("EXISTS(n.missing)", &[]),
        ("n.missing IS NULL", &["B", "C", "D"]),
        ("n.age IS NOT NULL", &["B", "C", "D"]),
        ("NOT n.age = 10", &["C"]),
        ("(n.age = 10 OR n.name = 'B')", &["B", "C", "D"]),
    ] {
        assert_names(&db, &format!("{HOP} WHERE {cond} RETURN f.name"), want);
    }
}

#[test]
fn conjuncts_apply_to_the_variable_each_one_names() {
    let db = graph();
    for (cond, want) in [
        ("n.age = 10 AND f.age = 40", &["D"][..]),
        ("f.age = 40 AND n.age = 10", &["D"]),
        ("n.age = 40 AND f.age = 10", &[]),
        ("n.age = 10 AND r.since = 2020", &["B"]),
        ("(n.age = 10 AND (r.since > 2020 AND f.age > 20))", &["D"]),
        ("(f.age = 30 OR r.since = 2022) AND n.age = 20", &["C"]),
    ] {
        assert_names(&db, &format!("{HOP} WHERE {cond} RETURN f.name"), want);
    }
}

#[test]
fn each_node_of_a_longer_pattern_is_addressable() {
    let db = graph();
    let two = "MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c)";
    assert_names(&db, &format!("{two} WHERE a.age = 10 RETURN c"), &["C"]);
    assert_names(&db, &format!("{two} WHERE b.age = 20 RETURN c"), &["C"]);
    assert_names(&db, &format!("{two} WHERE b.age = 30 RETURN c"), &[]);
    assert_names(
        &db,
        &format!("{two} WHERE c.age = 30 AND b.age = 20 AND a.age = 10 RETURN c"),
        &["C"],
    );
    let deep = "MATCH (a:Person)-[:KNOWS*1..2]->(b)";
    assert_names(
        &db,
        &format!("{deep} WHERE a.age = 10 RETURN b"),
        &["B", "C", "D"],
    );
    let back = "MATCH (a:Person)<-[:KNOWS]-(b)";
    assert_names(&db, &format!("{back} WHERE a.age = 40 RETURN b"), &["A"]);
}

#[test]
fn a_provenance_accessor_reads_the_node_it_names() {
    let db = AletheiaDB::new().expect("db");
    let from = |name, age, source: &str| {
        let provenance = Provenance::builder().source(source).build().expect("prov");
        let options = WriteRequestOptions::new().with_provenance(provenance);
        db.create_node_with_options("Person", person(name, age), options)
            .expect("node")
    };
    let (a, b) = (from("A", 10, "hr"), from("B", 20, "crm"));
    knows(&db, a, b, 2020);
    assert_names(
        &db,
        &format!("{HOP} WHERE source(n) = 'hr' RETURN f"),
        &["B"],
    );
    assert_names(&db, &format!("{HOP} WHERE source(n) = 'crm' RETURN f"), &[]);
    assert_names(
        &db,
        &format!("{HOP} WHERE source(f) = 'crm' RETURN f"),
        &["B"],
    );
    assert_names(
        &db,
        &format!("{HOP} WHERE provenance(n) IS NULL RETURN f"),
        &[],
    );
}

#[test]
fn a_condition_that_mixes_nodes_is_refused() {
    let db = graph();
    for cond in [
        "n.age = 10 OR f.age = 30",
        "NOT (n.age = 10 AND f.age = 30)",
        "n.age = 10 OR r.since = 2021",
        "source(n) = 'hr' OR f.age = 30",
        "f.age = 30 AND (n.age = 10 OR f.age = 20)",
    ] {
        assert_unsupported(&db, &format!("{HOP} WHERE {cond} RETURN f"));
    }
    // A relationship and the node it leads to are on one row.
    assert_names(
        &db,
        &format!("{HOP} WHERE f.age = 30 OR r.since = 2020 RETURN f"),
        &["B", "C"],
    );
}

#[test]
fn a_condition_on_an_earlier_pattern_is_refused() {
    let db = graph();
    assert_unsupported(
        &db,
        "MATCH (a:Person), (b:Person) WHERE a.age = 10 RETURN b",
    );
    assert_unsupported(
        &db,
        "MATCH (a:Person)-[r:KNOWS]->(b), (c:Person) WHERE r.since = 2020 RETURN c",
    );
    assert_names(
        &db,
        "MATCH (a:Person), (b:Person) WHERE b.age = 10 RETURN b",
        &["A"],
    );
}

#[test]
fn the_first_node_is_read_at_the_as_of_time() {
    let after = |t: i64| {
        while time::now().wallclock() <= t {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    let db = AletheiaDB::new().expect("db");
    let a = db.create_node("Person", person("A", 10)).expect("a");
    let b = db.create_node("Person", person("B", 20)).expect("b");
    knows(&db, a, b, 2020);
    after(time::now().wallclock());
    let then = time::now().wallclock();
    after(then);
    db.write(|tx| tx.update_node(a, person("A", 11)))
        .expect("update");

    let past = format!("AS OF {then}, {then} {HOP}");
    assert_names(&db, &format!("{past} WHERE n.age = 10 RETURN f"), &["B"]);
    assert_names(&db, &format!("{past} WHERE n.age = 11 RETURN f"), &[]);
    assert_names(&db, &format!("{HOP} WHERE n.age = 11 RETURN f"), &["B"]);
}

/// `WHERE` on one node of the pattern, together with a clause that reads
/// another one (Issue #4001).
#[test]
fn where_composes_with_clauses_that_name_an_earlier_node() {
    let db = graph();
    for (tail, want) in [
        ("WHERE n.age = 10 RETURN n", &["A", "A"][..]),
        ("WHERE n.age = 20 RETURN n", &["B"]),
        ("WHERE f.age = 30 RETURN n", &["B"]),
        ("WHERE n.age = 10 AND f.age = 40 RETURN n", &["A"]),
        ("WHERE n.age = 10 AND r.since = 2020 RETURN n", &["A"]),
        ("WHERE f.age > 20 RETURN n ORDER BY n.age", &["A", "B"]),
    ] {
        assert_names(&db, &format!("{HOP} {tail}"), want);
    }
    let two = "MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c)";
    let all = "a.age = 10 AND b.age = 20 AND c.age = 30";
    for (var, want) in [("a", "A"), ("b", "B"), ("c", "C")] {
        assert_names(&db, &format!("{two} WHERE {all} RETURN {var}"), &[want]);
    }
    assert_names(&db, &format!("{two} WHERE b.age = 30 RETURN a"), &[]);
}

#[test]
fn a_count_counts_the_rows_of_the_matching_first_node() {
    let db = graph();
    let rows = db
        .execute_aql(&format!("{HOP} WHERE n.age = 10 RETURN COUNT(*)"))
        .and_then(|r| r.collect_all())
        .expect("count");
    let columns = rows[0].columns.as_ref().expect("columns");
    assert_eq!(columns[0].1, PropertyValue::Int(2));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// A two-hop `WHERE a AND b AND c` returns the rows that a direct walk of
    /// the edge list returns.
    #[test]
    fn a_two_hop_filter_agrees_with_a_walk_of_the_edges(
        ages in prop::collection::vec(0i64..3, 1..7),
        edges in prop::collection::btree_set((0usize..7, 0usize..7), 0..14),
        (x, y, z) in (0i64..3, 0i64..3, 0i64..3),
    ) {
        let db = AletheiaDB::new().expect("db");
        let ids: Vec<NodeId> = ages
            .iter()
            .enumerate()
            .map(|(i, age)| {
                db.create_node("Person", person(&format!("p{i}"), *age)).expect("node")
            })
            .collect();
        // No self-loops: a hop never binds its own start node.
        let edges: Vec<(usize, usize)> = edges
            .into_iter()
            .filter(|(s, t)| s != t && *s < ids.len() && *t < ids.len())
            .collect();
        for (s, t) in &edges {
            knows(&db, ids[*s], ids[*t], 0);
        }
        let mut want = Vec::new();
        for (a, b) in &edges {
            for (b2, c) in &edges {
                if b == b2 && ages[*a] <= x && ages[*b] != y && ages[*c] >= z {
                    want.push(format!("p{c}"));
                }
            }
        }
        want.sort_unstable();
        let q = format!(
            "MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c) \
             WHERE c.age >= {z} AND a.age <= {x} AND b.age <> {y} RETURN c"
        );
        prop_assert_eq!(names(&db, &q), want, "{}", q);
    }
}
