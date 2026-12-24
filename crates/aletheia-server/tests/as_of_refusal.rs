//! Issue #4045 on the daemon: a route whose tool takes no `as_of_*` argument
//! refuses one, over plain HTTP and over `/mcp`. The routes deserialize into
//! typed structs, which drop unknown keys, so the check runs before them, on
//! the raw query string and body of every tool route (Issue #4150).

use std::collections::HashMap;
use std::sync::Arc;

use aletheia_server::{
    SecurityConfig, all_routes, build_server_client, build_server_client_with_config,
};
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::mcp::AletheiaMcpServer;
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use autumn_web::test::TestClient;
use serde_json::{Value, json};

const AS_OF_KEYS: [&str; 2] = ["as_of_valid_time", "as_of_transaction_time"];
const PAST: &str = "2000-01-01T00:00:00Z";

fn client() -> TestClient {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    db.create_node("Person", PropertyMapBuilder::new().insert("n", 1).build())
        .expect("node");
    build_server_client(db, Arc::new(AuthStore::new()), AuthMode::Anonymous)
}

fn assert_refused(value: &Value, tool: &str, field: &str) {
    let error = &value["error"];
    assert_eq!(error["code"], "INVALID_ARGUMENT", "{tool} {field}: {value}");
    assert_eq!(error["details"]["field"], field, "{tool}: {value}");
    assert_eq!(error["details"]["tool"], tool, "{tool}: {value}");
    assert_eq!(
        error["details"]["reason"], "as_of_not_supported",
        "{tool}: {value}"
    );
}

/// Send `field` to a route, in the query string or in the JSON body.
async fn send(c: &TestClient, method: &str, path: &str, field: &str, in_body: bool) -> Value {
    let body = if in_body {
        json!({ field: PAST })
    } else {
        json!({})
    };
    let uri = if in_body {
        path.to_owned()
    } else {
        format!("{path}?{field}={PAST}")
    };
    let r = match method {
        "GET" => c.get(&uri).send().await,
        "POST" => c.post(&uri).json(&body).send().await,
        other => panic!("{path}: no test for {other}"),
    };
    serde_json::from_str(&r.text()).unwrap_or_else(|e| panic!("{path}: {e}: {}", r.text()))
}

/// Walks every tool route, so a route added later is covered too: a key that
/// the tool's schema lists gets past the check, and any other is refused.
#[tokio::test]
async fn every_tool_route_refuses_exactly_the_as_of_keys_it_does_not_take() {
    let schemas: HashMap<_, _> = AletheiaMcpServer::tool_input_schemas()
        .into_iter()
        .collect();
    let c = client();
    let (mut refused, mut accepted) = (0, 0);
    for route in all_routes() {
        let doc = &route.api_doc;
        if !doc.mcp_tool {
            continue;
        }
        let tool = doc.operation_id;
        let params = schemas
            .get(tool)
            .unwrap_or_else(|| panic!("{tool} has no schema"))
            .get("properties");
        let path = doc
            .path_params
            .iter()
            .fold(doc.path.to_owned(), |path, param| {
                path.replace(&format!("{{{param}}}"), "0")
            });
        for field in AS_OF_KEYS {
            let takes = params.is_some_and(|p| p.get(field).is_some());
            for in_body in [false, true] {
                if in_body && doc.request_body.is_none() {
                    continue;
                }
                let value = send(&c, doc.method, &path, field, in_body).await;
                if takes {
                    accepted += 1;
                    assert_ne!(
                        value["error"]["details"]["reason"], "as_of_not_supported",
                        "{tool}: {value}"
                    );
                } else {
                    refused += 1;
                    assert_refused(&value, tool, field);
                }
            }
        }
    }
    assert!(refused > 100, "only {refused} refusals checked");
    assert!(accepted >= 4, "only {accepted} accepted keys checked");
}

