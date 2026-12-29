//! A write that gets an argument it does not take refuses it.
//! Before, it dropped the key and committed: a `valid_from` for `valid_time`
//! recorded the fact as true from now on.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::core::PropertyMapBuilder;
use crate::db::AletheiaDB;

const T: &str = "2024-03-31T00:00:00Z";

/// A server on a database with nodes 0 and 1 and edge 0 between them.
fn setup() -> (Arc<AletheiaDB>, AletheiaMcpServer) {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let props = || PropertyMapBuilder::new().insert("n", 1).build();
    let a = db.create_node("P", props()).expect("a");
    let b = db.create_node("P", props()).expect("b");
    db.create_edge(a, b, "R", props()).expect("edge");
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    (db, server)
}

fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> (Value, bool) {
    let result = server.dispatch_tool(tool, args);
    let is_error = result.is_error.unwrap_or(false);
    let text = AletheiaMcpServer::extract_text(result);
    (serde_json::from_str(&text).expect("JSON"), is_error)
}

/// The counts and the property that every write below would change.
fn state(db: &AletheiaDB, server: &AletheiaMcpServer) -> (usize, usize, Value, Value) {
    let node = call(server, "get_node", json!({"node_id": 0})).0;
    let edge = call(server, "get_edge", json!({"edge_id": 0})).0;
    (db.node_count(), db.edge_count(), node, edge)
}

#[test]
fn a_write_refuses_an_argument_it_does_not_take_and_writes_nothing() {
    let (db, server) = setup();
    let before = state(&db, &server);
    let edge = json!({"source_id": 0, "target_id": 1, "label": "R"});
    for (tool, args, field, value) in [
        ("create_node", json!({"label": "P"}), "valid_from", json!(T)),
        ("create_node", json!({"label": "P"}), "name", json!("Ada")),
        ("create_edge", edge, "valid_from", json!(T)),
        (
            "update_node",
            json!({"node_id": 0, "properties": {"n": 2}}),
            "valid_from",
            json!(T),
        ),
        (
            "update_edge",
            json!({"edge_id": 0, "properties": {"n": 2}}),
            "confidence",
            json!(0.4),
        ),
        (
            "apply_batch",
            json!({"operations": [{"op": "create_node", "label": "P"}]}),
            "valid_time",
            json!(T),
        ),
        // The answer calls the end `valid_to`. The argument is `valid_time`.
        (
            "retract_node",
            json!({"node_id": 0, "detach": true}),
            "valid_to",
            json!(T),
        ),
        ("retract_edge", json!({"edge_id": 0}), "valid_to", json!(T)),
        (
            "delete_node",
            json!({"node_id": 0, "detach": true}),
            "provenance",
            json!({"source": "hr"}),
        ),
        (
            "delete_edge",
            json!({"edge_id": 0}),
            "provenance",
            json!({"source": "hr"}),
        ),
        (
            "delete_node_cascade",
            json!({"node_id": 0}),
            "valid_time",
            json!(T),
        ),
    ] {
        let mut args = args;
        args[field] = value;
        let (value, is_error) = call(&server, tool, args);
        assert!(is_error, "{tool} accepted {field}: {value}");
        let error = &value["error"];
        assert_eq!(error["code"], "INVALID_ARGUMENT", "{tool}: {value}");
        assert_eq!(error["retriable"], false, "{tool}: {value}");
        let details = &error["details"];
        assert_eq!(details["reason"], "unknown_argument", "{tool}: {value}");
        assert_eq!(details["field"], field, "{tool}: {value}");
        assert_eq!(details["tool"], tool, "{tool}: {value}");
        let message = error["message"].as_str().unwrap_or_default();
        assert!(message.contains(field), "{tool}: {message}");
        let accepted = details["accepted"].as_array().expect("accepted");
        assert!(!accepted.is_empty(), "{tool}: {value}");
        for name in accepted {
            let name = name.as_str().expect("a name");
            assert!(message.contains(name), "{tool}: {name} not in {message}");
        }
    }
    assert_eq!(state(&db, &server), before);
}

#[test]
fn a_nested_argument_is_refused_with_its_path() {
    let (db, server) = setup();
    let before = state(&db, &server);
    let (value, is_error) = call(
        &server,
        "create_node",
        json!({"label": "P", "provenance": {"source": "hr", "confidense": 0.3}}),
    );
    assert!(is_error, "{value}");
    let details = &value["error"]["details"];
    assert_eq!(details["field"], "provenance.confidense", "{value}");
    assert_eq!(
        details["accepted"],
        json!(["confidence", "correlation_id", "note", "source"])
    );

    let (value, is_error) = call(
        &server,
        "create_node",
        json!({"label": "P", "derived_from": [
            {"entity_kind": "node", "id": 0, "version": 0, "version_id": 0}
        ]}),
    );
    assert!(is_error, "{value}");
    assert_eq!(
        value["error"]["details"]["field"], "derived_from[0].version_id",
        "{value}"
    );
    assert_eq!(state(&db, &server), before);
}

