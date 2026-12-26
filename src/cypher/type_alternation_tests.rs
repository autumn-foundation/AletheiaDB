//! `[:A|B]` follows an edge of any listed type, and `(n:A:B)` needs every
//! listed label, in single-variable queries (Issue #4120).

use std::time::Duration;

use crate::AletheiaDB;
use crate::api::transaction::WriteOps;
use crate::core::property::{PropertyMap, PropertyMapBuilder};

/// Run `cypher` and return the sorted `n` property of each row's node.
/// A null row gives `"null"`.
fn names(db: &AletheiaDB, cypher: &str) -> Vec<String> {
    let results = db
        .execute_cypher(cypher)
        .unwrap_or_else(|e| panic!("`{cypher}`: {e}"));
    let mut names: Vec<String> = results
        .map(|row| {
            let row = row.unwrap_or_else(|e| panic!("`{cypher}`: {e}"));
            row.entity.as_node().map_or_else(
                || "null".to_string(),
                |node| {
                    let name = node.properties.get("n").and_then(|v| v.as_str());
                    name.expect("node has `n`").to_string()
                },
            )
        })
        .collect();
    names.sort();
    names
}

/// The single integer column of a one-row aggregate.
fn count(db: &AletheiaDB, cypher: &str) -> i64 {
    let rows: Vec<_> = db
        .execute_cypher(cypher)
        .unwrap_or_else(|e| panic!("`{cypher}`: {e}"))
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 1, "`{cypher}`");
    let columns = rows[0].columns.as_ref().expect("aggregate columns");
    columns[0].1.as_int().expect("integer count")
}

/// `a -KNOWS-> b`, `a -LIKES-> c`, `a -HATES-> d`, `b -LIKES-> e`; all `P`.
fn graph() -> AletheiaDB {
    let db = AletheiaDB::new().unwrap();
    let id = |n: &str| {
        db.create_node("P", PropertyMapBuilder::new().insert("n", n).build())
            .unwrap()
    };
    let (a, b, c, d, e) = (id("a"), id("b"), id("c"), id("d"), id("e"));
    for (source, target, label) in [
        (a, b, "KNOWS"),
        (a, c, "LIKES"),
        (a, d, "HATES"),
        (b, e, "LIKES"),
    ] {
        db.create_edge(source, target, label, PropertyMap::new())
            .unwrap();
    }
    db
}

#[test]
fn any_listed_type_matches_in_either_order() {
    let db = graph();
    for types in ["KNOWS|LIKES", "LIKES|KNOWS", "KNOWS|LIKES|KNOWS"] {
        let from_a = format!("MATCH (x {{n: 'a'}})-[:{types}]->(y)");
        assert_eq!(names(&db, &format!("{from_a} RETURN y")), ["b", "c"]);
        assert_eq!(count(&db, &format!("{from_a} RETURN count(*)")), 2);
        assert_eq!(
            names(&db, &format!("{from_a} WHERE y.n = 'c' RETURN y")),
            ["c"]
        );
    }
}

#[test]
fn listed_order_does_not_change_a_limited_result() {
    let db = graph();
    let first = |types: &str| names(&db, &format!("MATCH (x)-[:{types}]->(y) RETURN y LIMIT 1"));
    assert_eq!(first("KNOWS|LIKES"), first("LIKES|KNOWS"));
}

#[test]
fn single_variable_and_multi_variable_queries_agree() {
    let db = graph();
    for types in ["KNOWS|LIKES", "HATES|LIKES", "NOPE|LIKES", "NOPE|NADA"] {
        let single = names(&db, &format!("MATCH (x)-[:{types}]->(y) RETURN y"));
        let multi = db
            .execute_cypher(&format!("MATCH (x)-[:{types}]->(y) RETURN x.n, y.n"))
            .unwrap()
            .count();
        assert_eq!(single.len(), multi, "{types}");
    }
}

#[test]
fn incoming_undirected_and_variable_length_hops_match_any_type() {
    let db = graph();
    assert_eq!(
        names(&db, "MATCH (x {n: 'e'})<-[:KNOWS|LIKES]-(y) RETURN y"),
        ["b"]
    );
    assert_eq!(
        names(&db, "MATCH (x {n: 'b'})-[:KNOWS|LIKES]-(y) RETURN y"),
        ["a", "e"]
    );
    // `e` needs one hop of each type.
    assert_eq!(
        names(&db, "MATCH (x {n: 'a'})-[:KNOWS|LIKES*1..2]->(y) RETURN y"),
        ["b", "c", "e"]
    );
}

