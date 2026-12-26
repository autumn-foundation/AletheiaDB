//! Warden: the daemon's REST write and admin routes must refuse on a read-only
//! replica, like the MCP surface and the legacy HTTP server do.
//!
//! Threat model: a client holding a writer (or admin) key for an
//! `aletheia-daemon` that runs as a replica (`[replication] primary = ...` in
//! `ALETHEIADB_CONFIG`) changes the replica's state through a REST route.
//! `docs/guides/replication-guide.md` promises that every write and admin
//! surface on a replica answers `FAILED_PRECONDITION` with
//! `details.reason: "read_only_replica"`, `POST /admin/promote` alone excepted,
//! "including `POST /admin/keys` and `POST /admin/keys/revoke`".
//!
//! Graph writes were already refused by `write_transaction`, but the routes
//! that change state without a write transaction were not:
//! `POST /constraints/unique` appended a `DeclareUniqueConstraint` record to
//! the replica's own WAL (it survives a restart and the primary never has it),
//! `POST /vector/indexes`, `POST /namespaces`, and the key lifecycle routes
//! changed the replica's local state, and `POST /subjects/erase` reached the
//! crypto-shred keyring.
//!
//! The fix is in the `Authorized<C>` extractor, the layer every REST handler
//! already passes through, so a new write route is covered by its class.

use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use serde_json::{Value, json};

const ADMIN_TOKEN: &str = "warden-admin-token-abcdefghijklmnop";
const WRITER_TOKEN: &str = "warden-writer-token-abcdefghijklmnop";
const READER_TOKEN: &str = "warden-reader-token-abcdefghijklmnop";

fn keyed_store() -> Arc<AuthStore> {
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("admin", Role::Admin, ADMIN_TOKEN)
        .expect("admin key");
    store
        .insert_bootstrap_key("writer", Role::Writer, WRITER_TOKEN)
        .expect("writer key");
    store
        .insert_bootstrap_key("reader", Role::Reader, READER_TOKEN)
        .expect("reader key");
    store
}

/// A replica-role database seeded (before the role flip) with one node, so
/// the update/delete routes have a real target.
fn replica_db() -> (Arc<AletheiaDB>, u64) {
    let db = Arc::new(AletheiaDB::new().expect("create db"));
    let node = db
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert("email", "sentinel@warden.test")
                .build(),
        )
        .expect("seed node");
    db.enter_replica_mode();
    (db, node.as_u64())
}

fn reason_of(body: &Value) -> Option<&str> {
    body.pointer("/error/details/reason")
        .or_else(|| body.pointer("/details/reason"))
        .and_then(Value::as_str)
}

/// Every write-class and admin-class REST route that changes state, with a
/// request body the handler accepts on a primary.
fn mutating_routes(node: u64) -> Vec<(&'static str, &'static str, Value)> {
    vec![
        // Writer class, no write transaction behind them on trunk.
        (
            "/constraints/unique",
            WRITER_TOKEN,
            json!({"label": "Person", "property": "email"}),
        ),
        (
            "/property/indexes",
            WRITER_TOKEN,
            json!({"label": "Person", "property": "age", "kind": "ordered"}),
        ),
        (
            "/property/indexes/drop",
            WRITER_TOKEN,
            json!({"label": "Person", "property": "age"}),
        ),
        (
            "/vector/indexes",
            WRITER_TOKEN,
            json!({"property_name": "embedding", "dimensions": 4}),
        ),
        (
            "/namespaces",
            WRITER_TOKEN,
            json!({"name": "warden-ns", "description": "sentinel"}),
        ),
        (
            "/drift_monitors",
            WRITER_TOKEN,
            json!({"property_key": "embedding", "metric": "cosine", "threshold": 0.5, "window_micros": 1000}),
        ),
        // Writer class, graph writes.
        (
            "/nodes",
            WRITER_TOKEN,
            json!({"label": "Person", "properties": {"email": "x@warden.test"}}),
        ),
        (
            "/nodes/update",
            WRITER_TOKEN,
            json!({"node_id": node, "properties": {"email": "y@warden.test"}}),
        ),
        ("/nodes/delete", WRITER_TOKEN, json!({"node_id": node})),
        (
            "/edges",
            WRITER_TOKEN,
            json!({"source_id": node, "target_id": node, "label": "SELF", "properties": {}}),
        ),
        // Admin class.
        (
            "/admin/keys",
            ADMIN_TOKEN,
            json!({"name": "minted-on-replica", "role": "admin"}),
        ),
        (
            "/subjects/designate",
            ADMIN_TOKEN,
            json!({"subject_id": "warden", "targets": [{"entity_kind": "node", "id": node}]}),
        ),
        (
            "/subjects/erase",
            ADMIN_TOKEN,
            json!({"subject_id": "warden"}),
        ),
    ]
}

