use super::super::MatchKind;
use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::cypher::ast::CypherStatement;
use crate::cypher::parser::CypherParser;
use crate::db::AletheiaDB;
use std::collections::HashMap;

const PEOPLE: usize = 1_000;

/// `PEOPLE` people, each with an edge to one of 100 companies. Only the people
/// 400 and 900 work at the company `rare`. All of them have the team `t`.
fn people() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    db.property_index("Company", "name")
        .enable()
        .expect("index");
    db.property_index("Person", "team").enable().expect("index");
    let named = |name: String| PropertyMapBuilder::new().insert("name", name).build();
    let companies: Vec<NodeId> = (0..100)
        .map(|i| {
            db.create_node("Company", named(format!("C{i}")))
                .expect("node")
        })
        .collect();
    let rare = db
        .create_node("Company", named("rare".into()))
        .expect("node");
    for i in 0..PEOPLE {
        let props = PropertyMapBuilder::new()
            .insert("name", format!("P{i}"))
            .insert("team", "t")
            .build();
        let person = db.create_node("Person", props).expect("node");
        let company = if i == 400 || i == 900 {
            rare
        } else {
            companies[i % 100]
        };
        db.create_edge(
            person,
            company,
            "WORKS_AT",
            PropertyMapBuilder::new().build(),
        )
        .expect("edge");
    }
    db
}

/// How many first nodes the match reads until they run out.
fn first_nodes_read(db: &AletheiaDB, query: &str) -> usize {
    let statement = CypherParser::parse(query).expect("parses");
    let CypherStatement::Match {
        pattern,
        where_clause,
        ..
    } = &statement
    else {
        panic!("{query} is not a MATCH");
    };
    let params = HashMap::new();
    let eval = MultiEval::new(
        db,
        &params,
        pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        None,
    )
    .expect("plans");
    let Some(CypherPatternElement::Node(first)) = pattern[0].elements.first() else {
        panic!("{query} does not start with a node");
    };
    let mut source = eval.first_nodes(&pattern[0], first);
    let mut read = 0;
    while eval.first_node(&mut source, read).expect("reads").is_some() {
        read += 1;
    }
    assert!(
        source.nodes.windows(2).all(|w| w[0].id < w[1].id),
        "{query}"
    );
    read
}

/// After the first page, the match reads only the people that the index of the
/// company leads to. This holds for a scan and for an index on the person.
#[test]
fn the_index_of_a_later_node_gives_the_rest_of_the_first_nodes() {
    let db = people();
    for person in ["(p:Person)", "(p:Person {team: 't'})"] {
        let rare = format!("MATCH {person}-[:WORKS_AT]->(c:Company {{name: 'rare'}}) RETURN p, c");
        assert_eq!(first_nodes_read(&db, &rare), FIRST_PAGE + 2, "{person}");
        let any = format!("MATCH {person}-[:WORKS_AT]->(c:Company) RETURN p, c");
        assert_eq!(first_nodes_read(&db, &any), PEOPLE, "{person}");
    }
}

/// Each page is the slice of the full match, also where the index of a later
/// node gives the rest of the first nodes.
#[test]
fn a_limited_match_from_a_later_node_returns_the_same_rows() {
    let db = people();
    let _hold = db.current.hold_adjacency_maintenance();
    let rows = |query: &str| -> Vec<String> {
        db.execute_cypher(query)
            .and_then(|r| r.collect_all())
            .unwrap_or_else(|e| panic!("{query}: {e}"))
            .iter()
            .map(|row| format!("{row:?}"))
            .collect()
    };
    for (statement, total) in [
        (
            "MATCH (p:Person)-[:WORKS_AT]->(c:Company {name: 'rare'}) RETURN p, c",
            2,
        ),
        (
            "MATCH (p:Person {team: 't'})-[:WORKS_AT]->(c:Company {name: 'rare'}) RETURN p, c",
            2,
        ),
        (
            "MATCH (p:Person)-[:WORKS_AT]->(c:Company {name: 'C7'}) RETURN p, c",
            10,
        ),
        (
            "MATCH (p:Person {team: 't'})-[:WORKS_AT]->(c) RETURN p, c",
            PEOPLE,
        ),
    ] {
        let full = rows(statement);
        assert_eq!(full.len(), total, "{statement}");
        for (skip, limit) in [(0, 1), (1, 1), (0, 5), (2, 20), (255, 3), (998, 5)] {
            let want: Vec<String> = full.iter().skip(skip).take(limit).cloned().collect();
            let page = format!("{statement} SKIP {skip} LIMIT {limit}");
            assert_eq!(rows(&page), want, "{page}");
        }
    }
}