#[test]
fn a_batch_operation_reports_its_index_and_the_batch_writes_nothing() {
    let (db, server) = setup();
    let before = state(&db, &server);
    let (value, is_error) = call(
        &server,
        "apply_batch",
        json!({"operations": [
            {"op": "create_node", "label": "P", "ref": "a", "valid_time": T},
            {"op": "create_edge", "source_id": "$a", "target_id": 0, "label": "R", "valid_from": T}
        ]}),
    );
    assert!(is_error, "{value}");
    let error = &value["error"];
    assert_eq!(error["details"]["failed_op_index"], 1, "{value}");
    assert_eq!(error["details"]["field"], "operations[1].valid_from");
    let message = error["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("Operation 1:"), "{message}");
    assert!(message.contains("create_edge"), "{message}");

    for (op, id) in [("delete_node", "node_id"), ("delete_edge", "edge_id")] {
        let (value, is_error) = call(
            &server,
            "apply_batch",
            json!({"operations": [{"op": op, id: 0, "provenance": {"source": "hr"}}]}),
        );
        assert!(is_error, "{op}: {value}");
        let details = &value["error"]["details"];
        assert_eq!(details["field"], "operations[0].provenance", "{value}");
        assert_eq!(details["failed_op_index"], 0, "{value}");
    }
    assert_eq!(state(&db, &server), before);
}

/// A read returns `provenance.principal`, so a caller that copies the bundle
/// sends it back. It stays accepted and ignored, and hides no other key.
#[test]
fn a_copied_provenance_bundle_is_accepted() {
    let (_db, server) = setup();
    let mut args = json!({"label": "P", "provenance": {"principal": "x", "source": "hr"}});
    let (value, is_error) = call(&server, "create_node", args.clone());
    assert!(!is_error, "{value}");
    assert_eq!(value["provenance"], json!({"source": "hr"}), "{value}");

    args["provenance"]["zz"] = json!(1);
    let (value, _) = call(&server, "create_node", args);
    assert_eq!(value["error"]["details"]["field"], "provenance.zz");
}

/// Property names are the caller's, a null counts as absent, and every
/// documented argument still works.
#[test]
fn valid_writes_are_not_refused() {
    let (_db, server) = setup();
    let provenance = json!({"source": "hr", "confidence": 0.9, "note": "n", "correlation_id": "c"});
    let lineage = json!([{"entity_kind": "node", "id": 0, "version": 0}]);
    let props = json!({"valid_from": "x", "confidense": 1, "op": "y"});
    for (tool, args) in [
        (
            "create_node",
            json!({"label": "P", "properties": props, "valid_time": T, "namespace": "default",
                   "provenance": provenance, "derived_from": lineage, "valid_from": null}),
        ),
        (
            "create_edge",
            json!({"source_id": 0, "target_id": 1, "label": "R", "properties": props,
                   "valid_time": null, "provenance": provenance, "derived_from": lineage}),
        ),
        (
            "update_node",
            json!({"node_id": 0, "properties": props, "provenance": null}),
        ),
        ("update_edge", json!({"edge_id": 0, "properties": props})),
        (
            "apply_batch",
            json!({"operations": [
                {"op": "create_node", "label": "P", "ref": "a", "properties": props,
                 "valid_time": T, "provenance": provenance},
                {"op": "create_edge", "source_id": "$a", "target_id": 0, "label": "R"},
                {"op": "update_node", "node_id": 1, "properties": props},
                {"op": "delete_edge", "edge_id": 0, "valid_time": null},
            ]}),
        ),
        (
            "retract_edge",
            json!({"edge_id": 1, "valid_time": null, "provenance": provenance}),
        ),
        (
            "retract_node",
            json!({"node_id": 1, "valid_time": null, "detach": true, "provenance": provenance,
                   "valid_to": null}),
        ),
        ("delete_node", json!({"node_id": 2, "detach": true})),
        ("delete_node_cascade", json!({"node_id": 0})),
    ] {
        let (value, is_error) = call(&server, tool, args);
        assert!(!is_error, "{tool}: {value}");
    }
}

/// The checks that came first keep their answers.
#[test]
fn older_refusals_keep_their_reason() {
    let (_db, server) = setup();
    let (value, _) = call(
        &server,
        "create_node",
        json!({"label": "P", "as_of_valid_time": T}),
    );
    assert_eq!(value["error"]["details"]["reason"], "as_of_not_supported");
    let (value, _) = call(&server, "create_node", json!({"nope": 1}));
    let message = value["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("missing field `label`"), "{message}");
    let (value, _) = call(
        &server,
        "apply_batch",
        json!({"operations": [{"op": "no_such_op", "valid_from": T}]}),
    );
    assert_eq!(value["error"]["details"]["failed_op_index"], 0, "{value}");
    let message = value["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("no_such_op"), "{message}");
}
