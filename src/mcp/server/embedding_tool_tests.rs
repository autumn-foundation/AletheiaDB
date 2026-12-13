//! The embedding and vector-index tools after the move to typed `run_*`
//! functions: the unavailable/precondition errors with and without the
//! `embeddings` feature, argument limits, vector-index management, and
//! wrapper parity.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;
use crate::mcp::tools::{
    CreateNodeWithEmbeddingRequest, EmbedQueryRequest, EmbedTextRequest, EnableVectorIndexRequest,
    ListVectorIndexesRequest, UpdateNodeEmbeddingRequest,
};

fn setup() -> (Arc<AletheiaDB>, AletheiaMcpServer) {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    (db, server)
}

/// Dispatch a tool by name and parse its text payload.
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

#[cfg(feature = "embeddings")]
fn message(value: &Value) -> &str {
    value["error"]["message"].as_str().unwrap_or_default()
}

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("tool output is JSON")
}

fn embed_query_req() -> EmbedQueryRequest {
    serde_json::from_value(json!({"text": "hello"})).expect("req")
}

fn embed_text_req() -> EmbedTextRequest {
    serde_json::from_value(json!({"texts": ["hello"]})).expect("req")
}

fn create_req() -> CreateNodeWithEmbeddingRequest {
    CreateNodeWithEmbeddingRequest {
        label: "Doc".into(),
        text: "body".into(),
        embedding_property: "embedding".into(),
        properties: None,
        valid_time: None,
        provenance: None,
    }
}

fn update_req(node_id: u64) -> UpdateNodeEmbeddingRequest {
    serde_json::from_value(json!({"node_id": node_id, "text": "body",
                                  "embedding_property": "embedding"}))
    .expect("req")
}

/// Every typed embedding wrapper answers exactly like its dispatched tool.
fn assert_wrappers_match_dispatch(server: &AletheiaMcpServer) -> Vec<Value> {
    let pairs = [
        (
            parse(&server.embed_query(embed_query_req())),
            "embed_query",
            serde_json::to_value(embed_query_req()).expect("ser"),
        ),
        (
            parse(&server.embed_text(embed_text_req())),
            "embed_text",
            serde_json::to_value(embed_text_req()).expect("ser"),
        ),
        (
            parse(&server.create_node_with_embedding(create_req())),
            "create_node_with_embedding",
            serde_json::to_value(create_req()).expect("ser"),
        ),
        (
            parse(&server.update_node_embedding(update_req(1))),
            "update_node_embedding",
            serde_json::to_value(update_req(1)).expect("ser"),
        ),
    ];
    pairs
        .into_iter()
        .map(|(typed, tool, args)| {
            let dispatched = err(server, tool, args);
            assert_eq!(typed, dispatched, "{tool}");
            typed
        })
        .collect()
}

#[cfg(not(feature = "embeddings"))]
#[test]
fn without_the_feature_every_embedding_tool_is_unavailable() {
    let (_db, server) = setup();
    for typed in assert_wrappers_match_dispatch(&server) {
        assert_eq!(code(&typed), "FAILED_PRECONDITION", "{typed}");
        assert_eq!(typed["error"]["details"]["feature"], "embeddings");
    }
    // Arguments are not parsed when the feature is off.
    for tool in [
        "embed_query",
        "embed_text",
        "semantic_search",
        "create_node_with_embedding",
        "update_node_embedding",
    ] {
        let v = err(&server, tool, json!({"bogus": true}));
        assert_eq!(v["error"]["details"]["available"], false, "{tool}: {v}");
    }
}

#[cfg(feature = "embeddings")]
#[test]
fn without_a_model_every_embedding_tool_needs_one() {
    let (_db, server) = setup();
    for typed in assert_wrappers_match_dispatch(&server) {
        assert_eq!(code(&typed), "FAILED_PRECONDITION", "{typed}");
        assert!(message(&typed).starts_with("No embedding model"), "{typed}");
    }
    ok(
        &server,
        "enable_vector_index",
        json!({"property_name": "embedding", "dimensions": 3}),
    );
    let v = err(
        &server,
        "semantic_search",
        json!({"property_name": "embedding", "query_text": "q"}),
    );
    assert!(message(&v).starts_with("No embedding model"), "{v}");
}

