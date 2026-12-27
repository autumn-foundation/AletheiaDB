//! The daemon's `/mcp` describes and accepts the stdio argument shape
//! (Issue #4009).
//!
//! Oracle: the stdio server. `tools/list` must give the same input schemas, and
//! a flat `tools/call` must give the same answer as the stdio dispatch over the
//! same database.

use std::collections::BTreeMap;
use std::sync::Arc;

use aletheia_server::{SecurityConfig, try_build_server_client};
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore};
use aletheiadb::mcp::AletheiaMcpServer;
use autumn_web::mcp::McpCatalog;
use autumn_web::test::TestClient;
use serde_json::{Value, json};

fn client(catalog: McpCatalog) -> (TestClient, AletheiaMcpServer) {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let cfg = SecurityConfig::new(Arc::new(AuthStore::new()), AuthMode::Anonymous)
        .with_mcp_catalog(catalog);
    let client = try_build_server_client(Arc::clone(&db), cfg).expect("client");
    (client, AletheiaMcpServer::new(db))
}

async fn post(c: &TestClient, body: Value) -> Value {
    let r = c.post("/mcp").json(&body).send().await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.text());
    serde_json::from_str(&r.text()).expect("JSON-RPC body")
}

fn frame(name: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":name,"arguments":args}})
}

