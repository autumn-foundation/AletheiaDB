//! Warden: a `reader` key must not be able to write through the read-only
//! `query` tool (HTTP `POST /query` and MCP-over-HTTP `tools/call query`).
//!
//! Threat model: an attacker who holds a `reader` API key can delete or modify
//! any node through `POST /query` or the `query` MCP tool, both `read`-class,
//! by writing a Cypher write clause right after a `n.prop` (or `n:Label`)
//! token, e.g. `MATCH (n) WHERE n.flag DELETE n`. The read-only text guard
//! (`detect_mutating_clause`) skipped every keyword after a `.prop` / `:Label`
//! token until the next punctuation, so the statement was classified as a read
//! and the Cypher planner then executed it as a mutation.
//!
//! Each test seeds a sentinel node, sends the attack as the reader, and checks
//! that the sentinel is unchanged and the call was refused as
//! `read_only_violation`.
#![cfg(feature = "cypher")]

use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::core::NodeId;
use aletheiadb::core::property::PropertyValue;
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use autumn_web::test::TestClient;
use serde_json::{Value, json};

const READER_TOKEN: &str = "reader-token-warden-0123456789";
const SENTINEL: &str = "WARDEN_SENTINEL_7f3a";

fn store() -> Arc<AuthStore> {
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("reader", Role::Reader, READER_TOKEN)
        .expect("insert reader key");
    store
}

/// A database holding one `Secret` node with a truthy `flag` property and the
/// sentinel `name`.
fn seeded() -> (Arc<AletheiaDB>, NodeId) {
    let db = Arc::new(AletheiaDB::new().expect("create db"));
    let id = db
        .create_node(
            "Secret",
            PropertyMapBuilder::new()
                .insert("name", SENTINEL)
                .insert("flag", true)
                .build(),
        )
        .expect("seed sentinel");
    (db, id)
}

/// The sentinel node still exists, still carries its name, and gained no
/// `pwned` property.
fn assert_sentinel_intact(db: &AletheiaDB, id: NodeId, attack: &str) {
    assert_eq!(
        db.node_count(),
        1,
        "reader changed the node count via `{attack}`"
    );
    let node = db
        .get_node(id)
        .unwrap_or_else(|e| panic!("reader deleted the sentinel via `{attack}`: {e:?}"));
    assert_eq!(
        node.properties.get("name").and_then(PropertyValue::as_str),
        Some(SENTINEL),
        "reader overwrote the sentinel via `{attack}`"
    );
    assert!(
        node.properties.get("pwned").is_none(),
        "reader set a property via `{attack}`"
    );
}

async fn body_of(resp: autumn_web::test::TestResponse) -> (u16, Value) {
    let status = resp.status.as_u16();
    let text = resp.text();
    let body: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, body)
}

async fn http_query(client: &TestClient, query: &str) -> (u16, Value) {
    let resp = client
        .post("/query")
        .header("authorization", &format!("Bearer {READER_TOKEN}"))
        .json(&json!({ "language": "cypher", "query": query, "namespace": "all" }))
        .send()
        .await;
    body_of(resp).await
}

async fn mcp_query(client: &TestClient, query: &str) -> (u16, Value) {
    let rpc = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "query",
                    "arguments": { "body": {
                        "language": "cypher", "query": query, "namespace": "all" } } }
    });
    let resp = client
        .post("/mcp")
        .header("authorization", &format!("Bearer {READER_TOKEN}"))
        .json(&rpc)
        .send()
        .await;
    body_of(resp).await
}

/// Write clauses placed right after a `.prop` token. Each one ran as a write
/// for a reader on trunk 5db0b74.
const ATTACKS: &[&str] = &[
    "MATCH (n:Secret) WHERE n.flag DELETE n",
    "MATCH (n:Secret) WHERE n.flag DETACH DELETE n",
    "MATCH (n:Secret) WHERE n.flag SET n.pwned = 1 RETURN n",
    "MATCH (n:Secret) WHERE n.flag SET n.name = 'overwritten'",
    "MATCH (n:Secret) WHERE n.flag CREATE (m:Pwned {x: 1})",
];

fn assert_refused_read_only(status: u16, body: &Value, attack: &str) {
    let text = body.to_string();
    assert!(
        text.contains("read_only_violation"),
        "`{attack}` must be refused as read_only_violation (status {status}): {text}"
    );
}

#[tokio::test]
async fn reader_cannot_write_through_http_query_route() {
    for attack in ATTACKS {
        let (db, id) = seeded();
        let client = build_server_client(Arc::clone(&db), store(), AuthMode::Required);
        let (status, body) = http_query(&client, attack).await;
        assert_sentinel_intact(&db, id, attack);
        assert_refused_read_only(status, &body, attack);
    }
}

#[tokio::test]
async fn reader_cannot_write_through_mcp_query_tool() {
    for attack in ATTACKS {
        let (db, id) = seeded();
        let client = build_server_client(Arc::clone(&db), store(), AuthMode::Required);
        let (status, body) = mcp_query(&client, attack).await;
        assert_sentinel_intact(&db, id, attack);
        assert_refused_read_only(status, &body, attack);
    }
}

/// Control: the same reads without a write clause still work for a reader, so
/// the fix does not turn the `query` tool off.
#[tokio::test]
async fn reader_read_queries_still_succeed() {
    let (db, id) = seeded();
    let client = build_server_client(Arc::clone(&db), store(), AuthMode::Required);
    for read in [
        "MATCH (n:Secret) WHERE n.flag = true RETURN n",
        "MATCH (n:Secret) RETURN n.name",
    ] {
        let (status, body) = http_query(&client, read).await;
        assert_eq!(status, 200, "`{read}` must succeed for a reader: {body}");
        assert!(
            body.to_string().contains(SENTINEL),
            "`{read}` returns the sentinel: {body}"
        );
    }
    assert_sentinel_intact(&db, id, "reads");
}
