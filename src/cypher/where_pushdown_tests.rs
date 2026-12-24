//! WHERE pushdown tests for the multi-pattern evaluator (Issue #3831).
//!
//! The matcher checks each top-level `AND` conjunct when it binds the last
//! variable of that conjunct. These tests make sure that the result rows and
//! errors do not change. They also make sure that a selective `WHERE` keeps the
//! bindings below the cap.

use std::collections::HashMap;

use proptest::prelude::*;

use crate::AletheiaDB;
use crate::config::{AletheiaDBConfig, HistoricalConfigBuilder, WalConfigBuilder};
use crate::core::error::{Error, QueryError, Result};
use crate::core::property::{PropertyMapBuilder, PropertyValue};
use crate::cypher::CypherParameterValue;
use crate::query::executor::{EntityResult, QueryRow};
use crate::test_utils::unique_wal_dir;

/// Make a database with a binding cap of `cap` and three `N` nodes (`name` is
/// `N0`, `N1`, `N2`). One `N0 -[:R]-> M` edge goes to an `M` node with `k = 1`.
/// The returned guard keeps the WAL directory until you drop it.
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
    let mut first = None;
    for i in 0..3 {
        let id = db
            .create_node(
                "N",
                PropertyMapBuilder::new()
                    .insert("name", format!("N{i}"))
                    .insert("flag", true)
                    .build(),
            )
            .unwrap();
        first.get_or_insert(id);
    }
    let m = db
        .create_node("M", PropertyMapBuilder::new().insert("k", 1i64).build())
        .unwrap();
    db.create_edge(first.unwrap(), m, "R", PropertyMapBuilder::new().build())
        .unwrap();
    (db, wal_home)
}

/// Run a query and collect its rows. Panic on an error.
fn run(db: &AletheiaDB, query: &str) -> Vec<QueryRow> {
    db.execute_cypher(query).unwrap().collect_all().unwrap()
}

/// Run a query and collect its rows, or return the error.
fn run_result(db: &AletheiaDB, query: &str) -> Result<Vec<QueryRow>> {
    db.execute_cypher(query).and_then(|r| r.collect_all())
}

/// Whether `result` is the intermediate-binding cap error.
fn is_cap_error(result: &Result<Vec<QueryRow>>) -> bool {
    matches!(
        result,
        Err(Error::Query(QueryError::UnsupportedFeature { feature }))
            if feature.contains("intermediate")
    )
}

/// Whether `result` is an unbound-parameter error for `name`.
fn is_unbound_param(result: &Result<Vec<QueryRow>>, name: &str) -> bool {
    matches!(
        result,
        Err(Error::Query(QueryError::InvalidParameter { reason, .. }))
            if reason.contains(&format!("unbound parameter: ${name}"))
    )
}

/// The `name` values of the `N` nodes whose `seen` is `true`, sorted.
fn seen_names(db: &AletheiaDB) -> Vec<String> {
    let mut names: Vec<String> = db
        .scan_nodes_by_label("N")
        .filter_map(|id| {
            let node = db.get_node(id).unwrap();
            let seen = node
                .get_property("seen")
                .is_some_and(|v| *v == PropertyValue::Bool(true));
            match node.get_property("name") {
                Some(PropertyValue::String(s)) if seen => Some(s.to_string()),
                _ => None,
            }
        })
        .collect();
    names.sort();
    names
}

/// A stable identity for each row: `(variable, kind, id)` for each binding.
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

// ---- A selective WHERE must remove rows before the cap check. --------------

/// 3 x 3 = 9 bindings is more than the cap of 5. `a.name = 'N0'` keeps 3.
#[test]
fn selective_where_keeps_product_under_cap() {
    let (db, _guard) = capped_db(5);
    let rows = run(&db, "MATCH (a:N),(b:N) WHERE a.name = 'N0' RETURN a, b");
    assert_eq!(rows.len(), 3);
}

