//! The node tools after the move to typed `run_*` functions: argument
//! type errors, the cascade delete wrapper, and parity between the typed
//! public wrappers and the JSON dispatch path.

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

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("tool output is JSON")
}

fn node(db: &AletheiaDB, label: &str) -> NodeId {
    db.create_node(label, PropertyMap::default())
        .expect("create node")
}

fn assert_invalid_field(value: &Value, field: &str) {
    assert_eq!(value["error"]["code"], "INVALID_ARGUMENT", "{value}");
    assert_eq!(value["error"]["retriable"], false, "{value}");
    assert_eq!(value["error"]["details"]["field"], field, "{value}");
    let message = value["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(field),
        "message names the field: {message}"
    );
}

#[test]
fn get_node_rejects_wrong_typed_provenance_filter_fields() {
    let (db, server) = setup();
    let id = node(&db, "Doc").as_u64();
    let cases = [
        (
            json!({"node_id": id, "provenance_source": 7}),
            "provenance_source",
        ),
        (
            json!({"node_id": id, "provenance_sources": "crm"}),
            "provenance_sources",
        ),
        (
            json!({"node_id": id, "provenance_sources": ["crm", 3]}),
            "provenance_sources",
        ),
        (
            json!({"node_id": id, "min_confidence": "high"}),
            "min_confidence",
        ),
        (
            json!({"node_id": id, "include_unattributed": "yes"}),
            "include_unattributed",
        ),
    ];
    for (args, field) in cases {
        let (value, is_error) = call(&server, "get_node", args);
        assert!(is_error, "{field}: {value}");
        assert_invalid_field(&value, field);
    }
}

#[test]
fn get_node_rejects_a_scope_array_with_a_non_string_element() {
    let (db, server) = setup();
    let id = node(&db, "Doc").as_u64();
    let (value, is_error) = call(
        &server,
        "get_node",
        json!({"node_id": id, "namespace": ["default", 1]}),
    );
    assert!(is_error);
    assert_eq!(value["error"]["code"], "INVALID_ARGUMENT");
    assert_eq!(
        value["error"]["message"],
        "namespace scope array elements must be strings"
    );
}

#[test]
fn get_node_rejects_a_malformed_name_inside_a_scope_array() {
    let (db, server) = setup();
    let id = node(&db, "Doc").as_u64();
    let (value, is_error) = call(
        &server,
        "get_node",
        json!({"node_id": id, "namespace": ["default", "not a valid name!"]}),
    );
    assert!(is_error);
    assert_eq!(value["error"]["code"], "INVALID_ARGUMENT", "{value}");
}

#[test]
fn delete_node_cascade_wrapper_removes_the_node_and_its_edges() {
    let (db, server) = setup();
    let a = node(&db, "Person");
    let b = node(&db, "Person");
    db.create_edge(a, b, "KNOWS", PropertyMap::default())
        .expect("create edge");

    let req = serde_json::from_value(json!({"node_id": a.as_u64()})).expect("request");
    let value = parse(&server.delete_node_cascade(req));
    assert_eq!(
        value,
        json!({"success": true, "deleted_node_id": a.as_u64(), "cascade": true})
    );
    assert!(db.get_node(a).is_err(), "node is gone");
    assert_eq!(db.count_connected_edges(b).expect("count"), 0);
}

#[test]
fn delete_node_cascade_rejects_bad_arguments() {
    let (_db, server) = setup();

    let (value, is_error) = call(&server, "delete_node_cascade", json!({"node_id": "x"}));
    assert!(is_error);
    assert_eq!(value["error"]["code"], "INVALID_ARGUMENT");
    let message = value["error"]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("Invalid arguments: "), "{message}");

    let (value, is_error) = call(&server, "delete_node_cascade", json!({"node_id": u64::MAX}));
    assert!(is_error);
    assert_eq!(value["error"]["code"], "INVALID_ARGUMENT");
    let message = value["error"]["message"].as_str().unwrap_or_default();
    assert!(
        !message.starts_with("Storage error"),
        "an out-of-range id keeps the bare message: {message}"
    );
}

#[test]
fn delete_node_cascade_of_a_missing_node_is_not_found() {
    let (_db, server) = setup();
    let (value, is_error) = call(&server, "delete_node_cascade", json!({"node_id": 424_242}));
    assert!(is_error);
    assert_eq!(value["error"]["code"], "NOT_FOUND", "{value}");
}

/// The typed wrappers call `run_*` directly; their output must match the
/// JSON dispatch path for the same request.
#[test]
fn typed_wrappers_match_the_dispatch_path() {
    let (_db_a, typed) = setup();
    let (_db_b, raw) = setup();

    let create = json!({"label": "Doc", "properties": {"title": "a"}});
    let typed_out = parse(&typed.create_node(serde_json::from_value(create.clone()).expect("req")));
    let (raw_out, _) = call(&raw, "create_node", create);
    let id = typed_out["id"].clone();
    assert_eq!(id, raw_out["id"]);
    assert_eq!(typed_out["properties"], raw_out["properties"]);

    let update = json!({"node_id": id, "properties": {"title": "b"}});
    let typed_out = parse(&typed.update_node(serde_json::from_value(update.clone()).expect("req")));
    let (raw_out, _) = call(&raw, "update_node", update);
    assert_eq!(typed_out["properties"], raw_out["properties"]);
    assert_eq!(typed_out["properties"]["title"], "b");

    let get = json!({"node_id": id});
    let typed_out = parse(&typed.get_node(serde_json::from_value(get.clone()).expect("req")));
    let (raw_out, _) = call(&raw, "get_node", get);
    assert_eq!(typed_out["properties"], raw_out["properties"]);

    let delete = json!({"node_id": id});
    let typed_out = parse(&typed.delete_node(serde_json::from_value(delete.clone()).expect("req")));
    let (raw_out, _) = call(&raw, "delete_node", delete);
    assert_eq!(typed_out, raw_out);
    assert_eq!(typed_out["success"], true);
}

/// Retraction timestamps default to now, so compare everything but them.
#[test]
fn typed_retract_wrapper_matches_the_dispatch_path() {
    let (db_a, typed) = setup();
    let (db_b, raw) = setup();
    let id = node(&db_a, "Doc").as_u64();
    assert_eq!(node(&db_b, "Doc").as_u64(), id);

    let retract = json!({"node_id": id});
    let typed_out =
        parse(&typed.retract_node(serde_json::from_value(retract.clone()).expect("req")));
    let (raw_out, _) = call(&raw, "retract_node", retract);
    for key in [
        "success",
        "node_id",
        "retracted",
        "already_retracted",
        "edges_retracted",
    ] {
        assert_eq!(typed_out[key], raw_out[key], "{key}");
    }
    assert_eq!(typed_out["retracted"], true);
}

#[test]
fn typed_wrapper_reports_errors_like_the_dispatch_path() {
    let (_db, server) = setup();
    let req = serde_json::from_value(json!({"node_id": 999_999})).expect("req");
    let typed_out = parse(&server.get_node(req));
    let (raw_out, _) = call(&server, "get_node", json!({"node_id": 999_999}));
    assert_eq!(typed_out, raw_out);
    assert_eq!(typed_out["error"]["code"], "NOT_FOUND");
}
