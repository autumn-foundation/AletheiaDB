//! Runs every statement of `docs/guides/sql-queries.md`.

#![cfg(feature = "sql")]

use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::query::executor::QueryRow;
use aletheiadb::sql::{SqlParameterValue, parse_sql, parse_sql_with_params};
use aletheiadb::{AletheiaDB, Result};

const GUIDE: &str = include_str!("../../docs/guides/sql-queries.md");

/// The statements of the guide's `sql` blocks, one for each line.
fn statements() -> Vec<&'static str> {
    GUIDE
        .split("```sql\n")
        .skip(1)
        .filter_map(|rest| rest.split("```").next())
        .flat_map(str::lines)
        .collect()
}

/// Alice(30) -> Bob(25) -> Carol(35), and one `Order Line`.
fn graph() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    db.vector_index("embedding")
        .hnsw(HnswConfig::new(2, DistanceMetric::Cosine))
        .enable()
        .expect("vector index");
    let person = |name: &str, age: i64, embedding: [f32; 2]| {
        let props = PropertyMapBuilder::new()
            .insert("name", name)
            .insert("age", age)
            .insert_vector("embedding", &embedding)
            .build();
        db.create_node("Person", props).expect("person")
    };
    let alice = person("Alice", 30, [1.0, 0.0]);
    let bob = person("Bob", 25, [0.9, 0.1]);
    let carol = person("Carol", 35, [0.0, 1.0]);
    for (from, to) in [(alice, bob), (bob, carol)] {
        db.create_edge(from, to, "KNOWS", PropertyMapBuilder::new().build())
            .expect("edge");
    }
    db.create_node("Order Line", PropertyMapBuilder::new().build())
        .expect("order line");
    db
}

fn rows(db: &AletheiaDB, sql: &str) -> Result<Vec<QueryRow>> {
    let query = parse_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    db.execute_query(query)?.collect_all()
}

#[test]
fn every_statement_of_the_guide_runs() {
    let db = graph();
    let statements = statements();
    assert!(statements.len() >= 15, "found only {statements:?}");
    for sql in statements {
        let found = rows(&db, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        // The data is newer than the past times that the guide names.
        let past = sql.contains("_TIME ");
        assert_eq!(found.is_empty(), past, "{sql}: {found:?}");
    }
}

#[test]
fn a_system_time_range_is_refused_when_it_runs() {
    let sql = "SELECT * FROM Person FOR SYSTEM_TIME BETWEEN TIMESTAMP '2024-01-01' \
               AND TIMESTAMP '2024-12-31'";
    assert!(rows(&graph(), sql).is_err());
}

#[test]
fn the_guide_binds_a_vector_parameter() {
    let params = [(
        "query".to_string(),
        SqlParameterValue::Embedding(vec![0.0_f32, 1.0].into()),
    )]
    .into();
    let query = parse_sql_with_params(
        "SELECT * FROM Person ORDER BY embedding <=> $query LIMIT 10",
        params,
    )
    .expect("query");
    let found = graph()
        .execute_query(query)
        .and_then(|rows| rows.collect_all())
        .expect("rows");
    assert_eq!(found.len(), 3);
}
