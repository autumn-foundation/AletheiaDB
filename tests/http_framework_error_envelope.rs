//! Framework-answered errors carry the #3234 envelope on the legacy HTTP
//! server (Issue #3915).
//!
//! axum's extractor rejections (`text/plain`), autumn's problem+json errors, and
//! the empty 405 all become `{"error":{"code","message","retriable"}}`. Checked
//! on the test router (which mounts the same `FrameworkErrorLayer`) and over a
//! real socket against the production `run_server` stack.
//!
//! Run with: `cargo test --test http_framework_error_envelope --features http-server`

#![cfg(feature = "http-server")]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aletheiadb::AletheiaDB;
use aletheiadb::auth::AuthMode;
use aletheiadb::http::{AppState, ServerConfig, build_test_client, run_server};
use serde_json::{Value, json};

const BODY_LIMIT: usize = 1024;

/// An expected envelope: `(status, code, retriable)`.
type Want<'a> = (u16, &'a str, bool);

fn config() -> ServerConfig {
    ServerConfig::builder()
        .auth_mode(AuthMode::Anonymous)
        .max_request_body_bytes(BODY_LIMIT)
        .build()
}

fn assert_envelope(status: u16, content_type: &str, body: &str, want: Want<'_>) -> Value {
    assert_eq!(status, want.0, "status, body: {body}");
    assert!(
        content_type.starts_with("application/json"),
        "content type {content_type:?}, body: {body}"
    );
    let v: Value = serde_json::from_str(body).expect("JSON body");
    assert_eq!(v["error"]["code"], want.1, "body: {body}");
    assert_eq!(v["error"]["retriable"], want.2, "body: {body}");
    assert!(
        v["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "body: {body}"
    );
    v
}

// ── test router ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn test_router_renders_framework_errors_as_envelopes() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let client = build_test_client(AppState::new(db), &config()).expect("client");
    let ct = |r: &autumn_web::test::TestResponse| {
        r.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };

    let r = client.get("/no/such/route").send().await;
    assert_envelope(
        r.status.as_u16(),
        &ct(&r),
        &r.text(),
        (404, "NOT_FOUND", false),
    );

    let r = client.delete("/status").send().await;
    assert_envelope(
        r.status.as_u16(),
        &ct(&r),
        &r.text(),
        (405, "INVALID_ARGUMENT", false),
    );

    let big = json!({ "operation": "find_node", "label": "a".repeat(BODY_LIMIT * 4) });
    let r = client.post("/query").json(&big).send().await;
    let v = assert_envelope(
        r.status.as_u16(),
        &ct(&r),
        &r.text(),
        (413, "RESOURCE_EXHAUSTED", false),
    );
    assert_eq!(v["error"]["details"]["limit_bytes"], BODY_LIMIT);

    let r = client
        .post("/query")
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await;
    assert_envelope(
        r.status.as_u16(),
        &ct(&r),
        &r.text(),
        (400, "INVALID_ARGUMENT", false),
    );

    let r = client
        .post("/query")
        .header("content-type", "text/plain")
        .body("hi")
        .send()
        .await;
    assert_envelope(
        r.status.as_u16(),
        &ct(&r),
        &r.text(),
        (415, "INVALID_ARGUMENT", false),
    );

    let r = client
        .post("/query")
        .json(&json!({ "nope": 1 }))
        .send()
        .await;
    let v = assert_envelope(
        r.status.as_u16(),
        &ct(&r),
        &r.text(),
        (422, "INVALID_ARGUMENT", false),
    );
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("operation"),
        "the rejection reason survives: {v}"
    );

    // A success is untouched.
    let r = client.get("/status").send().await;
    assert_eq!(r.status.as_u16(), 200);
}

// ── production stack over a real socket ──────────────────────────────────────

