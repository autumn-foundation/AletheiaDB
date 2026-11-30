//! Native per-principal rate limiting on the assembled daemon (Issue #3915).
//!
//! The daemon uses autumn-web's own limiter, keyed per authenticated principal
//! (a valid API key) and per client IP otherwise. These tests drive the real
//! assembled router (`build_server_client_with_config(..).into_router()`), with
//! a `ConnectInfo` peer injected the way `axum::serve` sets it.
//!
//! - Off by default: a burst never sees a `429`.
//! - On: the request past the burst gets a `429` in the #3234 envelope, with
//!   `Retry-After` and `X-RateLimit-*`.
//! - Keyless callers are bucketed per IP; a valid key has its own bucket that
//!   follows it across IPs; made-up tokens fall back to the IP bucket.

use std::net::SocketAddr;
use std::sync::Arc;

use aletheia_server::SecurityConfig;
use aletheia_server::security::RateLimitSettings;
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

const KEY_A: &str = "reader-a-token-abcdefghijklmnop";
const KEY_B: &str = "reader-b-token-abcdefghijklmnop";
const BURST: u32 = 3;

fn store() -> Arc<AuthStore> {
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("a", Role::Reader, KEY_A)
        .expect("key a");
    store
        .insert_bootstrap_key("b", Role::Reader, KEY_B)
        .expect("key b");
    store
}

/// The assembled daemon router, rate-limited at 1 req/s with a burst of
/// [`BURST`] (or not at all).
fn router(rate_limit: Option<RateLimitSettings>) -> Router {
    let cfg = SecurityConfig::new(store(), AuthMode::Required).with_rate_limit(rate_limit);
    aletheia_server::build_server_client_with_config(Arc::new(AletheiaDB::new().expect("db")), cfg)
        .into_router()
}