/// The write path (`MATCH ... WHERE ... SET`) uses the same matcher. Only the
/// rows that pass the filter get the write.
#[test]
fn selective_where_keeps_write_product_under_cap() {
    let (db, _guard) = capped_db(5);
    run(
        &db,
        "MATCH (a:N),(b:N) WHERE a.name = 'N0' SET a.seen = true",
    );
    assert_eq!(seen_names(&db), vec!["N0"]);
    run(
        &db,
        "MATCH (a:N),(b:N) WHERE a.name = 'N0' SET b.seen = true",
    );
    assert_eq!(seen_names(&db), vec!["N0", "N1", "N2"]);
}

/// A fallible `WHERE` on the write path still gets the cap error.
#[test]
fn fallible_where_on_write_path_keeps_cap_error() {
    let (db, _guard) = capped_db(5);
    let result = run_result(
        &db,
        "MATCH (a:N),(b:N) WHERE a.name = 'N0' AND a.flag SET b.seen = true",
    );
    assert!(is_cap_error(&result), "got {result:?}");
    assert!(seen_names(&db).is_empty());
}

/// A false conjunct with no variables removes all rows before the product.
#[test]
fn constant_false_conjunct_returns_no_rows() {
    let (db, _guard) = capped_db(5);
    let rows = run(
        &db,
        "MATCH (a:N),(b:N) WHERE 1 = 2 AND a.name = 'N0' RETURN a, b",
    );
    assert!(rows.is_empty());
}

// ---- Behavior that must not change. ---------------------------------------

/// A fallible conjunct (`a.flag`, a bare boolean) disables pushdown. The
/// post-filter and its cap behavior then apply.
#[test]
fn fallible_conjunct_disables_pushdown() {
    let (db, _guard) = capped_db(5);
    let result = run_result(
        &db,
        "MATCH (a:N),(b:N) WHERE a.name = 'N0' AND a.flag RETURN a, b",
    );
    assert!(is_cap_error(&result), "got {result:?}");
}

/// A non-boolean bare property still causes an error. No row passes the first
/// conjunct, so this also makes sure that pruning does not hide the error.
#[test]
fn non_boolean_predicate_still_causes_error() {
    let (db, _guard) = capped_db(100);
    let result = run_result(
        &db,
        "MATCH (a:N),(b:N) WHERE a.name = 'N9' AND a.name RETURN a, b",
    );
    assert!(
        matches!(
            &result,
            Err(Error::Query(QueryError::UnsupportedFeature { feature }))
                if feature.contains("not a boolean predicate")
        ),
        "got {result:?}"
    );
}

/// A top-level OR is one conjunct. The matcher does not split it.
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