/// RED on trunk: `POST /constraints/unique` with a writer key succeeds on a
/// replica and the constraint is live there (and in the replica's WAL).
#[tokio::test]
async fn writer_cannot_declare_a_unique_constraint_on_a_replica() {
    let (db, _) = replica_db();
    let client = build_server_client(Arc::clone(&db), keyed_store(), AuthMode::Required);

    let resp = client
        .post("/constraints/unique")
        .header("authorization", &format!("Bearer {WRITER_TOKEN}"))
        .json(&json!({"label": "Person", "property": "email"}))
        .send()
        .await;
    let status = resp.status.as_u16();
    let body: Value = resp.json();

    assert!(
        db.list_unique_constraints().is_empty(),
        "the replica accepted a DDL write: constraints now {:?} (status {status}, body {body})",
        db.list_unique_constraints()
    );
    assert_eq!(
        reason_of(&body),
        Some("read_only_replica"),
        "status {status}, body {body}"
    );
}

/// RED on trunk: `POST /admin/keys` mints a working key on a replica, which
/// `replication-guide.md` names as refused.
#[tokio::test]
async fn admin_cannot_mint_or_revoke_keys_on_a_replica() {
    let (db, _) = replica_db();
    let store = keyed_store();
    let before = store.list().len();
    let client = build_server_client(Arc::clone(&db), Arc::clone(&store), AuthMode::Required);

    let resp = client
        .post("/admin/keys")
        .header("authorization", &format!("Bearer {ADMIN_TOKEN}"))
        .json(&json!({"name": "minted-on-replica", "role": "admin"}))
        .send()
        .await;
    let status = resp.status.as_u16();
    let body: Value = resp.json();
    assert_eq!(
        store.list().len(),
        before,
        "the replica minted a key (status {status}, body {body})"
    );
    assert_eq!(status, 412, "body {body}");
    assert_eq!(reason_of(&body), Some("read_only_replica"), "body {body}");

    let writer_id = store.verify(WRITER_TOKEN).expect("writer key").id;
    let resp = client
        .post("/admin/keys/revoke")
        .header("authorization", &format!("Bearer {ADMIN_TOKEN}"))
        .json(&json!({"id": writer_id}))
        .send()
        .await;
    let status = resp.status.as_u16();
    let body: Value = resp.json();
    assert!(
        store.verify(WRITER_TOKEN).is_some(),
        "the replica revoked a key (status {status}, body {body})"
    );
    assert_eq!(status, 412, "body {body}");
    assert_eq!(reason_of(&body), Some("read_only_replica"), "body {body}");
}

/// Variant sweep: every mutating route answers the documented envelope on a
/// replica, and the replica's state does not change.
#[tokio::test]
async fn every_mutating_route_refuses_on_a_replica() {
    let (db, node) = replica_db();
    let store = keyed_store();
    let keys_before = store.list().len();
    let client = build_server_client(Arc::clone(&db), Arc::clone(&store), AuthMode::Required);

    let mut accepted = Vec::new();
    for (route, token, body) in mutating_routes(node) {
        let resp = client
            .post(route)
            .header("authorization", &format!("Bearer {token}"))
            .json(&body)
            .send()
            .await;
        let status = resp.status.as_u16();
        let got: Value = resp.json();
        if reason_of(&got) != Some("read_only_replica") {
            accepted.push(format!("{route} -> {status} {got}"));
        }
    }

    assert!(
        accepted.is_empty(),
        "routes that did not refuse on a replica:\n{}",
        accepted.join("\n")
    );
    assert!(db.list_unique_constraints().is_empty());
    assert!(db.list_vector_indexes().is_empty());
    assert!(db.get_namespace("warden-ns").is_err());
    assert_eq!(db.node_count(), 1);
    assert_eq!(store.list().len(), keys_before);
}

/// Reads and the one documented exception keep working on a replica.
#[tokio::test]
async fn reads_list_keys_and_promote_still_work_on_a_replica() {
    let (db, node) = replica_db();
    let client = build_server_client(Arc::clone(&db), keyed_store(), AuthMode::Required);

    let resp = client
        .get(&format!("/nodes/{node}"))
        .header("authorization", &format!("Bearer {READER_TOKEN}"))
        .send()
        .await;
    assert_eq!(
        resp.status.as_u16(),
        200,
        "reader reads a node on a replica"
    );

    let resp = client
        .get("/admin/keys")
        .header("authorization", &format!("Bearer {ADMIN_TOKEN}"))
        .send()
        .await;
    assert_eq!(resp.status.as_u16(), 200, "admin lists keys on a replica");

    let resp = client
        .post("/admin/promote")
        .header("authorization", &format!("Bearer {ADMIN_TOKEN}"))
        .json(&json!({}))
        .send()
        .await;
    assert_eq!(resp.status.as_u16(), 200, "promote is the exception");
    assert!(!db.is_replica());

    // Writes work again after promotion.
    let resp = client
        .post("/constraints/unique")
        .header("authorization", &format!("Bearer {WRITER_TOKEN}"))
        .json(&json!({"label": "Person", "property": "email"}))
        .send()
        .await;
    let body: Value = resp.json();
    assert_eq!(
        db.list_unique_constraints().len(),
        1,
        "writes work after promotion: {body}"
    );
}
