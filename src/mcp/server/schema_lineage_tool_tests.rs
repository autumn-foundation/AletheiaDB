//! The unique-constraint, schema and lineage tools after the move to typed
//! `run_*` functions: argument errors, results, paging and wrapper parity.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::core::NodeId;
use crate::db::AletheiaDB;
use crate::mcp::tools::{
    EnableUniqueConstraintRequest, GetSchemaRequest, LineageQueryRequest,
    ListUniqueConstraintsRequest,
};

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

fn create(server: &AletheiaMcpServer, args: Value) -> (u64, u64) {
    let v = ok(server, "create_node", args);
    let id = v["id"].as_u64().expect("id");
    let version = server
        .db()
        .get_node(NodeId::new(id).expect("id"))
        .expect("node")
        .current_version
        .as_u64();
    (id, version)
}

#[test]
fn unique_constraints_are_enabled_listed_and_enforced() {
    let (_db, server) = setup();
    let empty = ok(&server, "list_unique_constraints", json!({}));
    assert_eq!(empty["count"], 0, "{empty}");

    let v = ok(
        &server,
        "enable_unique_constraint",
        json!({"label": "User", "property": "email"}),
    );
    assert_eq!(
        v,
        json!({"success": true, "label": "User", "property": "email"})
    );
    let v = parse(
        &server.enable_unique_constraint(typed::<EnableUniqueConstraintRequest>(
            json!({"label": "User", "property": "handle"}),
        )),
    );
    assert_eq!(v["success"], true, "{v}");

    let listed = ok(&server, "list_unique_constraints", json!({}));
    assert_eq!(listed["count"], 2, "{listed}");
    assert_eq!(
        parse(&server.list_unique_constraints(ListUniqueConstraintsRequest {})),
        listed
    );

    let v = err(
        &server,
        "enable_unique_constraint",
        json!({"label": "User"}),
    );
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");

    // Existing duplicates make the constraint fail to enable.
    for _ in 0..2 {
        create(
            &server,
            json!({"label": "Team", "properties": {"name": "x"}}),
        );
    }
    let v = err(
        &server,
        "enable_unique_constraint",
        json!({"label": "Team", "property": "name"}),
    );
    assert!(!code(&v).is_empty(), "{v}");
}

#[test]
fn get_schema_reports_current_and_as_of_state() {
    let (_db, server) = setup();
    let empty = ok(&server, "get_schema", json!({}));
    assert!(empty.is_object(), "{empty}");

    create(
        &server,
        json!({"label": "Person", "properties": {"name": "Ada"}}),
    );
    let now = ok(&server, "get_schema", json!({}));
    assert!(now.to_string().contains("Person"), "{now}");
    assert_eq!(
        parse(&server.get_schema(typed::<GetSchemaRequest>(json!({})))),
        now
    );

    let past = ok(
        &server,
        "get_schema",
        json!({"as_of_valid_time": "2000-01-01T00:00:00Z"}),
    );
    assert!(!past.to_string().contains("Person"), "{past}");
    assert!(past["as_of"].is_object(), "{past}");

    let v = err(
        &server,
        "get_schema",
        json!({"as_of_valid_time": "yesterday"}),
    );
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    let v = err(&server, "get_schema", json!({"as_of_valid_time": 5}));
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    let v = parse(&server.get_schema(typed::<GetSchemaRequest>(
        json!({"as_of_transaction_time": "nope"}),
    )));
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
}

#[test]
fn lineage_queries_page_both_directions() {
    let (_db, server) = setup();
    let (a, a_ver) = create(&server, json!({"label": "Doc", "properties": {"t": "a"}}));
    let (b, b_ver) = create(&server, json!({"label": "Doc", "properties": {"t": "b"}}));
    let (c, c_ver) = create(
        &server,
        json!({
            "label": "Summary",
            "properties": {"t": "a+b"},
            "derived_from": [
                {"entity_kind": "node", "id": a, "version": a_ver},
                {"entity_kind": "node", "id": b, "version": b_ver},
            ],
        }),
    );

    let root = |id: u64, version: u64| json!({"entity_kind": "node", "id": id, "version": version});
    let up = ok(&server, "lineage_upstream", root(c, c_ver));
    assert_eq!(up["direction"], "upstream", "{up}");
    assert_eq!(up["count"], 2, "{up}");
    assert_eq!(up["has_more"], false, "{up}");
    assert!(up.get("next_offset").is_none(), "{up}");
    assert_eq!(
        up["root"],
        json!({"entity_kind": "node", "id": c, "version": c_ver})
    );
    assert_eq!(
        parse(&server.lineage_upstream(typed::<LineageQueryRequest>(root(c, c_ver)))),
        up
    );

    let mut first = root(c, c_ver);
    first["limit"] = json!(1);
    let page = ok(&server, "lineage_upstream", first.clone());
    assert_eq!(page["count"], 1, "{page}");
    assert_eq!(page["has_more"], true, "{page}");
    assert_eq!(page["next_offset"], 1, "{page}");
    first["offset"] = json!(1);
    let page = ok(&server, "lineage_upstream", first);
    assert_eq!(page["count"], 1, "{page}");

    let mut shallow = root(c, c_ver);
    shallow["max_depth"] = json!(1);
    shallow["as_of_transaction_time"] = json!("2100-01-01T00:00:00Z");
    assert_eq!(ok(&server, "lineage_upstream", shallow)["count"], 2);

    let down = ok(&server, "lineage_downstream", root(a, a_ver));
    assert_eq!(down["direction"], "downstream", "{down}");
    assert_eq!(down["count"], 1, "{down}");
    assert_eq!(down["entries"][0]["id"], c, "{down}");
    assert_eq!(
        parse(&server.lineage_downstream(typed::<LineageQueryRequest>(root(a, a_ver)))),
        down
    );
}

#[test]
fn lineage_queries_reject_bad_arguments() {
    let (_db, server) = setup();
    for tool in ["lineage_upstream", "lineage_downstream"] {
        let v = err(&server, tool, json!({"entity_kind": "node", "id": 1}));
        assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
        let v = err(
            &server,
            tool,
            json!({"entity_kind": "vertex", "id": 1, "version": 1}),
        );
        assert!(v.to_string().contains("entity_kind"), "{v}");
        let v = err(
            &server,
            tool,
            json!({"entity_kind": "edge", "id": u64::MAX, "version": 1}),
        );
        assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
        let v = err(
            &server,
            tool,
            json!({
                "entity_kind": "node",
                "id": 1,
                "version": 1,
                "as_of_transaction_time": "soon",
            }),
        );
        assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    }
}