/// A reference to a variable that the pattern does not bind still causes an
/// error, also when another conjunct removes all rows.
#[test]
fn unbound_variable_still_causes_error() {
    let (db, _guard) = capped_db(100);
    for query in [
        "MATCH (a:N),(b:N) WHERE z.name = 'N0' RETURN a, b",
        "MATCH (a:N),(b:N) WHERE a.name = 'N9' AND z.name = 'N0' RETURN a, b",
    ] {
        let result = run_result(&db, query);
        assert!(
            format!("{result:?}").contains("unbound variable 'z'"),
            "{query}: got {result:?}"
        );
    }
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

/// The first-node candidates are filtered before they are sorted. The rows
/// still come in ascending first-node id order. 96 nodes spread over several
/// `DashMap` shards, so the storage iteration order is not the id order.
#[test]
fn pruned_first_node_memo_keeps_ascending_id_order() {
    let db = AletheiaDB::new().unwrap();
    let target = db
        .create_node("M", PropertyMapBuilder::new().build())
        .unwrap();
    let mut expected = Vec::new();
    for i in 0..96i64 {
        let id = db
            .create_node("N", PropertyMapBuilder::new().insert("k", i % 3).build())
            .unwrap();
        db.create_edge(id, target, "R", PropertyMapBuilder::new().build())
            .unwrap();
        if i % 3 == 1 {
            expected.push(id.as_u64());
        }
    }
    let rows = run(&db, "MATCH (a:N)-[:R]->(b:M) WHERE a.k = 1 RETURN a, b");
    let got: Vec<u64> = row_keys(&rows)
        .iter()
        .filter_map(|row| row.iter().find(|(name, _, _)| name == "a").map(|k| k.2))
        .collect();
    assert_eq!(got, expected);
}

// ---- Unbound parameters always cause an error, before the match. ----------

/// Each query has an unbound `$missing`. Before this change, some of them
/// returned no rows, because no candidate reached the check. Now the check runs
/// before the match, as in the single-entity pipeline.
#[test]
fn unbound_parameter_always_causes_error() {
    let (db, _guard) = capped_db(100);
    for query in [
        // In WHERE, with rows.
        "MATCH (a:N),(b:N) WHERE a.name = $missing RETURN a, b",
        // In WHERE, after another conjunct removes all rows.
        "MATCH (a:N),(b:N) WHERE a.name = 'N9' AND b.name = $missing RETURN a, b",
        // In WHERE, with no candidates at all.
        "MATCH (a:Absent),(b:N) WHERE a.name = $missing RETURN a, b",
        // In a pattern, after WHERE removes the branch.
        "MATCH (a:N)-[:R]->(b {k: $missing}), (c) WHERE a.name = 'zzz' RETURN a, b, c",
        "MATCH (a:N)-[r:R {w: $missing}]->(b), (c) WHERE a.name = 'zzz' RETURN a, b, c",
        // In a pattern whose first variable an earlier pattern binds.
        "MATCH (a:N), (a {k: $missing})-[:R]->(b) RETURN a, b",
        // In a pattern, with a false constant conjunct.
        "MATCH (a {k: $missing}), (c) WHERE 1 = 2 RETURN a, c",
    ] {
        let result = run_result(&db, query);
        assert!(
            is_unbound_param(&result, "missing"),
            "{query}: got {result:?}"
        );
    }
}

/// The write path checks its parameters before the match too.
#[test]
fn unbound_parameter_on_write_path_causes_error() {
    let (db, _guard) = capped_db(100);
    let result = run_result(
        &db,
        "MATCH (a:N),(b:N) WHERE a.name = 'N9' AND b.name = $missing SET b.seen = true",
    );
    assert!(is_unbound_param(&result, "missing"), "got {result:?}");
    assert!(seen_names(&db).is_empty());
}

// ---- Differential property test: pushdown == post-filter. -----------------

/// A generated node: label `B` (else `A`) and an optional `v`.
#[derive(Debug, Clone)]
struct GenNode {
    label_b: bool,
    v: Option<i64>,
}

/// A generated edge: endpoints, type `S` (else `R`), and an optional `w`.
#[derive(Debug, Clone)]
struct GenEdge {
    src: usize,
    dst: usize,
    type_s: bool,
    w: Option<i64>,
}

/// Generate one node.
fn gen_node() -> impl Strategy<Value = GenNode> {
    (any::<bool>(), proptest::option::of(0i64..4)).prop_map(|(label_b, v)| GenNode { label_b, v })
}

/// Generate one edge between nodes `0..n`. Self-loops can occur.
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

/// Generate a graph with 1 to 6 nodes and up to 14 edges.
fn gen_graph() -> impl Strategy<Value = (Vec<GenNode>, Vec<GenEdge>)> {
    (1usize..7).prop_flat_map(|n| {
        (
            proptest::collection::vec(gen_node(), n),
            proptest::collection::vec(gen_edge(n), 0..14),
        )
    })
}

/// One predicate leaf over the nodes `a`, `b`, `c`, the edge `r`, and the bound
/// parameter `$p`.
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
        (op.clone(), 0i64..4).prop_map(|(o, k)| format!("r.w {o} {k}")),
        (op.clone(), 0i64..4).prop_map(|(o, k)| format!("{k} {o} r.w")),
        (var.clone(), op).prop_map(|(v, o)| format!("{v}.v {o} $p")),
        var.clone().prop_map(|v| format!("{v}.v IS NULL")),
        var.clone().prop_map(|v| format!("{v}.v IS NOT NULL")),
        Just("r.w IS NULL".to_string()),
        (var.clone(), 0i64..4, 0i64..4).prop_map(|(v, x, y)| format!("{v}.v IN [{x}, {y}]")),
        (var.clone(), 0i64..4).prop_map(|(v, x)| format!("{v}.v IN [{x}, null]")),
        (0i64..4).prop_map(|x| format!("r.w IN [{x}, 2]")),
        (var.clone(), 0usize..7).prop_map(|(v, k)| format!("{v}.name STARTS WITH 'n{k}'")),
        (var.clone(), 0usize..7).prop_map(|(v, k)| format!("{v}.name ENDS WITH '{k}'")),
        var.clone().prop_map(|v| format!("{v}.name CONTAINS 'n'")),
        (var.clone(), 0usize..7).prop_map(|(v, k)| format!("{v}.name = 'n{k}'")),
        (var.clone(), 0usize..7, 0usize..7)
            .prop_map(|(v, j, k)| format!("{v}.name IN ['n{j}', 'n{k}']")),
        Just("r.type = 'R'".to_string()),
        (var.clone(), var.clone()).prop_map(|(x, y)| format!("{x}.v = {y}.v")),
        var.prop_map(|v| format!("{v}.v = r.w")),
        prop_oneof![
            Just("1 = 1"),
            Just("1 = 2"),
            Just("true"),
            Just("false"),
            Just("$p = 1")
        ]
        .prop_map(str::to_string),
    ]
}

