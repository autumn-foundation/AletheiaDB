//! WHERE pushdown tests for the multi-pattern evaluator (Issue #3831).
//!
//! The matcher checks each top-level `AND` conjunct when its last variable
//! binds. These tests pin that the result rows do not change, and that a
//! selective `WHERE` keeps the intermediate bindings under the cap.

use proptest::prelude::*;

use crate::AletheiaDB;
use crate::config::{AletheiaDBConfig, HistoricalConfigBuilder, WalConfigBuilder};
use crate::core::error::{Error, QueryError};
use crate::core::property::{PropertyMapBuilder, PropertyValue};
use crate::query::executor::{EntityResult, QueryRow};
use crate::test_utils::unique_wal_dir;

/// Make a database with a binding cap of `cap`, plus three `N` nodes
/// (`name` = `N0`..`N2`). The guard keeps the WAL directory alive.
fn capped_db(cap: usize) -> (AletheiaDB, tempfile::TempDir) {
    let wal_home = unique_wal_dir();
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(wal_home.path().join("wal"))
                .build(),
        )
        .historical(
            HistoricalConfigBuilder::new()
                .max_schema_as_of_entities(cap)
                .build(),
        )
        .build();
    let db = AletheiaDB::with_unified_config(config).unwrap();
    for i in 0..3 {
        db.create_node(
            "N",
            PropertyMapBuilder::new()
                .insert("name", format!("N{i}"))
                .insert("flag", true)
                .build(),
        )
        .unwrap();
    }
    (db, wal_home)
}

fn run(db: &AletheiaDB, query: &str) -> Vec<QueryRow> {
    db.execute_cypher(query).unwrap().collect_all().unwrap()
}

fn is_cap_error(result: &crate::core::error::Result<Vec<QueryRow>>) -> bool {
    matches!(
        result,
        Err(Error::Query(QueryError::UnsupportedFeature { feature }))
            if feature.contains("intermediate")
    )
}

fn run_result(db: &AletheiaDB, query: &str) -> crate::core::error::Result<Vec<QueryRow>> {
    db.execute_cypher(query).and_then(|r| r.collect_all())
}

