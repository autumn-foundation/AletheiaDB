use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::super::MatchKind;
use super::*;
use crate::AletheiaDB;
use crate::core::property::{PropertyMap, PropertyMapBuilder};
use crate::cypher::ast::CypherStatement;
use crate::cypher::parser::CypherParser;

/// `P` node `i` works at `C` node `i % 10`, and knows the next `P`. The `C`
/// nodes have ids 0 to 9, a number `v`, a string `s`, and `half` in two values.
fn graph(people: usize) -> (AletheiaDB, Vec<NodeId>) {
    let db = AletheiaDB::new().expect("db");
    let companies: Vec<NodeId> = (0..10_i64)
        .map(|i| {
            let props = PropertyMapBuilder::new()
                .insert("v", i)
                .insert("s", format!("c{i}"))
                .insert("half", format!("h{}", i % 2))
                .build();
            db.create_node("C", props).expect("node")
        })
        .collect();
    let people: Vec<NodeId> = (0..people)
        .map(|i| {
            let props = PropertyMapBuilder::new()
                .insert("email", format!("p{i}"))
                .build();
            db.create_node("P", props).expect("node")
        })
        .collect();
    for (i, person) in people.iter().enumerate() {
        let next = people[(i + 1) % people.len()];
        for (to, label) in [(companies[i % 10], "WORKS_AT"), (next, "KNOWS")] {
            db.create_edge(*person, to, label, PropertyMap::new())
                .expect("edge");
        }
    }
    db.property_index("C", "s").enable().expect("index");
    db.property_index("C", "half").enable().expect("index");
    (db, people)
}

/// What the walk gives for the first pattern of `query`, against `first_rows`
/// first nodes.
fn walk(
    db: &AletheiaDB,
    query: &str,
    first_rows: usize,
    deadline: Option<Instant>,
) -> Result<Option<Vec<NodeId>>, CypherError> {
    let Ok(CypherStatement::Match {
        pattern,
        where_clause,
        ..
    }) = CypherParser::parse(query)
    else {
        panic!("not a MATCH statement: {query}");
    };
    let params = HashMap::new();
    MultiEval::new(
        db,
        &params,
        &pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        deadline,
    )?
    .start_from_a_later_node(&pattern[0], first_rows)
}

fn start(db: &AletheiaDB, query: &str) -> Option<Vec<NodeId>> {
    walk(db, query, 100, None).expect("no deadline")
}

fn every_tenth(people: &[NodeId], from: usize) -> Option<Vec<NodeId>> {
    Some(people.iter().skip(from).step_by(10).copied().collect())
}

#[test]
fn the_walk_finds_the_first_nodes_and_no_others() {
    let (db, people) = graph(100);
    for query in [
        "MATCH (a:P)-[:WORKS_AT]->(c:C) WHERE c.s = 'c3' RETURN a, c",
        "MATCH (a:P)-[:WORKS_AT]->(c:C {s: 'c3'}) RETURN a, c",
        "MATCH (a:P)-[:WORKS_AT]->(c:C) WHERE c.s IN ['c3', 'none'] RETURN a, c",
        "MATCH (a:P)-[:WORKS_AT]->(c:C) WHERE c.half = 'h1' AND c.s = 'c3' RETURN a, c",
        "MATCH (a:P)-[:WORKS_AT]->(c:C) WHERE c.s = 'c3' AND c.s IN ['c3', 'c4'] RETURN a, c",
        "MATCH (a)-[]-(c:C {s: 'c3'}) RETURN a, c",
    ] {
        assert_eq!(start(&db, query), every_tenth(&people, 3), "{query}");
    }
    let two_hops = "MATCH (a:P)-[:KNOWS]->(b:P)-[:WORKS_AT]->(c:C {s: 'c3'}) RETURN a, c";
    assert_eq!(start(&db, two_hops), every_tenth(&people, 2));
    let against = "MATCH (a:P)<-[:KNOWS]-(b:P)-[:WORKS_AT]->(c:C {s: 'c3'}) RETURN a, c";
    assert_eq!(start(&db, against), every_tenth(&people, 4));
    let no_company = "MATCH (a:P)-[:WORKS_AT]->(c:C {s: 'none'}) RETURN a, c";
    assert_eq!(start(&db, no_company), Some(Vec::new()));
}

#[test]
fn the_smallest_later_node_is_the_start_of_the_walk() {
    let (db, people) = graph(100);
    db.property_index("P", "email").enable().expect("index");
    // One person against ten: two hops to `b` are not in the way.
    let query = "MATCH (c:C)<-[:WORKS_AT]-(a:P)-[:KNOWS]->(b:P {email: 'p5'}) \
                 WHERE a.email IN ['p1', 'p2'] RETURN c, a, b";
    let company = db.get_edge(db.get_outgoing_edges(people[4])[0]).expect("e");
    assert_eq!(start(&db, query), Some(vec![company.target]));
    // The nearer node wins a tie.
    let company = db.get_edge(db.get_outgoing_edges(people[1])[0]).expect("e");
    for far in ["b.email = 'p9'", "b.email IN ['p9']"] {
        let tie = format!(
            "MATCH (c:C)<-[:WORKS_AT]-(a:P {{email: 'p1'}})-[:KNOWS]->(b:P) \
             WHERE {far} RETURN c, a, b"
        );
        assert_eq!(start(&db, &tie), Some(vec![company.target]), "{far}");
    }
}