/// A predicate tree of leaves with `AND`, `OR`, `NOT`, and parentheses.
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
const SHAPES: [&str; 7] = [
    "MATCH (a)-[r:R]->(b)-[:S]->(c)",
    "MATCH (a:A)-[r]-(b), (b)-[:S]->(c)",
    "MATCH (a), (b:B)-[r:R]->(c)",
    "MATCH (a)-[r]->(b)<-[:S]-(c)",
    // A repeated variable in one pattern (a cycle).
    "MATCH (a)-[r]->(b)-[]->(a), (c)",
    // An anonymous node.
    "MATCH (a)-[r]->()<-[:S]-(c), (b:B)",
    // Inline properties and a labeled re-anchor.
    "MATCH (a {v: 1})-[r]->(b), (b:B)-[]->(c {v: $p})",
];

/// Build a graph in a new database. Then compact the adjacency, so that both
/// queries read the same adjacency order.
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
    db.compact_adjacency();
    db
}

/// Run `query` with `$p` bound to `p`.
fn run_with_p(db: &AletheiaDB, query: &str, p: i64) -> Result<Vec<QueryRow>> {
    let params = HashMap::from([("p".to_string(), CypherParameterValue::Int(p))]);
    db.execute_cypher_with_params(query, params)
        .and_then(|r| r.collect_all())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Pushdown gives the same rows, in the same order, as the post-filter.
    /// `AND a.t` is a fallible conjunct that is always true here. It disables
    /// pushdown, so the second query is the post-filter reference.
    #[test]
    fn pushdown_matches_post_filter(
        (nodes, edges) in gen_graph(),
        shape in 0usize..SHAPES.len(),
        predicate in gen_predicate(),
        p in 0i64..4,
    ) {
        let db = build_graph(&nodes, &edges);
        let pattern = SHAPES[shape];
        let pushed = format!("{pattern} WHERE {predicate} RETURN a, b, c, r");
        let post = format!("{pattern} WHERE ({predicate}) AND a.t RETURN a, b, c, r");
        match (run_with_p(&db, &pushed, p), run_with_p(&db, &post, p)) {
            (Ok(x), Ok(y)) => prop_assert_eq!(row_keys(&x), row_keys(&y)),
            (x, y) => prop_assert!(false, "query failed: {pushed}: {x:?} / {y:?}"),
        }
    }
}
