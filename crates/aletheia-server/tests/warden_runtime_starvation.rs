//! Warden: a slow read must not stall the server for everyone else.
//!
//! Threat model: an attacker who holds a `reader` API key can freeze every
//! route of `aletheia-daemon` / the autumn-web server, for every client
//! (`/status` included), by sending as many slow `POST /query` calls as the
//! runtime has worker threads. The forwarded tools ran synchronously inside the
//! async handlers, so each call held a Tokio worker thread for the whole query,
//! and `run_with_timeout` could not fire: `tokio::time::timeout` only checks
//! its deadline after the inner future yields, and a synchronous body never
//! yields. A reader could also raise the engine deadline to five minutes with
//! `limits.timeout_ms`, because the shared MCP server kept its own ceiling
//! instead of the server's `query_timeout`.
//!
//! The test serves the real router on a TCP socket from a runtime with two
//! worker threads, sends two slow reads, then asks for `/status`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aletheia_server::{SecurityConfig, build_server_client_with_config};
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::{AletheiaDB, PropertyMap};
use serde_json::{Value, json};

const READER_TOKEN: &str = "reader-token-warden-starvation-01";

/// Worker threads of the server runtime under test.
const WORKERS: usize = 2;

/// The server's per-query wall-clock timeout.
/// Longer than the `/status` wait below, so an engine deadline alone (with the
/// query still on a worker thread) cannot make the test pass.
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);

/// A complete graph on nine nodes: 36 edges, degree 8.
const CLIQUE: usize = 9;

/// A 10-hop chain over the clique: billions of paths, none kept. It runs until
/// its deadline stops it.
const AQL_CHAIN: &str = "MATCH (a:K)-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-(b:K) WHERE b.missing = 1 RETURN b";

fn seeded_db() -> Arc<AletheiaDB> {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let ids: Vec<_> = (0..CLIQUE)
        .map(|_| db.create_node("K", PropertyMap::new()).expect("node"))
        .collect();
    for (i, a) in ids.iter().enumerate() {
        for b in &ids[i + 1..] {
            db.create_edge(*a, *b, "R", PropertyMap::new())
                .expect("edge");
        }
    }
    db
}

/// Serve the assembled router on `127.0.0.1:0` from a runtime with
/// [`WORKERS`] worker threads. Returns the runtime (to shut down) and the
/// bound address.
fn serve() -> (tokio::runtime::Runtime, SocketAddr) {
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("reader", Role::Reader, READER_TOKEN)
        .expect("reader key");
    let cfg = SecurityConfig::new(store, AuthMode::Required).with_query_timeout(QUERY_TIMEOUT);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKERS)
        .enable_all()
        .build()
        .expect("runtime");
    let db = seeded_db();
    let addr = rt.block_on(async move {
        let router = build_server_client_with_config(db, cfg).into_router();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        addr
    });
    (rt, addr)
}

/// Send one HTTP/1.1 request and read the whole response, giving up after
/// `deadline`. Returns `(status, body)`, or `None` if no response arrived.
fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&Value>,
    deadline: Duration,
) -> Option<(u16, Value)> {
    let mut stream = TcpStream::connect(addr).ok()?;
    stream.set_read_timeout(Some(deadline)).ok()?;
    let payload = body.map(Value::to_string).unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {READER_TOKEN}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let status = text.split_whitespace().nth(1)?.parse().ok()?;
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| serde_json::from_str(b).unwrap_or(Value::String(b.to_string())))
        .unwrap_or(Value::Null);
    Some((status, body))
}

/// The slow read, with no per-call limits.
fn slow_query() -> Value {
    json!({ "language": "aql", "query": AQL_CHAIN, "namespace": "all" })
}

#[test]
fn slow_reads_do_not_stall_other_requests() {
    let (rt, addr) = serve();

    // As many slow reads as the runtime has worker threads.
    let attackers: Vec<_> = (0..WORKERS)
        .map(|_| {
            std::thread::spawn(move || {
                let started = Instant::now();
                let out = http(
                    addr,
                    "POST",
                    "/query",
                    Some(&slow_query()),
                    Duration::from_secs(30),
                );
                (out, started.elapsed())
            })
        })
        .collect();

    // Let them reach the engine, then ask for the status page.
    std::thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    let status = http(addr, "GET", "/status", None, Duration::from_secs(1));
    let status_wait = started.elapsed();

    let slow: Vec<_> = attackers
        .into_iter()
        .map(|t| t.join().expect("attacker thread"))
        .collect();
    rt.shutdown_timeout(Duration::from_secs(1));

    assert!(
        matches!(status, Some((200, _))),
        "GET /status got no answer within 1 s while {WORKERS} slow reads ran \
         (waited {status_wait:?}): {status:?}"
    );
    for (out, elapsed) in slow {
        let (code, body) = out.expect("the slow read got a response");
        assert!(
            is_wall_clock_timeout(code, &body),
            "the slow read should hit the server's {QUERY_TIMEOUT:?} query timeout \
             (got {code} after {elapsed:?}): {body}"
        );
        assert!(
            elapsed < Duration::from_secs(8),
            "the {QUERY_TIMEOUT:?} timeout took {elapsed:?} to answer"
        );
    }
}

/// A wall-clock timeout, from either layer: the HTTP `429` envelope, or the
/// query tool's own in-band `RESOURCE_EXHAUSTED` (`wall_clock_timeout`) when
/// the engine deadline fires first.
fn is_wall_clock_timeout(code: u16, body: &Value) -> bool {
    let error = &body["error"];
    (code == 429 || code == 200)
        && error["code"] == "RESOURCE_EXHAUSTED"
        && error["details"]["dimension"] == "wall_clock_timeout"
}

#[test]
fn per_call_limits_cannot_outlast_the_server_query_timeout() {
    let (rt, addr) = serve();
    let mut body = slow_query();
    body["limits"] = json!({ "timeout_ms": 20_000 });

    let started = Instant::now();
    let out = http(addr, "POST", "/query", Some(&body), Duration::from_secs(30));
    let elapsed = started.elapsed();
    rt.shutdown_timeout(Duration::from_secs(1));

    let (code, body) = out.expect("the slow read got a response");
    assert!(
        elapsed < Duration::from_secs(8),
        "a reader kept a query running for {elapsed:?} past the server's \
         {QUERY_TIMEOUT:?} query timeout ({code}): {body}"
    );
    assert!(
        code != 200 || body.get("error").is_some(),
        "the slow read returned rows: {body}"
    );
}
