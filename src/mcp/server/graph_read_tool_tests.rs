//! The count, list_edges and adjacency tools after the move to typed
//! `run_*` functions: filters, argument errors, and parity between the
//! typed public wrappers and the JSON dispatch path.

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

fn ok(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let (value, is_error) = call(server, tool, args);
    assert!(!is_error, "{tool}: {value}");
    value
}

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("tool output is JSON")
}

fn code(value: &Value) -> &str {
    value["error"]["code"].as_str().unwrap_or_default()
}

/// hub -KNOWS-> a, hub -LIKES-> b, a -KNOWS-> hub.
fn seed(db: &AletheiaDB) -> (NodeId, NodeId, NodeId) {
    let hub = db
        .create_node("Person", PropertyMap::default())
        .expect("hub");
    let a = db.create_node("Person", PropertyMap::default()).expect("a");
    let b = db.create_node("Thing", PropertyMap::default()).expect("b");
    db.create_edge(hub, a, "KNOWS", PropertyMap::default())
        .expect("e1");
    db.create_edge(hub, b, "LIKES", PropertyMap::default())
        .expect("e2");
    db.create_edge(a, hub, "KNOWS", PropertyMap::default())
        .expect("e3");
    (hub, a, b)
}

#[test]
fn count_nodes_counts_all_and_by_label() {
    let (db, server) = setup();
    seed(&db);
    assert_eq!(ok(&server, "count_nodes", json!({}))["count"], 3);
    let v = ok(&server, "count_nodes", json!({"label": "Person"}));
    assert_eq!(v, json!({"count": 2, "label": "Person"}));
    assert_eq!(
        ok(&server, "count_nodes", json!({"label": "Nope"}))["count"],
        0
    );
    let (v, is_error) = call(&server, "count_nodes", json!({"label": 5}));
    assert!(is_error);
    assert_eq!(code(&v), "INVALID_ARGUMENT");
}

#[test]
fn count_edges_and_list_edges_report_totals() {
    let (db, server) = setup();
    seed(&db);
    assert_eq!(ok(&server, "count_edges", json!({})), json!({"count": 3}));
    let v = ok(&server, "count_edges", json!({"label": "KNOWS"}));
    assert_eq!(v["total_count"], 3);
    assert!(v["count"].is_null());

    let v = ok(
        &server,
        "list_edges",
        json!({"label": "KNOWS", "offset": 2}),
    );
    assert_eq!(v["total_count"], 3);
    assert_eq!(v["offset"], 2);
    assert_eq!(v["label_filter"], "KNOWS");
    assert_eq!(v["has_more"], false);

    let (v, is_error) = call(&server, "count_edges", json!({"label": []}));
    assert!(is_error);
    assert_eq!(code(&v), "INVALID_ARGUMENT");
}

#[test]
fn list_edges_refuses_cursors_and_narrowing_scopes() {
    let (_db, server) = setup();
    let (v, is_error) = call(&server, "list_edges", json!({"use_cursor": true}));
    assert!(is_error);
    assert_eq!(code(&v), "INVALID_ARGUMENT");
    assert!(v["error"]["details"]["cursorable_alternatives"].is_array());

    // A narrowing scope is refused even when another field is malformed.
    let (v, is_error) = call(
        &server,
        "list_edges",
        json!({"namespace": "team_a", "limit": "ten"}),
    );
    assert!(is_error);
    let message = v["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("namespace scope is not supported"),
        "{message}"
    );

    let (v, is_error) = call(&server, "list_edges", json!({"limit": "ten"}));
    assert!(is_error);
    let message = v["error"]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("Invalid arguments: "), "{message}");

    assert!(!call(&server, "list_edges", json!({"namespace": "all"})).1);
}

