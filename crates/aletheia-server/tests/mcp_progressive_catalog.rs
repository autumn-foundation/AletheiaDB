//! Progressive MCP tool catalog (Issue #3916).
//!
//! `tools/list` shows the core tools plus `search_tools` and `call_tool`.
//! The `/mcp` gate checks RBAC against the INNER tool of a `call_tool`.

use std::collections::BTreeSet;
use std::sync::Arc;

use aletheia_server::{SecurityConfig, try_build_server_client};
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use autumn_web::mcp::McpCatalog;
use autumn_web::test::TestClient;
use serde_json::{Value, json};

const READER: &str = "reader-token-abcdefghijklmnop";
const WRITER: &str = "writer-token-abcdefghijklmnop";

fn client(catalog: McpCatalog) -> (TestClient, Arc<AletheiaDB>) {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("reader", Role::Reader, READER)
        .expect("reader");
    store
        .insert_bootstrap_key("writer", Role::Writer, WRITER)
        .expect("writer");
    let cfg = SecurityConfig::new(store, AuthMode::Required).with_mcp_catalog(catalog);
    let c = try_build_server_client(Arc::clone(&db), cfg).expect("client");
    (c, db)
}

async fn rpc(c: &TestClient, token: &str, body: Value) -> (u16, Value) {
    let r = c
        .post("/mcp")
        .header("authorization", &format!("Bearer {token}"))
        .json(&body)
        .send()
        .await;
    let status = r.status.as_u16();
    (
        status,
        serde_json::from_str(&r.text()).unwrap_or(Value::Null),
    )
}

fn names(list: &Value) -> BTreeSet<String> {
    list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().expect("name").to_owned())
        .collect()
}

async fn list_names(c: &TestClient) -> BTreeSet<String> {
    let (s, v) = rpc(
        c,
        READER,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    names(&v)
}

fn call(name: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":args}})
}

fn call_tool(inner: &str, args: Value) -> Value {
    call("call_tool", json!({ "name": inner, "arguments": args }))
}

#[tokio::test]
async fn list_shows_core_tools_and_meta_tools_only() {
    let (full, _) = client(McpCatalog::Full);
    let (prog, _) = client(McpCatalog::Progressive);
    let all = list_names(&full).await;
    let short = list_names(&prog).await;
    assert!(
        short.contains("search_tools") && short.contains("call_tool"),
        "{short:?}"
    );
    assert!(
        short.contains("get_node") && short.contains("query"),
        "{short:?}"
    );
    assert!(!short.contains("erase_subject"), "{short:?}");
    assert!(short.len() < 25, "short list: {}", short.len());
    assert!(all.len() > 60, "full list: {}", all.len());
}

#[tokio::test]
async fn search_tools_finds_the_whole_full_catalog() {
    let (full, _) = client(McpCatalog::Full);
    let (prog, _) = client(McpCatalog::Progressive);
    let want = list_names(&full).await;
    let mut got = BTreeSet::new();
    let mut offset = 0u64;
    loop {
        let (s, v) = rpc(
            &prog,
            READER,
            call(
                "search_tools",
                json!({"detail":"name","limit":50,"offset":offset}),
            ),
        )
        .await;
        assert_eq!(s, 200, "{v}");
        let found = &v["result"]["structuredContent"];
        let page = found["tools"].as_array().expect("tools");
        if page.is_empty() {
            break;
        }
        for t in page {
            got.insert(t["name"].as_str().expect("name").to_owned());
        }
        offset += page.len() as u64;
        if offset >= found["total"].as_u64().expect("total") {
            break;
        }
    }
    assert_eq!(got, want, "search covers the same tools as the full list");
}

#[tokio::test]
async fn call_tool_runs_a_permitted_inner_tool() {
    let (c, _) = client(McpCatalog::Progressive);
    let (s, v) = rpc(
        &c,
        WRITER,
        call_tool("create_node", json!({"body":{"label":"P","properties":{}}})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = rpc(&c, READER, call_tool("count_nodes", json!({}))).await;
    assert_eq!(s, 200, "{v}");
}

#[tokio::test]
async fn call_tool_denies_inner_tool_above_the_role() {
    let (c, db) = client(McpCatalog::Progressive);
    let (s, v) = rpc(
        &c,
        READER,
        call_tool("create_node", json!({"body":{"label":"P","properties":{}}})),
    )
    .await;
    assert_eq!(s, 403, "reader cannot write via call_tool: {v}");
    assert_eq!(v["error"]["code"], "PERMISSION_DENIED", "{v}");
    assert_eq!(db.node_count(), 0, "nothing written");
    let (s, v) = rpc(&c, WRITER, call_tool("erase_subject", json!({"body":{}}))).await;
    assert_eq!(s, 403, "writer cannot reach admin tool via call_tool: {v}");
}

#[tokio::test]
async fn call_tool_unroutable_frames_are_refused() {
    let (c, _) = client(McpCatalog::Progressive);
    for args in [
        json!({}),
        json!({"name": 7}),
        json!({"name":"call_tool","arguments":{}}),
        json!({"name":"search_tools"}),
    ] {
        let (s, v) = rpc(&c, WRITER, call("call_tool", args.clone())).await;
        assert_eq!(s, 400, "refused fail-closed for {args}: {v}");
    }
}

#[tokio::test]
async fn search_tools_needs_authentication() {
    let (c, _) = client(McpCatalog::Progressive);
    let r = c
        .post("/mcp")
        .json(&call("search_tools", json!({})))
        .send()
        .await;
    assert_eq!(r.status.as_u16(), 401);
}
