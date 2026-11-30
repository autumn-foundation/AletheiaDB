//! Framework-answered errors carry the #3234 envelope (Issue #3915).
//!
//! autumn-web and axum answer some requests before an AletheiaDB handler runs:
//! an unknown route, a wrong method, an oversized or malformed body, and the
//! request deadline. Before #3915 the daemon sent those as
//! `application/problem+json` (or an empty 405), so a caller branching on
//! `error.code` / `error.retriable` got nothing. These tests drive the
//! assembled daemon stack and assert the shared envelope for each, plus that
//! success responses and MCP JSON-RPC bodies are untouched.

use std::sync::Arc;
use std::time::Duration;

use aletheia_server::{SecurityConfig, build_server_client_with_config, build_server_testapp};
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use autumn_web::config::AutumnConfig;
use autumn_web::prelude::{get, routes};
use autumn_web::test::{TestClient, TestResponse};
use serde_json::{Value, json};

const WRITER: &str = "writer-token-abcdefghijklmnop";
const BODY_LIMIT: usize = 1024;

fn client() -> TestClient {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("w", Role::Writer, WRITER)
        .expect("key");
    let cfg =
        SecurityConfig::new(store, AuthMode::Required).with_max_request_body_bytes(BODY_LIMIT);
    build_server_client_with_config(db, cfg)
}

fn auth() -> String {
    format!("Bearer {WRITER}")
}

fn content_type(r: &TestResponse) -> String {
    r.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// Assert `r` is the #3234 envelope with `code` and `retriable`, and return it.
fn envelope(r: &TestResponse, status: u16, code: &str, retriable: bool) -> Value {
    let text = r.text();
    assert_eq!(r.status.as_u16(), status, "status, body: {text}");
    assert_eq!(content_type(r), "application/json", "body: {text}");
    let v: Value = serde_json::from_str(&text).expect("JSON body");
    assert_eq!(v["error"]["code"], code, "body: {text}");
    assert_eq!(v["error"]["retriable"], retriable, "body: {text}");
    assert!(
        v["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "a message: {text}"
    );
    assert!(
        v.get("type").is_none() && v.get("title").is_none(),
        "no problem+json fields: {text}"
    );
    v
}

#[tokio::test]
async fn unknown_route_is_not_found() {
    let r = client()
        .get("/no/such/route")
        .header("authorization", &auth())
        .send()
        .await;
    let v = envelope(&r, 404, "NOT_FOUND", false);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("/no/such/route")
    );
}

#[tokio::test]
async fn wrong_method_is_invalid_argument() {
    let r = client()
        .delete("/status")
        .header("authorization", &auth())
        .send()
        .await;
    envelope(&r, 405, "INVALID_ARGUMENT", false);
}

#[tokio::test]
async fn oversized_body_is_resource_exhausted_with_the_limit() {
    let big = json!({ "label": "X", "properties": { "k": "a".repeat(BODY_LIMIT * 4) } });
    let r = client()
        .post("/nodes")
        .header("authorization", &auth())
        .json(&big)
        .send()
        .await;
    let v = envelope(&r, 413, "RESOURCE_EXHAUSTED", false);
    assert_eq!(v["error"]["details"]["reason"], "request_body_too_large");
    assert_eq!(v["error"]["details"]["limit_bytes"], BODY_LIMIT);
}

#[tokio::test]
async fn malformed_json_is_invalid_argument() {
    let r = client()
        .post("/nodes")
        .header("authorization", &auth())
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await;
    envelope(&r, 400, "INVALID_ARGUMENT", false);
}

#[tokio::test]
async fn wrong_content_type_is_invalid_argument() {
    let r = client()
        .post("/nodes")
        .header("authorization", &auth())
        .header("content-type", "text/plain")
        .body("hi")
        .send()
        .await;
    envelope(&r, 415, "INVALID_ARGUMENT", false);
}

#[tokio::test]
async fn wrong_body_shape_names_the_missing_field() {
    let r = client()
        .post("/nodes")
        .header("authorization", &auth())
        .json(&json!({ "nope": 1 }))
        .send()
        .await;
    let v = envelope(&r, 422, "INVALID_ARGUMENT", false);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("label"),
        "the extractor's reason survives so a caller can fix the call: {v}"
    );
}

#[tokio::test]
async fn our_own_errors_and_successes_are_unchanged() {
    let c = client();
    // An AletheiaDB handler error keeps its own envelope (here: no credential).
    let r = c.get("/nodes/count").send().await;
    envelope(&r, 401, "UNAUTHENTICATED", false);
    // A success is not touched.
    let r = c
        .get("/nodes/count")
        .header("authorization", &auth())
        .send()
        .await;
    assert_eq!(r.status.as_u16(), 200, "{}", r.text());
}

#[tokio::test]
async fn mcp_json_rpc_is_unchanged() {
    let r = client()
        .post("/mcp")
        .header("authorization", &auth())
        .header("accept", "application/json, text/event-stream")
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send()
        .await;
    let text = r.text();
    assert_eq!(r.status.as_u16(), 200, "{text}");
    let v: Value = serde_json::from_str(&text).expect("JSON-RPC body");
    assert_eq!(v["jsonrpc"], "2.0", "{text}");
    assert!(v["result"]["tools"].is_array(), "{text}");
}

/// A handler slow enough to trip a short request deadline.
#[get("/test/slow")]
async fn slow() -> &'static str {
    tokio::time::sleep(Duration::from_secs(30)).await;
    "late"
}

/// The request-deadline 503 is raised outside autumn's user-layer slot, so the
/// `FrameworkErrorLayer` never sees it; the `EnvelopeExceptionFilter` does.
#[tokio::test]
async fn request_deadline_is_retriable_unavailable() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let mut config = AutumnConfig::default();
    config.server.timeouts.request_timeout_ms = Some(100);
    let c = build_server_testapp(db, Arc::new(AuthStore::new()), AuthMode::Anonymous)
        .routes(routes![slow])
        .config(config)
        .build();
    let r = c.get("/test/slow").send().await;
    let v = envelope(&r, 503, "UNAVAILABLE", true);
    assert!(
        r.headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("retry-after")),
        "a retriable 503 hints when to retry: {v}"
    );
}

/// The daemon and the legacy server share one `FrameworkErrorLayer` and status
/// table, so the same framework error yields a byte-identical body on both.
#[tokio::test]
async fn daemon_and_legacy_render_framework_errors_identically() {
    let legacy = {
        let db = Arc::new(AletheiaDB::new().expect("db"));
        let config = aletheiadb::http::ServerConfig::builder()
            .auth_mode(AuthMode::Anonymous)
            .max_request_body_bytes(BODY_LIMIT)
            .build();
        aletheiadb::http::build_test_client(aletheiadb::http::AppState::new(db), &config)
            .expect("legacy client")
    };
    let daemon = {
        let db = Arc::new(AletheiaDB::new().expect("db"));
        let cfg = SecurityConfig::new(Arc::new(AuthStore::new()), AuthMode::Anonymous)
            .with_max_request_body_bytes(BODY_LIMIT);
        build_server_client_with_config(db, cfg)
    };
    for path in ["/no/such/route", "/also/missing?x=1"] {
        let a = legacy.get(path).send().await;
        let b = daemon.get(path).send().await;
        assert_eq!(a.status, b.status, "{path}");
        assert_eq!(a.text(), b.text(), "{path}");
    }
    let a = legacy.delete("/status").send().await;
    let b = daemon.delete("/status").send().await;
    assert_eq!(a.status, b.status);
    assert_eq!(a.text(), b.text());
}
