//! Warden reproduction: an AQL `WINDOW` query must respect the query limits.
//!
//! Threat model: a caller holding any key that may call the read-class `query`
//! tool (every RBAC role) sends one short query. Two things went wrong:
//!
//! * **Memory.** The number of windows was capped (100,000) but the number of
//!   aggregates was not, and the operator allocates one accumulator for each
//!   window and aggregate before it reads the clock or emits a row. The cost
//!   does not depend on the stored data: a few kilobytes of query text over an
//!   empty database asked for gigabytes, and the allocation failure or the OOM
//!   killer ends the server for every client.
//! * **Time.** The loop over matched nodes and windows never polled the
//!   deadline, and it holds the `historical` read lock. A timed-out query kept
//!   its worker, and every writer waited for it.
//!
//! `ALIGN`, the other operator that expands rows in memory, has the same shape.
//!
//! Run with: `cargo test --test warden_window_limits --features mcp-server`

#![cfg(feature = "mcp-server")]

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use aletheiadb::core::property::PropertyMap;
use aletheiadb::mcp::{AletheiaMcpServer, QueryLimitsConfig};
use aletheiadb::{AletheiaDB, PropertyMapBuilder, WriteOps};
use serde_json::{Value, json};

/// 99,999 one-minute windows: just under the documented window cap.
const RANGE: &str = "WINDOW 1 minute OVER VALID_TIME FROM 0 TO 5999940000000";

fn query(server: &AletheiaMcpServer, query: &str) -> Value {
    let text = server.dispatch_tool_json("query", json!({ "language": "aql", "query": query }));
    serde_json::from_str(&text).expect("query tool answers JSON")
}

/// Peak resident set size of this process, in KiB (Linux `VmHWM`).
#[cfg(target_os = "linux")]
fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// 60 aggregates (under 700 bytes of query) over an empty database.
#[cfg(target_os = "linux")]
#[test]
fn window_query_over_an_empty_database_is_bounded_in_memory() {
    let server = AletheiaMcpServer::new(Arc::new(AletheiaDB::new().expect("db")));
    let text = format!(
        "MATCH (v:Nothing) {RANGE} RETURN {}",
        vec!["COUNT(*)"; 60].join(", ")
    );
    assert!(text.len() < 700, "the attack is one short query");

    let before = peak_rss_kib();
    let answer = query(&server, &text);
    let grown_mib = peak_rss_kib().saturating_sub(before) / 1024;

    assert!(
        grown_mib < 256,
        "a {}-byte query over an empty database grew the server by {grown_mib} MiB",
        text.len()
    );
    assert_eq!(
        answer["error"]["code"].as_str(),
        Some("INVALID_ARGUMENT"),
        "expected the window size error, got {}",
        answer.to_string().chars().take(300).collect::<String>()
    );
}

/// A timed-out `WINDOW` query must stop and release the `historical` lock, so
/// that a writer is not blocked behind it.
#[test]
fn timed_out_window_query_does_not_block_writers() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    for _ in 0..40 {
        db.write(|tx| {
            for _ in 0..500 {
                tx.create_node("N", PropertyMap::new())?;
            }
            Ok::<_, aletheiadb::Error>(())
        })
        .expect("seed");
    }
    let server = AletheiaMcpServer::new(Arc::clone(&db)).with_query_limits(QueryLimitsConfig {
        default_timeout_ms: 200,
        ..QueryLimitsConfig::default()
    });

    let answer = query(&server, &format!("MATCH (v:N) {RANGE} RETURN COUNT(*)"));
    assert_eq!(
        answer["error"]["code"].as_str(),
        Some("RESOURCE_EXHAUSTED"),
        "expected a wall-clock timeout: {answer}"
    );

    let (done, written) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(db.create_node("W", PropertyMap::new()).is_ok());
    });
    assert_eq!(
        written.recv_timeout(Duration::from_secs(5)),
        Ok(true),
        "a write still waits 5 s after the query's 200 ms timeout"
    );
}

/// `ALIGN` expands rows under the same `historical` read guard as `WINDOW` and
/// has the same shape of bug. The per-row drain in its Phase 2 must poll the
/// deadline and drop the lock on breach.
///
/// This is deterministic, not timing-sensitive: 4,000 driver rows are resolved
/// (Phase 1, outside the guard) before the drain begins, so with a 1 ms budget
/// the deadline is already past when the first Phase-2 row polls it.
#[test]
fn timed_out_align_query_is_cut_off() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    for _ in 0..8 {
        db.write(|tx| {
            for _ in 0..500 {
                tx.create_node(
                    "Product",
                    PropertyMapBuilder::new().insert("k", 1_i64).build(),
                )?;
            }
            Ok::<_, aletheiadb::Error>(())
        })
        .expect("seed");
    }
    let server = AletheiaMcpServer::new(Arc::clone(&db)).with_query_limits(QueryLimitsConfig {
        default_timeout_ms: 1,
        ..QueryLimitsConfig::default()
    });

    let answer = query(
        &server,
        "MATCH (p:Product) ALIGN EVENTS DRIVER p \
         OVER VALID_TIME FROM '2000-01-01T00:00:00Z' TO '2100-01-01T00:00:00Z' \
         RETURN p.k",
    );
    assert_eq!(
        answer["error"]["code"].as_str(),
        Some("RESOURCE_EXHAUSTED"),
        "expected a wall-clock timeout from the ALIGN drain: {answer}"
    );
}
