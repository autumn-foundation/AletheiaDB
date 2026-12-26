//! Warden: a large variable-length traversal depth in a reader's query must not
//! panic the query planner's cost model.
//!
//! Threat model: an attacker who holds the lowest role (`reader`) can submit a
//! read-only query through the MCP `query` tool / HTTP `POST /query` /
//! `execute_aql` / `execute_cypher` whose variable-length traversal names a
//! large finite maximum depth, e.g. `MATCH (a)-[:KNOWS*1..1000000]->(x)`. The
//! query is a read, so it passes every authorization and read-only gate and
//! reaches the planner. The planner's cost model estimates a traversal's
//! fan-out as `average_out_degree.powi(depth)`; with the default degree of 10
//! and a depth in the thousands this overflows an `f64` to `+inf`, and
//! `inf as usize` saturates to `usize::MAX`. The model then computes a memory
//! term `cardinality * size_of::<u64>()`, i.e. `usize::MAX * 8`, which panics
//! under overflow-checks (every dev/test build and any embedding built in debug)
//! and wraps to a meaningless cost in release.
//!
//! The planner is plan-structure-driven, not data-driven: the panic needs only
//! a two-node graph and the query text, so it is reachable by any reader
//! regardless of what is stored. These tests seed a tiny graph and run such a
//! query through the public read API (the exact path the `query` tool takes),
//! asserting it returns the correct single row instead of panicking.

use aletheiadb::AletheiaDB;
use aletheiadb::PropertyMapBuilder;

/// A two-node graph `a -KNOWS-> b`.
fn tiny_graph() -> AletheiaDB {
    let db = AletheiaDB::new().expect("create db");
    let a = db
        .create_node("P", PropertyMapBuilder::new().insert("name", "a").build())
        .expect("node a");
    let b = db
        .create_node("P", PropertyMapBuilder::new().insert("name", "b").build())
        .expect("node b");
    db.create_edge(a, b, "KNOWS", PropertyMapBuilder::new().build())
        .expect("edge");
    db
}

/// AQL (the language the MCP `query` tool runs by default): a large finite
/// max depth must not panic the planner.
#[test]
fn aql_large_traversal_depth_does_not_panic_the_planner() {
    let db = tiny_graph();
    let rows = db
        .execute_aql("MATCH (a)-[:KNOWS*1..1000000]->(x) RETURN x")
        .expect("plan and execute")
        .collect_all()
        .expect("collect");
    assert_eq!(
        rows.len(),
        1,
        "a->b is reachable at depth 1 within *1..1000000"
    );
}

/// A large depth combined with an ORDER BY reaches a second overflow site
/// (the sort's memory estimate reads the traversal's saturated cardinality).
#[test]
fn aql_large_traversal_depth_with_order_by_does_not_panic() {
    let db = tiny_graph();
    let rows = db
        .execute_aql("MATCH (a)-[:KNOWS*1..1000000]->(x) RETURN x ORDER BY x.name")
        .expect("plan and execute")
        .collect_all()
        .expect("collect");
    assert_eq!(rows.len(), 1);
}

/// The same query through the Cypher front end (the other language the `query`
/// tool accepts) reaches the identical planner.
#[cfg(feature = "cypher")]
#[test]
fn cypher_large_traversal_depth_does_not_panic_the_planner() {
    let db = tiny_graph();
    let rows = db
        .execute_cypher("MATCH (a)-[:KNOWS*1..1000000]->(x) RETURN x")
        .expect("plan and execute")
        .collect_all()
        .expect("collect");
    assert_eq!(rows.len(), 1);
}
