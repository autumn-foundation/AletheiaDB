//! Cypher statements across the converter, the multi-variable pattern
//! evaluator and the mutation executor (Issue #3948): what each accepts,
//! what it returns, and the message each refusal carries.

#![cfg(feature = "cypher")]

use std::collections::HashMap;

use aletheiadb::AletheiaDB;
use aletheiadb::cypher::CypherParameterValue;

/// (a:P {name:'a'})-[:R {w:1}]->(b:P {name:'b'})
fn graph() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    db.execute_cypher("CREATE (a:P {name: 'a'})-[:R {w: 1}]->(b:P {name: 'b'})")
        .expect("seed");
    db
}

fn params() -> HashMap<String, CypherParameterValue> {
    let mut p = HashMap::new();
    p.insert(
        "emb".to_string(),
        CypherParameterValue::Embedding(vec![0.1_f32, 0.2].into()),
    );
    p.insert(
        "lst".to_string(),
        CypherParameterValue::List(vec![CypherParameterValue::Int(1)]),
    );
    p.insert("nul".to_string(), CypherParameterValue::Null);
    p.insert("flag".to_string(), CypherParameterValue::Bool(true));
    p.insert("f".to_string(), CypherParameterValue::Float(1.5));
    p
}

fn count(db: &AletheiaDB, query: &str) -> usize {
    db.execute_cypher_with_params(query, params())
        .unwrap_or_else(|e| panic!("`{query}`: {e}"))
        .collect_all()
        .unwrap_or_else(|e| panic!("`{query}` rows: {e}"))
        .len()
}

