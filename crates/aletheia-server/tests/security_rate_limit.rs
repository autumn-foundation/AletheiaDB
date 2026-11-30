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
//! - `/mcp` (Issue #3919): non-tool methods and refused requests are charged
//!   at the gate; a `tools/call` is charged once, on the replay.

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
const KEY_METRICS: &str = "metrics-token-abcdefghijklmnop";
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
        .insert_bootstrap_key("m", Role::Metrics, KEY_METRICS)
        .expect("key m");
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
/// error carrying the envelope. `tools/list` is limited too (Issue #3919).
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

    // Listing tools is limited too (Issue #3919), from the same empty bucket.
    let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
    let reply = send(&r, "POST", "/mcp", peer, Some(KEY_A), Some(list)).await;
    assert_eq!(
        reply.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        reply.body
    );

    // Another key is unaffected.
    let other = send(&r, "POST", "/mcp", peer, Some(KEY_B), Some(call)).await;
    assert_eq!(other.body["result"]["isError"], false, "{}", other.body);
}

fn rpc(method: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": method })
}

fn assert_envelope_429(reply: &Reply) {
    assert_eq!(
        reply.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        reply.body
    );
    assert_eq!(reply.headers["content-type"], "application/json");
    let e = &reply.body["error"];
    assert_eq!(e["code"], "RESOURCE_EXHAUSTED", "{}", reply.body);
    assert_eq!(e["retriable"], true, "{}", reply.body);
    assert_eq!(e["details"]["reason"], "rate_limit", "{}", reply.body);
    assert!(reply.headers.contains_key("retry-after"));
    assert_eq!(
        e["details"]["retry_after_secs"],
        reply.headers["retry-after"]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    );
}

/// Issue #3919: `initialize`, `tools/list`, and `ping` are charged to the
/// principal at the gate, and a throttled one is the HTTP envelope.
#[tokio::test]
async fn mcp_non_tool_methods_are_limited_per_principal() {
    let r = limited();
    let peer = "10.0.5.1:1000";
    for i in 0..BURST {
        let method = ["initialize", "tools/list", "ping"][i as usize % 3];
        let reply = send(&r, "POST", "/mcp", peer, Some(KEY_A), Some(rpc(method))).await;
        assert_eq!(reply.status, StatusCode::OK, "{method}: {}", reply.body);
    }
    let throttled = send(&r, "POST", "/mcp", peer, Some(KEY_A), Some(rpc("ping"))).await;
    assert_envelope_429(&throttled);
    // The bucket is the principal's: it follows the key to another address.
    let moved = send(
        &r,
        "POST",
        "/mcp",
        "10.0.5.99:1",
        Some(KEY_A),
        Some(rpc("ping")),
    )
    .await;
    assert_eq!(moved.status, StatusCode::TOO_MANY_REQUESTS);
    // Another key has its own bucket.
    let other = send(&r, "POST", "/mcp", peer, Some(KEY_B), Some(rpc("ping"))).await;
    assert_eq!(other.status, StatusCode::OK, "{}", other.body);
}

/// The gate shares the HTTP bucket: HTTP calls spend what MCP frames draw.
#[tokio::test]
async fn mcp_non_tool_methods_share_the_http_bucket() {
    let r = limited();
    let peer = "10.0.6.1:1000";
    let (admitted, _) = until_throttled(&r, peer, Some(KEY_A)).await;
    assert_eq!(admitted, BURST);
    let reply = send(
        &r,
        "POST",
        "/mcp",
        peer,
        Some(KEY_A),
        Some(rpc("tools/list")),
    )
    .await;
    assert_envelope_429(&reply);
}

