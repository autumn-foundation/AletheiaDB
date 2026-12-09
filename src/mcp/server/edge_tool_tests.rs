//! The edge tools after the move to typed `run_*` functions: argument
//! errors, namespace handling, and parity between the typed public
//! wrappers and the JSON dispatch path.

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

fn node(db: &AletheiaDB) -> NodeId {
    db.create_node("Person", PropertyMap::default())
        .expect("create node")
}

fn error_code(value: &Value) -> &str {
    value["error"]["code"].as_str().unwrap_or_default()
}

fn error_message(value: &Value) -> &str {
    value["error"]["message"].as_str().unwrap_or_default()
}

#[test]
fn create_edge_names_the_out_of_range_endpoint() {
    let (db, server) = setup();
    let a = node(&db).as_u64();

    let (value, is_error) = call(
        &server,
        "create_edge",
        json!({"source_id": u64::MAX, "target_id": a, "label": "KNOWS"}),
    );
    assert!(is_error);
    assert_eq!(error_code(&value), "INVALID_ARGUMENT");
    assert!(
        error_message(&value).starts_with("Invalid source_id: "),
        "{value}"
    );

    let (value, is_error) = call(
        &server,
        "create_edge",
        json!({"source_id": a, "target_id": u64::MAX, "label": "KNOWS"}),
    );
    assert!(is_error);
    assert_eq!(error_code(&value), "INVALID_ARGUMENT");
    assert!(
        error_message(&value).starts_with("Invalid target_id: "),
        "{value}"
    );
}

#[test]
fn create_edge_rejects_malformed_arguments_and_bad_valid_time() {
    let (db, server) = setup();
    let (a, b) = (node(&db).as_u64(), node(&db).as_u64());

    let (value, is_error) = call(&server, "create_edge", json!({"source_id": a}));
    assert!(is_error);
    assert!(
        error_message(&value).starts_with("Invalid arguments: "),
        "{value}"
    );

    let (value, is_error) = call(
        &server,
        "create_edge",
        json!({"source_id": a, "target_id": b, "label": "KNOWS", "valid_time": "soon"}),
    );
    assert!(is_error);
    assert_eq!(error_code(&value), "INVALID_ARGUMENT");
    assert!(
        error_message(&value).starts_with("Invalid valid_time: "),
        "{value}"
    );
}

#[test]
fn create_edge_in_a_new_namespace_registers_it() {
    let (db, server) = setup();
    let (a, b) = (node(&db).as_u64(), node(&db).as_u64());

    let (value, is_error) = call(
        &server,
        "create_edge",
        json!({"source_id": a, "target_id": b, "label": "KNOWS", "namespace": "team_a"}),
    );
    assert!(!is_error, "{value}");
    let edge_id = value["id"].clone();

    let (listed, _) = call(&server, "list_namespaces", json!({}));
    assert!(listed.to_string().contains("team_a"), "{listed}");

    let (value, is_error) = call(
        &server,
        "get_edge",
        json!({"edge_id": edge_id, "namespace": "team_a"}),
    );
    assert!(!is_error, "{value}");
    assert_eq!(value["id"], edge_id);
}

#[test]
fn update_and_delete_edge_refuse_a_namespace() {
    let (db, server) = setup();
    let (a, b) = (node(&db), node(&db));
    let edge = db
        .create_edge(a, b, "KNOWS", PropertyMap::default())
        .expect("edge")
        .as_u64();

    let (value, is_error) = call(
        &server,
        "update_edge",
        json!({"edge_id": edge, "properties": {}, "namespace": "other"}),
    );
    assert!(is_error);
    assert_eq!(error_code(&value), "INVALID_ARGUMENT", "{value}");

    let (value, is_error) = call(
        &server,
        "delete_edge",
        json!({"edge_id": edge, "namespace": "other"}),
    );
    assert!(is_error);
    assert_eq!(error_code(&value), "INVALID_ARGUMENT", "{value}");
}