/// The refusal comes after authentication and the role check, and a refused
/// write writes nothing.
#[tokio::test]
async fn the_refusal_does_not_bypass_auth() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let store = Arc::new(AuthStore::new());
    for (name, role) in [("reader", Role::Reader), ("writer", Role::Writer)] {
        store
            .insert_bootstrap_key(name, role, &format!("{name}-key-0123456789abcdef"))
            .expect("key");
    }
    let c = build_server_client(Arc::clone(&db), store, AuthMode::Required);
    let body = json!({"label": "P", "properties": {}, "as_of_valid_time": PAST});

    for (key, status, code) in [
        (None, 401, "UNAUTHENTICATED"),
        (Some("wrong"), 401, "UNAUTHENTICATED"),
        (
            Some("reader-key-0123456789abcdef"),
            403,
            "PERMISSION_DENIED",
        ),
        (Some("writer-key-0123456789abcdef"), 200, "INVALID_ARGUMENT"),
    ] {
        let mut request = c.post("/nodes").json(&body);
        if let Some(key) = key {
            request = request.header("x-api-key", key);
        }
        let r = request.send().await;
        let value: Value = serde_json::from_str(&r.text()).expect("json");
        assert_eq!(r.status.as_u16(), status, "{key:?}: {value}");
        assert_eq!(value["error"]["code"], code, "{key:?}: {value}");
    }
    assert_eq!(db.node_count(), 0);
}

/// The check reads the body, so the route must still see all of it, and the
/// body cap must still hold.
#[tokio::test]
async fn a_checked_body_reaches_the_route_and_keeps_its_cap() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let cfg = SecurityConfig::new(Arc::new(AuthStore::new()), AuthMode::Anonymous)
        .with_max_request_body_bytes(1024);
    let c = build_server_client_with_config(Arc::clone(&db), cfg);

    // Null counts as absent, and a property may have the name.
    let r = c
        .post("/nodes")
        .json(&json!({
            "label": "P",
            "properties": {"as_of_valid_time": PAST},
            "as_of_valid_time": null,
        }))
        .send()
        .await;
    let value: Value = serde_json::from_str(&r.text()).expect("json");
    assert!(value.get("error").is_none(), "{value}");
    assert_eq!(db.node_count(), 1);

    let r = c
        .post("/nodes")
        .json(&json!({"label": "P", "properties": {"text": "x".repeat(2048)}}))
        .send()
        .await;
    let value: Value = serde_json::from_str(&r.text()).expect("json");
    assert_eq!(r.status.as_u16(), 413, "{value}");
    assert_eq!(value["error"]["code"], "RESOURCE_EXHAUSTED", "{value}");
    assert_eq!(db.node_count(), 1);
}

#[tokio::test]
async fn mcp_calls_refuse_as_of() {
    let c = client();
    for (tool, arguments) in [
        (
            "get_node",
            json!({"id": 0, "query": {"as_of_valid_time": PAST}}),
        ),
        // Flat arguments, the shape the listed schemas describe (#4009).
        ("get_node", json!({"node_id": 0, "as_of_valid_time": PAST})),
        ("count_nodes", json!({"as_of_valid_time": PAST})),
        (
            "get_outgoing_edges",
            json!({"node_id": 0, "as_of_valid_time": PAST}),
        ),
        (
            "find_similar",
            json!({"property_name": "v", "embedding": [0.1], "as_of_valid_time": PAST}),
        ),
        // A route that has no field for the key.
        (
            "get_node_history",
            json!({"node_id": 0, "as_of_valid_time": PAST}),
        ),
        (
            "create_node",
            json!({"label": "P", "properties": {}, "as_of_valid_time": PAST}),
        ),
        ("list_nodes", json!({"query": {"as_of_valid_time": PAST}})),
        (
            "hybrid_query",
            json!({"body": {"start_node_id": 0, "as_of_valid_time": PAST}}),
        ),
    ] {
        let r = c
            .post("/mcp")
            .json(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": tool, "arguments": arguments},
            }))
            .send()
            .await;
        let reply: Value = serde_json::from_str(&r.text()).expect("json");
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool}: {reply}"));
        let value = serde_json::from_str(text).expect("tool json");
        assert_refused(&value, tool, "as_of_valid_time");
    }
}

/// The tools that take `as_of_*` still do.
#[tokio::test]
async fn as_of_tools_still_answer() {
    let c = client();
    let r = c
        .get(&format!("/schema?as_of_valid_time={PAST}"))
        .send()
        .await;
    let value: Value = serde_json::from_str(&r.text()).expect("json");
    assert!(value.get("error").is_none(), "{value}");
}