/// Call a tool and return its JSON payload.
async fn call(c: &TestClient, name: &str, args: Value) -> Value {
    let v = post(c, frame(name, args)).await;
    let text = v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{name}: no tool result in {v}"));
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

fn stdio(server: &AletheiaMcpServer, name: &str, args: Value) -> Value {
    serde_json::from_str(&server.dispatch_tool_json(name, args)).expect("stdio JSON")
}

fn stdio_schemas() -> BTreeMap<String, Value> {
    AletheiaMcpServer::tool_input_schemas()
        .into_iter()
        .map(|(name, schema)| (name, Value::Object(schema)))
        .collect()
}

fn assert_stdio_schemas(tools: &Value) -> usize {
    let want = stdio_schemas();
    let mut checked = 0;
    for tool in tools.as_array().expect("tools array") {
        let name = tool["name"].as_str().expect("name");
        if name == "search_tools" || name == "call_tool" {
            continue;
        }
        assert_eq!(tool["inputSchema"], want[name], "{name}");
        checked += 1;
    }
    checked
}

/// Two `A` nodes and one `B` node, joined by `KNOWS` edges from node 0.
async fn seed(c: &TestClient) {
    for (label, name, age) in [("A", "Ada", 30), ("B", "Bob", 30), ("A", "Cy", 40)] {
        let made = call(
            c,
            "create_node",
            json!({"label": label, "properties": {"name": name, "age": age}}),
        )
        .await;
        assert_eq!(made["label"], label, "{made}");
    }
    for target in [1, 2] {
        let made = call(
            c,
            "create_edge",
            json!({"source_id": 0, "target_id": target, "label": "KNOWS"}),
        )
        .await;
        assert!(made.get("error").is_none(), "{made}");
    }
}

#[tokio::test]
async fn full_catalog_lists_the_stdio_schemas() {
    let (c, _) = client(McpCatalog::Full);
    let v = post(&c, json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    assert_eq!(
        assert_stdio_schemas(&v["result"]["tools"]),
        stdio_schemas().len()
    );
}

#[tokio::test]
async fn progressive_catalog_and_batches_list_the_stdio_schemas() {
    let (c, _) = client(McpCatalog::Progressive);
    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    let v = post(&c, list.clone()).await;
    assert_eq!(
        assert_stdio_schemas(&v["result"]["tools"]),
        aletheia_server::app::CORE_TOOLS.len()
    );
    let v = post(&c, json!([{"jsonrpc":"2.0","id":0,"method":"ping"}, list])).await;
    assert_eq!(
        assert_stdio_schemas(&v[1]["result"]["tools"]),
        aletheia_server::app::CORE_TOOLS.len()
    );
}

#[tokio::test]
async fn search_tools_gives_the_stdio_schemas() {
    let (c, _) = client(McpCatalog::Progressive);
    let v = post(
        &c,
        frame(
            "search_tools",
            json!({"query":"count nodes","detail":"full"}),
        ),
    )
    .await;
    let found = &v["result"]["structuredContent"];
    assert!(assert_stdio_schemas(&found["tools"]) > 0, "{v}");
    let text: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().expect("text"))
            .expect("text is JSON");
    assert_eq!(&text, found, "text and structured content agree");
}

/// Every documented flat read gives the stdio answer.
#[tokio::test]
async fn flat_reads_match_stdio() {
    let (c, server) = client(McpCatalog::Full);
    seed(&c).await;
    for (name, args) in [
        ("count_nodes", json!({"label": "A"})),
        ("count_nodes", json!({})),
        ("count_edges", json!({"label": "NOPE"})),
        ("list_nodes", json!({"label": "A"})),
        ("list_nodes", json!({"label": "A", "limit": 1, "offset": 1})),
        // A number stays a number: "30" is not 30.
        (
            "list_nodes",
            json!({"label": "A", "property_key": "age", "property_value": 30}),
        ),
        (
            "list_nodes",
            json!({"label": "A", "property_key": "age", "property_value": "30"}),
        ),
        (
            "list_nodes",
            json!({"label": "A", "property_key": "name", "property_value": "Ada"}),
        ),
        (
            "list_nodes",
            json!({"label": "A", "namespace": ["default"]}),
        ),
        (
            "list_nodes",
            json!({"label": "A", "namespace": ["default", "agent:x"]}),
        ),
        ("get_node", json!({"node_id": 0})),
        ("get_node", json!({"node_id": 999})),
        (
            "get_node",
            json!({"node_id": 0, "max_response_tokens": 120, "priority_properties": ["name", "age"]}),
        ),
        (
            "get_node",
            json!({"node_id": 0, "max_response_tokens": 120, "priority_properties": ["name"]}),
        ),
        ("get_node", json!({"node_id": 0, "priority_properties": []})),
        ("get_edge", json!({"edge_id": 0})),
        ("get_node_history", json!({"node_id": 0})),
        ("get_edge_history", json!({"edge_id": 1})),
        (
            "get_outgoing_edges",
            json!({"node_id": 0, "label": "KNOWS"}),
        ),
        ("get_incoming_edges", json!({"node_id": 2})),
        (
            "traverse",
            json!({"start_node_id": 0, "edge_label": "KNOWS", "depth": 2}),
        ),
        ("temporal_extent", json!({"by_label": true})),
        ("get_schema", json!({"label": null})),
        ("list_namespaces", json!({})),
        (
            "query",
            json!({"query": "MATCH (n:A) RETURN n", "language": "aql"}),
        ),
    ] {
        let want = stdio(&server, name, args.clone());
        assert_eq!(call(&c, name, args.clone()).await, want, "{name} {args}");
    }
}

/// The token budget reaches the reads that take a JSON body.
#[tokio::test]
async fn budget_arguments_reach_the_body_reads() {
    let (c, server) = client(McpCatalog::Full);
    for (name, args) in [
        ("get_belief_revisions", json!({"entity_kind":"node","id":0})),
        ("list_drift_monitors", json!({})),
        ("query_drift_alarms", json!({})),
        (
            "contradiction_genealogy",
            json!({"entity_kind":"node","id":0,"property":"p"}),
        ),
        ("find_contradictions", json!({})),
        (
            "trust_breakdown",
            json!({"entity_kind":"node","id":0,"version":0}),
        ),
    ] {
        for (key, bad) in [
            ("max_response_tokens", json!(0)),
            ("max_response_bytes", json!(0)),
        ] {
            let mut args = args.clone();
            args[key] = bad;
            let want = stdio(&server, name, args.clone());
            assert_eq!(want["error"]["code"], "INVALID_ARGUMENT", "{name}: {want}");
            assert_eq!(call(&c, name, args).await, want, "{name} {key}");
        }
    }
}

#[tokio::test]
async fn call_tool_takes_flat_inner_arguments() {
    let (c, _) = client(McpCatalog::Progressive);
    seed(&c).await;
    let inner = |name: &str, args: Value| json!({"name": name, "arguments": args});
    let v = call(&c, "call_tool", inner("count_nodes", json!({"label":"A"}))).await;
    assert_eq!(v["count"], 2, "{v}");
    let v = call(&c, "call_tool", inner("get_node", json!({"node_id":1}))).await;
    assert_eq!(v["label"], "B", "{v}");
}

/// A client written for the old wrapped shape keeps working.
#[tokio::test]
async fn wrapped_arguments_still_work() {
    let (c, _) = client(McpCatalog::Full);
    let v = call(&c, "create_node", json!({"body":{"label":"A"}})).await;
    assert_eq!(v["label"], "A", "{v}");
    let v = call(&c, "create_node", json!({"body":{"label":"B"}})).await;
    assert_eq!(v["label"], "B", "{v}");
    let v = call(&c, "count_nodes", json!({"query":{"label":"A"}})).await;
    assert_eq!(v["count"], 1, "{v}");
    let v = call(
        &c,
        "get_node",
        json!({"id":"1","query":{"include_vectors":true}}),
    )
    .await;
    assert_eq!(v["label"], "B", "{v}");
}

#[tokio::test]
async fn unusable_arguments_are_named_in_the_error() {
    let (c, _) = client(McpCatalog::Full);
    for (name, args, needle) in [
        ("get_node", json!({}), "`node_id`"),
        ("get_edge", json!({"include_vectors": true}), "`edge_id`"),
        (
            "count_nodes",
            json!({"label": "A", "query": {"label": "B"}}),
            "`label`",
        ),
        ("get_node", json!({"node_id": 1, "id": 2}), "`node_id`"),
    ] {
        let v = post(&c, frame(name, args)).await;
        assert_eq!(v["error"]["code"], -32602, "{v}");
        assert_eq!(v["id"], 7, "{v}");
        let message = v["error"]["message"].as_str().expect("message");
        assert!(message.contains(needle), "{message}");
    }
}

/// A cursor continuation carries the token alone, also for the reads whose
/// route has the node id in its path.
#[tokio::test]
async fn cursor_continuation_needs_only_the_token() {
    let (c, _) = client(McpCatalog::Full);
    seed(&c).await;
    for (name, args) in [
        ("get_outgoing_edges", json!({"node_id": 0})),
        ("list_nodes", json!({"label": "A"})),
        (
            "query",
            json!({"language": "aql", "query": "MATCH (n:A) RETURN n"}),
        ),
    ] {
        let mut args = args;
        args["use_cursor"] = json!(true);
        args["limit"] = json!(1);
        let first = call(&c, name, args).await;
        let token = first["cursor"]
            .as_str()
            .or_else(|| first["next_cursor"].as_str())
            .unwrap_or_else(|| panic!("{name}: no cursor in {first}"));
        let next = call(&c, name, json!({"cursor": token})).await;
        assert!(next.get("error").is_none(), "{name}: {next}");
        let count = next.get("count").or_else(|| next.get("row_count"));
        assert_eq!(count, Some(&json!(1)), "{name}: {next}");
    }
}

/// `GET /nodes` takes a property value that is not a string as JSON text.
#[tokio::test]
async fn http_property_value_json_is_checked() {
    let (c, _) = client(McpCatalog::Full);
    seed(&c).await;
    for (query, status, needle) in [
        ("property_value_json=30", 200, "Ada"),
        ("property_value_json=nope", 400, "not JSON"),
        ("property_value_json=30&property_value=30", 400, "not both"),
    ] {
        let r = c
            .get(&format!("/nodes?label=A&property_key=age&{query}"))
            .send()
            .await;
        assert_eq!(r.status.as_u16(), status, "{query}: {}", r.text());
        assert!(r.text().contains(needle), "{query}: {}", r.text());
    }
}
