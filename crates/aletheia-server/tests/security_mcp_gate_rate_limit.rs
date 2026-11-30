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