#[test]
fn adjacency_tools_filter_by_label() {
    let (db, server) = setup();
    let (hub, a, _b) = seed(&db);
    let hub = hub.as_u64();

    assert_eq!(
        ok(&server, "get_outgoing_edges", json!({"node_id": hub}))["count"],
        2
    );
    let v = ok(
        &server,
        "get_outgoing_edges",
        json!({"node_id": hub, "label": "LIKES"}),
    );
    assert_eq!(v["count"], 1);
    assert_eq!(v["total_matching"], 1);
    assert_eq!(v["has_more"], false);

    let v = ok(&server, "get_incoming_edges", json!({"node_id": hub}));
    assert_eq!(v["count"], 1);
    assert_eq!(v["edges"][0]["source_id"], a.as_u64(), "{v}");
    let v = ok(
        &server,
        "get_incoming_edges",
        json!({"node_id": hub, "label": "LIKES"}),
    );
    assert_eq!(v["count"], 0);
}

#[test]
fn adjacency_tools_apply_and_validate_the_provenance_filter() {
    let (db, server) = setup();
    let (hub, _a, _b) = seed(&db);
    let hub = hub.as_u64();
    for tool in ["get_outgoing_edges", "get_incoming_edges"] {
        let v = ok(
            &server,
            tool,
            json!({"node_id": hub, "provenance_source": "crm"}),
        );
        assert_eq!(v["count"], 0, "{tool}: unattributed edges are filtered out");

        let (v, is_error) = call(
            &server,
            tool,
            json!({"node_id": hub, "provenance_source": 1}),
        );
        assert!(is_error, "{tool}");
        assert_eq!(v["error"]["details"]["field"], "provenance_source");

        let (v, is_error) = call(
            &server,
            tool,
            json!({"node_id": hub, "use_cursor": true, "provenance_source": "crm"}),
        );
        assert!(is_error, "{tool}: a filter is refused with a cursor");
        assert!(!code(&v).is_empty(), "{v}");

        let (v, is_error) = call(&server, tool, json!({"node_id": u64::MAX}));
        assert!(is_error, "{tool}");
        assert_eq!(code(&v), "INVALID_ARGUMENT", "{tool}: {v}");
        let (v, _) = call(&server, tool, json!({"node_id": "x"}));
        let message = v["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.starts_with("Invalid arguments: "),
            "{tool}: {message}"
        );
    }
}

/// The typed wrappers call `run_*` directly; their output must match the
/// JSON dispatch path for the same request.
#[test]
fn typed_wrappers_match_the_dispatch_path() {
    let (db, server) = setup();
    let (hub, _a, _b) = seed(&db);
    let hub = hub.as_u64();

    let args = json!({"label": "Person"});
    let typed = parse(&server.count_nodes(serde_json::from_value(args.clone()).expect("req")));
    assert_eq!(typed, ok(&server, "count_nodes", args));

    let args = json!({"label": "KNOWS"});
    let typed = parse(&server.count_edges(serde_json::from_value(args.clone()).expect("req")));
    assert_eq!(typed, ok(&server, "count_edges", args));

    let args = json!({"limit": 5});
    let typed = parse(&server.list_edges(serde_json::from_value(args.clone()).expect("req")));
    assert_eq!(typed, ok(&server, "list_edges", args));

    let args = json!({"namespace": "team_a"});
    let typed = parse(&server.list_edges(serde_json::from_value(args.clone()).expect("req")));
    assert_eq!(typed, call(&server, "list_edges", args).0);
    assert_eq!(code(&typed), "INVALID_ARGUMENT");

    let args = json!({"node_id": hub, "label": "KNOWS"});
    let typed =
        parse(&server.get_outgoing_edges(serde_json::from_value(args.clone()).expect("req")));
    let raw = ok(&server, "get_outgoing_edges", args);
    assert_eq!(typed["count"], raw["count"]);
    assert_eq!(typed["edges"][0]["id"], raw["edges"][0]["id"]);

    let args = json!({"node_id": hub});
    let typed =
        parse(&server.get_incoming_edges(serde_json::from_value(args.clone()).expect("req")));
    let raw = ok(&server, "get_incoming_edges", args);
    assert_eq!(typed["count"], raw["count"]);
    assert_eq!(typed["edges"][0]["id"], raw["edges"][0]["id"]);
}