/// Send one HTTP/1.1 request and return `(status, content-type, body)`, or
/// `None` while the server is not up yet.
fn send(
    addr: &str,
    method: &str,
    path: &str,
    ct: Option<&str>,
    body: &[u8],
) -> Option<(u16, String, String)> {
    let mut stream = TcpStream::connect(addr).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let ct = ct
        .map(|c| format!("Content-Type: {c}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{ct}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).ok()?;
    // The server may answer a too-large body and close before we finish writing.
    let _ = stream.write_all(body);
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    let content_type = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-type")
                .then(|| v.trim().to_owned())
        })
        .unwrap_or_default();
    Some((status, content_type, body.to_owned()))
}

/// Sends a request. Tries again if no response arrives.
///
/// The server answers a too-large body with 413 and closes the connection
/// before it reads the full body. The unread bytes make the kernel send a
/// reset, and the reset can discard the 413 before the client reads it.
/// `http_run_server_body_limit.rs` tries again for the same reason.
fn send_with_retry(
    addr: &str,
    method: &str,
    path: &str,
    ct: Option<&str>,
    body: &[u8],
) -> (u16, String, String) {
    for _ in 0..5 {
        if let Some(response) = send(addr, method, path, ct, body) {
            return response;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("no response to {method} {path} after 5 tries");
}

/// The autumn/axum `run_server` future cannot be `tokio::spawn`ed, so the real
/// server runs on its own thread with a current-thread runtime (as in
/// `http_run_server_body_limit.rs`).
#[test]
fn run_server_renders_framework_errors_as_envelopes() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr").port()
    };
    let addr = format!("127.0.0.1:{port}");
    let config = ServerConfig::builder()
        .host("127.0.0.1")
        .port(port)
        .auth_mode(AuthMode::Anonymous)
        .max_request_body_bytes(BODY_LIMIT)
        .build();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let _ = rt.block_on(run_server(config));
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    while send(&addr, "GET", "/status", None, b"").is_none() {
        assert!(Instant::now() < deadline, "server never came up");
        std::thread::sleep(Duration::from_millis(50));
    }

    let big = format!(
        r#"{{"operation":"find_node","label":"{}"}}"#,
        "a".repeat(BODY_LIMIT * 4)
    );
    let cases: [(&str, &str, Option<&str>, &str, Want<'_>); 6] = [
        ("GET", "/no/such", None, "", (404, "NOT_FOUND", false)),
        (
            "DELETE",
            "/status",
            None,
            "",
            (405, "INVALID_ARGUMENT", false),
        ),
        (
            "POST",
            "/query",
            Some("application/json"),
            &big,
            (413, "RESOURCE_EXHAUSTED", false),
        ),
        (
            "POST",
            "/query",
            Some("application/json"),
            "{not json",
            (400, "INVALID_ARGUMENT", false),
        ),
        (
            "POST",
            "/query",
            Some("text/plain"),
            "hi",
            (415, "INVALID_ARGUMENT", false),
        ),
        (
            "POST",
            "/query",
            Some("application/json"),
            r#"{"nope":1}"#,
            (422, "INVALID_ARGUMENT", false),
        ),
    ];
    for (method, path, ct, body, want) in cases {
        let (status, content_type, text) =
            send_with_retry(&addr, method, path, ct, body.as_bytes());
        assert_envelope(status, &content_type, &text, want);
    }

    // autumn's trusted-host rejection is a framework error too.
    let mut stream = TcpStream::connect(&addr).expect("connect");
    stream
        .write_all(b"GET /status HTTP/1.1\r\nHost: not-this-server\r\nConnection: close\r\n\r\n")
        .expect("write");
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    let (head, body) = raw.split_once("\r\n\r\n").expect("response");
    assert!(
        head.starts_with("HTTP/1.1 400"),
        "a foreign Host is refused: {head}"
    );
    let v: Value = serde_json::from_str(body).expect("JSON body");
    assert_eq!(v["error"]["code"], "INVALID_ARGUMENT", "{body}");
    assert_eq!(v["error"]["message"], "Invalid Host header", "{body}");
}
