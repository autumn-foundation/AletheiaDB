//! One `POST /nodes` must not stop the database from opening again.
//!
//! Threat model: an attacker who holds a `writer` API key sends one node with
//! 100,001 properties to the daemon. The body is under 1 MB, and the default
//! body limit is 2 MiB. Before the fix the daemon answered `200`, and no later
//! start could read the log: every open failed with "PropertyMap count 100001
//! exceeds maximum allowed 100000". The sweep of the other write tools is in
//! `tests/integration/warden_oversized_property_map.rs` of the root crate.

use std::path::Path;
use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::config::durable_config_for_data_dir;
use autumn_web::test::TestClient;
use serde_json::{Value, json};

const WRITER_TOKEN: &str = "warden-writer-token-abcdefghijklmnop";

fn start(dir: &Path) -> Result<(TestClient, Arc<AletheiaDB>), aletheiadb::Error> {
    let config = durable_config_for_data_dir(dir.to_path_buf());
    let db = Arc::new(AletheiaDB::with_unified_config(config)?);
    let store = AuthStore::new();
    store
        .insert_bootstrap_key("writer", Role::Writer, WRITER_TOKEN)
        .expect("writer key");
    let client = build_server_client(Arc::clone(&db), Arc::new(store), AuthMode::Required);
    Ok((client, db))
}

async fn post_node(client: &TestClient, body: &Value) -> (u16, String) {
    let resp = client
        .post("/nodes")
        .header("authorization", &format!("Bearer {WRITER_TOKEN}"))
        .json(body)
        .send()
        .await;
    (resp.status.as_u16(), resp.text())
}

#[tokio::test]
async fn an_oversized_node_does_not_stop_the_next_start() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (server, db) = start(dir.path()).expect("first start");
    let kept = post_node(&server, &json!({ "label": "Kept" })).await;
    assert_eq!(kept.0, 200, "{}", kept.1);

    let properties: serde_json::Map<String, Value> =
        (0..100_001).map(|i| (format!("{i:x}"), json!(0))).collect();
    let (status, body) = post_node(
        &server,
        &json!({ "label": "Big", "properties": properties }),
    )
    .await;

    // Stop as a killed process does: no index save.
    db.release_dir_lock_for_crash_test();
    std::mem::forget((server, db));
    if let Err(e) = start(dir.path()) {
        panic!("the server does not start again after the write answered {status}: {e}");
    }
    // A tool route answers a refused write with `200` and the error envelope.
    assert_eq!(status, 200, "{}", &body[..body.len().min(300)]);
    let answer: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(answer["error"]["code"], json!("FAILED_PRECONDITION"));
}