/// A stable identity for each row: `(variable, kind, id)` per binding.
fn row_keys(rows: &[QueryRow]) -> Vec<Vec<(String, u8, u64)>> {
    rows.iter()
        .map(|row| {
            row.bindings
                .as_ref()
                .map(|b| {
                    b.iter()
                        .map(|(name, e)| {
                            let (kind, id) = match e {
                                EntityResult::Node(n) => (0, n.id.as_u64()),
                                EntityResult::NodeId(id) => (0, id.as_u64()),
                                EntityResult::Edge(e) => (1, e.id.as_u64()),
                                EntityResult::EdgeId(id) => (1, id.as_u64()),
                                EntityResult::Null => (2, 0),
                            };
                            (name.clone(), kind, id)
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect()
}

// ---- RED: a selective WHERE must prune before the cap applies. -------------

/// 3 x 3 = 9 bindings is over the cap of 5. `a.name = 'N0'` keeps 1 x 3 = 3.
#[test]
fn selective_where_keeps_product_under_cap() {
    let (db, _guard) = capped_db(5);
    let rows = run(&db, "MATCH (a:N),(b:N) WHERE a.name = 'N0' RETURN a, b");
    assert_eq!(rows.len(), 3);
}

/// The write path (`MATCH ... WHERE ... SET`) uses the same matcher.
#[test]
fn selective_where_keeps_write_product_under_cap() {
    let (db, _guard) = capped_db(5);
    run(
        &db,
        "MATCH (a:N),(b:N) WHERE a.name = 'N0' SET b.seen = true",
    );
    let seen = db
        .scan_nodes_by_label("N")
        .filter(|id| {
            db.get_node(*id)
                .unwrap()
                .get_property("seen")
                .is_some_and(|v| *v == PropertyValue::Bool(true))
        })
        .count();
    assert_eq!(seen, 3);
}

/// A false conjunct with no variables drops every row before the product.
#[test]
fn constant_false_conjunct_returns_no_rows() {
    let (db, _guard) = capped_db(5);
    let rows = run(
        &db,
        "MATCH (a:N),(b:N) WHERE 1 = 2 AND a.name = 'N0' RETURN a, b",
    );
    assert!(rows.is_empty());
}

// ---- Characterization: behavior that must not change. ---------------------

/// A fallible conjunct (`a.flag` as a bare boolean) disables pushdown, so the
/// old post-filter (and its cap behavior) applies.
#[test]
fn fallible_conjunct_keeps_post_filter() {
    let (db, _guard) = capped_db(5);
    let result = run_result(
        &db,
        "MATCH (a:N),(b:N) WHERE a.name = 'N0' AND a.flag RETURN a, b",
    );
    assert!(is_cap_error(&result), "got {result:?}");
}

/// A non-boolean bare property still errors (pushdown is off for it).
#[test]
fn non_boolean_predicate_still_errors() {
    let (db, _guard) = capped_db(100);
    let result = run_result(
        &db,
        "MATCH (a:N),(b:N) WHERE a.name = 'N0' AND a.name RETURN a, b",
    );
    assert!(
        matches!(
            result,
            Err(Error::Query(QueryError::UnsupportedFeature { .. }))
        ),
        "got {result:?}"
    );
}

/// An unbound parameter still errors when rows exist.
#[test]
fn unbound_parameter_still_errors() {
    let (db, _guard) = capped_db(100);
    let result = run_result(&db, "MATCH (a:N),(b:N) WHERE a.name = $missing RETURN a, b");
    assert!(result.is_err(), "got {result:?}");
}

/// A top-level OR is one conjunct. It is not split.
#[test]
fn or_predicate_is_not_split() {
    let (db, _guard) = capped_db(100);
    let rows = run(
        &db,
        "MATCH (a:N),(b:N) WHERE a.name = 'N0' OR b.name = 'N1' RETURN a, b",
    );
    // a = N0 (3 rows) + b = N1 with a != N0 (2 rows).
    assert_eq!(rows.len(), 5);
}

/// A reference to a variable that the pattern does not bind still errors.
#[test]
fn unbound_variable_still_errors() {
    let (db, _guard) = capped_db(100);
    let result = run_result(&db, "MATCH (a:N),(b:N) WHERE z.name = 'N0' RETURN a, b");
    assert!(result.is_err(), "got {result:?}");
}

/// Output order is the same as without pushdown (ascending ids per pattern).
#[test]
fn pushdown_keeps_output_order() {
    let (db, _guard) = capped_db(100);
    let pushed = run(&db, "MATCH (a:N),(b:N) WHERE b.name <> 'N1' RETURN a, b");
    let post = run(
        &db,
        "MATCH (a:N),(b:N) WHERE b.name <> 'N1' AND a.flag RETURN a, b",
    );
    assert_eq!(row_keys(&pushed), row_keys(&post));
}

// ---- Differential property test: pushdown == post-filter. -----------------

#[derive(Debug, Clone)]
struct GenNode {
    label_b: bool,
    v: Option<i64>,
}

#[derive(Debug, Clone)]
struct GenEdge {
    src: usize,
    dst: usize,
    type_s: bool,
    w: Option<i64>,
}

fn gen_node() -> impl Strategy<Value = GenNode> {
    (any::<bool>(), proptest::option::of(0i64..4)).prop_map(|(label_b, v)| GenNode { label_b, v })
}

fn gen_edge(n: usize) -> impl Strategy<Value = GenEdge> {
    (0..n, 0..n, any::<bool>(), proptest::option::of(0i64..4)).prop_map(|(src, dst, type_s, w)| {
        GenEdge {
            src,
            dst,
            type_s,
            w,
        }
    })
}

fn gen_graph() -> impl Strategy<Value = (Vec<GenNode>, Vec<GenEdge>)> {
    (1usize..7).prop_flat_map(|n| {
        (
            proptest::collection::vec(gen_node(), n),
            proptest::collection::vec(gen_edge(n), 0..14),
        )
    })
}

/// One predicate leaf over the variables `a`, `b`, `c` (nodes) and `r` (edge).
fn gen_leaf() -> impl Strategy<Value = String> {
    let var = prop_oneof![Just("a"), Just("b"), Just("c")];
    let op = prop_oneof![
        Just("="),
        Just("<>"),
        Just("<"),
        Just("<="),
        Just(">"),
        Just(">=")
    ];
    prop_oneof![
        (var.clone(), op.clone(), 0i64..4).prop_map(|(v, o, k)| format!("{v}.v {o} {k}")),
        (op, 0i64..4).prop_map(|(o, k)| format!("r.w {o} {k}")),
        var.clone().prop_map(|v| format!("{v}.v IS NULL")),
        var.clone().prop_map(|v| format!("{v}.v IS NOT NULL")),
        (var.clone(), 0i64..4, 0i64..4).prop_map(|(v, x, y)| format!("{v}.v IN [{x}, {y}]")),
        (var.clone(), 0usize..7).prop_map(|(v, k)| format!("{v}.name STARTS WITH 'n{k}'")),
        (var.clone(), var).prop_map(|(x, y)| format!("{x}.v = {y}.v")),
    ]
}

fn gen_predicate() -> impl Strategy<Value = String> {
    gen_leaf().prop_recursive(3, 12, 2, |inner| {
        prop_oneof![
            (inner.clone(), inner.clone()).prop_map(|(x, y)| format!("({x}) AND ({y})")),
            (inner.clone(), inner.clone()).prop_map(|(x, y)| format!("{x} AND {y}")),
            (inner.clone(), inner.clone()).prop_map(|(x, y)| format!("({x}) OR ({y})")),
            inner.prop_map(|x| format!("NOT ({x})")),
        ]
    })
}

/// Pattern shapes. Each binds `a`, `b`, `c`, and `r`.
const SHAPES: [&str; 4] = [
    "MATCH (a)-[r:R]->(b)-[:S]->(c)",
    "MATCH (a:A)-[r]-(b), (b)-[:S]->(c)",
    "MATCH (a), (b:B)-[r:R]->(c)",
    "MATCH (a)-[r]->(b)<-[:S]-(c)",
];

fn build_graph(nodes: &[GenNode], edges: &[GenEdge]) -> AletheiaDB {
    let db = AletheiaDB::new().unwrap();
    let mut ids = Vec::with_capacity(nodes.len());
    for (i, n) in nodes.iter().enumerate() {
        let mut props = PropertyMapBuilder::new()
            .insert("name", format!("n{i}"))
            .insert("t", true);
        if let Some(v) = n.v {
            props = props.insert("v", v);
        }
        let label = if n.label_b { "B" } else { "A" };
        ids.push(db.create_node(label, props.build()).unwrap());
    }
    for e in edges {
        let mut props = PropertyMapBuilder::new();
        if let Some(w) = e.w {
            props = props.insert("w", w);
        }
        let label = if e.type_s { "S" } else { "R" };
        db.create_edge(ids[e.src], ids[e.dst], label, props.build())
            .unwrap();
    }
    db
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Pushdown gives the same rows, in the same order, as the post-filter.
    /// `AND a.t` is a fallible conjunct (always true here): it turns pushdown
    /// off, so the second query is the post-filter reference.
    #[test]
    fn pushdown_matches_post_filter(
        (nodes, edges) in gen_graph(),
        shape in 0usize..SHAPES.len(),
        predicate in gen_predicate(),
    ) {
        let db = build_graph(&nodes, &edges);
        let pattern = SHAPES[shape];
        let pushed = format!("{pattern} WHERE {predicate} RETURN a, b, c, r");
        let post = format!("{pattern} WHERE ({predicate}) AND a.t RETURN a, b, c, r");
        let pushed_rows = run_result(&db, &pushed);
        let post_rows = run_result(&db, &post);
        match (pushed_rows, post_rows) {
            (Ok(p), Ok(q)) => prop_assert_eq!(row_keys(&p), row_keys(&q)),
            (p, q) => prop_assert!(false, "query failed: {pushed}: {p:?} / {q:?}"),
        }
    }
}
