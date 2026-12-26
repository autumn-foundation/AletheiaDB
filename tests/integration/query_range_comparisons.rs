//! Range comparisons (`<`, `<=`, `>`, `>=`) in AQL and single-pattern Cypher
//! compare integers with floats numerically and strings lexicographically.
//!
//! The shared predicate evaluator only ordered Int with Int and Float with
//! Float; every other pair was false. So `n.age > 2.5` never matched an
//! integer age, and `n.name >= 'M'` never matched anything. Multi-pattern
//! Cypher already compared them. Found by battle testing.

use aletheiadb::AletheiaDB;
use aletheiadb::core::property::PropertyMapBuilder;

fn db() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    for (name, k, f) in [("Ann", 1_i64, 0.5_f64), ("Max", 3, 2.5), ("Zoe", 5, 4.5)] {
        db.create_node(
            "P",
            PropertyMapBuilder::new()
                .insert("name", name)
                .insert("k", k)
                .insert("f", f)
                .build(),
        )
        .expect("node");
    }
    db
}

fn names(rows: &[aletheiadb::query::QueryRow]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .filter_map(|r| r.as_node())
        .filter_map(|n| {
            n.properties
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .collect();
    out.sort();
    out
}

fn aql(db: &AletheiaDB, q: &str) -> Vec<String> {
    names(
        &db.execute_aql(q)
            .and_then(|r| r.collect_all())
            .unwrap_or_else(|e| panic!("{q}: {e}")),
    )
}

#[test]
fn aql_int_property_against_float_literal() {
    let db = db();
    assert_eq!(
        aql(&db, "MATCH (n:P) WHERE n.k > 2.5 RETURN n"),
        ["Max", "Zoe"]
    );
    assert_eq!(
        aql(&db, "MATCH (n:P) WHERE n.k <= 3.0 RETURN n"),
        ["Ann", "Max"]
    );
    assert_eq!(
        aql(&db, "MATCH (n:P) WHERE n.k < 0.5 RETURN n"),
        Vec::<String>::new()
    );
}

#[test]
fn aql_float_property_against_int_literal() {
    let db = db();
    assert_eq!(aql(&db, "MATCH (n:P) WHERE n.f >= 3 RETURN n"), ["Zoe"]);
    assert_eq!(aql(&db, "MATCH (n:P) WHERE n.f < 1 RETURN n"), ["Ann"]);
}

#[test]
fn aql_string_ranges() {
    let db = db();
    assert_eq!(
        aql(&db, "MATCH (n:P) WHERE n.name >= 'M' RETURN n"),
        ["Max", "Zoe"]
    );
    assert_eq!(
        aql(&db, "MATCH (n:P) WHERE n.name < 'Max' RETURN n"),
        ["Ann"]
    );
}

#[test]
fn mismatched_types_never_match() {
    let db = db();
    assert!(aql(&db, "MATCH (n:P) WHERE n.name > 1 RETURN n").is_empty());
    assert!(aql(&db, "MATCH (n:P) WHERE n.k > 'a' RETURN n").is_empty());
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_single_and_multi_pattern_agree() {
    let db = db();
    db.create_node("Q", PropertyMapBuilder::new().build())
        .expect("q");
    for (single, multi) in [
        (
            "MATCH (n:P) WHERE n.k > 2.5 RETURN n",
            "MATCH (n:P), (m:Q) WHERE n.k > 2.5 RETURN n",
        ),
        (
            "MATCH (n:P) WHERE n.name >= 'M' RETURN n",
            "MATCH (n:P), (m:Q) WHERE n.name >= 'M' RETURN n",
        ),
    ] {
        let run = |q: &str| {
            let rows = db
                .execute_cypher(q)
                .and_then(|r| r.collect_all())
                .unwrap_or_else(|e| panic!("{q}: {e}"));
            let mut out: Vec<String> = rows
                .iter()
                .filter_map(|r| {
                    r.bindings
                        .as_ref()
                        .and_then(|b| b.iter().find(|(v, _)| v == "n"))
                        .and_then(|(_, e)| e.as_node())
                        .or_else(|| r.as_node())
                })
                .filter_map(|n| {
                    n.properties
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .collect();
            out.sort();
            out
        };
        assert_eq!(run(single), ["Max", "Zoe"], "{single}");
        assert_eq!(run(single), run(multi), "{single} vs {multi}");
    }
}