#[cfg(feature = "embeddings")]
#[test]
fn embedding_arguments_are_checked_before_the_model() {
    let (_db, server) = setup();
    let long = "x".repeat(super::MAX_EMBED_TEXT_BYTES + 1);
    let cases = [
        (
            "embed_query",
            json!({"text": long}),
            "text exceeds the maximum",
        ),
        ("embed_text", json!({"texts": []}), "texts must contain"),
        (
            "embed_text",
            json!({"texts": [long]}),
            "a text entry exceeds",
        ),
        (
            "embed_text",
            json!({"texts": ["a"], "max_chunks": 0}),
            "max_chunks must be greater than zero",
        ),
        (
            "semantic_search",
            json!({"property_name": "embedding", "query_text": long}),
            "query_text exceeds the maximum",
        ),
        (
            "semantic_search",
            json!({"property_name": "missing", "query_text": "q"}),
            "Vector index not enabled",
        ),
        (
            "create_node_with_embedding",
            json!({"label": "Doc", "text": long, "embedding_property": "e"}),
            "text exceeds the maximum",
        ),
        (
            "update_node_embedding",
            json!({"node_id": u64::MAX, "text": "a", "embedding_property": "e"}),
            "",
        ),
        ("embed_query", json!({}), "Invalid arguments: "),
    ];
    for (tool, args, prefix) in cases {
        let v = err(&server, tool, args);
        assert!(message(&v).starts_with(prefix), "{tool}: {v}");
    }
}

/// Arguments exactly at a limit are accepted, so the call reaches the
/// missing model; one past it is refused.
#[cfg(feature = "embeddings")]
#[test]
fn embedding_limits_are_inclusive() {
    let (_db, server) = setup();
    let at = "x".repeat(super::MAX_EMBED_TEXT_BYTES);
    let texts = vec!["a"; super::MAX_EMBED_TEXTS];
    let mut over = texts.clone();
    over.push("a");
    let accepted = [
        ("embed_query", json!({"text": at})),
        ("embed_text", json!({"texts": [at]})),
        ("embed_text", json!({"texts": texts})),
        ("embed_text", json!({"texts": ["a"], "max_chunks": 1})),
        (
            "create_node_with_embedding",
            json!({"label": "Doc", "text": at, "embedding_property": "e"}),
        ),
        (
            "update_node_embedding",
            json!({"node_id": 1, "text": at, "embedding_property": "e"}),
        ),
    ];
    for (tool, args) in accepted {
        let v = err(&server, tool, args);
        assert!(message(&v).starts_with("No embedding model"), "{tool}: {v}");
    }
    let v = err(&server, "embed_text", json!({"texts": over}));
    assert!(message(&v).starts_with("texts exceeds the maximum"), "{v}");
}

#[test]
fn vector_indexes_are_enabled_and_listed() {
    let (_db, server) = setup();
    let v = ok(
        &server,
        "enable_vector_index",
        json!({"property_name": "a", "dimensions": 3}),
    );
    assert_eq!(v["distance_metric"], "cosine", "{v}");
    for (property, metric) in [("b", "euclidean"), ("c", "dot"), ("d", "dot_product")] {
        let v = ok(
            &server,
            "enable_vector_index",
            json!({"property_name": property, "dimensions": 2, "distance_metric": metric}),
        );
        assert_eq!(v["distance_metric"], metric, "{v}");
    }
    let listed = ok(&server, "list_vector_indexes", json!({}));
    assert_eq!(listed["count"], 4, "{listed}");
    assert_eq!(
        parse(&server.list_vector_indexes(ListVectorIndexesRequest {})),
        listed
    );

    let v = err(
        &server,
        "enable_vector_index",
        json!({"property_name": "a", "dimensions": "three"}),
    );
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    let v = err(
        &server,
        "enable_vector_index",
        json!({"property_name": "z", "dimensions": 0}),
    );
    assert!(!code(&v).is_empty(), "{v}");

    let req: EnableVectorIndexRequest =
        serde_json::from_value(json!({"property_name": "e", "dimensions": 4})).expect("req");
    assert_eq!(parse(&server.enable_vector_index(req))["success"], true);
}
