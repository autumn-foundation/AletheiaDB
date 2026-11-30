//! `await_changes` over `/mcp` ends before the request deadline (Issue #3916).
//!
//! autumn 0.11 cannot exempt one MCP tool from the `/mcp` request deadline.
//! A wait longer than the deadline gets a 503. The handler caps the wait to
//! the time left. The caller then gets a normal `timed_out` result.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aletheia_server::build_server_testapp;
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use autumn_web::config::AutumnConfig;
use serde_json::{Value, json};

const READER_TOKEN: &str = "reader-token-abcdefghijklmnop";
const DEADLINE_MS: u64 = 3_000;

fn app_with_deadline(deadline_ms: Option<u64>) -> autumn_web::test::TestClient {
    let db = Arc::new(AletheiaDB::new().expect("create db"));
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("reader", Role::Reader, READER_TOKEN)
        .expect("reader key");
    let mut config = AutumnConfig::default();
    config.server.timeouts.request_timeout_ms = deadline_ms;
    build_server_testapp(db, store, AuthMode::Required)
        .config(config)
        .build()
}

async fn mcp_await(
    client: &autumn_web::test::TestClient,
    timeout_ms: Option<u64>,
) -> (u16, Value, Duration) {
    let body = timeout_ms.map_or_else(|| json!({}), |ms| json!({ "timeout_ms": ms }));
    let rpc = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "await_changes", "arguments": { "body": body } }
    });
    let start = Instant::now();
    let resp = client
        .post("/mcp")
        .header("authorization", &format!("Bearer {READER_TOKEN}"))
        .json(&rpc)
        .send()
        .await;
    let took = start.elapsed();
    let status = resp.status.as_u16();
    let body: Value = serde_json::from_str(&resp.text()).unwrap_or(Value::Null);
    (status, body, took)
}

fn tool_payload(body: &Value) -> Value {
    let text = body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    serde_json::from_str(text).unwrap_or(Value::Null)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn long_poll_longer_than_deadline_times_out_cleanly() {
    let client = app_with_deadline(Some(DEADLINE_MS));
    let (status, body, took) = mcp_await(&client, Some(30_000)).await;
    assert_eq!(status, 200, "no 503 from the deadline: {body}");
    assert_eq!(tool_payload(&body)["timed_out"], true, "{body}");
    assert!(
        took < Duration::from_millis(DEADLINE_MS),
        "ended before the deadline: {took:?}"
    );
    assert!(
        tool_payload(&body)["resume_token"].is_string(),
        "caller can resume: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn short_long_poll_is_not_capped() {
    let client = app_with_deadline(Some(DEADLINE_MS));
    let (status, body, took) = mcp_await(&client, Some(300)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(tool_payload(&body)["timed_out"], true, "{body}");
    assert!(
        took >= Duration::from_millis(250),
        "waited it out: {took:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_deadline_the_requested_wait_applies() {
    let client = app_with_deadline(None);
    let (status, body, took) = mcp_await(&client, Some(2_000)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(tool_payload(&body)["timed_out"], true, "{body}");
    assert!(
        took >= Duration::from_millis(1_900),
        "no cap without a deadline: {took:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn omitted_timeout_is_capped_too() {
    let client = app_with_deadline(Some(2_000));
    let (status, body, took) = mcp_await(&client, None).await;
    assert_eq!(status, 200, "default 25s wait is capped: {body}");
    assert_eq!(tool_payload(&body)["timed_out"], true, "{body}");
    assert!(took < Duration::from_millis(2_000), "{took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tiny_deadline_returns_at_once() {
    let client = app_with_deadline(Some(400));
    let (status, body, took) = mcp_await(&client, Some(30_000)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(tool_payload(&body)["timed_out"], true, "{body}");
    assert!(took < Duration::from_millis(400), "{took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_http_long_poll_is_not_capped() {
    let client = app_with_deadline(Some(1_000));
    let start = Instant::now();
    let resp = client
        .post("/changes/await")
        .header("authorization", &format!("Bearer {READER_TOKEN}"))
        .json(&json!({ "timeout_ms": 2_000 }))
        .send()
        .await;
    let body: Value = resp.json();
    assert_eq!(body["timed_out"], true, "{body}");
    assert!(
        start.elapsed() >= Duration::from_millis(1_900),
        "route has no deadline: {:?}",
        start.elapsed()
    );
}