#[test]
fn a_type_that_no_edge_has_adds_no_rows() {
    let db = graph();
    let nope = "NEVER_INTERNED_4120";
    assert_eq!(
        names(
            &db,
            &format!("MATCH (x {{n: 'a'}})-[:{nope}|LIKES]->(y) RETURN y")
        ),
        ["c"]
    );
    assert!(names(&db, &format!("MATCH (x)-[:{nope}|{nope}_B]->(y) RETURN y")).is_empty());
}

#[test]
fn optional_match_follows_any_type() {
    let db = graph();
    for types in ["KNOWS|LIKES", "LIKES|KNOWS"] {
        assert_eq!(
            names(
                &db,
                &format!("MATCH (x {{n: 'a'}}) OPTIONAL MATCH (x)-[:{types}]->(y) RETURN y")
            ),
            ["b", "c"]
        );
        assert_eq!(
            names(
                &db,
                &format!("MATCH (x {{n: 'c'}}) OPTIONAL MATCH (x)-[:{types}]->(y) RETURN y")
            ),
            ["null"]
        );
    }
}

#[test]
fn as_of_follows_any_type_including_since_deleted_edges() {
    let db = AletheiaDB::new().unwrap();
    let id = |n: &str| {
        db.create_node("P", PropertyMapBuilder::new().insert("n", n).build())
            .unwrap()
    };
    let (a, b, c) = (id("a"), id("b"), id("c"));
    let knows = db.create_edge(a, b, "KNOWS", PropertyMap::new()).unwrap();
    db.create_edge(a, c, "LIKES", PropertyMap::new()).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let before = crate::core::temporal::time::now().wallclock();
    std::thread::sleep(Duration::from_millis(5));
    db.write(|tx| tx.delete_edge(knows)).unwrap();

    for types in ["KNOWS|LIKES", "LIKES|KNOWS"] {
        assert_eq!(
            names(&db, &format!("MATCH (x)-[:{types}]->(y) RETURN y")),
            ["c"]
        );
        for (pattern, expected) in [
            (format!("(x)-[:{types}]->(y)"), vec!["b", "c"]),
            (format!("(x {{n: 'b'}})<-[:{types}]-(y)"), vec!["a"]),
        ] {
            let cypher = format!("MATCH {pattern} AS OF TIMESTAMP '{before}' RETURN y");
            assert_eq!(names(&db, &cypher), expected, "`{cypher}`");
        }
    }
}

#[test]
fn explain_shows_every_type() {
    let db = graph();
    let rows: Vec<_> = db
        .execute_cypher("EXPLAIN MATCH (x)-[:LIKES|KNOWS]->(y) RETURN y")
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let plan = format!("{:?}", rows[0].columns);
    assert!(plan.contains("KNOWS|LIKES"), "{plan}");
}

/// A node has one label, so two different labels match nothing.
#[test]
fn a_first_node_needs_every_listed_label() {
    let db = graph();
    db.create_node("Q", PropertyMapBuilder::new().insert("n", "q").build())
        .unwrap();
    for labels in ["P:Q", "Q:P"] {
        assert!(names(&db, &format!("MATCH (x:{labels}) RETURN x")).is_empty());
        assert_eq!(
            count(&db, &format!("MATCH (x:{labels}) RETURN count(*)")),
            0
        );
        assert!(names(&db, &format!("MATCH (x:{labels})-[:KNOWS]->(y) RETURN y")).is_empty());
        assert_eq!(
            names(&db, &format!("OPTIONAL MATCH (x:{labels}) RETURN x")),
            ["null"]
        );
    }
    assert_eq!(names(&db, "MATCH (x:Q:Q) RETURN x"), ["q"]);
}

/// Type alternation and the labels of a later node restrict a hop together.
#[test]
fn listed_types_combine_with_the_label_of_the_reached_node() {
    let db = graph();
    let id = |n: &str, label: &str| {
        db.create_node(label, PropertyMapBuilder::new().insert("n", n).build())
            .unwrap()
    };
    let (hub, p, q) = (id("hub", "Hub"), id("p", "P"), id("q", "Q"));
    db.create_edge(hub, p, "KNOWS", PropertyMap::new()).unwrap();
    db.create_edge(hub, q, "LIKES", PropertyMap::new()).unwrap();
    let from_hub = |to: &str| {
        names(
            &db,
            &format!("MATCH (h:Hub)-[:KNOWS|LIKES]->({to}) RETURN y"),
        )
    };
    assert_eq!(from_hub("y"), ["p", "q"]);
    assert_eq!(from_hub("y:Q"), ["q"]);
    assert!(from_hub("y:P:Q").is_empty());
}
