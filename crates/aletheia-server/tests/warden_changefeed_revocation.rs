//! A revoked API key must stop receiving changefeed data.
//!
//! Threat model: an attacker who holds a reader API key (leaked, or held by a
//! departed agent) opens `GET /changes/stream?namespace=all` on
//! `aletheia-daemon`. The operator notices and revokes the key through
//! `POST /admin/keys/revoke`, as `security-quickstart.md` says to. The guide
//! promises "Revocation is immediate ... with no cached sessions to wait
//! out", so the attacker should get nothing more. Before the fix, the SSE
//! stream authenticated once, when it opened, and then kept delivering every
//! committed change (entity id, label, namespace, times) for as long as the
//! TCP connection stayed up. The `POST /changes/await` long-poll did the same
//! for the rest of its wait (up to 60s).
//!
//! The tests revoke the key through the real admin route, commit a write
//! with a sentinel label after the revocation, and check that the revoked
//! reader never sees it and that its changefeed slot is released.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aletheia_server::build_server_client;
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::core::changefeed_subscription::ChangefeedConfig;
use aletheiadb::core::property::PropertyMapBuilder;
use autumn_web::test::TestClient;
use serde_json::json;

const READER_TOKEN: &str = "warden-reader-token-abcdefghijklmnop";
const OTHER_READER_TOKEN: &str = "warden-other-reader-token-qrstuvwxyz";
const ADMIN_TOKEN: &str = "warden-admin-token-abcdefghijklmnop";

/// Label of the node committed after the revocation. It must never reach the
/// revoked reader.
const SENTINEL_LABEL: &str = "WardenSentinelAfterRevoke";

/// Loose bound for slot registration and release, so it never flakes on a
/// loaded CI worker. Far below the 15s SSE keepalive interval.
const BOUND: Duration = Duration::from_secs(5);

struct Fixture {
    db: Arc<AletheiaDB>,
    reader_id: String,
    other_reader_id: String,
    client: Arc<TestClient>,
}

fn fixture() -> Fixture {
    let db = Arc::new(AletheiaDB::new().expect("create db"));
    db.set_changefeed_config(
        ChangefeedConfig::default()
            .with_max_subscriptions(128)
            .with_max_subscriptions_per_principal(4),
    );
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("reader", Role::Reader, READER_TOKEN)
        .expect("reader key");
    store
        .insert_bootstrap_key("other-reader", Role::Reader, OTHER_READER_TOKEN)
        .expect("other reader key");
    store
        .insert_bootstrap_key("admin", Role::Admin, ADMIN_TOKEN)
        .expect("admin key");
    let reader_id = store.verify(READER_TOKEN).expect("verify reader").id;
    let other_reader_id = store
        .verify(OTHER_READER_TOKEN)
        .expect("verify other reader")
        .id;
    let client = Arc::new(build_server_client(
        Arc::clone(&db),
        store,
        AuthMode::Required,
    ));
    Fixture {
        db,
        reader_id,
        other_reader_id,
        client,
    }
}

fn principal_count(db: &AletheiaDB, id: &str) -> usize {
    db.changefeed_principal_counts()
        .into_iter()
        .find(|(k, _)| k == id)
        .map_or(0, |(_, c)| c)
}

async fn wait_until(bound: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < bound {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cond()
}

/// Revoke `id` through `POST /admin/keys/revoke` as the admin.
async fn revoke_over_http(client: &TestClient, id: &str) {
    let resp = client
        .post("/admin/keys/revoke")
        .header("authorization", &format!("Bearer {ADMIN_TOKEN}"))
        .json(&json!({ "id": id }))
        .send()
        .await;
    assert_eq!(resp.status.as_u16(), 200, "revoke failed: {}", resp.text());
}

fn commit_sentinel(db: &AletheiaDB) {
    db.create_node(
        SENTINEL_LABEL,
        PropertyMapBuilder::new()
            .insert("secret", "s3nt1nel")
            .build(),
    )
    .expect("commit sentinel");
}

fn open_stream(
    client: &Arc<TestClient>,
    token: &'static str,
) -> tokio::task::JoinHandle<autumn_web::test::TestResponse> {
    let client = Arc::clone(client);
    tokio::spawn(async move {
        client
            .get("/changes/stream?namespace=all")
            .header("authorization", &format!("Bearer {token}"))
            .send()
            .await
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoked_key_stops_receiving_the_sse_changefeed() {
    let f = fixture();
    let revoked = open_stream(&f.client, READER_TOKEN);
    let still_valid = open_stream(&f.client, OTHER_READER_TOKEN);
    assert!(
        wait_until(BOUND, || principal_count(&f.db, &f.reader_id) == 1
            && principal_count(&f.db, &f.other_reader_id) == 1)
        .await,
        "both SSE streams should register their changefeed slots"
    );

    revoke_over_http(&f.client, &f.reader_id).await;
    commit_sentinel(&f.db);

    // The revoked stream must end, releasing its slot, without waiting for
    // the server to shut down.
    let released = wait_until(BOUND, || principal_count(&f.db, &f.reader_id) == 0).await;

    // End every stream so the bodies can be read.
    f.client.state().trigger_shutdown_for_test();
    let revoked_body = tokio::time::timeout(BOUND, revoked)
        .await
        .expect("revoked stream must end")
        .expect("request task")
        .text();
    let valid_body = tokio::time::timeout(BOUND, still_valid)
        .await
        .expect("valid stream must end on shutdown")
        .expect("request task")
        .text();

    assert!(
        !revoked_body.contains(SENTINEL_LABEL),
        "a change committed after the key was revoked reached the revoked \
         reader's SSE stream: {revoked_body:?}"
    );
    assert!(
        released,
        "the revoked reader's SSE stream kept its changefeed slot after revocation"
    );
    // The control: an unrevoked reader still gets the same change.
    assert!(
        valid_body.contains(SENTINEL_LABEL),
        "the unrevoked reader's stream should carry the change: {valid_body:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoked_key_gets_no_changes_from_a_pending_long_poll() {
    let f = fixture();
    let task = {
        let client = Arc::clone(&f.client);
        tokio::spawn(async move {
            client
                .post("/changes/await")
                .header("authorization", &format!("Bearer {READER_TOKEN}"))
                .json(&json!({ "timeout_ms": 30000, "namespace": "all" }))
                .send()
                .await
        })
    };
    assert!(
        wait_until(BOUND, || principal_count(&f.db, &f.reader_id) == 1).await,
        "the long-poll should register its changefeed slot"
    );

    revoke_over_http(&f.client, &f.reader_id).await;
    commit_sentinel(&f.db);

    let resp = tokio::time::timeout(Duration::from_secs(35), task)
        .await
        .expect("long-poll must finish")
        .expect("request task");
    let status = resp.status.as_u16();
    let text = resp.text();
    assert!(
        !text.contains(SENTINEL_LABEL),
        "a change committed after the key was revoked was returned to the \
         revoked reader's pending long-poll (status {status}): {text}"
    );
    assert_eq!(
        status, 401,
        "a revoked key's pending long-poll must answer the uniform 401: {text}"
    );
}
