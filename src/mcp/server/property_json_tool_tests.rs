//! MCP writes refuse JSON objects in property values (Issue #3978).
//!
//! Before the fix, the MCP converter dropped an object value and an object
//! array element, and the write reported success.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::core::PropertyMap;
use crate::core::id::NodeId;
use crate::db::AletheiaDB;

fn setup() -> (Arc<AletheiaDB>, AletheiaMcpServer) {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    (db, server)
}

/// Dispatches a tool and parses its text payload.
fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> (Value, bool) {
    let result = server.dispatch_tool(tool, args);
    let is_error = result.is_error.unwrap_or(false);
    let text = AletheiaMcpServer::extract_text(result);
    (
        serde_json::from_str(&text).expect("tool output is JSON"),
        is_error,
    )
}

fn node(db: &AletheiaDB) -> NodeId {
    db.create_node("Doc", PropertyMap::default())
        .expect("create node")
}

/// Asserts an `INVALID_ARGUMENT` that names the property key.
fn assert_refused(value: &Value, is_error: bool, key: &str) {
    assert!(is_error, "expected an error: {value}");
    let error = &value["error"];
    assert_eq!(error["code"], "INVALID_ARGUMENT", "{value}");
    assert_eq!(error["retriable"], false, "{value}");
    assert_eq!(error["details"]["field"], "properties", "{value}");
    assert_eq!(error["details"]["key"], key, "{value}");
    let message = error["message"].as_str().unwrap_or_default();
    assert!(message.contains(&format!("'{key}'")), "{message}");
}

/// Two bad keys: map order picks the one the error names, so this test checks
/// only the code.
#[test]
fn create_node_with_the_issue_payload_is_refused_and_stores_nothing() {
    let (db, server) = setup();
    let (value, is_error) = call(
        &server,
        "create_node",
        json!({"label": "Doc", "properties": {"meta": {"lang": "en"}, "tags": [1, {"x": 1}]}}),
    );
    assert!(is_error, "{value}");
    assert_eq!(value["error"]["code"], "INVALID_ARGUMENT", "{value}");
    assert_eq!(db.node_count(), 0);
}

#[test]
fn create_node_names_the_object_key() {
    let (db, server) = setup();
    let (value, is_error) = call(
        &server,
        "create_node",
        json!({"label": "Doc", "properties": {"meta": {"lang": "en"}}}),
    );
    assert_refused(&value, is_error, "meta");
    assert_eq!(db.node_count(), 0);
}

#[test]
fn create_node_refuses_an_object_inside_an_array() {
    let (db, server) = setup();
    for tags in [json!([1, {"x": 1}]), json!([{"x": 1}])] {
        let (value, is_error) = call(
            &server,
            "create_node",
            json!({"label": "Doc", "properties": {"tags": tags}}),
        );
        assert_refused(&value, is_error, "tags");
    }
    assert_eq!(db.node_count(), 0);
}

#[test]
fn create_node_keeps_scalars_and_arrays() {
    let (_db, server) = setup();
    let props = json!({"s": "x", "i": 1, "b": true, "n": null, "mixed": [1, "a"], "empty": []});
    let (value, is_error) = call(
        &server,
        "create_node",
        json!({"label": "Doc", "properties": props}),
    );
    assert!(!is_error, "{value}");
    for key in ["s", "i", "b", "n", "mixed", "empty"] {
        assert_eq!(value["properties"][key], props[key], "{key}: {value}");
    }
}

#[test]
fn update_node_is_refused_and_keeps_the_old_value() {
    let (_db, server) = setup();
    let (value, is_error) = call(
        &server,
        "create_node",
        json!({"label": "Doc", "properties": {"keep": 1}}),
    );
    assert!(!is_error, "{value}");
    let id = value["id"].as_u64().expect("node id");
    let (value, is_error) = call(
        &server,
        "update_node",
        json!({"node_id": id, "properties": {"meta": "old"}}),
    );
    assert!(!is_error, "{value}");

    let (value, is_error) = call(
        &server,
        "update_node",
        json!({"node_id": id, "properties": {"meta": {"lang": "en"}}}),
    );
    assert_refused(&value, is_error, "meta");

    let (value, is_error) = call(&server, "get_node", json!({"node_id": id}));
    assert!(!is_error, "{value}");
    assert_eq!(value["properties"]["meta"], "old", "{value}");
    assert_eq!(
        value["properties"]["keep"], 1,
        "update_node merges: {value}"
    );
}

