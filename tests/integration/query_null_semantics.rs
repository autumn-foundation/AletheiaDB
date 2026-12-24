//! `WHERE` on a missing property follows openCypher three-valued logic in
//! AQL, single-pattern Cypher and SQL.
//!
//! A missing property is null, so `n.k <> 1`, `NOT n.k = 1` and
//! `NOT n.k IN [1]` do not match a node without `k`. Before, the shared
//! evaluator was two-valued: `<>` on a missing property was true and `NOT`
//! flipped a false `=` to true, so these matched. Multi-pattern Cypher was
//! already three-valued, so the two Cypher paths disagreed. SQL `IS NULL`
//! also missed absent properties. Found by battle testing.

use aletheiadb::AletheiaDB;
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};

/// `one` has k = 1, `two` has k = 2, `none` has no k, `nil` stores k = null,
/// `text` has k = "a".
fn db() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    let rows: [(&str, Option<PropertyValue>); 5] = [
        ("one", Some(PropertyValue::Int(1))),
        ("two", Some(PropertyValue::Int(2))),
        ("none", None),
        ("nil", Some(PropertyValue::Null)),
        ("text", Some(PropertyValue::String("a".into()))),
    ];
    for (name, k) in rows {
        let mut props = PropertyMapBuilder::new().insert("name", name);
        if let Some(k) = k {
            props = props.insert("k", k);
        }
        db.create_node("p", props.build()).expect("node");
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

/// `(WHERE clause, expected names)`, written in the syntax all three
/// languages share.
const CASES: &[(&str, &[&str])] = &[
    ("n.k = 1", &["one"]),
    ("n.k <> 1", &["text", "two"]),
    ("NOT n.k = 1", &["text", "two"]),
    ("n.k IN [1]", &["one"]),
    ("NOT n.k IN [1]", &["text", "two"]),
    ("n.k > 1", &["two"]),
    ("NOT n.k > 1", &["one"]),
    ("n.k <> 1 OR n.name = 'none'", &["none", "text", "two"]),
    // `none`: null AND true is null, and NOT null is null.
    (
        "NOT (n.k = 1 AND n.name = 'none')",
        &["nil", "one", "text", "two"],
    ),
    ("n.k IS NULL", &["nil", "none"]),
    ("n.k IS NOT NULL", &["one", "text", "two"]),
];

#[test]
fn aql_missing_property_is_null() {
    let db = db();
    for (clause, expected) in CASES {
        let q = format!("MATCH (n:p) WHERE {clause} RETURN n");
        assert_eq!(aql(&db, &q), *expected, "{q}");
    }
}

#[test]
fn aql_string_ops_on_non_strings_are_null() {
    let db = db();
    assert_eq!(
        aql(&db, "MATCH (n:p) WHERE NOT n.k STARTS WITH 'a' RETURN n"),
        Vec::<String>::new()
    );
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_single_and_multi_pattern_agree_on_null() {
    let db = db();
    db.create_node("q", PropertyMapBuilder::new().build())
        .expect("q");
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
    for (clause, expected) in CASES {
        let single = format!("MATCH (n:p) WHERE {clause} RETURN n");
        let multi = format!("MATCH (n:p), (m:q) WHERE {clause} RETURN n");
        assert_eq!(run(&single), *expected, "{single}");
        assert_eq!(run(&multi), *expected, "{multi}");
    }
}

#[cfg(feature = "sql")]
#[test]
fn sql_missing_property_is_null() {
    let db = db();
    let sql_cases: &[(&str, &[&str])] = &[
        ("k = 1", &["one"]),
        ("k <> 1", &["text", "two"]),
        ("NOT k = 1", &["text", "two"]),
        ("k NOT IN (1)", &["text", "two"]),
        ("k IS NULL", &["nil", "none"]),
        ("k IS NOT NULL", &["one", "text", "two"]),
    ];
    for (clause, expected) in sql_cases {
        let q = format!("SELECT * FROM nodes WHERE {clause}");
        let query = aletheiadb::sql::parse_sql(&q).unwrap_or_else(|e| panic!("{q}: {e}"));
        let rows = db
            .execute_query(query)
            .and_then(|r| r.collect_all())
            .unwrap_or_else(|e| panic!("{q}: {e}"));
        assert_eq!(names(&rows), *expected, "{q}");
    }
}
