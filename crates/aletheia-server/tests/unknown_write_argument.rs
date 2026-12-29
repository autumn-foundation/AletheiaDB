//! A write route refuses an argument that its tool does not take,
//! over plain HTTP and over `/mcp`. The routes deserialize into typed structs,
//! which drop unknown keys, so the check runs on the raw body.

use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::auth::{AuthMode, AuthStore};
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use autumn_web::test::TestClient;
use serde_json::{Value, json};

const T: &str = "2024-03-31T00:00:00Z";

fn setup() -> (Arc<AletheiaDB>, TestClient) {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let props = || PropertyMapBuilder::new().insert("n", 1).build();
    let a = db.create_node("P", props()).expect("a");
    let b = db.create_node("P", props()).expect("b");
    db.create_edge(a, b, "R", props()).expect("edge");
    let client = build_server_client(
        Arc::clone(&db),
        Arc::new(AuthStore::new()),
        AuthMode::Anonymous,
    );
    (db, client)
}

/// Each write: the route, the tool, and arguments that the tool takes.
fn writes() -> [(&'static str, &'static str, Value); 10] {
    [
        ("/nodes", "create_node", json!({"label": "P"})),
        (
            "/nodes/update",
            "update_node",
            json!({"node_id": 0, "properties": {"n": 2}}),
        ),
        (
            "/edges",
            "create_edge",
            json!({"source_id": 0, "target_id": 1, "label": "R"}),
        ),
        (
            "/edges/update",
            "update_edge",
            json!({"edge_id": 0, "properties": {"n": 2}}),
        ),
        (
            "/batch",
            "apply_batch",
            json!({"operations": [{"op": "create_node", "label": "P"}]}),
        ),
        (
            "/nodes/retract",
            "retract_node",
            json!({"node_id": 0, "detach": true}),
        ),
        ("/edges/retract", "retract_edge", json!({"edge_id": 0})),
        (
            "/nodes/delete",
            "delete_node",
            json!({"node_id": 0, "detach": true}),
        ),
        ("/edges/delete", "delete_edge", json!({"edge_id": 0})),
        (
            "/nodes/delete_cascade",
            "delete_node_cascade",
            json!({"node_id": 0}),
        ),
    ]
}

async fn post(c: &TestClient, path: &str, body: &Value) -> Value {
    let r = c.post(path).json(body).send().await;
    serde_json::from_str(&r.text()).unwrap_or_else(|e| panic!("{path}: {e}: {}", r.text()))
}

async fn call_tool(c: &TestClient, tool: &str, args: &Value) -> Value {
    let frame = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": {"name": tool, "arguments": args}});
    let answer = post(c, "/mcp", &frame).await;
    let text = answer["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{tool}: {answer}"));
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{tool}: {e}: {text}"))
}

fn assert_refused(value: &Value, tool: &str) {
    let error = &value["error"];
    assert_eq!(error["code"], "INVALID_ARGUMENT", "{tool}: {value}");
    let details = &error["details"];
    assert_eq!(details["reason"], "unknown_argument", "{tool}: {value}");
    assert_eq!(details["field"], "valid_from", "{tool}: {value}");
    assert_eq!(details["tool"], tool, "{tool}: {value}");
}

#[tokio::test]
async fn every_write_route_refuses_an_unknown_argument_and_writes_nothing() {
    let (db, c) = setup();
    for (path, tool, mut args) in writes() {
        args["valid_from"] = json!(T);
        assert_refused(&post(&c, path, &args).await, tool);
        assert_refused(&call_tool(&c, tool, &args).await, tool);
        // The wrapped shape that autumn derives from the route.
        assert_refused(&call_tool(&c, tool, &json!({ "body": args })).await, tool);
    }
    assert_eq!((db.node_count(), db.edge_count()), (2, 1));
    let node = call_tool(&c, "get_node", &json!({"node_id": 0})).await;
    assert_eq!(node["properties"]["n"], 1, "{node}");
}

#[tokio::test]
async fn the_same_writes_pass_with_the_arguments_the_tool_takes() {
    for (path, tool, args) in writes() {
        // A database for each call: a second delete finds nothing.
        for value in [
            post(&setup().1, path, &args).await,
            call_tool(&setup().1, tool, &args).await,
            call_tool(&setup().1, tool, &json!({ "body": args })).await,
        ] {
            assert!(value.get("error").is_none(), "{tool}: {value}");
        }
    }
}
