//! Warden reproduction: the `query` tool's wall-clock limit must stop the
//! query, not only the caller's wait.
//!
//! Threat model: a caller holding any key that may call the read-class `query`
//! tool (every RBAC role) sends one query over a small, dense graph whose
//! `WHERE` keeps no row. The caller gets the timeout error, but the detached
//! worker keeps its in-flight slot (and a core) until the query ends, which can
//! be hours. `max_in_flight_queries` such calls (64 by default) and every later
//! timed query on the server is refused `UNAVAILABLE`.
//!
//! Three paths ignore the engine-lane deadline:
//!
//! * The standard pipeline (AQL and single-variable Cypher) polls the deadline
//!   only when a row leaves the plan. A `Filter`, `Sort`, `Aggregate`,
//!   `Distinct` or `Count` that pulls input without emitting never reaches
//!   that poll.
//! * Cypher `PROFILE` runs and drains the plan with no limits at all.
//! * The Cypher multi-variable evaluator (`src/cypher/multi_pattern.rs`)
//!   takes no limits, and it checks its intermediate-binding cap only after a
//!   whole pattern is matched for one base binding. The first pattern has one
//!   base, so a 6-hop pattern over a 9-node clique held about 1.7 GB before
//!   the 50,000-binding cap error came back.
//!
//! Run with: `cargo test --test warden_query_deadline --features mcp-server,cypher`

#![cfg(feature = "mcp-server")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use aletheiadb::AletheiaDB;
use aletheiadb::core::property::PropertyMap;
use aletheiadb::mcp::{AletheiaMcpServer, QueryLimitsConfig};
use serde_json::{Value, json};

/// Nodes in the complete graph. Every pair is joined by one `R` edge.
const CLIQUE: usize = 9;

/// A complete graph on [`CLIQUE`] nodes: 36 edges, degree 8.
fn seed_clique(db: &AletheiaDB) {
    let ids: Vec<_> = (0..CLIQUE)
        .map(|_| db.create_node("K", PropertyMap::new()).expect("node"))
        .collect();
    for (i, a) in ids.iter().enumerate() {
        for b in &ids[i + 1..] {
            db.create_edge(*a, *b, "R", PropertyMap::new())
                .expect("edge");
        }
    }
}

/// An undirected trail pattern of `hops` relationships that binds two
/// variables (so the multi-variable evaluator runs it). The `WHERE` matches no
/// node, so the work is all matching and no binding is kept.
#[cfg(feature = "cypher")]
fn trail_query(hops: usize) -> String {
    let mut q = String::from("MATCH (v0)");
    for i in 1..=hops {
        q.push_str(&format!("-[]-(v{i})"));
    }
    q.push_str(&format!(" WHERE v{hops}.missing = 1 RETURN v0, v{hops}"));
    q
}

/// Peak resident set size of this process, in KiB (Linux `VmHWM`).
#[cfg(all(feature = "cypher", target_os = "linux"))]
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

/// A 10-hop single-variable chain over the clique: billions of paths, none kept, streamed
/// by the standard pipeline.
#[cfg(feature = "cypher")]
const CHAIN: &str = "MATCH (a:K)-[]-()-[]-()-[]-()-[]-()-[]-()-[]-()-[]-()-[]-()-[]-()-[]-(b:K) WHERE b.missing = 1 RETURN b";

/// [`CHAIN`] in AQL.
const AQL_CHAIN: &str = "MATCH (a:K)-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-()-[:R]-(b:K) WHERE b.missing = 1 RETURN b";

#[cfg(feature = "cypher")]
fn call(server: &AletheiaMcpServer, query: &str) -> Value {
    call_in(server, "cypher", query)
}

fn call_in(server: &AletheiaMcpServer, language: &str, query: &str) -> Value {
    let text = server.dispatch_tool_json(
        "query",
        json!({ "language": language, "query": query, "namespace": "all" }),
    );
    serde_json::from_str(&text).expect("query tool answers JSON")
}

/// Send `expensive` under a 200 ms timeout with one in-flight slot, then
/// require that a cheap query is admitted again within 5 s: the timed-out
/// worker must stop at its engine deadline and free the slot.
#[cfg(feature = "cypher")]
fn assert_timeout_frees_the_slot(expensive: &str) {
    assert_timeout_frees_the_slot_in("cypher", expensive);
}

fn assert_timeout_frees_the_slot_in(language: &str, expensive: &str) {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    seed_clique(&db);
    let server = AletheiaMcpServer::new(Arc::clone(&db)).with_query_limits(QueryLimitsConfig {
        default_timeout_ms: 200,
        max_in_flight_queries: 1,
        ..QueryLimitsConfig::default()
    });

    // The expensive query: the caller sees the wall-clock timeout.
    let first = call_in(&server, language, expensive);
    assert_eq!(
        first["error"]["code"].as_str(),
        Some("RESOURCE_EXHAUSTED"),
        "expected a wall-clock timeout: {first}"
    );

    let grace = Instant::now() + Duration::from_secs(5);
    let mut last;
    loop {
        last = call_in(&server, language, "MATCH (n:K) RETURN n LIMIT 1");
        if last.get("error").is_none() || Instant::now() >= grace {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        last.get("error").is_none(),
        "the timed-out worker still holds the only query slot 5 s after its \
         200 ms deadline: {last}"
    );
}

#[cfg(feature = "cypher")]
#[test]
fn multi_pattern_cypher_stops_at_the_query_timeout() {
    assert_timeout_frees_the_slot(&trail_query(12));
}

/// The chain in single-variable Cypher runs through the standard pipeline.
#[cfg(feature = "cypher")]
#[test]
fn cypher_chain_stops_at_the_query_timeout() {
    assert_timeout_frees_the_slot(CHAIN);
}

/// Variant: the same chain in AQL, the default query language.
#[test]
fn aql_chain_stops_at_the_query_timeout() {
    assert_timeout_frees_the_slot_in("aql", AQL_CHAIN);
}

/// Variant: `PROFILE` executes the plan and drains it, so it must run under
/// the same limits as the plain query.
#[cfg(feature = "cypher")]
#[test]
fn profile_cypher_stops_at_the_query_timeout() {
    assert_timeout_frees_the_slot(&format!("PROFILE {CHAIN}"));
}

/// A pattern whose trails far exceed the binding cap must stop at the cap,
/// not after it has materialized every trail.
#[cfg(all(feature = "cypher", target_os = "linux"))]
#[test]
fn multi_pattern_cypher_binding_cap_bounds_memory() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    seed_clique(&db);
    // No wall-clock limit: only the binding cap may stop this query.
    let server = AletheiaMcpServer::new(Arc::clone(&db)).with_query_limits(QueryLimitsConfig {
        default_timeout_ms: 0,
        ..QueryLimitsConfig::default()
    });

    // 6 hops over the clique: 1,028,160 trails against the default cap of
    // 50,000 intermediate bindings.
    let query = "MATCH (v0)-[]-(v1)-[]-(v2)-[]-(v3)-[]-(v4)-[]-(v5)-[]-(v6) RETURN v0, v6";
    let before = peak_rss_kib();
    let answer = call(&server, query);
    let grown_mib = peak_rss_kib().saturating_sub(before) / 1024;

    assert_eq!(
        answer["error"]["code"].as_str(),
        Some("INVALID_ARGUMENT"),
        "expected the binding-cap error: {answer}"
    );
    assert!(
        answer["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("intermediate bindings")),
        "expected the binding-cap error: {answer}"
    );
    assert!(
        grown_mib < 512,
        "peak RSS grew by {grown_mib} MiB before the 50,000-binding cap fired"
    );
}
