//! A revoke that is repeated after a failed save must reach the disk.
//!
//! Threat model: an attacker holds a leaked reader key. The admin revokes it
//! while the disk is full, so `POST /admin/keys/revoke` answers `500`.
//! `security-quickstart.md` tells the admin to fix the disk and to send the
//! revoke again. Before the fix, the second revoke answered `404` ("no key with
//! id") and wrote nothing, so the key file still held the key. The next restart
//! of the server loaded it, and the attacker's key worked again.

use std::path::Path;
use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use autumn_web::test::{TestClient, TestResponse};
use serde_json::{Value, json};

const ADMIN_TOKEN: &str = "warden-admin-token-abcdefghijklmnop";

/// Start a server on the key file at `path`, as the daemon does.
fn start(path: &Path) -> TestClient {
    let store = AuthStore::with_persistence(path).expect("open key store");
    store
        .insert_bootstrap_key("admin", Role::Admin, ADMIN_TOKEN)
        .expect("admin key");
    let db = Arc::new(AletheiaDB::new().expect("create db"));
    build_server_client(db, Arc::new(store), AuthMode::Required)
}

async fn admin_post(client: &TestClient, path: &str, body: Value) -> TestResponse {
    client
        .post(path)
        .header("authorization", &format!("Bearer {ADMIN_TOKEN}"))
        .json(&body)
        .send()
        .await
}

/// Create a reader key and return its id and its plaintext.
async fn create_reader(client: &TestClient, name: &str) -> (String, String) {
    let resp = admin_post(
        client,
        "/admin/keys",
        json!({ "name": name, "role": "reader" }),
    )
    .await;
    assert_eq!(resp.status.as_u16(), 200, "create key: {}", resp.text());
    let body: Value = serde_json::from_str(&resp.text()).expect("json");
    let field = |name: &str| body["data"][name].as_str().expect("string").to_owned();
    (field("id"), field("key"))
}

async fn read_status(client: &TestClient, key: &str) -> u16 {
    client
        .get("/nodes")
        .header("authorization", &format!("Bearer {key}"))
        .send()
        .await
        .status
        .as_u16()
}

#[tokio::test]
async fn a_repeated_revoke_survives_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("auth").join("keys.json");
    let server = start(&path);
    let (leaked_id, leaked_key) = create_reader(&server, "leaked").await;
    let (_, other_key) = create_reader(&server, "other").await;
    assert_eq!(read_status(&server, &leaked_key).await, 200);

    // The save cannot create its temp file, as on a full disk. A directory in
    // its place also stops a test that runs as root.
    let blocker = path.with_extension("tmp");
    std::fs::create_dir(&blocker).expect("block the save");
    let revoke = json!({ "id": leaked_id });
    let failed = admin_post(&server, "/admin/keys/revoke", revoke.clone()).await;
    assert_eq!(failed.status.as_u16(), 500, "{}", failed.text());
    assert_eq!(read_status(&server, &leaked_key).await, 401);

    // The documented recovery: fix the disk, then send the revoke again.
    std::fs::remove_dir(&blocker).expect("unblock the save");
    let repeated = admin_post(&server, "/admin/keys/revoke", revoke).await;
    let repeated = (repeated.status.as_u16(), repeated.text());

    drop(server);
    let restarted = start(&path);
    let after_restart = read_status(&restarted, &leaked_key).await;
    assert_eq!(
        after_restart, 401,
        "the revoked key works again after a restart; the repeated revoke answered {repeated:?}"
    );
    assert_eq!(repeated.0, 200, "{}", repeated.1);
    assert_eq!(read_status(&restarted, &other_key).await, 200);
}