#[test]
fn edge_tools_keep_the_bare_out_of_range_message() {
    let (_db, server) = setup();
    for (tool, args) in [
        ("get_edge", json!({"edge_id": u64::MAX})),
        (
            "update_edge",
            json!({"edge_id": u64::MAX, "properties": {}}),
        ),
        ("delete_edge", json!({"edge_id": u64::MAX})),
        ("retract_edge", json!({"edge_id": u64::MAX})),
    ] {
        let (value, is_error) = call(&server, tool, args);
        assert!(is_error, "{tool}");
        assert_eq!(error_code(&value), "INVALID_ARGUMENT", "{tool}: {value}");
        assert!(
            !error_message(&value).starts_with("Storage error"),
            "{tool}: {value}"
        );
    }
}

#[test]
fn missing_edges_are_not_found() {
    let (_db, server) = setup();
    for (tool, args) in [
        ("get_edge", json!({"edge_id": 777})),
        (
            "update_edge",
            json!({"edge_id": 777, "properties": {"w": 1}}),
        ),
        ("delete_edge", json!({"edge_id": 777})),
        ("retract_edge", json!({"edge_id": 777})),
    ] {
        let (value, is_error) = call(&server, tool, args);
        assert!(is_error, "{tool}");
        assert_eq!(error_code(&value), "NOT_FOUND", "{tool}: {value}");
    }
}

/// The typed wrappers call `run_*` directly; their output must match the
/// JSON dispatch path for the same request.
#[test]
fn typed_wrappers_match_the_dispatch_path() {
    let (db_a, typed) = setup();
    let (db_b, raw) = setup();
    let (a, b) = (node(&db_a).as_u64(), node(&db_a).as_u64());
    assert_eq!((node(&db_b).as_u64(), node(&db_b).as_u64()), (a, b));

    let create = json!({
        "source_id": a, "target_id": b, "label": "KNOWS", "properties": {"since": 2020}
    });
    let typed_out = parse(&typed.create_edge(serde_json::from_value(create.clone()).expect("req")));
    let (raw_out, _) = call(&raw, "create_edge", create);
    let id = typed_out["id"].clone();
    assert_eq!(id, raw_out["id"]);
    assert_eq!(typed_out["properties"], raw_out["properties"]);

    let update = json!({"edge_id": id, "properties": {"since": 2021}});
    let typed_out = parse(&typed.update_edge(serde_json::from_value(update.clone()).expect("req")));
    let (raw_out, _) = call(&raw, "update_edge", update);
    assert_eq!(typed_out["properties"], raw_out["properties"]);
    assert_eq!(typed_out["properties"]["since"], 2021);

    let get = json!({"edge_id": id});
    let typed_out = parse(&typed.get_edge(serde_json::from_value(get.clone()).expect("req")));
    let (raw_out, _) = call(&raw, "get_edge", get);
    assert_eq!(typed_out["properties"], raw_out["properties"]);
    assert_eq!(typed_out["label"], raw_out["label"]);

    let delete = json!({"edge_id": id});
    let typed_out = parse(&typed.delete_edge(serde_json::from_value(delete.clone()).expect("req")));
    let (raw_out, _) = call(&raw, "delete_edge", delete);
    assert_eq!(typed_out, raw_out);
    assert_eq!(typed_out, json!({"success": true, "deleted_edge_id": id}));
}

/// Retraction timestamps default to now, so compare everything but them.
#[test]
fn typed_retract_wrapper_matches_the_dispatch_path() {
    let (db_a, typed) = setup();
    let (db_b, raw) = setup();
    let make_edge = |db: &AletheiaDB| {
        let (a, b) = (node(db), node(db));
        db.create_edge(a, b, "KNOWS", PropertyMap::default())
            .expect("edge")
            .as_u64()
    };
    let id = make_edge(&db_a);
    assert_eq!(make_edge(&db_b), id);

    let retract = json!({"edge_id": id});
    let typed_out =
        parse(&typed.retract_edge(serde_json::from_value(retract.clone()).expect("req")));
    let (raw_out, _) = call(&raw, "retract_edge", retract.clone());
    for key in ["success", "edge_id", "retracted", "already_retracted"] {
        assert_eq!(typed_out[key], raw_out[key], "{key}");
    }
    assert_eq!(typed_out["already_retracted"], false);

    let again = parse(&typed.retract_edge(serde_json::from_value(retract).expect("req")));
    assert_eq!(again["already_retracted"], true, "{again}");
}
