//! Changefeed long-lived requests end promptly on server shutdown.
//!
//! Since autumn-web 0.11 a graceful shutdown drains in-flight requests for at
//! most `server.shutdown_timeout_secs`, then calls `process::exit(1)` before
//! anything else runs. An open `GET /changes/stream` SSE stream or a
//! `POST /changes/await` long-poll (up to 60s) would hold the drain open until
//! that deadline, so the daemon would exit non-zero without flushing its
//! indexes. Both handlers take autumn's `ShutdownToken` and finish as soon as
//! the shutdown signal fires:
//!
//! - the SSE stream sends a terminal `event: shutdown` frame and ends,
//! - the long-poll returns a retriable `UNAVAILABLE` error, so the caller
//!   retries against the restarted server from its last `resume_token`.
//!
//! Both release their per-principal changefeed slot.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aletheia_server::build_server_client;
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::core::changefeed_subscription::ChangefeedConfig;
use serde_json::{Value, json};

const READER_TOKEN: &str = "reader-token-abcdefghijklmnop";

/// How long a long-lived request may take to finish after the shutdown
/// signal. Loose so it never flakes on a loaded CI worker, and far below the
/// 15s SSE poll interval and the 60s long-poll it replaces.
const SHUTDOWN_BOUND: Duration = Duration::from_secs(5);

fn fixture() -> (Arc<AletheiaDB>, Arc<AuthStore>, String) {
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
    let reader_id = store.verify(READER_TOKEN).expect("verify").id;
    (db, store, reader_id)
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn await_changes_returns_retriable_unavailable_on_shutdown() {
    let (db, store, reader_id) = fixture();
    let client = Arc::new(build_server_client(
        Arc::clone(&db),
        store,
        AuthMode::Required,
    ));

    let task = {
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            client
                .post("/changes/await")
                .header("authorization", &format!("Bearer {READER_TOKEN}"))
                .json(&json!({ "timeout_ms": 60000 }))
                .send()
                .await
        })
    };

    assert!(
        wait_until(SHUTDOWN_BOUND, || principal_count(&db, &reader_id) == 1).await,
        "the long-poll should register its changefeed slot"
    );
    assert!(!task.is_finished(), "the long-poll ended before shutdown");

    client.state().trigger_shutdown_for_test();

    let resp = tokio::time::timeout(SHUTDOWN_BOUND, task)
        .await
        .expect("the long-poll must end promptly on shutdown, not at timeout_ms")
        .expect("request task");
    assert_eq!(resp.status.as_u16(), 200);
    let body: Value = resp.json();
    assert_eq!(body["error"]["code"], "UNAVAILABLE", "{body}");
    assert_eq!(body["error"]["retriable"], true, "{body}");
    assert_eq!(body["error"]["details"]["reason"], "server_shutting_down");

    assert!(
        wait_until(SHUTDOWN_BOUND, || principal_count(&db, &reader_id) == 0).await,
        "the long-poll must release its slot on shutdown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_stream_sends_a_shutdown_frame_and_ends() {
    let (db, store, reader_id) = fixture();
    let client = Arc::new(build_server_client(
        Arc::clone(&db),
        store,
        AuthMode::Required,
    ));

    let task = {
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            client
                .get("/changes/stream")
                .header("authorization", &format!("Bearer {READER_TOKEN}"))
                .send()
                .await
        })
    };

    assert!(
        wait_until(SHUTDOWN_BOUND, || principal_count(&db, &reader_id) == 1).await,
        "the SSE stream should register its changefeed slot"
    );
    assert!(!task.is_finished(), "the SSE stream ended before shutdown");

    client.state().trigger_shutdown_for_test();

    let resp = tokio::time::timeout(SHUTDOWN_BOUND, task)
        .await
        .expect("the SSE stream must end promptly on shutdown")
        .expect("request task");
    assert_eq!(resp.status.as_u16(), 200);
    let text = resp.text();
    assert!(
        text.contains("event: shutdown"),
        "terminal shutdown frame missing from the stream body: {text:?}"
    );

    assert!(
        wait_until(SHUTDOWN_BOUND, || principal_count(&db, &reader_id) == 0).await,
        "the SSE stream must release its slot on shutdown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn await_changes_without_shutdown_still_times_out_normally() {
    let (db, store, _reader_id) = fixture();
    let client = build_server_client(db, store, AuthMode::Required);
    let resp = client
        .post("/changes/await")
        .header("authorization", &format!("Bearer {READER_TOKEN}"))
        .json(&json!({ "timeout_ms": 100 }))
        .send()
        .await;
    let body: Value = resp.json();
    assert_eq!(body["timed_out"], true, "{body}");
}