#[test]
fn create_edge_and_update_edge_are_refused() {
    let (db, server) = setup();
    let (a, b) = (node(&db).as_u64(), node(&db).as_u64());
    let (value, is_error) = call(
        &server,
        "create_edge",
        json!({"source_id": a, "target_id": b, "label": "R",
               "properties": {"src": {"url": "u"}}}),
    );
    assert_refused(&value, is_error, "src");
    assert_eq!(db.edge_count(), 0);

    let (value, is_error) = call(
        &server,
        "create_edge",
        json!({"source_id": a, "target_id": b, "label": "R"}),
    );
    assert!(!is_error, "{value}");
    let edge = value["id"].as_u64().expect("edge id");
    let (value, is_error) = call(
        &server,
        "update_edge",
        json!({"edge_id": edge, "properties": {"w": [{"x": 1}]}}),
    );
    assert_refused(&value, is_error, "w");
}

#[test]
fn apply_batch_is_refused_with_zero_writes() {
    let (db, server) = setup();
    let (value, is_error) = call(
        &server,
        "apply_batch",
        json!({"operations": [
            {"op": "create_node", "label": "Doc", "properties": {"ok": 1}},
            {"op": "create_node", "label": "Doc", "properties": {"meta": {"lang": "en"}}},
        ]}),
    );
    assert_refused(&value, is_error, "meta");
    assert_eq!(value["error"]["details"]["failed_op_index"], 1, "{value}");
    assert_eq!(db.node_count(), 0);
}

#[test]
fn property_lookup_refuses_an_object_inside_an_array() {
    let (db, server) = setup();
    let (value, is_error) = call(
        &server,
        "create_node",
        json!({"label": "Doc", "properties": {"tags": [1]}}),
    );
    assert!(!is_error, "{value}");
    assert_eq!(db.node_count(), 1);

    for tool in ["list_nodes", "find_nodes_at_time"] {
        let (value, is_error) = call(
            &server,
            tool,
            json!({"label": "Doc", "property_key": "tags", "property_value": [1, {"x": 1}],
                   "valid_time": "2100-01-01T00:00:00Z"}),
        );
        assert!(is_error, "{tool}: {value}");
        assert_eq!(
            value["error"]["code"], "INVALID_ARGUMENT",
            "{tool}: {value}"
        );
        assert_eq!(
            value["error"]["details"]["field"], "property_value",
            "{tool}: {value}"
        );
    }
}

#[test]
fn apply_batch_names_the_failed_update_op() {
    let (db, server) = setup();
    let (a, b) = (node(&db), node(&db));
    let edge = db
        .create_edge(a, b, "R", PropertyMap::default())
        .expect("edge")
        .as_u64();
    let (value, is_error) = call(
        &server,
        "apply_batch",
        json!({"operations": [
            {"op": "update_node", "node_id": a.as_u64(), "properties": {"ok": 1}},
            {"op": "update_edge", "edge_id": edge, "properties": {"w": {"x": 1}}},
        ]}),
    );
    assert_refused(&value, is_error, "w");
    assert_eq!(value["error"]["details"]["failed_op_index"], 1, "{value}");
    let (value, _) = call(&server, "get_node", json!({"node_id": a.as_u64()}));
    assert!(
        value["properties"].get("ok").is_none(),
        "batch wrote op 0: {value}"
    );
}

/// MCP now has the HTTP limits. Before, these values failed at commit or
/// were stored with no check.
#[test]
fn create_node_refuses_values_over_the_limits() {
    let (db, server) = setup();
    let vector = vec![0.5_f32; crate::core::property::MAX_VECTOR_DIMENSIONS + 1];
    let mut deep = json!(1);
    for _ in 0..=crate::core::property::MAX_RECURSION_DEPTH {
        deep = json!([deep]);
    }
    for (key, value) in [("vec", json!(vector)), ("deep", deep)] {
        let (out, is_error) = call(
            &server,
            "create_node",
            json!({"label": "Doc", "properties": { key: value }}),
        );
        assert_refused(&out, is_error, key);
    }
    assert_eq!(db.node_count(), 0);
}

/// The properties are checked before the model runs, so this needs no model.
#[cfg(feature = "embeddings")]
#[test]
fn create_node_with_embedding_refuses_an_object() {
    let (db, server) = setup();
    let (value, is_error) = call(
        &server,
        "create_node_with_embedding",
        json!({"label": "Doc", "text": "hello", "embedding_property": "emb",
               "properties": {"meta": {"lang": "en"}}}),
    );
    assert_refused(&value, is_error, "meta");
    assert_eq!(db.node_count(), 0);
}
