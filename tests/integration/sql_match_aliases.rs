//! Issue #4146: a clause of a SQL `MATCH` query reads the node it names.
//!
//! The converter used to drop the alias, so `WHERE`, `ORDER BY`, `SELECT` and
//! a second `MATCH` all read the last node of the pattern.

#![cfg(feature = "sql")]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use aletheiadb::core::graph::Node;
use aletheiadb::core::id::NodeId;
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::query::executor::{EntityResult, QueryRow};
use aletheiadb::sql::{SqlError, SqlParameterValue, parse_sql, parse_sql_with_params};
use aletheiadb::{AletheiaDB, query::builder::Query};
use proptest::prelude::*;

/// Edges `A(10) -> B(20) -> C(30)` and `A(10) -> D(40)`, all `KNOWS`, plus
/// `D(40) -LIKES-> B(20)`.
fn graph() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    for property in ["vec", "at"] {
        db.vector_index(property)
            .hnsw(HnswConfig::new(2, DistanceMetric::Cosine))
            .enable()
            .expect("vector index");
    }
    let node = |name: &str, age: i64, vec: [f32; 2], at: [f32; 2]| {
        let props = PropertyMapBuilder::new()
            .insert("name", name)
            .insert("age", age)
            .insert_vector("vec", &vec)
            .insert_vector("at", &at)
            .build();
        db.create_node("person", props).expect("node")
    };
    let a = node("A", 10, [1.0, 0.0], [1.0, 0.0]);
    let b = node("B", 20, [0.0, 1.0], [9.0, 0.0]);
    let c = node("C", 30, [0.6, 0.8], [1.0, 0.5]);
    let d = node("D", 40, [0.8, 0.6], [0.0, 0.1]);
    for (from, to, label) in [
        (a, b, "KNOWS"),
        (b, c, "KNOWS"),
        (a, d, "KNOWS"),
        (d, b, "LIKES"),
    ] {
        db.create_edge(from, to, label, PropertyMapBuilder::new().build())
            .expect("edge");
    }
    db
}

