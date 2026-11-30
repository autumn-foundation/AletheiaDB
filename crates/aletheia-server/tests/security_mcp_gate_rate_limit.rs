//! Rate limiting inside the `/mcp` gate (Issue #3919), at layer level.
//!
//! The gate charges a shared limiter for frames that never reach the tool
//! replay. A `tools/call` that passes the gate is charged on the replay
//! instead, so the gate must not charge it too.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use aletheia_server::security::mcp_gate::McpSecurityLayer;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::http::NativeRateLimitLayer;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, Response, StatusCode};
use serde_json::{Value, json};
use tower::{Layer, Service, ServiceExt};

const TOKEN: &str = "reader-token-abcdefghijklmnop";
const METRICS: &str = "metrics-token-abcdefghijklmnop";

#[derive(Clone, Default)]
struct Hits(Arc<AtomicUsize>);

impl Service<Request<Body>> for Hits {
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Body>, Infallible>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: Request<Body>) -> Self::Future {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(Response::new(Body::from("inner-ok"))) })
    }
}

fn store() -> Arc<AuthStore> {
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("reader", Role::Reader, TOKEN)
        .expect("reader");
    store
        .insert_bootstrap_key("metrics", Role::Metrics, METRICS)
        .expect("metrics");
    store
}

fn frame(token: Option<&str>, peer: &str, body: Value) -> Request<Body> {
    let mut b = Request::builder().method("POST").uri("/mcp");
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    let mut req = b.body(Body::from(body.to_string())).expect("request");
    let addr: SocketAddr = peer.parse().expect("peer");
    req.extensions_mut().insert(ConnectInfo(addr));
    req
}

fn list() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})
}

fn call(tool: &str) -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":{}}})
}

async fn status_and_body(resp: Response<Body>) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A gate in front of a hit counter, with a limiter of `burst` tokens.
fn gate(
    store: &Arc<AuthStore>,
    mode: AuthMode,
    burst: u32,
) -> (
    impl Service<Request<Body>, Response = Response<Body>, Error = Infallible>,
    Hits,
    NativeRateLimitLayer,
) {
    let limiter = NativeRateLimitLayer::new(Arc::clone(store), 1, burst);
    let hits = Hits::default();
    let svc = McpSecurityLayer::new(Arc::clone(store), mode)
        .with_rate_limit(Some(limiter.clone()))
        .layer(hits.clone());
    (svc, hits, limiter)
}

