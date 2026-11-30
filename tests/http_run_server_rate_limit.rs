//! Native per-principal rate limiting on the legacy server's production stack,
//! over a real socket (Issue #3915).
//!
//! `run_server` with a `RateLimitConfig` turns on autumn-web's limiter, keyed
//! per authenticated principal (a valid API key) and per client IP otherwise.
//! Checks: a key that spends its burst gets a `429` in the #3234 envelope with
//! `Retry-After` and `X-RateLimit-*`; a second key has its own bucket; and
//! made-up tokens share the client-IP bucket instead of minting fresh ones.
//!
//! Run with: `cargo test --test http_run_server_rate_limit --features http-server`

#![cfg(feature = "http-server")]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use aletheiadb::auth::{AuthMode, SecretString};
use aletheiadb::http::{RateLimitConfig, ServerConfig, run_server};
use serde_json::{Value, json};

const ADMIN_KEY: &str = "rate-limit-admin-key-0123456789abcdef";
/// One request per second sustained, bursts of two: the third request inside a
/// second is over the limit.
const RPS: u32 = 1;
const BURST: u32 = 2;

struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

fn send(
    addr: &str,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<&Value>,
) -> Option<Reply> {
    let mut stream = TcpStream::connect(addr).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let payload = body.map(Value::to_string).unwrap_or_default();
    let auth = key
        .map(|k| format!("Authorization: Bearer {k}\r\n"))
        .unwrap_or_default();
    let ct = if body.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}{ct}Content-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(head.as_bytes()).ok()?;
    stream.write_all(payload.as_bytes()).ok()?;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n")?;
    let mut lines = head.lines();
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    Some(Reply {
        status,
        headers,
        body: body.to_owned(),
    })
}

/// Requests from `key` until the first 429, returning how many were admitted
/// and the 429 itself.
fn until_throttled(addr: &str, key: Option<&str>) -> (usize, Reply) {
    for admitted in 0..20 {
        let r = send(addr, "GET", "/status", key, None).expect("response");
        if r.status == 429 {
            return (admitted, r);
        }
    }
    panic!("no 429 after 20 requests: the limiter is not running");
}

#[test]
fn run_server_rate_limits_per_principal_with_the_envelope() {
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr").port()
    };
    let addr = format!("127.0.0.1:{port}");
    let config = ServerConfig::builder()
        .host("127.0.0.1")
        .port(port)
        .auth_mode(AuthMode::Required)
        .bootstrap_admin_key(SecretString::new(ADMIN_KEY.to_owned()))
        .rate_limit(RateLimitConfig::new(RPS, BURST))
        .build();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let _ = rt.block_on(run_server(config));
    });
    // Wait for the server without spending the admin key's bucket: probe with
    // no key (the client-IP bucket), then let that bucket refill.
    let deadline = Instant::now() + Duration::from_secs(30);
    while send(&addr, "GET", "/status", None, None).is_none() {
        assert!(Instant::now() < deadline, "server never came up");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(2500));

    // Mint a second principal (spends one of the admin key's tokens).
    let minted = send(
        &addr,
        "POST",
        "/admin/keys",
        Some(ADMIN_KEY),
        Some(&json!({ "name": "reader", "role": "reader" })),
    )
    .expect("mint");
    assert_eq!(minted.status, 200, "{}", minted.body);
    let reader_key = serde_json::from_str::<Value>(&minted.body).expect("json")["data"]["key"]
        .as_str()
        .expect("key")
        .to_owned();

    // The admin key spends the rest of its burst, then is throttled.
    let (admitted, throttled) = until_throttled(&addr, Some(ADMIN_KEY));
    assert!(
        admitted <= BURST as usize,
        "admitted {admitted} past a burst of {BURST}"
    );
    let v: Value = serde_json::from_str(&throttled.body).expect("JSON 429 body");
    assert_eq!(
        throttled.headers["content-type"], "application/json",
        "{}",
        throttled.body
    );
    assert_eq!(v["error"]["code"], "RESOURCE_EXHAUSTED", "{v}");
    assert_eq!(v["error"]["retriable"], true, "{v}");
    assert_eq!(v["error"]["details"]["reason"], "rate_limit", "{v}");
    let retry_after: u64 = throttled.headers["retry-after"]
        .parse()
        .expect("Retry-After");
    assert!(retry_after >= 1, "Retry-After {retry_after}");
    assert_eq!(
        v["error"]["details"]["retry_after_secs"], retry_after,
        "{v}"
    );
    assert_eq!(throttled.headers["x-ratelimit-limit"], BURST.to_string());
    assert_eq!(throttled.headers["x-ratelimit-remaining"], "0");

    // The reader key has its own, untouched bucket.
    let (admitted, _) = until_throttled(&addr, Some(&reader_key));
    assert_eq!(
        admitted, BURST as usize,
        "a second key gets a full burst of its own"
    );

    // Made-up tokens do not mint buckets: each falls back to the client-IP
    // bucket, so a rotating-token flood is throttled like any keyless caller.
    let mut statuses = Vec::new();
    for i in 0..(BURST + 3) {
        let fake = format!("made-up-token-{i:04}-0123456789abcdef");
        statuses.push(
            send(&addr, "GET", "/status", Some(&fake), None)
                .expect("response")
                .status,
        );
    }
    assert!(
        statuses.contains(&429),
        "rotating made-up tokens share the IP bucket and are throttled: {statuses:?}"
    );
    assert!(
        statuses.iter().all(|s| *s == 401 || *s == 429),
        "a made-up token never authenticates: {statuses:?}"
    );
}
