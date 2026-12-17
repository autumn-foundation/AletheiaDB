//! `POST /lineage/upstream` and `POST /lineage/downstream` must honor
//! the MCP result and pagination caps.
//!
//! Before the caps, a caller with a `reader` API key for `aletheia-daemon`
//! could make the server walk and serialize the whole
//! derivation closure of a fact in one request, by sending a `limit` or an
//! `offset` far above the 10,000 caps every other paginated read tool applies.
//! These routes forward inline on a runtime worker, with no in-flight slot, no
//! wall-clock timeout and no byte cap, so the closure size alone bounds the
//! work and the response. The main crate's `tests/lineage_limits.rs`
//! drives the same case through the MCP tool dispatcher.

use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::core::NodeId;
use aletheiadb::core::lineage::LineageRef;
use aletheiadb::{AletheiaDB, PropertyMap, WriteOps};
use autumn_web::test::TestClient;
use serde_json::{Value, json};

const READER_TOKEN: &str = "reader-token-warden-lineage-http-01";

/// The documented per-call result cap of the MCP read tools.
const MAX_RESULT_LIMIT: usize = 10_000;

/// Sources of the seeded fact: more than one capped page.
const SOURCES: usize = MAX_RESULT_LIMIT + 50;

/// A database holding `SOURCES` source facts and one fact derived from all of
/// them. Returns the database and the derived fact's `(id, version)`.
fn seeded_db() -> (Arc<AletheiaDB>, u64, u64) {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let mut ids: Vec<NodeId> = Vec::with_capacity(SOURCES);
    // One transaction per 500 sources: a transaction's WAL batch must fit the
    // ring buffer.
    for chunk in (0..SOURCES).collect::<Vec<_>>().chunks(500) {
        let mut tx = db.write_transaction().expect("tx");
        for _ in chunk {
            ids.push(tx.create_node("Doc", PropertyMap::new()).expect("node"));
        }
        tx.commit().expect("commit");
    }
    let refs: Vec<LineageRef> = ids
        .iter()
        .map(|id| db.node_lineage_ref(*id).expect("source version"))
        .collect();
    let claim = db
        .create_node_with_lineage("Claim", PropertyMap::new(), &refs)
        .expect("derived fact");
    let version = db.node_lineage_ref(claim).expect("claim version").version;
    (db, claim.as_u64(), version.as_u64())
}

fn client(db: Arc<AletheiaDB>) -> TestClient {
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("reader", Role::Reader, READER_TOKEN)
        .expect("reader key");
    build_server_client(db, store, AuthMode::Required)
}

async fn post(client: &TestClient, uri: &str, body: &Value) -> (u16, Value) {
    let resp = client
        .post(uri)
        .header("authorization", &format!("Bearer {READER_TOKEN}"))
        .json(body)
        .send()
        .await;
    let status = resp.status.as_u16();
    let body: Value = serde_json::from_str(&resp.text()).expect("JSON body");
    (status, body)
}

#[tokio::test]
async fn reader_cannot_fetch_more_than_the_cap_over_http() {
    let (db, id, version) = seeded_db();
    let client = client(db);

    let (status, body) = post(
        &client,
        "/lineage/upstream",
        &json!({
            "entity_kind": "node", "id": id, "version": version,
            "limit": 1_000_000_000_u64,
        }),
    )
    .await;

    assert_eq!(status, 200, "{}", body["error"]);
    let got = body["entries"].as_array().map_or(0, Vec::len);
    assert!(
        got <= MAX_RESULT_LIMIT,
        "a reader got {got} lineage entries in one request; the cap is {MAX_RESULT_LIMIT}"
    );
    assert_eq!(body["has_more"], json!(true));
}