fn run(db: &AletheiaDB, sql: &str, query: Query) -> Vec<QueryRow> {
    db.execute_query(query)
        .and_then(|rows| rows.collect_all())
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn rows(db: &AletheiaDB, sql: &str) -> Vec<QueryRow> {
    run(
        db,
        sql,
        parse_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")),
    )
}

fn name(node: &Node) -> String {
    match node.properties.get("name") {
        Some(PropertyValue::String(s)) => s.to_string(),
        other => panic!("name is {other:?}"),
    }
}

fn entity_name(entity: &EntityResult) -> String {
    match entity {
        EntityResult::Node(node) => name(node),
        other => panic!("not a node: {other:?}"),
    }
}

/// The `name` of each returned node, in row order.
fn names(db: &AletheiaDB, sql: &str) -> Vec<String> {
    rows(db, sql)
        .iter()
        .map(|row| entity_name(&row.entity))
        .collect()
}

fn assert_set(db: &AletheiaDB, sql: &str, want: &[&str]) {
    let mut got = names(db, sql);
    got.sort_unstable();
    assert_eq!(got, want, "{sql}");
}

fn assert_unsupported(sql: &str) {
    match parse_sql(sql) {
        Err(SqlError::UnsupportedFeature(_)) => {}
        other => panic!("{sql}: expected UnsupportedFeature, got {other:?}"),
    }
}

fn assert_unknown(sql: &str) {
    match parse_sql(sql) {
        Err(SqlError::InvalidColumn(message)) => assert!(message.contains("nosuch"), "{message}"),
        other => panic!("{sql}: expected InvalidColumn, got {other:?}"),
    }
}

const HOP: &str = "SELECT * FROM person AS a MATCH (a)-[:KNOWS]->(b)";

#[test]
fn where_tests_the_node_it_names() {
    let db = graph();
    for (condition, want) in [
        ("a.age = 10", &["B", "D"][..]),
        ("a.age = 20", &["C"]),
        ("a.age = 30", &[]),
        ("b.age = 20", &["B"]),
        ("a.age = 10 AND b.age = 40", &["D"]),
        ("b.age = 40 AND (a.age = 10 AND a.name = 'A')", &["D"]),
        ("a.age = 10 AND (a.name = 'A' AND b.name = 'D')", &["D"]),
        ("a.age = 10 OR a.age = 20", &["B", "C", "D"]),
        ("NOT a.age = 10", &["C"]),
        ("a.name LIKE 'A%'", &["B", "D"]),
        ("a.age IN (20, 30)", &["C"]),
        (
            "a.nosuch IS NULL AND a.age IS NOT NULL AND b.age > 20",
            &["C", "D"],
        ),
        // SQL aliases do not depend on case.
        ("A.age = 20", &["C"]),
        // A column without an alias reads the last node, as before.
        ("age = 20", &["B"]),
    ] {
        assert_set(&db, &format!("{HOP} WHERE {condition}"), want);
    }
}

#[test]
fn where_works_at_each_node_of_a_chain_and_in_each_direction() {
    let db = graph();
    let chain = "SELECT * FROM person AS a MATCH (a)-[:KNOWS]->(b) MATCH (b)-[:KNOWS]->(c)";
    assert_set(&db, &format!("{chain} WHERE a.age = 10"), &["C"]);
    assert_set(&db, &format!("{chain} WHERE b.age = 20"), &["C"]);
    assert_set(&db, &format!("{chain} WHERE b.age = 40"), &[]);
    let incoming = "SELECT * FROM person AS a MATCH (a)<-[:KNOWS]-(b)";
    assert_set(&db, &format!("{incoming} WHERE a.age = 30"), &["B"]);
    let range = "SELECT * FROM person AS a MATCH (a)-[:KNOWS*1..2]->(b)";
    assert_set(&db, &format!("{range} WHERE a.age = 10"), &["B", "C", "D"]);
}

#[test]
fn a_table_without_an_alias_is_the_first_node() {
    let db = graph();
    let hop = "SELECT * FROM person MATCH (n)-[:KNOWS]->(m)";
    assert_set(&db, &format!("{hop} WHERE n.age = 20"), &["C"]);
    assert_set(&db, &format!("{hop} WHERE person.age = 20"), &["C"]);
}

#[test]
fn order_by_reads_the_node_it_names() {
    let db = graph();
    // Pairs: (A,B) (A,D) (B,C).
    for (order, want) in [
        ("a.age DESC, b.age", ["C", "B", "D"]),
        ("a.age, b.age DESC", ["D", "B", "C"]),
        ("b.age DESC", ["D", "C", "B"]),
        ("age DESC", ["D", "C", "B"]),
    ] {
        let sql = format!("{HOP} ORDER BY {order}");
        assert_eq!(names(&db, &sql), want, "{sql}");
    }
    let sql = format!("{HOP} ORDER BY a.age DESC, b.age LIMIT 1 OFFSET 1");
    assert_eq!(names(&db, &sql), ["B"]);
}

#[test]
fn select_returns_the_node_it_names() {
    let db = graph();
    let hop = "FROM person AS a MATCH (a)-[:KNOWS]->(b)";
    assert_set(&db, &format!("SELECT a.* {hop}"), &["A", "A", "B"]);
    assert_set(&db, &format!("SELECT b.* {hop}"), &["B", "C", "D"]);
    assert_set(&db, &format!("SELECT a.name {hop}"), &["A", "A", "B"]);
    assert_set(&db, &format!("SELECT b.name {hop}"), &["B", "C", "D"]);

    let sql = format!("SELECT a.*, b.* {hop} ORDER BY b.age");
    let pairs: Vec<Vec<(String, String)>> = rows(&db, &sql)
        .iter()
        .map(|row| {
            let bindings = row.bindings.as_ref().expect("bindings");
            bindings
                .iter()
                .map(|(alias, entity)| (alias.clone(), entity_name(entity)))
                .collect()
        })
        .collect();
    let pair = |a: &str, b: &str| vec![("a".into(), a.into()), ("b".into(), b.into())];
    assert_eq!(pairs, [pair("A", "B"), pair("B", "C"), pair("A", "D")]);

    let sql = format!("SELECT a.name AS who, b.age {hop} ORDER BY who DESC, b.age");
    let columns: Vec<_> = rows(&db, &sql)
        .into_iter()
        .map(|row| row.columns.expect("columns"))
        .collect();
    let row = |who: &str, age: i64| {
        vec![
            ("who".to_string(), PropertyValue::from(who)),
            ("b.age".to_string(), PropertyValue::from(age)),
        ]
    };
    assert_eq!(columns, [row("B", 30), row("A", 20), row("A", 40)]);
}

#[test]
fn a_sort_key_does_not_have_to_be_selected() {
    let db = graph();
    let hop = "FROM person AS a MATCH (a)-[:KNOWS]->(b)";
    for select in ["b.name", "name"] {
        let sql = format!("SELECT {select} {hop} ORDER BY b.age DESC");
        assert_eq!(names(&db, &sql), ["D", "C", "B"], "{sql}");
    }
    // `age` is not a selected column, so it is a property of the last node.
    let sql = format!("SELECT a.name, b.name {hop} ORDER BY age DESC");
    let last: Vec<_> = rows(&db, &sql)
        .into_iter()
        .filter_map(|row| row.columns.expect("columns").pop())
        .map(|(_, value)| value)
        .collect();
    assert_eq!(last, ["D", "C", "B"].map(PropertyValue::from));
}

#[test]
fn a_second_match_continues_from_the_node_it_names() {
    let db = graph();
    // A knows B and D. B knows C. D likes B.
    let fork = "FROM person AS a MATCH (a)-[:KNOWS]->(b) MATCH (a)-[:KNOWS]->(c)";
    let sql = format!("SELECT b.name, c.name {fork} WHERE a.age = 10");
    let mut pairs: Vec<Vec<PropertyValue>> = rows(&db, &sql)
        .into_iter()
        .map(|row| {
            let columns = row.columns.expect("columns");
            columns.into_iter().map(|(_, value)| value).collect()
        })
        .collect();
    pairs.sort_by_key(|pair| format!("{pair:?}"));
    let pair = |b: &str, c: &str| vec![PropertyValue::from(b), PropertyValue::from(c)];
    assert_eq!(
        pairs,
        [
            pair("B", "B"),
            pair("B", "D"),
            pair("D", "B"),
            pair("D", "D")
        ]
    );

    let mixed = "SELECT * FROM person AS a MATCH (a)-[:KNOWS]->(b) MATCH (a)-[:KNOWS]->(c) \
                 MATCH (b)-[:LIKES]->(d) WHERE c.age = 20";
    assert_set(&db, mixed, &["B"]);

    // A clause can go back over the edge that an earlier clause crossed.
    let back = "SELECT * FROM person AS a MATCH (a)-[:KNOWS]->(b) MATCH (b)<-[:KNOWS]-(c) \
                WHERE a.age = 20";
    assert_set(&db, back, &["B"]);
}

#[test]
fn vector_ranking_reads_the_node_it_names() {
    let db = graph();
    let hop = "SELECT * FROM person AS a MATCH (a)-[:KNOWS]->(b)";
    let ranked = |clause: &str| {
        let sql = format!("{hop} {clause}");
        let params = HashMap::from([(
            "q".to_string(),
            SqlParameterValue::Embedding(Arc::from([1.0_f32, 0.0])),
        )]);
        let query = parse_sql_with_params(&sql, params).unwrap_or_else(|e| panic!("{sql}: {e}"));
        run(&db, &sql, query)
            .iter()
            .map(|row| entity_name(&row.entity))
            .collect::<Vec<_>>()
    };
    // Nearest to [1, 0]: A, D, C, B.
    assert_eq!(ranked("ORDER BY b.vec <=> $q LIMIT 3"), ["D", "C", "B"]);
    assert_eq!(ranked("ORDER BY vec <=> $q LIMIT 2"), ["D", "C"]);
    assert_eq!(ranked("ORDER BY b.vec <=> $q LIMIT 1 OFFSET 1"), ["C"]);
    // By `a`, the pair from B comes last.
    assert_eq!(ranked("ORDER BY a.vec <=> $q LIMIT 3")[2], "C");
    // `<->` ranks by distance: C 0.5, D 1.0, B 8.0. `<=>` ranks by angle: B, C, D.
    assert_eq!(ranked("ORDER BY b.at <-> $q LIMIT 3"), ["C", "D", "B"]);
    assert_eq!(ranked("ORDER BY b.at <=> $q LIMIT 3"), ["B", "C", "D"]);
    // SIMILAR_TO keeps A and D; A knows B and D.
    let mut similar = ranked("WHERE SIMILAR_TO(a.vec, $q, 0.7)");
    similar.sort_unstable();
    assert_eq!(similar, ["B", "D"]);
    assert_eq!(ranked("WHERE SIMILAR_TO(b.vec, $q, 0.7)"), ["D"]);
    assert_eq!(ranked("WHERE SIMILAR_TO(vec, $q, 0.7)"), ["D"]);
    assert_eq!(
        ranked("WHERE a.age = 20 AND SIMILAR_TO(b.vec, $q, 0.5)"),
        ["C"]
    );
    assert_eq!(
        ranked("WHERE a.age = 20 ORDER BY b.vec <=> $q LIMIT 3"),
        ["C"]
    );
}

#[test]
fn an_unknown_alias_is_refused() {
    for clause in [
        "WHERE nosuch.age = 20",
        "WHERE a.age = 10 AND nosuch.age IS NULL",
        "ORDER BY nosuch.age",
        "ORDER BY nosuch.vec <=> '[1.0, 0.0]'::vector LIMIT 2",
        "MATCH (nosuch)-[:KNOWS]->(c)",
    ] {
        assert_unknown(&format!("{HOP} {clause}"));
    }
    for projection in ["nosuch.*", "nosuch.age"] {
        assert_unknown(&format!(
            "SELECT {projection} FROM person AS a MATCH (a)-[:KNOWS]->(b)"
        ));
    }
    assert_unknown("SELECT * FROM person AS nosuch MATCH (a)-[:KNOWS]->(b)");
}

#[test]
fn a_query_that_cannot_be_placed_on_one_node_is_refused() {
    for clause in [
        "WHERE a.age = 10 OR b.age = 20",
        "WHERE NOT (a.age = 10 AND b.age = 20)",
        "WHERE a.age = 10 OR age = 20",
        // Both ends are bound, so this is a join.
        "MATCH (b)-[:KNOWS]->(a)",
    ] {
        assert_unsupported(&format!("{HOP} {clause}"));
    }
    for query in [
        "SELECT * FROM person AS a MATCH (a)-[:KNOWS]->(a)",
        // The table's label holds for `b`, but the walk starts at `a`.
        "SELECT * FROM person AS b MATCH (a)-[:KNOWS]->(b)",
        // The label would be ignored.
        "SELECT * FROM person AS a MATCH (a)-[:KNOWS]->(b:person)",
        "SELECT * FROM edges AS a MATCH (a)-[:KNOWS]->(b)",
        "SELECT COUNT(*), a.name FROM person AS a MATCH (a)-[:KNOWS]->(b)",
    ] {
        assert_unsupported(query);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Against a direct walk of the edge list: `WHERE` on both nodes, `ORDER
    /// BY` both nodes, and both nodes returned.
    #[test]
    fn a_hop_agrees_with_the_edge_list(
        ages in prop::collection::vec(0_i64..4, 2..7),
        raw_edges in prop::collection::btree_set((0_usize..7, 0_usize..7), 0..14),
        low in 0_i64..4,
        high in 0_i64..4,
    ) {
        let db = AletheiaDB::new().expect("db");
        let ids: Vec<NodeId> = ages
            .iter()
            .enumerate()
            .map(|(i, age)| {
                let props = PropertyMapBuilder::new()
                    .insert("id", i64::try_from(i).expect("small"))
                    .insert("age", *age)
                    .build();
                db.create_node("person", props).expect("node")
            })
            .collect();
        // Self-loops are left out: single-hop reads skip them (#4100).
        let edges: Vec<(usize, usize)> = raw_edges
            .into_iter()
            .map(|(a, b)| (a % ids.len(), b % ids.len()))
            .filter(|(a, b)| a != b)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        for (a, b) in &edges {
            db.create_edge(ids[*a], ids[*b], "KNOWS", PropertyMapBuilder::new().build())
                .expect("edge");
        }
        let sql = format!(
            "SELECT a.id, b.id FROM person AS a MATCH (a)-[:KNOWS]->(b) \
             WHERE a.age >= {low} AND b.age <= {high} ORDER BY b.age DESC, a.age, a.id, b.id"
        );
        let got: Vec<Vec<PropertyValue>> = rows(&db, &sql)
            .into_iter()
            .map(|row| {
                let columns: BTreeMap<_, _> = row.columns.expect("columns").into_iter().collect();
                columns.into_values().collect()
            })
            .collect();
        let mut want: Vec<(usize, usize)> = edges
            .into_iter()
            .filter(|(a, b)| ages[*a] >= low && ages[*b] <= high)
            .collect();
        want.sort_by_key(|&(a, b)| (std::cmp::Reverse(ages[b]), ages[a], a, b));
        let want: Vec<Vec<PropertyValue>> = want
            .into_iter()
            .map(|(a, b)| {
                [a, b]
                    .map(|i| PropertyValue::from(i64::try_from(i).expect("small")))
                    .to_vec()
            })
            .collect();
        prop_assert_eq!(got, want);
    }
}
