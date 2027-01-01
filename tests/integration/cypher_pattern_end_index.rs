//! The Cypher side of `pattern_end_index`: a pattern with several variables has
//! its own matcher. That matcher can also start from the index of a later node,
//! and the rows, their order and the errors must stay the same. Each test runs a
//! query without the index, adds the index to the same database, and runs it again.

use aletheiadb::AletheiaDB;
use proptest::prelude::*;

use crate::pattern_end_index::{build, employers, entity_text, graph};

/// Statements that name `v` of a node after the first one, and some that must
/// keep the scan of the first node.
fn queries(limit: usize) -> Vec<String> {
    let patterns = [
        "(a:P)-[:WORKS_AT]->(b:C)",
        "(a:P)<-[r:KNOWS]-(b:C)",
        "(a:P)-[:KNOWS]-(b:P)",
        "(a)-[:KNOWS]->(b:P)",
        "(a:P)-[]->(b:P)",
        "(a:P)-[:KNOWS|WORKS_AT]->(b:C)",
        "(a:P)-[:KNOWS]->(b)",
        "(a:P)-[:NEVER]->(b:C)",
        "(a:Never)-[:KNOWS]->(b:C)",
        "(a:P)-[:KNOWS]->(x:P)-[:WORKS_AT]->(b:C)",
        "(a:P)-[:KNOWS]-(x)-[:KNOWS]-(b:P)",
        "(a:P)-[:KNOWS]->(b:P)-[:WORKS_AT]->(x:C)",
        "(a:P)-[:KNOWS]->(b:P)-[:KNOWS]->(a)",
        // The second pattern starts at a new node, at a bound one, and ends at one.
        "(b:P)-[:KNOWS]->(x), (a:P)-[:WORKS_AT]->(b)",
        "(a:P)-[:KNOWS]->(x:C), (a)-[:WORKS_AT]->(b:C)",
        "(b:C {g: 1}), (a:P)-[:KNOWS]->(b)",
    ];
    let filters = [
        "b.v = 1",
        "b.v = 2.0",
        "b.v = 'a'",
        "b.v = 9",
        "b.v = null",
        "b.v IS NULL",
        "b.v IN [1, 'a', null]",
        "b.v = 1 OR b.v = 3",
        "NOT b.v = 1",
        "b.v > 1 AND b.g = 1",
        "b.v = 'a' AND a.g = 0",
        "b.v = 'a' AND a.v = 'a'",
        "b.v = 'a' AND a.g = b.g",
        "a.v = 'a'",
        // `a.g` is no predicate, so this fails when it reaches a row.
        "b.v = 'a' AND a.g",
    ];
    let mut queries = Vec::new();
    for pattern in patterns {
        for filter in filters {
            let start = format!("MATCH {pattern} WHERE {filter} RETURN");
            queries.push(format!("{start} a, b"));
            queries.push(format!("{start} a.g, b.v LIMIT {limit}"));
            queries.push(format!("{start} a.g, b.g ORDER BY a.g DESC LIMIT {limit}"));
        }
        queries.push(format!(
            "MATCH {pattern} WHERE b.v = 'a' RETURN DISTINCT a.g, b.g"
        ));
    }
    for value in ["'a'", "1", "2.0", "null", "'z'"] {
        queries.push(format!(
            "MATCH (a:P)-[:KNOWS]->(b:P {{v: {value}}}) RETURN a, b"
        ));
        queries.push(format!(
            "MATCH (a:P)-[:KNOWS]->(b:P {{v: {value}}}) WHERE a.g RETURN a, b"
        ));
        queries.push(format!(
            "MATCH (a:P)-[:KNOWS]->(:P {{v: {value}}})<-[:KNOWS]-(b) RETURN a, b"
        ));
    }
    queries
}

/// The rows in the order of the result, or the text of the error.
fn rows(db: &AletheiaDB, query: &str) -> Result<Vec<String>, String> {
    let rows = db
        .execute_cypher(query)
        .and_then(|rows| rows.collect_all())
        .map_err(|e| e.to_string())?;
    let line = |row: &aletheiadb::query::QueryRow| {
        let bound: Vec<String> = row
            .bindings
            .iter()
            .flatten()
            .map(|(name, entity)| format!("{name}={}", entity_text(entity)))
            .collect();
        format!("{} {bound:?} {:?}", entity_text(&row.entity), row.columns)
    };
    Ok(rows.iter().map(line).collect())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(60))]

    #[test]
    fn an_index_on_a_later_node_does_not_change_the_cypher_rows(
        graph in graph(),
        ordered in any::<bool>(),
        limit in 0usize..4,
    ) {
        let db = build(&graph);
        let queries = queries(limit);
        let plain: Vec<_> = queries.iter().map(|query| rows(&db, query)).collect();
        for label in ["P", "C"] {
            let index = db.property_index(label, "v");
            if ordered { index.ordered() } else { index }.enable().expect("index");
        }
        for (query, before) in queries.iter().zip(plain) {
            prop_assert_eq!(before, rows(&db, query), "{}", query);
        }
    }
}

/// `SET` and `DELETE` read their rows with the same matcher.
#[test]
fn a_write_through_a_later_node_changes_the_same_nodes() {
    let (db, _) = employers();
    db.execute_cypher("MATCH (a:P)-[:WORKS_AT]->(b:C) WHERE b.v = 7 SET a.seen = 7")
        .and_then(|rows| rows.collect_all())
        .expect("SET");
    let seen = |filter: &str| {
        let query = format!("MATCH (a:P)-[:WORKS_AT]->(b:C) WHERE {filter} RETURN a.seen, b.v");
        rows(&db, &query).expect("rows").len()
    };
    assert_eq!(seen("a.seen = 7"), 8);
    assert_eq!(seen("a.seen = 7 AND b.v = 7"), 8);
    assert_eq!(seen("a.seen IS NULL"), 192);
}
