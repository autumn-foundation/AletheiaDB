//! Warden: a write that the log cannot read back must be refused at commit.
//!
//! Threat model: an attacker who holds a `writer` API key can stop the database
//! from ever opening again with one `create_node` call of less than 1 MB, and no
//! operator did anything the docs told them not to do. The reader of a property
//! map refuses more than `MAX_PROPERTY_MAP_CAPACITY` entries, but the writer did
//! not check. So the commit was acknowledged, and the next open failed on that
//! log entry, also after a clean shutdown. All data in the database was then out
//! of reach.
//!
//! Each test sends the write, closes the database, and opens it again.
//!
//! Run with: `cargo test --test integration --features mcp-server warden_oversized`

#![cfg(feature = "mcp-server")]

use std::path::Path;
use std::sync::Arc;

use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role, SecretString};
use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::core::NodeId;
use aletheiadb::core::property::MAX_PROPERTY_MAP_CAPACITY;
use aletheiadb::mcp::{AletheiaMcpServer, McpAuthConfig};
use serde_json::{Value, json};

/// The most properties that the log reader takes for one entity.
const LIMIT: usize = MAX_PROPERTY_MAP_CAPACITY;
const WRITER_TOKEN: &str = "writer-token-warden-property-count";

fn open(dir: &Path) -> Result<Arc<AletheiaDB>, aletheiadb::Error> {
    AletheiaDB::with_unified_config(durable_config_for_data_dir(dir.to_path_buf())).map(Arc::new)
}

fn writer(db: &Arc<AletheiaDB>) -> AletheiaMcpServer {
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("writer", Role::Writer, WRITER_TOKEN)
        .expect("writer key");
    AletheiaMcpServer::with_auth(
        Arc::clone(db),
        McpAuthConfig::new(AuthMode::Required, store)
            .with_credential(SecretString::new(WRITER_TOKEN)),
    )
}

fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let text = server.dispatch_tool_json(tool, args);
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("{tool} answered non-JSON: {text}"))
}

/// `count` properties whose keys start at number `first`.
fn properties(first: usize, count: usize) -> Value {
    let keys = first..first + count;
    Value::Object(keys.map(|i| (format!("{i:x}"), json!(0))).collect())
}

/// Commit a node before and after `attack`, close the database, and open it
/// again. Returns the answers that `attack` returned, and the open database.
fn survive(
    clean_close: bool,
    attack: impl FnOnce(&AletheiaMcpServer) -> Vec<Value>,
) -> (Vec<Value>, Arc<AletheiaDB>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path()).expect("first open");
    let server = writer(&db);
    let victim = json!({ "label": "Victim", "properties": { "kept": true } });
    let before = call(&server, "create_node", victim.clone());
    let answers = attack(&server);
    let after = call(&server, "create_node", victim);
    drop(server);
    if clean_close {
        drop(db);
    } else {
        db.release_dir_lock_for_crash_test();
        std::mem::forget(db);
    }

    let db = open(dir.path()).unwrap_or_else(|e| panic!("the database does not open again: {e}"));
    for victim in [before, after] {
        let id = victim["id"].as_u64().expect("victim id");
        let node = db
            .get_node(NodeId::new(id).expect("node id"))
            .expect("a committed node is there after the reopen");
        assert!(node.properties.contains_key("kept"));
    }
    (answers, db, dir)
}

fn assert_refused(answer: &Value) {
    let error = &answer["error"];
    assert_eq!(error["code"], json!("FAILED_PRECONDITION"), "{error}");
    assert_eq!(error["retriable"], json!(false), "{error}");
    let message = error["message"].as_str().expect("message");
    assert!(message.contains("100000"), "names the limit: {message}");
}

#[test]
fn an_oversized_node_does_not_stop_the_next_open() {
    for clean_close in [true, false] {
        let (answers, db, _dir) = survive(clean_close, |server| {
            let node = json!({ "label": "Big", "properties": properties(0, LIMIT + 1) });
            assert!(node.to_string().len() < 1_000_000);
            vec![call(server, "create_node", node)]
        });
        assert_refused(&answers[0]);
        assert_eq!(db.node_count(), 2, "the refused write left nothing");
    }
}

#[test]
fn small_updates_cannot_add_up_to_an_oversized_node() {
    let (answers, db, _dir) = survive(false, |server| {
        let half = LIMIT / 2 + 1;
        let node = json!({ "label": "Big", "properties": properties(0, half) });
        let id = call(server, "create_node", node)["id"].clone();
        let more = json!({ "node_id": id, "properties": properties(half, half) });
        vec![id, call(server, "update_node", more)]
    });
    assert_refused(&answers[1]);
    let id = NodeId::new(answers[0].as_u64().expect("id")).expect("node id");
    let node = db.get_node(id).expect("the node before the refused update");
    assert_eq!(node.properties.len(), LIMIT / 2 + 1);
}

#[test]
fn an_oversized_edge_does_not_stop_the_next_open() {
    let (answers, db, _dir) = survive(false, |server| {
        let end = call(server, "create_node", json!({ "label": "End" }))["id"].clone();
        let edge = |properties| json!({ "source_id": end, "target_id": end, "label": "BIG", "properties": properties });
        let half = LIMIT / 2 + 1;
        let id = call(server, "create_edge", edge(properties(0, half)))["id"].clone();
        let more = json!({ "edge_id": id, "properties": properties(half, half) });
        vec![
            call(server, "create_edge", edge(properties(0, LIMIT + 1))),
            call(server, "update_edge", more),
        ]
    });
    answers.iter().for_each(assert_refused);
    assert_eq!(db.edge_count(), 1);
}

/// A batch is one transaction, so the oversized operation stops all of it.
#[test]
fn an_oversized_operation_stops_its_whole_batch() {
    let (answers, db, _dir) = survive(false, |server| {
        let batch = json!({ "operations": [
            { "op": "create_node", "label": "Small" },
            { "op": "create_node", "label": "Big", "properties": properties(0, LIMIT + 1) },
        ]});
        vec![call(server, "apply_batch", batch)]
    });
    assert!(answers[0].get("error").is_some(), "{}", answers[0]);
    assert_eq!(db.node_count(), 2);
}

/// The largest map that the reader takes is still a good write.
#[test]
fn a_node_at_the_limit_survives_a_reopen() {
    let (answers, db, _dir) = survive(false, |server| {
        let node = json!({ "label": "Big", "properties": properties(0, LIMIT) });
        vec![call(server, "create_node", node)["id"].clone()]
    });
    let id = NodeId::new(answers[0].as_u64().expect("id")).expect("node id");
    let node = db.get_node(id).expect("node at the limit");
    assert_eq!(node.properties.len(), LIMIT);
}
