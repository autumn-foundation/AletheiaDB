//! Issue #4045 on the daemon: a route whose tool takes no `as_of_*` argument
//! refuses one, over plain HTTP and over `/mcp`. The routes deserialize into
//! typed structs, which drop unknown keys, so each must forward these two.

use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::auth::{AuthMode, AuthStore};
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

#[tokio::test]
async fn get_routes_refuse_as_of() {
    let c = client();
    for (path, tool) in [
        ("/nodes/0", "get_node"),
        ("/nodes", "list_nodes"),
        ("/nodes/count", "count_nodes"),
        ("/edges/0", "get_edge"),
        ("/edges", "list_edges"),
        ("/edges/count", "count_edges"),
        ("/nodes/0/edges/outgoing", "get_outgoing_edges"),
        ("/nodes/0/edges/incoming", "get_incoming_edges"),
    ] {
        for field in AS_OF_KEYS {
            let r = c.get(&format!("{path}?{field}={PAST}")).send().await;
            let value = serde_json::from_str(&r.text()).expect("json");
            assert_refused(&value, tool, field);
        }
    }
}

#[tokio::test]
async fn post_routes_refuse_as_of() {
    let c = client();
    for (path, tool) in [
        ("/find_similar", "find_similar"),
        ("/hybrid_query", "hybrid_query"),
        ("/query", "query"),
        ("/semantic_search", "semantic_search"),
        ("/nodes/find_at_time", "find_nodes_at_time"),
        ("/semantic/path", "semantic_path"),
        ("/semantic/analogy", "concept_analogy"),
        ("/semantic/mean", "concept_mean"),
        ("/semantic/duplicates", "find_duplicate_candidates"),
        ("/semantic/horizon", "semantic_horizon"),
        ("/semantic/aspects", "context_aspects"),
    ] {
        for field in AS_OF_KEYS {
            let r = c.post(path).json(&json!({ field: PAST })).send().await;
            let value = serde_json::from_str(&r.text()).expect("json");
            assert_refused(&value, tool, field);
        }
    }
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