/// A `tools/call` is charged once. Spending the whole burst on calls and
/// listing afterwards shows no frame is charged twice.
#[tokio::test]
async fn mcp_tool_call_is_not_charged_at_the_gate() {
    let r = limited();
    let peer = "10.0.7.1:1000";
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "count_nodes", "arguments": {} } });
    // One list, then BURST - 1 calls: exactly the burst. A double-charged call
    // would be throttled before the last one.
    let list = send(
        &r,
        "POST",
        "/mcp",
        peer,
        Some(KEY_A),
        Some(rpc("tools/list")),
    )
    .await;
    assert_eq!(list.status, StatusCode::OK);
    for _ in 0..(BURST - 1) {
        let reply = send(&r, "POST", "/mcp", peer, Some(KEY_A), Some(call.clone())).await;
        assert_eq!(reply.body["result"]["isError"], false, "{}", reply.body);
    }
    let over = send(&r, "POST", "/mcp", peer, Some(KEY_A), Some(call)).await;
    assert_eq!(over.body["result"]["isError"], true, "{}", over.body);
    let text = over.body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(text.contains("RESOURCE_EXHAUSTED"), "{text}");
}

/// Refused `/mcp` requests cost the caller a token: a bad key is charged to
/// its peer address, so guessing keys is throttled.
#[tokio::test]
async fn mcp_auth_failures_are_limited_per_ip() {
    let r = limited();
    let peer = "10.0.8.1:1000";
    for i in 0..BURST {
        let fake = format!("made-up-token-{i:04}-abcdefghijkl");
        let reply = send(&r, "POST", "/mcp", peer, Some(&fake), Some(rpc("ping"))).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    }
    let fake = "made-up-token-9999-abcdefghijkl";
    let throttled = send(&r, "POST", "/mcp", peer, Some(fake), Some(rpc("ping"))).await;
    assert_envelope_429(&throttled);
    // A missing key is charged to the same address.
    let none = send(&r, "POST", "/mcp", peer, None, Some(rpc("ping"))).await;
    assert_eq!(none.status, StatusCode::TOO_MANY_REQUESTS);
    // Another address, and a valid key on this one, are unaffected.
    let other = send(
        &r,
        "POST",
        "/mcp",
        "10.0.8.2:1",
        Some(fake),
        Some(rpc("ping")),
    )
    .await;
    assert_eq!(other.status, StatusCode::UNAUTHORIZED);
    let valid = send(&r, "POST", "/mcp", peer, Some(KEY_A), Some(rpc("ping"))).await;
    assert_eq!(valid.status, StatusCode::OK, "{}", valid.body);
}

/// A tool call the gate refuses never reaches the replay, so the gate charges
/// it: a role that is denied cannot spam `403`s for free.
#[tokio::test]
async fn mcp_refused_tool_calls_are_charged() {
    let r = limited();
    let peer = "10.0.9.1:1000";
    let denied = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "count_nodes", "arguments": {} } });
    for _ in 0..BURST {
        let reply = send(
            &r,
            "POST",
            "/mcp",
            peer,
            Some(KEY_METRICS),
            Some(denied.clone()),
        )
        .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    }
    let throttled = send(&r, "POST", "/mcp", peer, Some(KEY_METRICS), Some(denied)).await;
    assert_envelope_429(&throttled);
}

/// An unroutable frame is charged on its own: a fresh bucket admits the burst
/// of `400`s, then throttles.
#[tokio::test]
async fn mcp_unroutable_frames_are_charged() {
    let r = limited();
    let odd = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {} });
    for _ in 0..BURST {
        let reply = send(
            &r,
            "POST",
            "/mcp",
            "10.0.11.1:1",
            Some(KEY_A),
            Some(odd.clone()),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    }
    let reply = send(&r, "POST", "/mcp", "10.0.11.1:1", Some(KEY_A), Some(odd)).await;
    assert_envelope_429(&reply);
}

#[tokio::test]
async fn mcp_is_not_limited_when_rate_limiting_is_off() {
    let r = router(None);
    for _ in 0..(BURST * 5) {
        let reply = send(
            &r,
            "POST",
            "/mcp",
            "10.0.10.1:1",
            Some(KEY_A),
            Some(rpc("ping")),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    }
}