#[test]
fn an_ordered_index_starts_the_walk_from_a_number_or_a_range() {
    let (db, people) = graph(100);
    let number = "MATCH (a:P)-[:WORKS_AT]->(c:C) WHERE c.v = 3.0 RETURN a, c";
    let range = "MATCH (a:P)-[:WORKS_AT]->(c:C) WHERE c.v > 2 AND c.v < 4 RETURN a, c";
    assert_eq!(start(&db, number), None, "no index");
    let index = db.property_index("C", "v").ordered();
    index.enable().expect("index");
    assert_eq!(start(&db, number), every_tenth(&people, 3));
    assert_eq!(start(&db, range), every_tenth(&people, 3));
}

#[test]
fn without_a_selective_index_the_matcher_reads_the_first_nodes() {
    let (db, _) = graph(100);
    for query in [
        "MATCH (a:P)-[:WORKS_AT]->(c:C) RETURN a, c",
        "MATCH (a:P)-[:WORKS_AT]->(c:C) WHERE c.v = 3 RETURN a, c",
        "MATCH (a:P)-[:WORKS_AT]->(c {s: 'c3'}) RETURN a, c",
        "MATCH (a:P)-[:WORKS_AT]->(c:C) WHERE c.s = 'c3' OR a.email = 'p1' RETURN a, c",
        // `a.email` is no predicate: the full `WHERE` runs after the match, and
        // it must fail on the same rows.
        "MATCH (a:P)-[:WORKS_AT]->(c:C) WHERE c.s = 'c3' AND a.email RETURN a, c",
        "MATCH (a:P)-[:WORKS_AT*1..2]->(c:C {s: 'c3'}) RETURN a, c",
    ] {
        assert_eq!(start(&db, query), None, "{query}");
    }
}

#[test]
fn a_walk_over_the_budget_gives_up() {
    let (db, people) = graph(100);
    // One company and its ten edges, against a quarter of the first nodes.
    let query = "MATCH (a:P)-[:WORKS_AT]->(c:C {s: 'c3'}) RETURN a, c";
    let at = |first_rows| walk(&db, query, first_rows, None).expect("no deadline");
    assert_eq!(at(44), every_tenth(&people, 3));
    assert_eq!(at(43), None);
    assert_eq!(at(3), None);
    assert_eq!(at(0), None);
    // Five companies: the index is not read for a budget of four.
    let half = "MATCH (a:P)-[:WORKS_AT]->(c:C {half: 'h1'}) RETURN a, c";
    assert_eq!(walk(&db, half, 16, None).expect("no deadline"), None);
    // The five companies alone use up a budget of five.
    let no_edges = "MATCH (a:P)<-[:HIRED]-(c:C {half: 'h1'}) RETURN a, c";
    let at = |first_rows| walk(&db, no_edges, first_rows, None).expect("no deadline");
    assert_eq!(at(20), Some(Vec::new()));
    assert_eq!(at(19), None);
}

#[test]
fn a_scan_reads_the_rarest_label() {
    let (db, _) = graph(100);
    let rows = |labels: &[&str]| {
        let query = format!("MATCH (a{})-[]->(b) RETURN a, b", labels.concat());
        let Ok(CypherStatement::Match { pattern, .. }) = CypherParser::parse(&query) else {
            panic!("not a MATCH statement: {query}");
        };
        let params = HashMap::new();
        let eval =
            MultiEval::new(&db, &params, &pattern, None, MatchKind::Read, None).expect("plans");
        let Some(CypherPatternElement::Node(first)) = pattern[0].elements.first() else {
            panic!("starts with a node");
        };
        eval.scanned_rows(first)
    };
    assert_eq!(rows(&[]), 110);
    assert_eq!(rows(&[":P"]), 100);
    assert_eq!(rows(&[":P", ":C"]), 10);
    assert_eq!(rows(&[":Never"]), 0);
}

#[test]
fn a_passed_deadline_stops_the_walk() {
    let (db, _) = graph(100);
    let query = "MATCH (a:P)-[:WORKS_AT]->(c:C {s: 'c3'}) RETURN a, c";
    let past = Instant::now() - Duration::from_millis(1);
    match walk(&db, query, 100, Some(past)) {
        Err(CypherError::ResourceExhausted { dimension, .. }) => {
            assert_eq!(dimension, "wall_clock_timeout");
        }
        other => panic!("expected a wall-clock breach, got {other:?}"),
    }
    assert_eq!(db.query_limit_counters().wall_clock_timeout, 1);
}