#[tokio::test]
async fn non_tool_frames_are_charged_and_a_throttled_one_never_reaches_dispatch() {
    let s = store();
    let (mut svc, hits, _) = gate(&s, AuthMode::Required, 2);
    for _ in 0..2 {
        let resp = svc
            .ready()
            .await
            .unwrap()
            .call(frame(Some(TOKEN), "10.1.0.1:1", list()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    let resp = svc
        .ready()
        .await
        .unwrap()
        .call(frame(Some(TOKEN), "10.1.0.1:1", list()))
        .await
        .unwrap();
    let (status, body) = status_and_body(resp).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(
        hits.0.load(Ordering::SeqCst),
        2,
        "no dispatch when throttled"
    );
}

#[tokio::test]
async fn a_passing_tool_call_is_not_charged_by_the_gate() {
    let s = store();
    let (mut svc, hits, _) = gate(&s, AuthMode::Required, 1);
    for _ in 0..5 {
        let resp = svc
            .ready()
            .await
            .unwrap()
            .call(frame(Some(TOKEN), "10.1.1.1:1", call("count_nodes")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    assert_eq!(hits.0.load(Ordering::SeqCst), 5, "the replay charges them");
    // The single token is still there for a non-tool frame.
    let resp = svc
        .ready()
        .await
        .unwrap()
        .call(frame(Some(TOKEN), "10.1.1.1:1", list()))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn the_gate_shares_buckets_with_other_clones_of_the_limiter() {
    let s = store();
    let (mut svc, hits, limiter) = gate(&s, AuthMode::Required, 1);
    // Spend the token through another clone, as the app-wide layer does.
    let mut other = limiter.layer(Hits::default());
    let req = Request::builder()
        .uri("/status")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        other
            .ready()
            .await
            .unwrap()
            .call(req)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let resp = svc
        .ready()
        .await
        .unwrap()
        .call(frame(Some(TOKEN), "10.1.2.1:1", list()))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hits.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn failed_authentication_is_charged_to_the_peer_address() {
    let s = store();
    let (mut svc, _, _) = gate(&s, AuthMode::Required, 1);
    let bad = || frame(Some("made-up-token-0123456789"), "10.1.3.1:1", list());
    assert_eq!(
        svc.ready()
            .await
            .unwrap()
            .call(bad())
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        svc.ready()
            .await
            .unwrap()
            .call(bad())
            .await
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    // A valid key from the same address keeps its own bucket.
    let ok = svc
        .ready()
        .await
        .unwrap()
        .call(frame(Some(TOKEN), "10.1.3.1:1", list()))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
}

#[tokio::test]
async fn refused_frames_are_charged() {
    let s = store();
    let (mut svc, hits, _) = gate(&s, AuthMode::Required, 1);
    // RBAC refusal: charged, so the second is throttled.
    let denied = || frame(Some(METRICS), "10.1.4.1:1", call("count_nodes"));
    assert_eq!(
        svc.ready()
            .await
            .unwrap()
            .call(denied())
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        svc.ready()
            .await
            .unwrap()
            .call(denied())
            .await
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(hits.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn anonymous_mode_is_charged_per_address() {
    let s = store();
    let (mut svc, _, _) = gate(&s, AuthMode::Anonymous, 1);
    let first = svc
        .ready()
        .await
        .unwrap()
        .call(frame(None, "10.1.5.1:1", list()))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let second = svc
        .ready()
        .await
        .unwrap()
        .call(frame(None, "10.1.5.1:1", list()))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    let other = svc
        .ready()
        .await
        .unwrap()
        .call(frame(None, "10.1.5.2:1", list()))
        .await
        .unwrap();
    assert_eq!(other.status(), StatusCode::OK);
}

#[tokio::test]
async fn no_limiter_means_no_change() {
    let s = store();
    let hits = Hits::default();
    let mut svc = McpSecurityLayer::new(s, AuthMode::Required)
        .with_rate_limit(None)
        .layer(hits.clone());
    for _ in 0..10 {
        let resp = svc
            .ready()
            .await
            .unwrap()
            .call(frame(Some(TOKEN), "10.1.6.1:1", list()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    assert_eq!(hits.0.load(Ordering::SeqCst), 10);
}

fn raw(token_header: (&str, &str), peer: &str, body: Vec<u8>) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(token_header.0, token_header.1)
        .body(Body::from(body))
        .expect("request");
    let addr: SocketAddr = peer.parse().expect("peer");
    req.extensions_mut().insert(ConnectInfo(addr));
    req
}

async fn send(
    svc: &mut impl Service<Request<Body>, Response = Response<Body>, Error = Infallible>,
    req: Request<Body>,
) -> (StatusCode, Value) {
    status_and_body(svc.ready().await.unwrap().call(req).await.unwrap()).await
}

#[tokio::test]
async fn unroutable_and_oversize_frames_are_charged_to_the_principal() {
    let s = store();
    let (mut svc, hits, _) = gate(&s, AuthMode::Required, 1);
    let auth = ("authorization", format!("Bearer {TOKEN}"));
    let odd = br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#.to_vec();
    let (st, body) = send(&mut svc, raw((auth.0, &auth.1), "10.2.0.1:1", odd.clone())).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    // Same key from another address: the principal bucket is spent.
    let (st, body) = send(&mut svc, raw((auth.0, &auth.1), "10.2.0.2:1", odd)).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["details"]["reason"], "rate_limit", "{body}");

    // Oversize: a second principal, so the bucket is fresh.
    let auth = ("x-api-key", METRICS);
    let big = vec![b'x'; 2 * 1024 * 1024 + 1];
    let (st, _) = send(&mut svc, raw(auth, "10.2.0.3:1", big.clone())).await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
    let (st, _) = send(&mut svc, raw(auth, "10.2.0.4:1", big)).await;
    assert_eq!(
        st,
        StatusCode::TOO_MANY_REQUESTS,
        "x-api-key keys on the principal"
    );
    assert_eq!(hits.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_batch_without_tool_calls_is_charged() {
    let s = store();
    let (mut svc, hits, _) = gate(&s, AuthMode::Required, 1);
    let batch = || {
        frame(
            Some(TOKEN),
            "10.2.1.1:1",
            json!([{"jsonrpc":"2.0","method":"ping","id":1}]),
        )
    };
    assert_eq!(send(&mut svc, batch()).await.0, StatusCode::OK);
    assert_eq!(
        send(&mut svc, batch()).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(hits.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_passing_tool_call_is_forwarded_when_the_bucket_is_empty() {
    let s = store();
    let (mut svc, hits, _) = gate(&s, AuthMode::Required, 1);
    assert_eq!(
        send(&mut svc, frame(Some(TOKEN), "10.2.2.1:1", list()))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        send(&mut svc, frame(Some(TOKEN), "10.2.2.1:1", list()))
            .await
            .0,
        StatusCode::TOO_MANY_REQUESTS
    );
    let (st, _) = send(
        &mut svc,
        frame(Some(TOKEN), "10.2.2.1:1", call("count_nodes")),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "the replay decides, not the gate");
    assert_eq!(hits.0.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_unauthenticated_denied_tool_call_is_a_401_charged_to_the_address() {
    let s = store();
    let (mut svc, hits, _) = gate(&s, AuthMode::Required, 1);
    let (st, body) = send(&mut svc, frame(None, "10.2.3.1:1", call("count_nodes"))).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "UNAUTHENTICATED");
    let (st, body) = send(&mut svc, frame(None, "10.2.3.1:1", call("count_nodes"))).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"]["details"]["reason"], "rate_limit", "{body}");
    assert_eq!(hits.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn refusals_key_on_the_principal_not_the_address() {
    let s = store();
    let (mut svc, _, _) = gate(&s, AuthMode::Required, 1);
    let denied = |peer: &str, tok| frame(Some(tok), peer, call("count_nodes"));
    let (st, body) = send(&mut svc, denied("10.2.4.1:1", METRICS)).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["details"]["required_class"], "read", "{body}");
    // Another address, same key: shared bucket.
    assert_eq!(
        send(&mut svc, denied("10.2.4.2:1", METRICS)).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Same address, another key: separate bucket.
    assert_eq!(
        send(&mut svc, frame(Some(TOKEN), "10.2.4.1:1", list()))
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_tool_call_that_cannot_replay_is_charged() {
    let s = store();
    // No id (a notification), and a non-object `arguments`: autumn answers
    // both without a replay, so only the gate can charge them.
    let bodies = [
        json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"count_nodes"}}),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"count_nodes","arguments":"x"}}),
        json!({"jsonrpc":"1.0","id":1,"method":"tools/call","params":{"name":"count_nodes"}}),
    ];
    for body in bodies {
        let (mut svc, _, _) = gate(&s, AuthMode::Required, 1);
        let first = send(&mut svc, frame(Some(TOKEN), "10.3.0.1:1", body.clone())).await;
        assert_eq!(first.0, StatusCode::OK, "{body}");
        let second = send(&mut svc, frame(Some(TOKEN), "10.3.0.1:1", body.clone())).await;
        assert_eq!(second.0, StatusCode::TOO_MANY_REQUESTS, "{body}");
    }
}

#[tokio::test]
async fn each_batch_element_costs_a_token() {
    let s = store();
    let (mut svc, hits, _) = gate(&s, AuthMode::Required, 2);
    let three: Vec<Value> = (0..3)
        .map(|i| json!({"jsonrpc":"2.0","id":i,"method":"ping"}))
        .collect();
    let (st, _) = send(
        &mut svc,
        frame(Some(TOKEN), "10.3.1.1:1", Value::Array(three)),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "3 elements, 2 tokens");
    assert_eq!(hits.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn anonymous_mode_with_a_valid_key_uses_the_principal_bucket() {
    let s = store();
    let (mut svc, _, _) = gate(&s, AuthMode::Anonymous, 1);
    assert_eq!(
        send(&mut svc, frame(Some(TOKEN), "10.3.2.1:1", list()))
            .await
            .0,
        StatusCode::OK
    );
    let (st, _) = send(&mut svc, frame(Some(TOKEN), "10.3.2.2:1", list())).await;
    assert_eq!(
        st,
        StatusCode::TOO_MANY_REQUESTS,
        "the bucket follows the key"
    );
}
