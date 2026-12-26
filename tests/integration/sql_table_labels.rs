//! Issue #4176: a SQL table name keeps the case of the label it reads.

#![cfg(feature = "sql")]

use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::sql::parse_sql;
use aletheiadb::{AletheiaDB, query::executor::EntityResult};

/// One node per label, named after the label, with the same vector, and one
/// `KNOWS` edge from `Person` to `person`.
fn graph() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .expect("vector index");
    let node = |label: &str| {
        let props = PropertyMapBuilder::new()
            .insert("name", label)
            .insert_vector("vec", &[1.0, 0.0])
            .build();
        db.create_node(label, props).expect("node")
    };
    let upper = node("Person");
    let lower = node("person");
    node("Order Line");
    node("It's");
    node("a\"b");
    db.create_edge(upper, lower, "KNOWS", PropertyMapBuilder::new().build())
        .expect("edge");
    db
}

const ALL: [&str; 5] = ["It's", "Order Line", "Person", "a\"b", "person"];

fn assert_names(db: &AletheiaDB, sql: &str, want: &[&str]) {
    let query = parse_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let nodes = db
        .execute_query(query)
        .and_then(|rows| rows.collect_nodes())
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut names: Vec<_> = nodes
        .iter()
        .map(|node| {
            let name = node.properties.get("name").and_then(|v| v.as_str());
            name.expect("name").to_string()
        })
        .collect();
    names.sort();
    assert_eq!(names, want, "{sql}");
}

#[test]
fn a_table_name_reads_the_label_of_the_same_case() {
    let db = graph();
    for (table, want) in [
        ("Person", &["Person"][..]),
        ("person", &["person"]),
        ("PERSON", &[]),
        (r#""Person""#, &["Person"]),
        (r#""person""#, &["person"]),
        (r#""Order Line""#, &["Order Line"]),
        (r#""a""b""#, &["a\"b"]),
    ] {
        assert_names(&db, &format!("SELECT * FROM {table}"), want);
    }
    assert_names(
        &db,
        "SELECT * FROM Person WHERE SIMILAR_TO(vec, '[1.0, 0.0]'::vector, 0.5)",
        &["Person"],
    );
}

#[test]
fn reserved_tables_do_not_depend_on_case() {
    let db = graph();
    for table in ["nodes", "NODES", "Nodes", r#""nodes""#] {
        assert_names(&db, &format!("SELECT * FROM {table}"), &ALL);
    }
    for table in ["edges", "EDGES", r#""edges""#] {
        let sql = format!("SELECT * FROM {table}");
        let rows = db
            .execute_query(parse_sql(&sql).expect(&sql))
            .and_then(|rows| rows.collect_all())
            .expect(&sql);
        assert!(
            matches!(rows.as_slice(), [row] if matches!(row.entity, EntityResult::Edge(_))),
            "{sql}: {rows:?}"
        );
        let hop = format!("{sql} MATCH (a)-[:KNOWS]->(b)");
        assert!(parse_sql(&hop).is_err(), "{hop}");
    }
}

#[test]
fn a_match_starts_at_the_label_of_the_same_case() {
    let db = graph();
    for (from, want) in [
        ("Person AS a", &["person"][..]),
        (r#""Person" AS a"#, &["person"]),
        ("person AS a", &[]),
    ] {
        let sql = format!("SELECT * FROM {from} MATCH (a)-[:KNOWS]->(b)");
        assert_names(&db, &sql, want);
    }
    // Without an alias, the table name is the first node.
    let sql = r#"SELECT * FROM "Person" MATCH (n)-[:KNOWS]->(m) WHERE Person.name = 'Person'"#;
    assert_names(&db, sql, &["person"]);
}

#[test]
fn knn_reads_the_label_of_the_same_case() {
    let db = graph();
    for (label, want) in [
        ("Person", &["Person"][..]),
        ("person", &["person"]),
        ("PERSON", &[]),
        ("Order Line", &["Order Line"]),
        ("It''s", &["It's"]),
        ("a\"b", &["a\"b"]),
        ("nodes", &ALL),
    ] {
        let sql = format!("SELECT * FROM KNN('{label}', 'vec', '[1.0, 0.0]'::vector, 10)");
        assert_names(&db, &sql, want);
        let filtered = format!("{sql} WHERE SIMILAR_TO(vec, '[1.0, 0.0]'::vector, 0.5)");
        assert_names(&db, &filtered, want);
    }
}