fn limited() -> Router {
    router(Some(RateLimitSettings::new(1, BURST)))
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

async fn send(
    router: &Router,
    method: &str,
    path: &str,
    peer: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> Reply {
    let addr: SocketAddr = peer.parse().expect("peer");
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(k) = key {
        builder = builder.header("authorization", format!("Bearer {k}"));
    }
    let req_body = match body {
        Some(v) => {
            builder = builder
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let mut req = builder.body(req_body).expect("request");
    req.extensions_mut().insert(ConnectInfo(addr));
    let resp = router.clone().oneshot(req).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Reply {
        status,
        headers,
        body,
    }
}

async fn get(router: &Router, peer: &str, key: Option<&str>) -> Reply {
    send(router, "GET", "/status", peer, key, None).await
}

/// Requests until the first `429`: `(admitted, the 429)`.
async fn until_throttled(router: &Router, peer: &str, key: Option<&str>) -> (u32, Reply) {
    for admitted in 0..(BURST * 5) {
        let r = get(router, peer, key).await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            return (admitted, r);
        }
    }
    panic!("no 429 from {peer} after {} requests", BURST * 5);
}

#[tokio::test]
async fn off_by_default_never_throttles() {
    let r = router(None);
    for _ in 0..(BURST * 5) {
        let reply = get(&r, "10.0.0.1:1000", Some(KEY_A)).await;
        assert_ne!(reply.status, StatusCode::TOO_MANY_REQUESTS);
    }
}

#[tokio::test]
async fn over_the_limit_is_a_retriable_envelope_with_rate_headers() {
    let r = limited();
    let (admitted, reply) = until_throttled(&r, "10.0.0.2:1000", Some(KEY_A)).await;
    assert_eq!(admitted, BURST, "the full burst is admitted first");
    assert_eq!(reply.headers["content-type"], "application/json");
    let e = &reply.body["error"];
    assert_eq!(e["code"], "RESOURCE_EXHAUSTED", "{}", reply.body);
    assert_eq!(e["retriable"], true, "{}", reply.body);
    assert_eq!(e["details"]["reason"], "rate_limit", "{}", reply.body);
    let retry_after: u64 = reply.headers["retry-after"]
        .to_str()
        .expect("ascii")
        .parse()
        .expect("Retry-After seconds");
    assert!(retry_after >= 1);
    assert_eq!(e["details"]["retry_after_secs"], retry_after);
    assert_eq!(
        reply.headers["x-ratelimit-limit"],
        BURST.to_string().as_str()
    );
    assert_eq!(reply.headers["x-ratelimit-remaining"], "0");
}

#[tokio::test]
async fn keyless_callers_are_bucketed_per_ip() {
    let r = limited();
    let (admitted, _) = until_throttled(&r, "10.0.1.1:1000", None).await;
    assert_eq!(admitted, BURST);
    let other = get(&r, "10.0.1.2:1000", None).await;
    assert_ne!(
        other.status,
        StatusCode::TOO_MANY_REQUESTS,
        "another IP has its own bucket"
    );
}

#[tokio::test]
async fn a_key_has_its_own_bucket_that_follows_it_across_ips() {
    let r = limited();
    // Key A spends its burst from one address...
    let (admitted, _) = until_throttled(&r, "10.0.2.1:1000", Some(KEY_A)).await;
    assert_eq!(admitted, BURST);
    // ...and is still throttled from another: the bucket is the principal's.
    let moved = get(&r, "10.0.2.99:1000", Some(KEY_A)).await;
    assert_eq!(
        moved.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        moved.body
    );
    // Key B, from the same address as A, has a full bucket of its own.
    let (admitted, _) = until_throttled(&r, "10.0.2.1:1000", Some(KEY_B)).await;
    assert_eq!(admitted, BURST, "a second key is not starved by the first");
}

#[tokio::test]
async fn made_up_tokens_share_the_ip_bucket() {
    let r = limited();
    let mut statuses = Vec::new();
    for i in 0..(BURST + 2) {
        let fake = format!("made-up-token-{i:04}-abcdefghijkl");
        statuses.push(get(&r, "10.0.3.1:1000", Some(&fake)).await.status);
    }
    assert!(
        statuses.contains(&StatusCode::TOO_MANY_REQUESTS),
        "rotating made-up tokens cannot mint buckets: {statuses:?}"
    );
    // A valid key from the same address is unaffected.
    let valid = get(&r, "10.0.3.1:1000", Some(KEY_A)).await;
    assert_eq!(valid.status, StatusCode::OK, "{}", valid.body);
}

/// MCP `tools/call` is replayed through the app stack with the caller's
/// `Authorization` header, so it is charged once, to the principal, and shares
/// that principal's bucket with its HTTP calls. A throttled call is an MCP tool
/// error carrying the envelope; `tools/list` (no tool runs) is not limited.
#[tokio::test]
async fn mcp_tool_calls_share_the_principals_bucket() {
    let r = limited();
    let peer = "10.0.4.1:1000";
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "count_nodes", "arguments": {} } });
    for _ in 0..BURST {
        let reply = send(&r, "POST", "/mcp", peer, Some(KEY_A), Some(call.clone())).await;
        assert_eq!(reply.body["result"]["isError"], false, "{}", reply.body);
    }
    let throttled = send(&r, "POST", "/mcp", peer, Some(KEY_A), Some(call.clone())).await;
    assert_eq!(
        throttled.status,
        StatusCode::OK,
        "a JSON-RPC response, not HTTP 429"
    );
    assert_eq!(
        throttled.body["result"]["isError"], true,
        "{}",
        throttled.body
    );
    let text = throttled.body["result"]["content"][0]["text"]
        .as_str()
        .expect("tool error text");
    assert!(
        text.contains("\"code\":\"RESOURCE_EXHAUSTED\"") && text.contains("\"retriable\":true"),
        "the tool error carries the envelope: {text}"
    );

    // The same principal over HTTP draws from the same, now empty, bucket.
    let http = get(&r, peer, Some(KEY_A)).await;
    assert_eq!(http.status, StatusCode::TOO_MANY_REQUESTS, "{}", http.body);

    // Listing tools runs no tool and is not limited.
    let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
    let reply = send(&r, "POST", "/mcp", peer, Some(KEY_A), Some(list)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body["result"]["tools"].is_array(), "{}", reply.body);

    // Another key is unaffected.
    let other = send(&r, "POST", "/mcp", peer, Some(KEY_B), Some(call)).await;
    assert_eq!(other.body["result"]["isError"], false, "{}", other.body);
}
