//! Cypher accepts negative number literals.
//!
//! The parser had no rule for a leading `-`, so `WHERE n.k = -1`,
//! `IN [-1, 2]`, `CREATE (n {k: -1})` and `SET n.k = -1` all failed with
//! "expected expression, found Dash". Found by
//! `tests/battle_cypher_differential.rs`.
#![cfg(feature = "cypher")]

use aletheiadb::AletheiaDB;
use aletheiadb::core::property::PropertyMapBuilder;

fn ks(db: &AletheiaDB, q: &str) -> Vec<i64> {
    let rows = db
        .execute_cypher(q)
        .and_then(|r| r.collect_all())
        .unwrap_or_else(|e| panic!("{q}: {e}"));
    let mut out: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.as_node())
        .filter_map(|n| n.properties.get("k").and_then(|v| v.as_int()))
        .collect();
    out.sort_unstable();
    out
}

fn db_with(values: &[i64]) -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    for v in values {
        db.create_node("N", PropertyMapBuilder::new().insert("k", *v).build())
            .expect("node");
    }
    db
}

#[test]
fn negative_integer_in_where() {
    let db = db_with(&[-3, -1, 0, 2]);
    assert_eq!(ks(&db, "MATCH (n:N) WHERE n.k = -1 RETURN n"), vec![-1]);
    assert_eq!(ks(&db, "MATCH (n:N) WHERE n.k < -1 RETURN n"), vec![-3]);
    assert_eq!(
        ks(&db, "MATCH (n:N) WHERE n.k IN [-3, 2] RETURN n"),
        vec![-3, 2]
    );
}

#[test]
fn extreme_and_float_negatives() {
    let db = db_with(&[i64::MIN, 5]);
    assert_eq!(
        ks(&db, "MATCH (n:N) WHERE n.k = -9223372036854775808 RETURN n"),
        vec![i64::MIN]
    );
    assert_eq!(
        ks(&db, "MATCH (n:N) WHERE n.k < -9223372036854775807 RETURN n"),
        vec![i64::MIN]
    );

    let floats = AletheiaDB::new().expect("db");
    for f in [-1.5, 0.5] {
        floats
            .create_node("F", PropertyMapBuilder::new().insert("f", f).build())
            .expect("node");
    }
    let rows = floats
        .execute_cypher("MATCH (n:F) WHERE n.f < -0.25 RETURN n")
        .and_then(|r| r.collect_all())
        .expect("float query");
    let got: Vec<f64> = rows
        .iter()
        .filter_map(|r| r.as_node())
        .filter_map(|n| n.properties.get("f").and_then(|v| v.as_float()))
        .collect();
    assert_eq!(got, vec![-1.5]);
}

#[test]
fn negative_values_in_create_and_set() {
    let db = AletheiaDB::new().expect("db");
    db.execute_cypher("CREATE (n:N {k: -7})")
        .and_then(|r| r.collect_all())
        .expect("create");
    assert_eq!(ks(&db, "MATCH (n:N) RETURN n"), vec![-7]);
    db.execute_cypher("MATCH (n:N) SET n.k = -8 RETURN n")
        .and_then(|r| r.collect_all())
        .expect("set");
    assert_eq!(ks(&db, "MATCH (n:N) RETURN n"), vec![-8]);
}

#[test]
fn relationship_dashes_still_parse() {
    let db = db_with(&[1, -1]);
    let rows = db
        .execute_cypher("MATCH (a:N)-[r]->(b:N) WHERE a.k = -1 RETURN b")
        .and_then(|r| r.collect_all())
        .expect("pattern with dashes parses");
    assert!(rows.is_empty());
}