/// Paged reads print rows from their types (`page.rs`). The text must still be
/// what printing the parsed body gives, so no tool changes its key order.
#[test]
fn paged_reads_keep_the_key_order_of_a_json_value() {
    let (db, server) = setup();
    let mut ids = Vec::new();
    for i in 0..4 {
        let props = crate::PropertyMapBuilder::new()
            .insert("name", format!("Person {i}"))
            .insert("city", "Oslo")
            .insert("age", i)
            .build();
        ids.push(db.create_node("Person", props).expect("node").as_u64());
    }
    for target in &ids[1..] {
        ok(
            &server,
            "create_edge",
            json!({
                "source_id": ids[0], "target_id": target, "label": "KNOWS",
                "properties": {"since": 2020, "how": "work"},
                "provenance": {"source": "hr", "note": "import", "confidence": 0.5},
            }),
        );
    }
    let hub = ids[0];
    let now = "2100-01-01T00:00:00Z";
    let calls = [
        ("get_node", json!({"node_id": hub}), None),
        (
            "list_nodes",
            json!({"label": "Person", "limit": 3}),
            Some(("nodes", 3)),
        ),
        (
            "list_nodes",
            json!({"label": "Person", "namespace": "all"}),
            Some(("nodes", 4)),
        ),
        (
            "list_nodes",
            json!({
                "label": "Person", "property_key": "city", "property_value": "Oslo",
                "namespace": "all",
            }),
            Some(("nodes", 4)),
        ),
        (
            "list_nodes",
            json!({"label": "Person", "use_cursor": true, "limit": 2}),
            Some(("nodes", 2)),
        ),
        (
            "find_nodes_at_time",
            json!({"label": "Person", "valid_time": now}),
            Some(("nodes", 4)),
        ),
        (
            "get_outgoing_edges",
            json!({"node_id": hub}),
            Some(("edges", 3)),
        ),
        (
            "get_outgoing_edges",
            json!({"node_id": hub, "use_cursor": true, "limit": 2}),
            Some(("edges", 2)),
        ),
        (
            "get_incoming_edges",
            json!({"node_id": ids[1]}),
            Some(("edges", 1)),
        ),
        (
            "traverse",
            json!({"start_node_id": hub, "edge_label": "KNOWS"}),
            Some(("results", 3)),
        ),
        (
            "traverse",
            json!({"start_node_id": hub, "edge_label": "KNOWS", "namespace": ["default"]}),
            Some(("results", 3)),
        ),
        (
            "traverse",
            json!({
                "start_node_id": hub, "edge_label": "KNOWS", "use_cursor": true, "limit": 2,
            }),
            Some(("results", 2)),
        ),
        (
            "hybrid_query",
            json!({"start_node_id": hub}),
            Some(("results", 1)),
        ),
        (
            "hybrid_query",
            json!({"start_node_id": hub, "traverse_edge": "KNOWS"}),
            Some(("results", 3)),
        ),
        (
            "hybrid_query",
            json!({"filter_label": "Person"}),
            Some(("results", 4)),
        ),
    ];
    for (tool, args, rows) in calls {
        let result = server.dispatch_tool(tool, args.clone());
        assert_ne!(result.is_error, Some(true), "{tool} {args}: {result:?}");
        let text = AletheiaMcpServer::extract_text(result);
        let value = parse(&text);
        assert_eq!(
            text,
            serde_json::to_string_pretty(&value).expect("pretty"),
            "{tool} {args}"
        );
        if let Some((key, count)) = rows {
            assert_eq!(
                value[key].as_array().map(Vec::len),
                Some(count),
                "{tool} {args}"
            );
            assert_eq!(value["count"], json!(count), "{tool} {args}");
        }
    }
}
