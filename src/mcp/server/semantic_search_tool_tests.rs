//! The six semantic-search tools after the move to typed `run_*` functions:
//! argument errors keep their code, message and order, and the shared
//! vector-index precondition answers the same way for every tool.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;

/// An id above `MAX_VALID_ID`, which `NodeId::new` refuses.
const BAD_ID: u64 = u64::MAX;

const MISSING_INDEX: &str =
    "Vector index not enabled for property 'nowhere'. Use enable_vector_index first.";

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

fn err(server: &AletheiaMcpServer, tool: &str, args: &Value) -> Value {
    let (value, is_error) = call(server, tool, args.clone());
    assert!(is_error, "{tool} {args} should fail: {value}");
    value
}

fn assert_error(server: &AletheiaMcpServer, tool: &str, args: &Value, code: &str, text: &str) {
    let value = err(server, tool, args);
    assert_eq!(value["error"]["code"], code, "{tool} {args}: {value}");
    let message = value["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(text),
        "{tool} {args}: expected {text:?} in {message:?}"
    );
}

/// A server with a 2-dimensional `embedding` index and two linked nodes.
fn server() -> (AletheiaMcpServer, u64, u64) {
    let server = AletheiaMcpServer::new(Arc::new(AletheiaDB::new().expect("db init")));
    ok(
        &server,
        "enable_vector_index",
        json!({"property_name": "embedding", "dimensions": 2, "distance_metric": "cosine"}),
    );
    let node = |vector: [f32; 2]| {
        ok(
            &server,
            "create_node",
            json!({"label": "Doc", "properties": {"embedding": vector}}),
        )["id"]
            .as_u64()
            .expect("node id")
    };
    let a = node([1.0, 0.0]);
    let b = node([0.0, 1.0]);
    ok(
        &server,
        "create_edge",
        json!({"source_id": a, "target_id": b, "label": "NEXT"}),
    );
    (server, a, b)
}

/// Valid arguments for each tool against `server()`'s nodes.
fn valid_args(a: u64, b: u64) -> [(&'static str, Value); 6] {
    [
        (
            "semantic_path",
            json!({"start": a, "end": b, "property_name": "embedding"}),
        ),
        (
            "concept_analogy",
            json!({"a": a, "b": b, "c": a, "property_name": "embedding"}),
        ),
        (
            "concept_mean",
            json!({"nodes": [a, b], "property_name": "embedding"}),
        ),
        (
            "find_duplicate_candidates",
            json!({"node_id": a, "property_name": "embedding"}),
        ),
        (
            "semantic_horizon",
            json!({"seed": a, "property_name": "embedding", "threshold": 0.5}),
        ),
        (
            "context_aspects",
            json!({"node_id": a, "property_name": "embedding"}),
        ),
    ]
}

fn with(args: &Value, key: &str, value: Value) -> Value {
    let mut args = args.clone();
    args[key] = value;
    args
}

#[test]
fn every_tool_succeeds_with_valid_arguments() {
    let (server, a, b) = server();
    for (tool, args) in valid_args(a, b) {
        ok(&server, tool, args);
    }
}

#[test]
fn every_tool_reports_a_parse_error() {
    let (server, a, b) = server();
    for (tool, args) in valid_args(a, b) {
        let args = with(&args, "property_name", json!(7));
        assert_error(
            &server,
            tool,
            &args,
            "INVALID_ARGUMENT",
            "Invalid arguments:",
        );
    }
}

#[test]
fn every_tool_needs_a_vector_index_on_the_property() {
    let (server, a, b) = server();
    for (tool, args) in valid_args(a, b) {
        let args = with(&args, "property_name", json!("nowhere"));
        assert_error(&server, tool, &args, "FAILED_PRECONDITION", MISSING_INDEX);
    }
}

#[test]
fn every_node_id_argument_is_checked_before_the_index() {
    let (server, a, b) = server();
    let cases = [
        ("semantic_path", "start"),
        ("semantic_path", "end"),
        ("concept_analogy", "a"),
        ("concept_analogy", "b"),
        ("concept_analogy", "c"),
        ("find_duplicate_candidates", "node_id"),
        ("semantic_horizon", "seed"),
        ("context_aspects", "node_id"),
    ];
    let valid = valid_args(a, b);
    for (tool, key) in cases {
        let (_, args) = valid
            .iter()
            .find(|(name, _)| *name == tool)
            .expect("tool has valid args");
        let args = with(
            &with(args, key, json!(BAD_ID)),
            "property_name",
            json!("nowhere"),
        );
        let value = err(&server, tool, &args);
        assert_eq!(
            value["error"]["code"], "INVALID_ARGUMENT",
            "{tool}.{key}: {value}"
        );
    }

    let args = json!({"nodes": [a, BAD_ID], "property_name": "nowhere"});
    let value = err(&server, "concept_mean", &args);
    assert_eq!(value["error"]["code"], "INVALID_ARGUMENT", "{value}");
}

#[test]
fn concept_mean_checks_the_node_count_first() {
    let (server, _, _) = server();
    let too_many: Vec<u64> = vec![BAD_ID; super::MAX_RESULT_LIMIT + 1];
    let args = json!({"nodes": too_many, "property_name": "nowhere"});
    assert_error(
        &server,
        "concept_mean",
        &args,
        "INVALID_ARGUMENT",
        &format!(
            "Too many nodes ({}); at most {} are accepted.",
            super::MAX_RESULT_LIMIT + 1,
            super::MAX_RESULT_LIMIT
        ),
    );
}

#[test]
fn horizon_checks_the_threshold_before_the_index() {
    let (server, a, _) = server();
    let args = json!({"seed": a, "property_name": "nowhere", "threshold": 1.5});
    assert_error(
        &server,
        "semantic_horizon",
        &args,
        "INVALID_ARGUMENT",
        "threshold must be in [0, 1] (got 1.5).",
    );
}

#[test]
fn duplicates_check_the_index_before_the_threshold() {
    let (server, a, _) = server();
    let args = json!({"node_id": a, "property_name": "nowhere", "threshold": 1.5});
    assert_error(
        &server,
        "find_duplicate_candidates",
        &args,
        "FAILED_PRECONDITION",
        MISSING_INDEX,
    );
    let args = with(&args, "property_name", json!("embedding"));
    assert_error(
        &server,
        "find_duplicate_candidates",
        &args,
        "INVALID_ARGUMENT",
        "threshold must be in [0, 1] (got 1.5).",
    );
}

#[test]
fn an_unknown_node_is_a_database_error() {
    let (server, a, _) = server();
    for (tool, args) in [
        (
            "concept_analogy",
            json!({"a": a, "b": 9_999, "c": a, "property_name": "embedding"}),
        ),
        (
            "concept_mean",
            json!({"nodes": [9_999], "property_name": "embedding"}),
        ),
        (
            "semantic_horizon",
            json!({"seed": 9_999, "property_name": "embedding", "threshold": 0.5}),
        ),
    ] {
        let value = err(&server, tool, &args);
        assert!(value["error"]["code"].is_string(), "{tool}: {value}");
    }
}