fn refusal(db: &AletheiaDB, query: &str) -> String {
    match db.execute_cypher_with_params(query, params()) {
        Ok(_) => panic!("`{query}` should be refused"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn single_variable_predicates_return_the_matching_nodes() {
    let db = graph();
    for (query, rows) in [
        ("MATCH (n:P) WHERE n.name = $nul RETURN n", 0),
        ("MATCH (n:P) WHERE n.flag = $flag RETURN n", 0),
        ("MATCH (n:P) WHERE n.name IN ['a', $f] RETURN n", 1),
        (
            "MATCH (n:P) WHERE n.name = 'a' OR n.name = 'b' OR n.name = 'c' RETURN n",
            2,
        ),
        ("MATCH (n:P) WHERE true RETURN n", 2),
        ("MATCH (n:P) WHERE false RETURN n", 0),
        ("MATCH (n:P) WHERE (n.name = 'a') RETURN n", 1),
        (
            "MATCH (n:P) WHERE n.name CONTAINS 'a' AND n.name STARTS WITH 'a' \
             AND n.name ENDS WITH 'a' RETURN n",
            1,
        ),
        ("MATCH (n:P) WITH n WHERE n.name IN ['a'] RETURN n", 1),
        ("MATCH (n:P) WITH n WHERE n.name ENDS WITH 'b' RETURN n", 1),
        ("UNWIND [1, 'a', true, null, 1.5] AS x RETURN x", 5),
        ("UNWIND $lst AS x RETURN x", 1),
    ] {
        assert_eq!(count(&db, query), rows, "`{query}`");
    }
}

#[test]
fn multi_variable_patterns_bind_each_variable() {
    let db = graph();
    for (query, rows) in [
        ("MATCH (a:P)-[r:R]->(b:P) RETURN r", 1),
        ("MATCH (a:P)-[r:R]->(b:P) WHERE r.w = 1 RETURN a, b", 1),
        (
            "MATCH (a:P)-[r:R]->(b:P) RETURN a.name, b.name ORDER BY a.name SKIP 0 LIMIT 5",
            1,
        ),
        ("MATCH (a:P)-[r:R]->(b:P) RETURN DISTINCT a", 1),
        ("MATCH (a:P)-[r:R]->(b:P), (c:P) RETURN a, c", 2),
        ("MATCH (a:P)<-[:R]-(b:P) RETURN a, b", 1),
        // Undirected: the one edge matches from either end.
        ("MATCH (a:P)-[:R]-(b:P) RETURN a, b", 2),
        (
            "MATCH (a:P)-[:R]->(b:P) WHERE a.name = b.name RETURN a, b",
            0,
        ),
        (
            "MATCH (a:P)-[:R]->(b:P) WHERE NOT a.name = 'x' RETURN a, b",
            1,
        ),
        (
            "MATCH (a:P)-[:R]->(b:P) WHERE a.name IS NULL RETURN a, b",
            0,
        ),
        (
            "MATCH (a:P)-[:R]->(b:P) WHERE a.name IN ['a'] OR b.name CONTAINS 'b' \
             RETURN a.name AS x, b",
            1,
        ),
    ] {
        assert_eq!(count(&db, query), rows, "`{query}`");
    }
}

#[test]
fn unsupported_reads_are_refused_with_the_reason() {
    let db = graph();
    for (query, fragment) in [
        (
            "MATCH (n:P) WHERE n.name = $emb RETURN n",
            "embedding parameters cannot be used as predicate values",
        ),
        (
            "MATCH (n:P) WHERE n.name = $lst RETURN n",
            "list parameters cannot be used as predicate values",
        ),
        (
            "MATCH (n:P) WHERE confidence(n) = confidence(n) RETURN n",
            "comparing two provenance accessors is not supported",
        ),
        (
            "MATCH (n:P) WITH n, n RETURN n",
            "WITH projecting multiple items",
        ),
        (
            "MATCH (n:P) WITH n.name RETURN n",
            "WITH can only project a bound variable",
        ),
        (
            "MATCH (:P) WITH x RETURN x",
            "preceding clause's last node is unnamed",
        ),
        (
            "MATCH (n:P) WITH n AS m RETURN n",
            "not in scope after a WITH projection",
        ),
        (
            "MATCH (a:P)-[r:R]->(b:P) WITH a RETURN a",
            "not supported alongside multi-variable pattern binding",
        ),
        (
            "MATCH (a:P)-[:R*1..2]->(b:P) RETURN a, b",
            "variable-length relationships inside a multi-variable bound pattern",
        ),
        (
            "USE NAMESPACE '__aletheia_bad' MATCH (n:P) RETURN n",
            "engine-reserved prefix",
        ),
        (
            "USE NAMESPACE 'a', 'b' MATCH (n:P) RETURN n",
            "namespace \"a\" not found",
        ),
    ] {
        let error = refusal(&db, query);
        assert!(error.contains(fragment), "`{query}`: {error}");
    }
}

#[test]
fn mutations_apply_and_refuse_what_the_model_cannot_hold() {
    let db = graph();
    count(&db, "MATCH (n:P) SET n.age = 3");
    assert_eq!(count(&db, "MATCH (n:P) WHERE n.age = 3 RETURN n"), 2);

    // MERGE creates once, then matches.
    for _ in 0..2 {
        count(
            &db,
            "MERGE (n:P {name: 'z'}) ON CREATE SET n.c = 1 ON MATCH SET n.m = 1",
        );
    }
    assert_eq!(count(&db, "MATCH (n:P) WHERE n.name = 'z' RETURN n"), 1);
    assert_eq!(count(&db, "MATCH (n:P) WHERE n.m = 1 RETURN n"), 1);

    count(&db, "CREATE (a:P {name: 'c'})<-[:R]-(b:P {name: 'd'})");
    assert_eq!(
        count(&db, "MATCH (a:P)<-[:R]-(b:P) WHERE a.name = 'c' RETURN b"),
        1
    );
    count(&db, "CREATE (n:P {name: 'e'})-[:R]->(n)");
    assert_eq!(
        count(&db, "MATCH (a:P)-[:R]->(b:P) WHERE a.name = 'e' RETURN b"),
        1
    );
    count(
        &db,
        "MATCH (a:P {name: 'b'}), (b:P {name: 'z'}) CREATE (a)-[:S]->(b)",
    );
    assert_eq!(count(&db, "MATCH (a:P)-[:S]->(b:P) RETURN a, b"), 1);

    for (query, fragment) in [
        ("CREATE (n)", "CREATE requires exactly one label"),
        (
            "CREATE (a:P)-[:R]-(b:P)",
            "CREATE requires a directed relationship",
        ),
        (
            "CREATE (a:P)-[r]->(b:P)",
            "CREATE requires exactly one relationship type",
        ),
        ("MATCH (n:P) SET n:Q", "label assignment"),
        (
            "MATCH (n:P) SET m.x = 1",
            "SET references unbound variable 'm'",
        ),
        ("MATCH (n:P {name: 'a'}) DELETE n", "use DETACH DELETE"),
    ] {
        let error = refusal(&db, query);
        assert!(error.contains(fragment), "`{query}`: {error}");
    }

    count(&db, "MATCH ()-[r:S]->() DELETE r");
    assert_eq!(count(&db, "MATCH (a:P)-[:S]->(b:P) RETURN a, b"), 0);
    count(&db, "MATCH (n:P {name: 'a'}) DETACH DELETE n");
    assert_eq!(count(&db, "MATCH (n:P) WHERE n.name = 'a' RETURN n"), 0);
}

/// Inline relationship properties constrain the edge, not the node the
/// traversal reaches. Before the fix the single-entity pipeline filtered the
/// target node, so this returned `d` (whose own `w` is 1) instead of `b`.
#[test]
fn inline_relationship_properties_filter_the_edge() {
    let db = graph();
    db.execute_cypher("CREATE (c:P {name: 'c'})-[:R {w: 2}]->(d:P {name: 'd', w: 1})")
        .expect("seed");
    for query in [
        "MATCH (n:P)-[r:R {w: 1}]->(m:P) RETURN m",
        "MATCH (n:P)-[:R {w: 1}]->(m:P) RETURN m",
        "MATCH (n:P)-[r:R]->(m:P) WHERE r.w = 1 RETURN m",
    ] {
        let rows = db
            .execute_cypher(query)
            .expect("query")
            .collect_all()
            .expect("rows");
        let names: Vec<String> = rows
            .iter()
            .filter_map(|row| {
                let (_, value) = row.bindings.as_ref()?.iter().find(|(v, _)| v == "m")?;
                match value {
                    aletheiadb::query::executor::EntityResult::Node(n) => n
                        .get_property("name")
                        .and_then(|v| v.as_str().map(str::to_owned)),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(names, ["b"], "`{query}`");
    }
}

/// A write statement's RETURN hands back the entities it bound, and refuses
/// projections the mutation executor cannot produce.
#[test]
fn write_statements_return_bound_entities_and_refuse_the_rest() {
    let db = graph();
    assert_eq!(count(&db, "CREATE (n:P {name: 'r1'}) RETURN n"), 1);
    assert_eq!(count(&db, "CREATE (n:P {name: 'r2'}) RETURN n AS made"), 1);
    assert_eq!(count(&db, "CREATE (n:P {name: 'r3'}) RETURN *"), 1);
    assert_eq!(count(&db, "MATCH (n:P) WHERE n.name = 'r3' RETURN n"), 1);

    // SET on a relationship updates the edge, not its endpoints.
    count(&db, "MATCH (a:P)-[r:R]->(b:P) SET r.w = 5");
    assert_eq!(
        count(&db, "MATCH (a:P)-[r:R]->(b:P) WHERE r.w = 5 RETURN b"),
        1
    );
    assert_eq!(count(&db, "MATCH (n:P) WHERE n.w = 5 RETURN n"), 0);

    for (query, fragment) in [
        (
            "CREATE (n:P {name: 'x'}) RETURN n.name",
            "RETURN after a write supports only bound variables",
        ),
        (
            "CREATE (n:P {name: 'x'}) RETURN n LIMIT 1",
            "DISTINCT / ORDER BY / SKIP / LIMIT are not supported",
        ),
        (
            "MATCH (a:P)-[r:R]->(b:P) CREATE (r)-[:S]->(b)",
            "is bound to a relationship and cannot be used as a node",
        ),
        (
            "MATCH (a:P {name: 'a'}) CREATE (a:Q)-[:S]->(b:P)",
            "cannot re-declare labels or properties",
        ),
        (
            "MATCH (n:P) DELETE m",
            "DELETE references unbound variable 'm'",
        ),
    ] {
        let error = refusal(&db, query);
        assert!(error.contains(fragment), "`{query}`: {error}");
    }
    // A refused statement writes nothing.
    assert_eq!(count(&db, "MATCH (n:P) WHERE n.name = 'x' RETURN n"), 0);

    // Naming the same relationship twice deletes it once.
    count(&db, "MATCH (a:P)-[r:R]->(b:P) DELETE r, r");
    assert_eq!(count(&db, "MATCH (a:P)-[r:R]->(b:P) RETURN b"), 0);
}
