//! `hybrid_query` and `query` after the move to typed `run_*` functions: every
//! hybrid path (start node, AS-OF start node, traversal, vector, label scan),
//! the scope and provenance filters, the query tool's pre-execution checks,
//! and wrapper parity.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;
use crate::mcp::tools::{HybridQueryRequest, QueryRequest};

fn setup() -> (Arc<AletheiaDB>, AletheiaMcpServer) {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    (db, server)
}

fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> (Value, bool) {
    let result = server.dispatch_tool(tool, args);
    let is_error = result.is_error.unwrap_or(false);
    let text = AletheiaMcpServer::extract_text(result);
    (
        serde_json::from_str(&text).expect("tool output is JSON"),
        is_error,
    )
}

fn ok(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let (value, is_error) = call(server, tool, args);
    assert!(!is_error, "{tool}: {value}");
    value
}

fn err(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let (value, is_error) = call(server, tool, args);
    assert!(is_error, "{tool} should fail: {value}");
    value
}

fn code(value: &Value) -> &str {
    value["error"]["code"].as_str().unwrap_or_default()
}

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("tool output is JSON")
}

fn typed<T: serde::de::DeserializeOwned>(args: Value) -> T {
    serde_json::from_value(args).expect("req")
}

fn names(value: &Value) -> Vec<String> {
    let mut names: Vec<String> = value["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| {
            r["node"]["properties"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    names.sort();
    names
}

/// `a -KNOWS-> b -KNOWS-> c`, all `Person`, with a cosine index on
/// `embedding`. Only `b` has a provenance source.
fn graph() -> (AletheiaMcpServer, u64) {
    let (_db, server) = setup();
    ok(
        &server,
        "enable_vector_index",
        json!({"property_name": "embedding", "dimensions": 2}),
    );
    let mut ids = Vec::new();
    for (name, vector, provenance) in [
        ("a", json!([1.0, 0.0]), None),
        ("b", json!([0.8, 0.6]), Some(json!({"source": "crawler"}))),
        ("c", json!([0.0, 1.0]), None),
    ] {
        let mut args =
            json!({"label": "Person", "properties": {"name": name, "embedding": vector}});
        if let Some(p) = provenance {
            args["provenance"] = p;
        }
        ids.push(ok(&server, "create_node", args)["id"].as_u64().expect("id"));
    }
    for pair in ids.windows(2) {
        ok(
            &server,
            "create_edge",
            json!({"source_id": pair[0], "target_id": pair[1], "label": "KNOWS"}),
        );
    }
    (server, ids[0])
}

#[test]
fn hybrid_query_start_node_paths() {
    let (server, a) = graph();
    let only = ok(&server, "hybrid_query", json!({"start_node_id": a}));
    assert_eq!(names(&only), ["a"], "{only}");
    assert_eq!(only["results"][0]["traversal_path"], json!([a]), "{only}");
    let wrapper =
        parse(&server.hybrid_query(typed::<HybridQueryRequest>(json!({"start_node_id": a}))));
    assert_eq!(wrapper["count"], only["count"]);

    let as_of = ok(
        &server,
        "hybrid_query",
        json!({
            "start_node_id": a,
            "valid_time": "2200-01-01T00:00:00Z",
            "transaction_time": "2200-01-01T00:00:00Z",
        }),
    );
    assert_eq!(names(&as_of), ["a"], "{as_of}");
    assert!(as_of["temporal_query"].is_object(), "{as_of}");
    let before = err(
        &server,
        "hybrid_query",
        json!({
            "start_node_id": a,
            "valid_time": "1990-01-01T00:00:00Z",
            "transaction_time": "1990-01-01T00:00:00Z",
        }),
    );
    assert!(!code(&before).is_empty(), "{before}");

    // A provenance filter the start node fails yields an empty result.
    for extra in [
        json!({}),
        json!({"valid_time": "2200-01-01T00:00:00Z", "transaction_time": "2200-01-01T00:00:00Z"}),
    ] {
        let mut args = json!({"start_node_id": a, "provenance_source": "crawler"});
        for (k, v) in extra.as_object().expect("object") {
            args[k] = v.clone();
        }
        let v = ok(&server, "hybrid_query", args);
        assert_eq!(v["count"], 0, "{v}");
    }

    // An out-of-scope start node is filtered, never leaked.
    ok(&server, "create_namespace", json!({"name": "other"}));
    let v = ok(
        &server,
        "hybrid_query",
        json!({"start_node_id": a, "namespace": "other"}),
    );
    assert_eq!(v["count"], 0, "{v}");
    let v = err(
        &server,
        "hybrid_query",
        json!({"start_node_id": a, "namespace": "missing"}),
    );
    assert_eq!(code(&v), "NOT_FOUND", "{v}");
    let v = err(&server, "hybrid_query", json!({"start_node_id": u64::MAX}));
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    let v = err(&server, "hybrid_query", json!({"start_node_id": 999}));
    assert!(!code(&v).is_empty(), "{v}");
}

#[test]
fn hybrid_query_traversal_vector_and_label_paths() {
    let (server, a) = graph();
    let one = ok(
        &server,
        "hybrid_query",
        json!({"start_node_id": a, "traverse_edge": "KNOWS"}),
    );
    assert_eq!(names(&one), ["b"], "{one}");
    let two = ok(
        &server,
        "hybrid_query",
        json!({"start_node_id": a, "traverse_edge": "KNOWS", "traverse_depth": 2}),
    );
    assert!(names(&two).contains(&"c".to_owned()), "{two}");

    let vector = ok(
        &server,
        "hybrid_query",
        json!({"query_embedding": [1.0, 0.0], "top_k": 2, "limit": 1}),
    );
    assert_eq!(names(&vector), ["a"], "{vector}");
    assert_eq!(vector["vector_property"], "embedding", "{vector}");
    // An unrestricted, unfiltered search fetches only the top k.
    let all = ok(
        &server,
        "hybrid_query",
        json!({"query_embedding": [1.0, 0.0], "top_k": 1, "namespace": "all"}),
    );
    assert_eq!(names(&all), ["a"], "{all}");
    let filtered = ok(
        &server,
        "hybrid_query",
        json!({"query_embedding": [1.0, 0.0], "provenance_source": "crawler"}),
    );
    assert_eq!(names(&filtered), ["b"], "{filtered}");

    let v = err(
        &server,
        "hybrid_query",
        json!({"query_embedding": [1.0, 0.0], "vector_property": "other"}),
    );
    assert_eq!(code(&v), "FAILED_PRECONDITION", "{v}");
    let v = err(&server, "hybrid_query", json!({"query_embedding": [1.0]}));
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");

    let label = ok(&server, "hybrid_query", json!({"filter_label": "Person"}));
    assert_eq!(names(&label), ["a", "b", "c"], "{label}");
    let wrapper = parse(&server.hybrid_query(typed::<HybridQueryRequest>(
        json!({"filter_label": "Person", "namespace": "all"}),
    )));
    assert_eq!(names(&wrapper), ["a", "b", "c"], "{wrapper}");

    for (args, needle) in [
        (json!({}), "Must specify"),
        (
            json!({"filter_label": "Person", "valid_time": "x"}),
            "valid_time",
        ),
        (
            json!({"filter_label": "Person", "transaction_time": "x"}),
            "transaction_time",
        ),
        (json!({"filter_label": 3}), "Invalid arguments"),
        (
            json!({"filter_label": "Person", "provenance_source": 3}),
            "provenance_source",
        ),
        (json!({"filter_label": "Person", "namespace": []}), ""),
    ] {
        let v = err(&server, "hybrid_query", args);
        assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
        assert!(v.to_string().contains(needle), "{needle}: {v}");
    }
    let v = parse(&server.hybrid_query(typed::<HybridQueryRequest>(
        json!({"filter_label": "Person", "namespace": "missing"}),
    )));
    assert_eq!(code(&v), "NOT_FOUND", "{v}");
}

#[cfg(feature = "semantic-retrieval-fusion")]
#[test]
fn hybrid_query_fusion_on_every_path() {
    let (server, a) = graph();
    let policy = json!({"w_similarity": 1.0, "w_confidence": 0.0, "w_recency": 0.0});
    for args in [
        json!({"start_node_id": a}),
        json!({"start_node_id": a, "valid_time": "2200-01-01T00:00:00Z", "transaction_time": "2200-01-01T00:00:00Z"}),
        json!({"start_node_id": a, "traverse_edge": "KNOWS"}),
        json!({"query_embedding": [1.0, 0.0], "limit": 1}),
        json!({"filter_label": "Person"}),
    ] {
        let mut args = args;
        args["fusion_policy"] = policy.clone();
        let v = ok(&server, "hybrid_query", args);
        assert!(v["results"][0]["score_breakdown"].is_object(), "{v}");
    }
    let v = err(
        &server,
        "hybrid_query",
        json!({"filter_label": "Person", "fusion_policy": "fast"}),
    );
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");

    let (_db, euclid) = setup();
    ok(
        &euclid,
        "enable_vector_index",
        json!({"property_name": "embedding", "dimensions": 2, "distance_metric": "euclidean"}),
    );
    let v = err(
        &euclid,
        "hybrid_query",
        json!({"query_embedding": [1.0, 0.0], "fusion_policy": {}}),
    );
    assert_eq!(code(&v), "FAILED_PRECONDITION", "{v}");
}

#[test]
fn query_checks_run_before_execution() {
    let (server, _a) = graph();
    let req = |args: Value| typed::<QueryRequest>(args);

    let v = parse(&server.query(req(json!({"language": "sql", "query": "SELECT 1"}))));
    assert_eq!(v["error"]["kind"], "invalid_request", "{v}");
    let v = err(
        &server,
        "query",
        json!({"language": "cypher", "query": "MATCH (n) RETURN n", "cursor": "abc"}),
    );
    assert_eq!(v["error"]["kind"], "unsupported_construct", "{v}");
    let v = parse(&server.query(req(
        json!({"language": "cypher", "query": "CREATE (n:Person) RETURN n"}),
    )));
    assert_eq!(v["error"]["kind"], "read_only_violation", "{v}");
    let v = parse(&server.query(req(json!({
        "language": "cypher",
        "query": "MATCH (n) RETURN n",
        "limits": {"max_result_rows": 10_000_000},
    }))));
    assert_eq!(v["error"]["kind"], "invalid_params", "{v}");
    assert_eq!(v["error"]["details"]["dimension"], "result_rows", "{v}");
    let v = err(&server, "query", json!({"language": "AQL", "query": 7}));
    assert_eq!(v["error"]["language"], "aql", "{v}");
    let v = parse(&server.query(req(
        json!({"language": "cypher", "query": "MATCH (n) RETURN n", "namespace": []}),
    )));
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");

    let args = json!({
        "language": "cypher",
        "query": "MATCH (n:Person) RETURN n.name AS name ORDER BY name",
        "limit": 2,
        "namespace": "all",
    });
    let tool = ok(&server, "query", args.clone());
    assert_eq!(parse(&server.query(req(args))), tool);
}

/// The reproduction of Issue #4001: AQL answered with `b` whatever variable
/// `RETURN` named.
#[test]
fn an_aql_return_answers_with_the_variable_it_names() {
    let (_db, server) = setup();
    let create = |label: &str, name: &str| {
        ok(
            &server,
            "create_node",
            json!({"label": label, "properties": {"name": name}}),
        )["id"]
            .clone()
    };
    let a = create("A", "anchor");
    let b = create("B", "target");
    ok(
        &server,
        "create_edge",
        json!({"source_id": a, "target_id": b, "label": "E"}),
    );
    let query = |returned: &str| {
        let text = format!("MATCH (a:A)-[r:E]->(b:B) RETURN {returned}");
        ok(&server, "query", json!({"language": "aql", "query": text}))
    };

    let out = query("a");
    assert_eq!(out["rows"][0]["entity"]["id"], a, "{out}");
    let out = query("a.name");
    assert_eq!(out["rows"][0]["entity"]["id"], a, "{out}");
    assert_eq!(
        out["rows"][0]["entity"]["properties"],
        json!({"name": "anchor"})
    );
    let out = query("r");
    assert_eq!(out["rows"][0]["entity"]["type"], "edge", "{out}");
    let out = query("a, b, b.name");
    let row = &out["rows"][0];
    assert_eq!((&row["a"]["id"], &row["b"]["id"]), (&a, &b), "{out}");
    assert_eq!(row["b.name"], "target", "{out}");
}

#[test]
fn a_ranked_row_of_several_variables_keeps_its_score() {
    use crate::query::executor::{EntityResult, QueryRow};

    let (_db, server) = setup();
    let mut row = QueryRow::from_bindings(vec![("a".to_string(), EntityResult::Null)], None);
    row.score = Some(0.5);
    assert_eq!(
        server.query_row_to_json(row),
        json!({"a": null, "score": 0.5})
    );
}

#[test]
fn a_ranked_return_of_several_variables_lists_the_score_column() {
    use crate::core::property::PropertyMapBuilder;
    use crate::index::vector::{DistanceMetric, HnswConfig};

    let (db, server) = setup();
    db.vector_index("embedding")
        .hnsw(HnswConfig::new(2, DistanceMetric::Cosine))
        .enable()
        .expect("index");
    let props = PropertyMapBuilder::new()
        .insert_vector("embedding", &[1.0_f32, 0.0])
        .build();
    let a = db
        .create_node("A", PropertyMapBuilder::new().build())
        .expect("a");
    let b = db.create_node("B", props).expect("b");
    db.create_edge(a, b, "E", PropertyMapBuilder::new().build())
        .expect("edge");
    let columns = |returned: &str| {
        let text = format!(
            "MATCH (a:A)-[:E]->(b:B) RANK BY SIMILARITY TO [1.0, 0.0] TOP 5 RETURN {returned}"
        );
        let out = ok(&server, "query", json!({"language": "aql", "query": text}));
        out["columns"].to_string().matches("score").count()
    };
    assert_eq!(columns("a, b"), 1);
    assert_eq!(columns("a AS score, b"), columns("a, b"));
}

/// Two `Doc` nodes with a cosine index, for the scored Cypher `RETURN` tests.
fn scored_docs() -> AletheiaMcpServer {
    let (_db, server) = setup();
    ok(
        &server,
        "enable_vector_index",
        json!({"property_name": "embedding", "dimensions": 2}),
    );
    for (n, embedding) in [(1, [1.0, 0.0]), (2, [0.0, 1.0])] {
        ok(
            &server,
            "create_node",
            json!({"label": "Doc", "properties": {"n": n, "embedding": embedding}}),
        );
    }
    server
}

fn scored_query(server: &AletheiaMcpServer, tail: &str) -> Value {
    ok(
        server,
        "query",
        json!({
            "language": "cypher",
            "params": {"q": [1.0, 0.0]},
            "query": format!("MATCH (d:Doc) {tail}"),
        }),
    )
}

/// The reproduction of Issue #4147: the row held the score alone.
#[test]
fn a_cypher_score_alias_keeps_the_node() {
    let server = scored_docs();
    let out = scored_query(
        &server,
        "RETURN d, vector.cosine(d.embedding, $q) AS score ORDER BY score DESC",
    );
    assert_eq!(out["row_count"], 2, "{out}");
    let row = &out["rows"][0];
    assert_eq!(row["d"]["type"], "node", "{out}");
    assert_eq!(row["d"]["properties"]["n"], 1, "{out}");
    assert_eq!(row["score"], 1.0, "{out}");
    assert_eq!(out["rows"][1]["d"]["properties"]["n"], 2, "{out}");
}

/// Every item of a scored `RETURN` has one key in the row and one entry in
/// `columns` (Issue #4147).
#[test]
fn a_cypher_score_alias_answers_with_one_key_per_item() {
    let server = scored_docs();
    let score = "vector.cosine(d.embedding, $q)";
    for (tail, expected) in [
        (
            format!("RETURN d, {score} AS sim ORDER BY sim DESC LIMIT 1"),
            vec!["d", "sim"],
        ),
        (
            format!("RETURN d, {score} AS sim ORDER BY {score} DESC"),
            vec!["d", "sim"],
        ),
        (
            format!("RETURN d.n, {score} AS score ORDER BY score DESC"),
            vec!["d.n", "score"],
        ),
        (
            format!("RETURN {score} AS score, d.n AS n ORDER BY score DESC"),
            vec!["score", "n"],
        ),
        (
            format!("RETURN d.gone, {score} AS score ORDER BY score DESC"),
            vec!["d.gone", "score"],
        ),
        (
            format!("RETURN d AS doc, d AS same, {score} AS s, d.n ORDER BY s DESC"),
            vec!["doc", "same", "s", "d.n"],
        ),
        (
            format!("RETURN {score} AS score ORDER BY score DESC"),
            vec!["score"],
        ),
        (
            format!(
                "WITH d AS e RETURN e, {} AS s ORDER BY s DESC",
                score.replace("d.", "e.")
            ),
            vec!["e", "s"],
        ),
        (
            format!("RETURN d, {score} AS score, source(d) ORDER BY score DESC"),
            vec!["d", "score", "source(d)"],
        ),
    ] {
        let out = scored_query(&server, &tail);
        let columns: Vec<&str> = out["columns"]
            .as_array()
            .expect("columns")
            .iter()
            .filter_map(|column| column["name"].as_str())
            .collect();
        assert_eq!(columns, expected, "{tail}");
        let row = out["rows"][0].as_object().expect("row");
        assert_eq!(row.len(), expected.len(), "{tail}: {row:?}");
        for name in &expected {
            assert!(row.contains_key(*name), "{tail}: {row:?}");
        }
    }
    let out = scored_query(
        &server,
        &format!("RETURN d.n, d.gone, {score} AS score ORDER BY score DESC"),
    );
    assert_eq!(
        out["rows"][0],
        json!({"d.n": 1, "d.gone": null, "score": 1.0})
    );
}

/// Without an `ORDER BY` on the score, each row still has the score, and a
/// node with no vector keeps its row (Issue #4187).
#[test]
fn a_cypher_score_needs_no_order_by() {
    let server = scored_docs();
    ok(
        &server,
        "create_node",
        json!({"label": "Doc", "properties": {"n": 3}}),
    );
    let score = "vector.cosine(d.embedding, $q)";
    let first = json!({"d.n": 1, "s": 1.0});
    let second = json!({"d.n": 2, "s": 0.0});
    let no_vector = json!({"d.n": 3, "s": null});
    for (order, expected) in [
        (
            "ORDER BY d.n DESC",
            vec![no_vector.clone(), second.clone(), first.clone()],
        ),
        (
            "ORDER BY d.n, d.gone",
            vec![first, second.clone(), no_vector],
        ),
        ("ORDER BY d.n SKIP 1 LIMIT 1", vec![second]),
    ] {
        let out = scored_query(&server, &format!("RETURN d.n, {score} AS s {order}"));
        assert_eq!(out["rows"], json!(expected), "{order}");
    }

    let out = scored_query(&server, &format!("RETURN d, {score} AS s"));
    assert_eq!(out["row_count"], 3, "{out}");
    for row in out["rows"].as_array().expect("rows") {
        assert_eq!(row["d"]["type"], "node", "{out}");
        let expected = match row["d"]["properties"]["n"].as_i64() {
            Some(1) => json!(1.0),
            Some(2) => json!(0.0),
            _ => json!(null),
        };
        assert_eq!(row["s"], expected, "{out}");
    }
    let names: Vec<&str> = out["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .filter_map(|column| column["name"].as_str())
        .collect();
    assert_eq!(names, ["d", "s"]);
}
