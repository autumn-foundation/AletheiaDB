use std::sync::Arc;

use super::{AletheiaMcpServer, CallToolResult, ContentBlock};
use crate::core::PropertyValue;
use crate::core::error::{Error, QueryError};
use crate::core::id::{EdgeId, NodeId};
use crate::db::AletheiaDB;
use crate::query::executor::{EntityResult, QueryRow};

fn make_server() -> AletheiaMcpServer {
    AletheiaMcpServer::new(Arc::new(AletheiaDB::new().expect("db init")))
}

/// Issue #3799 (rmcp 3 upgrade): `tools/list` over the real protocol
/// returns every advertised tool, not an empty default list.
#[tokio::test]
async fn list_tools_over_the_protocol_returns_every_tool() {
    use rmcp::ServiceExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (client_io, server_io) = tokio::io::duplex(1 << 22);
    let server = tokio::spawn(async move {
        let running = make_server()
            .serve(tokio::io::split(server_io))
            .await
            .expect("serve");
        let _ = running.waiting().await;
    });
    let (client_read, mut client_write) = tokio::io::split(client_io);
    let mut lines = BufReader::new(client_read).lines();
    let mut send = async |frame: serde_json::Value| {
        let mut line = frame.to_string();
        line.push('\n');
        client_write
            .write_all(line.as_bytes())
            .await
            .expect("write");
    };

    send(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}
        }
    }))
    .await;
    send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;
    send(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await;

    let listed = loop {
        let line = lines.next_line().await.expect("read").expect("response");
        let frame: serde_json::Value = serde_json::from_str(&line).expect("json");
        if frame["id"] == 2 {
            break frame;
        }
    };
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(names.len(), super::tool_definitions().len(), "{listed}");
    assert!(names.contains(&"get_node"), "{listed}");
    server.abort();
}

/// Configurable interner cap (finding 1): a REAL `create_node` whose property
/// KEY tips the interner over must render as an actionable
/// `FAILED_PRECONDITION` with `{resource,current,limit}` details naming
/// `persistence.max_interned_strings` — NOT a generic `INVALID_ARGUMENT`.
///
/// Lowers the process-global interner cap, so it runs in a SUBPROCESS to
/// isolate the mutation from concurrent tests.
#[test]
fn interner_cap_property_key_breach_is_failed_precondition_via_subprocess() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().expect("failed to locate current test binary");
    let mut child = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "mcp::server::server_unit_tests::interner_cap_property_key_breach_helper",
        ])
        .spawn()
        .expect("failed to spawn subprocess for interner-cap property-key test");

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "interner-cap property-key helper failed");
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("interner-cap property-key helper did not complete");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("failed while polling subprocess: {e}"),
        }
    }
}

#[test]
#[ignore]
fn interner_cap_property_key_breach_helper() {
    use super::CreateNodeRequest;
    use crate::core::GLOBAL_INTERNER;
    use std::collections::HashMap;

    let server = make_server();

    // Pin the cap exactly at the live interner size, so the NEXT new intern —
    // the fresh property KEY below, interned by `json_to_property_map` before
    // the node label — tips it over. (No capacity rollbacks have occurred in
    // this fresh subprocess, so next_id == len().)
    let base = GLOBAL_INTERNER.len();
    GLOBAL_INTERNER.set_max_capacity(base);

    let mut props = HashMap::new();
    props.insert(
        "uniq_property_key_that_tips_the_interner_over".to_string(),
        serde_json::json!("some_value"),
    );
    let req = CreateNodeRequest {
        label: "TipLabel".to_string(),
        properties: Some(props),
        valid_time: None,
        provenance: None,
        derived_from: None,
        namespace: None,
    };

    let resp = server.create_node(req);
    let val: serde_json::Value = serde_json::from_str(&resp).expect("create_node must return JSON");

    // AFTER the fix: FAILED_PRECONDITION with structured details + actionable
    // message. (BEFORE the fix this was INVALID_ARGUMENT with no details.)
    assert_eq!(
        val["error"]["code"], "FAILED_PRECONDITION",
        "property-KEY interner breach must be FAILED_PRECONDITION, got: {resp}"
    );
    assert_eq!(val["error"]["retriable"], false);
    assert_eq!(val["error"]["details"]["resource"], "string interner");
    assert!(
        val["error"]["details"]["limit"].is_number(),
        "details must carry a numeric limit, got: {resp}"
    );
    assert!(
        val["error"]["details"]["current"].is_number(),
        "details must carry a numeric current, got: {resp}"
    );
    assert!(
        val["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("persistence.max_interned_strings"),
        "message must name the knob, got: {resp}"
    );
}

fn error_kind(server: &AletheiaMcpServer, err: Error) -> String {
    let result = server.map_query_error(err, "aql");
    let text = AletheiaMcpServer::extract_text(result);
    let val: serde_json::Value = serde_json::from_str(&text).unwrap();
    val["error"]["kind"].as_str().unwrap_or("").to_string()
}

/// Like [`error_kind`], but returning the whole serialized `error` object
/// so tests can assert `code`/`retriable` alongside `kind`.
fn error_payload(server: &AletheiaMcpServer, err: Error) -> serde_json::Value {
    let result = server.map_query_error(err, "aql");
    let text = AletheiaMcpServer::extract_text(result);
    let val: serde_json::Value = serde_json::from_str(&text).unwrap();
    val["error"].clone()
}

// ===================================================================
// Per-query resource limits (Issue #3368) — low-level unit tests of the
// timeout race + timeout-error shape. These access private methods, so
// they live in the descendant `server_unit_tests` module (the sibling
// `mcp::tests` integration tests cover the end-to-end behavior).
// ===================================================================

/// Acquire an unbounded (cap 0) in-flight slot for the low-level
/// `race_deadline` unit tests that exercise the race in isolation.
fn test_guard(server: &AletheiaMcpServer) -> super::InFlightGuard {
    server
        .try_acquire_in_flight(0)
        .expect("unbounded acquire always succeeds")
}

/// A computation that finishes within the deadline is returned intact.
#[test]
fn race_deadline_returns_fast_result() {
    let server = make_server();
    let out = server.race_deadline(1_000, test_guard(&server), || {
        CallToolResult::success(vec![ContentBlock::text("done".to_string())])
    });
    match out {
        super::RaceOutcome::Completed(result) => {
            assert_eq!(AletheiaMcpServer::extract_text(result), "done");
        }
        _ => panic!("fast computation must complete within the deadline"),
    }
}

/// A computation that overruns the deadline yields `TimedOut` (the caller
/// then synthesizes the timeout error). Deterministic: 300 ms work vs 10 ms
/// deadline.
#[test]
fn race_deadline_times_out_slow_result() {
    let server = make_server();
    let out = server.race_deadline(10, test_guard(&server), || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        CallToolResult::success(vec![ContentBlock::text("late".to_string())])
    });
    assert!(
        matches!(out, super::RaceOutcome::TimedOut),
        "a computation exceeding the deadline must race to TimedOut"
    );
}

/// FIX 1 (Issue #3368): a worker that panics mid-computation drops its
/// sender, which `race_deadline` must surface as `WorkerDied` — NOT a
/// timeout. The 1 s deadline is far longer than the immediate panic, so a
/// `TimedOut` here would prove the Disconnected/Timeout collapse bug.
#[test]
fn race_deadline_panicking_worker_is_worker_died_not_timeout() {
    let server = make_server();
    let out = server.race_deadline(1_000, test_guard(&server), || {
        panic!("deterministic worker panic");
    });
    assert!(
        matches!(out, super::RaceOutcome::WorkerDied),
        "a panicking worker must race to WorkerDied, never TimedOut"
    );
}

/// Issue #4104: calls made one after the other run on one worker thread.
#[test]
fn race_deadline_reuses_the_worker_thread() {
    let server = make_server();
    let ids: std::collections::HashSet<String> = (0..20)
        .map(|_| {
            let out = server.race_deadline(60_000, test_guard(&server), || {
                let id = format!("{:?}", std::thread::current().id());
                CallToolResult::success(vec![ContentBlock::text(id)])
            });
            match out {
                super::RaceOutcome::Completed(result) => AletheiaMcpServer::extract_text(result),
                _ => panic!("a trivial computation must complete"),
            }
        })
        .collect();
    assert_eq!(ids.len(), 1, "sequential calls started extra threads");
}

/// FIX 1 (Issue #3368): end-to-end, a panicking query worker yields a
/// non-retriable INTERNAL error (not a retriable RESOURCE_EXHAUSTED
/// timeout) and does NOT bump the wall-clock-timeout counter.
#[test]
fn query_panicking_worker_yields_internal_not_timeout() {
    let server = make_server();
    assert_eq!(server.limit_termination_counts().wall_clock_timeout, 0);
    // A generous 60 s deadline; the worker panics immediately, so any
    // timeout classification would be a bug, not a race artifact.
    let effective = super::EffectiveQueryLimits {
        timeout_ms: 60_000,
        max_result_rows: 0,
        max_response_bytes: 0,
        max_query_memory_bytes: 0,
    };
    let out = server.race_deadline(effective.timeout_ms, test_guard(&server), || {
        panic!("boom");
    });
    let result = match out {
        super::RaceOutcome::WorkerDied => server.worker_died_error("aql"),
        super::RaceOutcome::TimedOut => panic!("panic must not be classified as a timeout"),
        super::RaceOutcome::Completed(_) => panic!("panicking worker cannot complete"),
    };
    assert_eq!(result.is_error, Some(true));
    let val: serde_json::Value =
        serde_json::from_str(&AletheiaMcpServer::extract_text(result)).unwrap();
    let err = &val["error"];
    assert_eq!(err["kind"].as_str(), Some("runtime_error"));
    assert_eq!(err["code"].as_str(), Some("INTERNAL"));
    assert_eq!(err["retriable"].as_bool(), Some(false));
    // The panic must NOT have been counted as a wall-clock timeout.
    assert_eq!(server.limit_termination_counts().wall_clock_timeout, 0);
}

/// FIX 2 (Issue #3368): at the in-flight cap, an extra timed query is
/// rejected `UNAVAILABLE` (retriable) instead of spawning another worker;
/// once the occupying workers finish the slots are released and a
/// subsequent timed query succeeds again.
#[test]
fn in_flight_cap_rejects_then_releases() {
    use crate::core::property::PropertyMap;
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    db.create_node("Widget", PropertyMap::new()).unwrap();
    // Cap of 1 live worker, with a generous timeout so the guard (not the
    // deadline) is what rejects.
    let server = AletheiaMcpServer::new(db).with_query_limits(super::QueryLimitsConfig {
        max_in_flight_queries: 1,
        default_timeout_ms: 60_000,
        max_timeout_ms: 0,
        ..super::QueryLimitsConfig::default()
    });

    // Manually occupy the only slot to simulate a still-running worker.
    let held = server
        .try_acquire_in_flight(server.query_limits.max_in_flight_queries)
        .expect("first slot acquires");

    // A timed query now finds the pool full and is rejected UNAVAILABLE.
    let rejected = server.handle_query(serde_json::json!({
        "language": "aql",
        "query": "MATCH (n:Widget) RETURN n",
    }));
    assert_eq!(rejected.is_error, Some(true));
    let val: serde_json::Value =
        serde_json::from_str(&AletheiaMcpServer::extract_text(rejected)).unwrap();
    assert_eq!(val["error"]["code"].as_str(), Some("UNAVAILABLE"), "{val}");
    assert_eq!(val["error"]["retriable"].as_bool(), Some(true), "{val}");
    assert_eq!(
        val["error"]["details"]["max_in_flight_queries"].as_u64(),
        Some(1),
        "{val}"
    );

    // Release the held slot; the next timed query now admits and succeeds.
    drop(held);
    let ok = server.handle_query(serde_json::json!({
        "language": "aql",
        "query": "MATCH (n:Widget) RETURN n",
    }));
    let val: serde_json::Value =
        serde_json::from_str(&AletheiaMcpServer::extract_text(ok)).unwrap();
    assert!(val.get("error").is_none(), "slot released, query ok: {val}");
    assert_eq!(val["row_count"].as_u64(), Some(1));
    // No worker is left occupying a slot after completion. The worker
    // releases its slot when its closure ends (the `InFlightGuard` drops),
    // which is ordered strictly *after* it sends the result the caller
    // already received above — so under parallel test load the guard-drop
    // can lag the received result by a scheduling quantum. Wait
    // deterministically (bounded) for the count to fall back to 0 rather
    // than racing the worker with an immediate assert; a real slot leak
    // still fails the test when the deadline elapses.
    let start = std::time::Instant::now();
    let timeout = std::time::Duration::from_secs(5);
    while server.in_flight_queries.load(super::Ordering::Acquire) != 0 {
        if start.elapsed() >= timeout {
            panic!("workers must release their slot on completion (still occupied after 5s)");
        }
        std::thread::yield_now();
    }
}

/// FIX 2 (Issue #3368): the inline `timeout_ms == 0` path never spawns a
/// worker and is therefore unaffected by the in-flight guard — even with
/// the pool artificially saturated, an unlimited-timeout query runs inline
/// and succeeds.
#[test]
fn in_flight_cap_does_not_affect_inline_zero_timeout_path() {
    use crate::core::property::PropertyMap;
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    db.create_node("Widget", PropertyMap::new()).unwrap();
    // Unlimited timeout (default_timeout_ms 0) + cap 1, and saturate it.
    let server = AletheiaMcpServer::new(db).with_query_limits(super::QueryLimitsConfig {
        max_in_flight_queries: 1,
        default_timeout_ms: 0,
        max_timeout_ms: 0,
        ..super::QueryLimitsConfig::default()
    });
    let _held = server
        .try_acquire_in_flight(server.query_limits.max_in_flight_queries)
        .expect("first slot acquires");
    // Inline path: no guard consulted, no spawn, succeeds despite full pool.
    let ok = server.handle_query(serde_json::json!({
        "language": "aql",
        "query": "MATCH (n:Widget) RETURN n",
    }));
    let val: serde_json::Value =
        serde_json::from_str(&AletheiaMcpServer::extract_text(ok)).unwrap();
    assert!(
        val.get("error").is_none(),
        "inline zero-timeout path is unguarded: {val}"
    );
    assert_eq!(val["row_count"].as_u64(), Some(1));
}

/// The wall-clock-timeout error is a retriable RESOURCE_EXHAUSTED with
/// `details.dimension = wall_clock_timeout`, and it bumps the counter.
#[test]
fn wall_clock_timeout_error_shape_and_counter() {
    let server = make_server();
    assert_eq!(server.limit_termination_counts().wall_clock_timeout, 0);
    let result = server.wall_clock_timeout_error("aql", 25);
    assert_eq!(result.is_error, Some(true));
    let val: serde_json::Value =
        serde_json::from_str(&AletheiaMcpServer::extract_text(result)).unwrap();
    let err = &val["error"];
    assert_eq!(err["kind"].as_str(), Some("runtime_error"));
    assert_eq!(err["code"].as_str(), Some("RESOURCE_EXHAUSTED"));
    assert_eq!(err["retriable"].as_bool(), Some(true));
    assert_eq!(
        err["details"]["dimension"].as_str(),
        Some("wall_clock_timeout")
    );
    assert_eq!(err["details"]["limit"].as_u64(), Some(25));
    assert_eq!(server.limit_termination_counts().wall_clock_timeout, 1);
}

/// A configured wall-clock timeout wraps real execution: `execute_query_core`
/// runs on a raced thread, and a query that is not done at the deadline
/// terminates with the structured timeout error.
#[test]
fn query_wall_clock_timeout_terminates_with_resource_exhausted() {
    use crate::core::property::PropertyMap;
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    db.create_node("Widget", PropertyMap::new()).unwrap();
    let server =
        AletheiaMcpServer::new(Arc::clone(&db)).with_query_limits(super::QueryLimitsConfig {
            default_timeout_ms: 1,
            max_timeout_ms: 0,
            ..super::QueryLimitsConfig::default()
        });
    let now = crate::core::temporal::time::now().wallclock();
    // Hold the historical write lock, so the worker of this point-in-time
    // query blocks and the deadline always fires first, however fast the
    // query is.
    let historical = db.historical.write();
    let result = server.handle_query(serde_json::json!({
        "language": "aql",
        "query": format!("AS OF {now} MATCH (n:Widget) RETURN n"),
    }));
    drop(historical);
    assert_eq!(result.is_error, Some(true));
    let val: serde_json::Value =
        serde_json::from_str(&AletheiaMcpServer::extract_text(result)).unwrap();
    assert_eq!(val["error"]["code"].as_str(), Some("RESOURCE_EXHAUSTED"));
    assert_eq!(
        val["error"]["details"]["dimension"].as_str(),
        Some("wall_clock_timeout")
    );
    assert_eq!(val["error"]["retriable"].as_bool(), Some(true));
    assert!(server.limit_termination_counts().wall_clock_timeout >= 1);
}

/// EXPLAIN (Issue #562) flows through the MCP `query` tool's
/// computed-columns path unchanged: it is not a mutating clause, and its
/// single `plan`-column row renders like any aggregate/computed row.
#[cfg(feature = "cypher")]
#[test]
fn handle_query_explain_returns_plan_column() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    db.create_node("Person", crate::core::property::PropertyMap::new())
        .unwrap();
    let server = AletheiaMcpServer::new(db);

    let result = server.handle_query(serde_json::json!({
        "language": "cypher",
        "query": "EXPLAIN MATCH (n:Person) RETURN n",
    }));
    let text = AletheiaMcpServer::extract_text(result);
    let val: serde_json::Value = serde_json::from_str(&text).unwrap();

    assert!(
        val.get("error").is_none(),
        "EXPLAIN of a read query must not be rejected: {val}"
    );
    assert_eq!(val["row_count"], 1, "EXPLAIN yields one row: {val}");
    let rows = val["rows"].as_array().expect("rows array");
    let plan = rows[0]["plan"]
        .as_str()
        .expect("the row carries a `plan` string column");
    assert!(
        plan.contains("NodeScan"),
        "the plan text is surfaced through MCP: {plan}"
    );
    let columns = val["columns"].as_array().expect("columns array");
    assert!(
        columns.iter().any(|c| c["name"] == "plan"),
        "column metadata names the `plan` column: {val}"
    );
}

/// End-to-end (Issue #3354b): a Cypher provenance `WHERE` accessor filters
/// rows through the MCP `query` tool exactly like the AQL side, using the
/// shared executor evaluation. Alice (source `hr-system`) is kept; Bob
/// (source `crm-sync`) is excluded.
#[cfg(feature = "cypher")]
#[test]
fn handle_query_cypher_provenance_where_filters() {
    use crate::api::transaction::WriteRequestOptions;
    use crate::core::property::PropertyMapBuilder;
    use crate::core::provenance::Provenance;

    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let alice_prov = Provenance::builder()
        .source("hr-system")
        .build()
        .expect("prov");
    db.create_node_with_options(
        "Person",
        PropertyMapBuilder::new().insert("name", "alice").build(),
        WriteRequestOptions::new().with_provenance(alice_prov),
    )
    .expect("create alice");
    let bob_prov = Provenance::builder()
        .source("crm-sync")
        .build()
        .expect("prov");
    db.create_node_with_options(
        "Person",
        PropertyMapBuilder::new().insert("name", "bob").build(),
        WriteRequestOptions::new().with_provenance(bob_prov),
    )
    .expect("create bob");
    let server = AletheiaMcpServer::new(db);

    let result = server.handle_query(serde_json::json!({
        "language": "cypher",
        "query": "MATCH (n:Person) WHERE source(n) = 'hr-system' RETURN n",
    }));
    let val: serde_json::Value =
        serde_json::from_str(&AletheiaMcpServer::extract_text(result)).unwrap();
    assert!(
        val.get("error").is_none(),
        "provenance WHERE must not error: {val}"
    );
    assert_eq!(val["row_count"], 1, "only alice matches: {val}");
    let rows = val["rows"].as_array().expect("rows array");
    assert_eq!(
        rows[0]["entity"]["properties"]["name"], "alice",
        "the kept row is alice: {val}"
    );
}

/// A Cypher provenance accessor compared to the wrong type surfaces as the
/// structured `invalid_params` kind (never a silent empty result), mirroring
/// the AQL side (Issue #3354b).
#[cfg(feature = "cypher")]
#[test]
fn handle_query_cypher_provenance_type_mismatch_is_invalid_params() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::new(db);
    let result = server.handle_query(serde_json::json!({
        "language": "cypher",
        "query": "MATCH (n:Person) WHERE confidence(n) = 'high' RETURN n",
    }));
    let val: serde_json::Value =
        serde_json::from_str(&AletheiaMcpServer::extract_text(result)).unwrap();
    assert_eq!(
        val["error"]["kind"].as_str(),
        Some("invalid_params"),
        "type mismatch is a caller-repairable argument fault: {val}"
    );
}

/// The ordering-op-on-string rejection (fail-closed) surfaces as a
/// structured `parse_error` through the MCP `query` tool (Issue #3354b).
#[cfg(feature = "cypher")]
#[test]
fn handle_query_cypher_provenance_ordering_op_rejected() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::new(db);
    let result = server.handle_query(serde_json::json!({
        "language": "cypher",
        "query": "MATCH (n:Person) WHERE source(n) < 'x' RETURN n",
    }));
    let val: serde_json::Value =
        serde_json::from_str(&AletheiaMcpServer::extract_text(result)).unwrap();
    assert_eq!(
        val["error"]["kind"].as_str(),
        Some("parse_error"),
        "ordering op on a string accessor is rejected: {val}"
    );
}

/// Read-only invariant (Issue #3354b): a provenance predicate cannot smuggle
/// a write. A pure provenance-`WHERE` read is accepted, but the same query
/// with an appended mutating clause is rejected `read_only_violation`
/// *before* execution by the existing statement guard.
#[cfg(feature = "cypher")]
#[test]
fn handle_query_cypher_provenance_stays_read_only() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::new(db);

    // Pure provenance read: not a mutating clause, accepted.
    let ok = server.handle_query(serde_json::json!({
        "language": "cypher",
        "query": "MATCH (n:Person) WHERE provenance(n) IS NOT NULL RETURN n",
    }));
    let ok_val: serde_json::Value =
        serde_json::from_str(&AletheiaMcpServer::extract_text(ok)).unwrap();
    assert!(
        ok_val.get("error").is_none(),
        "a read-only provenance query must not be rejected: {ok_val}"
    );

    // Provenance WHERE with an appended write is rejected before execution.
    let bad = server.handle_query(serde_json::json!({
        "language": "cypher",
        "query": "MATCH (n:Person) WHERE source(n) = 'hr-system' DELETE n",
    }));
    let bad_val: serde_json::Value =
        serde_json::from_str(&AletheiaMcpServer::extract_text(bad)).unwrap();
    assert_eq!(
        bad_val["error"]["kind"].as_str(),
        Some("read_only_violation"),
        "a smuggled write is rejected read-only: {bad_val}"
    );
}

#[test]
fn map_query_error_unsupported_feature_yields_unsupported_construct() {
    let server = make_server();
    let err = Error::Query(QueryError::UnsupportedFeature {
        feature: "DISTINCT".to_string(),
    });
    assert_eq!(error_kind(&server, err), "unsupported_construct");
}

#[test]
fn map_query_error_scope_conflict_yields_invalid_request() {
    use crate::core::namespace::NamespaceError;
    let server = make_server();
    let payload = error_payload(&server, Error::Namespace(NamespaceError::ScopeConflict));
    assert_eq!(payload["kind"].as_str(), Some("invalid_request"));
    assert_eq!(payload["code"].as_str(), Some("INVALID_ARGUMENT"));
    assert_eq!(payload["retriable"].as_bool(), Some(false));
    // Must not disclose namespace contents.
    assert!(
        payload["details"].is_null(),
        "no namespace details: {payload}"
    );
}

#[test]
fn map_query_error_invalid_parameter_yields_invalid_params() {
    let server = make_server();
    let err = Error::Query(QueryError::InvalidParameter {
        parameter: "p".to_string(),
        reason: "out of range".to_string(),
    });
    assert_eq!(error_kind(&server, err), "invalid_params");
}

#[test]
fn map_query_error_execution_error_yields_runtime_error() {
    let server = make_server();
    let err = Error::Query(QueryError::ExecutionError {
        message: "boom".to_string(),
    });
    assert_eq!(error_kind(&server, err), "runtime_error");
}

#[test]
fn map_query_error_type_mismatch_yields_invalid_params() {
    // A provenance accessor compared to the wrong type (e.g.
    // `confidence(r) = 'high'`, Issue #3354a) surfaces as `invalid_params`,
    // never a silent empty result (AC5).
    let server = make_server();
    let err = Error::Query(QueryError::TypeMismatch {
        expected: "number".to_string(),
        actual: "string".to_string(),
    });
    assert_eq!(error_kind(&server, err), "invalid_params");
}

#[test]
fn map_query_error_other_variant_yields_runtime_error() {
    let server = make_server();
    // Error::Other is a variant not matched by any specific arm — falls through to `other`.
    let err = Error::Other("unexpected situation".to_string());
    assert_eq!(error_kind(&server, err), "runtime_error");
}

#[test]
fn map_query_error_timeout_yields_retriable_unavailable_runtime_error() {
    // A timeout keeps the query tool's own `kind` contract
    // ("runtime_error") but is classified UNAVAILABLE/retriable from the
    // underlying engine error — and `retriable: true` must survive the
    // query-tool serialization path, not just the in-memory struct.
    let server = make_server();
    let error = error_payload(
        &server,
        Error::Query(QueryError::Timeout { duration_ms: 5000 }),
    );
    assert_eq!(error["kind"], "runtime_error", "got: {error}");
    assert_eq!(error["code"], "UNAVAILABLE", "got: {error}");
    assert_eq!(error["retriable"], true, "got: {error}");
}

/// A `QueryError::ResourceExhausted` for the memory dimension maps to a
/// non-retriable `RESOURCE_EXHAUSTED` `runtime_error` carrying
/// `details.{dimension, limit, consumed}` (Issue #3368 cooperative
/// enforcement).
#[test]
fn map_query_error_resource_exhausted_memory_yields_resource_exhausted_non_retriable() {
    let server = make_server();
    let payload = error_payload(
        &server,
        Error::Query(QueryError::ResourceExhausted {
            dimension: "memory_bytes",
            limit: 1024,
            consumed: 2048,
            retriable: false,
        }),
    );
    assert_eq!(payload["kind"].as_str(), Some("runtime_error"), "{payload}");
    assert_eq!(
        payload["code"].as_str(),
        Some("RESOURCE_EXHAUSTED"),
        "{payload}"
    );
    assert_eq!(payload["retriable"].as_bool(), Some(false), "{payload}");
    assert_eq!(
        payload["details"]["dimension"].as_str(),
        Some("memory_bytes"),
        "{payload}"
    );
    assert_eq!(
        payload["details"]["limit"].as_u64(),
        Some(1024),
        "{payload}"
    );
    assert_eq!(
        payload["details"]["consumed"].as_u64(),
        Some(2048),
        "{payload}"
    );
}

/// The wall-clock-timeout dimension of the same engine error is retriable
/// (a read-only re-run is safe), unlike the memory dimension above (Issue
/// #3368).
#[test]
fn map_query_error_resource_exhausted_timeout_yields_retriable() {
    let server = make_server();
    let payload = error_payload(
        &server,
        Error::Query(QueryError::ResourceExhausted {
            dimension: "wall_clock_timeout",
            limit: 500,
            consumed: 501,
            retriable: true,
        }),
    );
    assert_eq!(
        payload["code"].as_str(),
        Some("RESOURCE_EXHAUSTED"),
        "{payload}"
    );
    assert_eq!(payload["retriable"].as_bool(), Some(true), "{payload}");
    assert_eq!(
        payload["details"]["dimension"].as_str(),
        Some("wall_clock_timeout"),
        "{payload}"
    );
}

#[test]
fn query_row_to_json_node_id_variant() {
    let server = make_server();
    let row = QueryRow::from_entity(EntityResult::NodeId(NodeId::new(42).unwrap()));
    let json = server.query_row_to_json(row);
    assert_eq!(json["entity"]["type"].as_str(), Some("node"));
    assert_eq!(json["entity"]["id"].as_u64(), Some(42));
}

#[test]
fn query_row_to_json_edge_id_variant() {
    let server = make_server();
    let row = QueryRow::from_entity(EntityResult::EdgeId(EdgeId::new(99).unwrap()));
    let json = server.query_row_to_json(row);
    assert_eq!(json["entity"]["type"].as_str(), Some("edge"));
    assert_eq!(json["entity"]["id"].as_u64(), Some(99));
}

// --- #558 MCP surface: computed/aggregate rows render their named columns.
// These are deliberately feature-independent (no `#[cfg(feature = "cypher")]`)
// so the coverage job -- which compiles without `cypher` -- still exercises
// the aggregate branches of `query_row_to_json`, `handle_query`'s column
// selection, and `computed_query_columns`. `QueryRow::from_columns` builds
// exactly the `entity: Null, columns: Some(..)` shape those branches key on.

#[test]
fn query_row_to_json_renders_computed_columns() {
    let server = make_server();
    let row = QueryRow::from_columns(vec![("count(*)".to_string(), PropertyValue::Int(5))]);
    let json = server.query_row_to_json(row);
    // The aggregate value is surfaced under its column name, not lost.
    assert_eq!(json["count(*)"].as_i64(), Some(5), "got: {json}");
    // Computed rows use the bare column-map shape: no entity/score/path/timestamp keys.
    let obj = json
        .as_object()
        .expect("computed row must be a JSON object");
    assert!(!obj.contains_key("entity"), "no entity key: {json}");
    assert!(!obj.contains_key("score"), "no score key: {json}");
    assert!(!obj.contains_key("path"), "no path key: {json}");
    assert!(!obj.contains_key("timestamp"), "no timestamp key: {json}");
}

#[test]
fn query_row_to_json_renders_multi_column_computed_row() {
    let server = make_server();
    let row = QueryRow::from_columns(vec![
        ("n.dept".to_string(), PropertyValue::String("Eng".into())),
        ("c".to_string(), PropertyValue::Int(3)),
    ]);
    let json = server.query_row_to_json(row);
    assert_eq!(json["n.dept"].as_str(), Some("Eng"), "got: {json}");
    assert_eq!(json["c"].as_i64(), Some(3), "got: {json}");
}

#[test]
fn computed_query_columns_names_the_columns() {
    let names = vec!["count(*)".to_string(), "c".to_string()];
    let cols = super::computed_query_columns(&names);
    let arr = cols.as_array().expect("columns must be a JSON array");
    assert_eq!(arr.len(), 2, "one entry per column, in order: {cols}");
    assert_eq!(arr[0]["name"].as_str(), Some("count(*)"), "got: {cols}");
    assert_eq!(arr[1]["name"].as_str(), Some("c"), "got: {cols}");
    // Each entry carries the response schema shape (name/type/description).
    assert!(arr[0].get("type").is_some(), "type present: {cols}");
    assert!(
        arr[0].get("description").is_some(),
        "description present: {cols}"
    );
}

#[test]
fn handle_enable_unique_constraint_invalid_json_returns_error() {
    // Covers the `Err(e) => return self.invalid_argument(...)` parse-error arm of
    // handle_enable_unique_constraint (added for Issue #3218).  The public
    // `enable_unique_constraint(req)` API always serialises a valid struct,
    // so this arm is only reachable via the internal handle_ function.
    let server = make_server();
    let result = server.handle_enable_unique_constraint(serde_json::Value::Null);
    // Must be an error CallToolResult (is_error = Some(true))
    assert!(
        result.is_error.unwrap_or(false),
        "Null JSON input must produce an error result"
    );
}

#[test]
fn timestamp_to_rfc3339_out_of_chrono_range_falls_back_to_micros() {
    // Coordinates outside chrono's representable range must render as
    // the raw-microseconds fallback instead of panicking. Timestamps up
    // to MAX_VALID_TIMESTAMP (i64::MAX - 1000 µs) are storable but far
    // beyond chrono's ~year-262143 ceiling.
    let ts = crate::core::temporal::Timestamp::from(i64::MAX - 1000);
    let rendered = AletheiaMcpServer::timestamp_to_rfc3339(ts);
    assert_eq!(rendered, format!("{}us", i64::MAX - 1000));

    // Sanity: an in-range coordinate renders as RFC3339, not the fallback.
    let ts = crate::core::temporal::Timestamp::from(1_614_556_800_000_000); // 2021-03-01
    let rendered = AletheiaMcpServer::timestamp_to_rfc3339(ts);
    assert_eq!(rendered, "2021-03-01T00:00:00.000000Z");
}

#[test]
fn handle_temporal_extent_invalid_by_label_type_routes_through_invalid_argument() {
    // A mistyped argument (string instead of bool) must produce the
    // structured Issue #3234 error payload with code INVALID_ARGUMENT
    // (Issue #3238).
    let server = make_server();
    let result = server.handle_temporal_extent(serde_json::json!({"by_label": "yes"}));
    assert!(
        result.is_error.unwrap_or(false),
        "mistyped by_label must produce an error result"
    );
    let text = AletheiaMcpServer::extract_text(result);
    let val: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        val["error"]["code"], "INVALID_ARGUMENT",
        "mistyped by_label must classify as INVALID_ARGUMENT: {val}"
    );
    assert_eq!(
        val["error"]["retriable"], false,
        "INVALID_ARGUMENT must not be retriable: {val}"
    );
    assert!(
        val["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("Invalid arguments")),
        "message must preserve the free-text detail: {val}"
    );
}

#[test]
fn handle_temporal_extent_null_args_behaves_like_no_arguments() {
    // The tool has no required arguments: an MCP call with the
    // `arguments` object omitted entirely (routed here as Null) must
    // succeed exactly like `{}`.
    let server = make_server();
    let result = server.handle_temporal_extent(serde_json::Value::Null);
    assert!(
        !result.is_error.unwrap_or(false),
        "temporal_extent with no arguments must succeed"
    );
    let text = AletheiaMcpServer::extract_text(result);
    let val: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(val["valid_time"]["earliest"].is_null());
    assert!(val["transaction_time"]["latest"].is_null());
}

#[test]
fn query_row_to_json_null_binding_serializes_entity_as_json_null() {
    // A null binding from an unmatched OPTIONAL MATCH pattern must
    // surface as an explicit JSON null entity (row preserved).
    let server = make_server();
    let value = server.query_row_to_json(QueryRow::from_entity(EntityResult::Null));
    assert!(
        value["entity"].is_null(),
        "null binding must serialize as JSON null: {value}"
    );
    assert!(value["score"].is_null());
    assert!(value["path"].is_null());
}

// --- #549 MCP surface: multi-variable binding rows serialize each bound
// entity under its variable name (never a lossy `entity: null`).

#[test]
fn query_row_to_json_bindings_serializes_each_entity() {
    use crate::core::graph::Node;
    use crate::core::id::VersionId;
    use crate::core::{GLOBAL_INTERNER, PropertyMapBuilder};

    let server = make_server();
    let mk = |id: u64, name: &str| {
        let label = GLOBAL_INTERNER.intern("Person").unwrap();
        Node::new(
            NodeId::new(id).unwrap(),
            label,
            PropertyMapBuilder::new().insert("name", name).build(),
            VersionId::new(1).unwrap(),
        )
    };
    let row = QueryRow::from_bindings(
        vec![
            ("a".to_string(), EntityResult::Node(mk(1, "Alice"))),
            ("b".to_string(), EntityResult::Node(mk(2, "Bob"))),
        ],
        None,
    );
    let json = server.query_row_to_json(row);
    let obj = json
        .as_object()
        .expect("bindings row must be a JSON object");
    // Both variables surface as node objects, NOT a lossy null.
    assert_eq!(obj["a"]["type"].as_str(), Some("node"), "got: {json}");
    assert_eq!(obj["a"]["id"].as_u64(), Some(1), "got: {json}");
    assert_eq!(
        obj["a"]["properties"]["name"].as_str(),
        Some("Alice"),
        "got: {json}"
    );
    assert_eq!(obj["b"]["type"].as_str(), Some("node"), "got: {json}");
    assert_eq!(obj["b"]["id"].as_u64(), Some(2), "got: {json}");
}

#[test]
fn query_row_to_json_bindings_merged_with_columns() {
    use crate::core::graph::Node;
    use crate::core::id::VersionId;
    use crate::core::{GLOBAL_INTERNER, PropertyMapBuilder};

    let server = make_server();
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let node = Node::new(
        NodeId::new(7).unwrap(),
        label,
        PropertyMapBuilder::new().insert("name", "Alice").build(),
        VersionId::new(1).unwrap(),
    );
    let row = QueryRow::from_bindings(
        vec![("a".to_string(), EntityResult::Node(node))],
        Some(vec![(
            "a.name".to_string(),
            PropertyValue::String("Alice".into()),
        )]),
    );
    let json = server.query_row_to_json(row);
    // The bound entity and the scalar column are both present, merged.
    assert_eq!(json["a"]["type"].as_str(), Some("node"), "got: {json}");
    assert_eq!(json["a.name"].as_str(), Some("Alice"), "got: {json}");
}

#[cfg(feature = "cypher")]
#[test]
fn handle_query_multi_pattern_returns_non_null_bindings() {
    use crate::core::PropertyMapBuilder;
    let server = make_server();
    server
        .db
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Alice").build(),
        )
        .unwrap();
    server
        .db
        .create_node(
            "Company",
            PropertyMapBuilder::new().insert("name", "Acme").build(),
        )
        .unwrap();
    // A multi-variable-pattern MATCH rejects any *restricting* namespace
    // scope (v1, src/db/query.rs), and the MCP `query` tool defaults an
    // omitted `namespace` to `default`-only (fail-closed / isolated-by-
    // default, #3349 / PR3d #3731). This test must therefore pass
    // `"namespace": "all"` to run the cartesian product unscoped.
    let result = server.handle_query(serde_json::json!({
        "language": "cypher",
        "query": "MATCH (a:Person),(b:Company) RETURN a,b",
        "namespace": "all"
    }));
    let text = AletheiaMcpServer::extract_text(result);
    let val: serde_json::Value = serde_json::from_str(&text).unwrap();
    let rows = val["rows"].as_array().expect("rows array");
    assert_eq!(rows.len(), 1, "got: {val}");
    assert_eq!(rows[0]["a"]["type"].as_str(), Some("node"), "got: {val}");
    assert_eq!(rows[0]["b"]["type"].as_str(), Some("node"), "got: {val}");
    // The response columns are derived dynamically from the binding names.
    let cols: Vec<String> = val["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();
    assert!(
        cols.contains(&"a".to_string()) && cols.contains(&"b".to_string()),
        "columns must name the bound variables: {val}"
    );
}

/// Fail-closed guard (companion to
/// `handle_query_multi_pattern_returns_non_null_bindings`): the SAME
/// multi-variable-pattern MATCH with NO `namespace` arg must be rejected,
/// not silently unscoped. An omitted `namespace` defaults to `default`-only
/// (#3349 / PR3d #3731), and a multi-variable-pattern MATCH rejects any
/// restricting scope (v1, src/db/query.rs), so the tool returns a
/// structured `unsupported_construct` / `INVALID_ARGUMENT` error. This pins
/// the fail-closed semantics so a future change can't silently unscope it.
#[cfg(feature = "cypher")]
#[test]
fn handle_query_multi_pattern_omitted_scope_is_rejected() {
    use crate::core::PropertyMapBuilder;
    let server = make_server();
    server
        .db
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Alice").build(),
        )
        .unwrap();
    server
        .db
        .create_node(
            "Company",
            PropertyMapBuilder::new().insert("name", "Acme").build(),
        )
        .unwrap();
    // No `namespace` arg -> defaults to `default`-only (fail-closed).
    let result = server.handle_query(serde_json::json!({
        "language": "cypher",
        "query": "MATCH (a:Person),(b:Company) RETURN a,b"
    }));
    let text = AletheiaMcpServer::extract_text(result);
    let val: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        val["error"]["code"].as_str(),
        Some("INVALID_ARGUMENT"),
        "got: {val}"
    );
    assert_eq!(
        val["error"]["kind"].as_str(),
        Some("unsupported_construct"),
        "got: {val}"
    );
}

// ===================================================================
// Per-query resource limits extended to the read tools (Issue #3368
// residue): wall-clock timeout + result-byte cap on
// traverse/hybrid_query/find_similar/get_node_at_time/get_edge_at_time/
// find_nodes_at_time, plus the `database_stats.resource_limits` counters.
// These drive the full `dispatch_tool` seam (auth -> #3368 wrapper ->
// #3353 budget), so they exercise the wrapper end to end.
// ===================================================================

use crate::core::property::PropertyMap;

/// Seed a star graph: one root with `leaves` outgoing `LINK` edges to
/// leaf nodes. Returns the root's id. A wide star makes a single-hop
/// traverse do real (multi-node) work, so a 1 ms wall-clock timeout races
/// against a computation that reliably overruns it.
fn seed_star(db: &Arc<AletheiaDB>, leaves: usize) -> u64 {
    let root = db.create_node("Root", PropertyMap::new()).expect("root");
    for _ in 0..leaves {
        let leaf = db.create_node("Leaf", PropertyMap::new()).expect("leaf");
        db.create_edge(root, leaf, "LINK", PropertyMap::new())
            .expect("edge");
    }
    root.as_u64()
}

fn parse(result: CallToolResult) -> serde_json::Value {
    serde_json::from_str(&AletheiaMcpServer::extract_text(result)).expect("json response")
}

/// The wrapper covers the residue read tools plus the enrolled #2907
/// semantic-search analysis tools, and never the self-enforcing `query`
/// tool.
#[test]
fn resource_limited_read_tools_membership() {
    for t in [
        "traverse",
        "hybrid_query",
        "find_similar",
        "get_node_at_time",
        "get_edge_at_time",
        "find_nodes_at_time",
        // Issue #2907 semantic-search tools enrolled for uniform coverage.
        "semantic_path",
        "concept_analogy",
        "concept_mean",
        "find_duplicate_candidates",
        "semantic_horizon",
        "context_aspects",
    ] {
        assert!(
            super::is_resource_limited_read_tool(t),
            "{t} must be covered"
        );
    }
    // `query` self-enforces inline; it must NOT be double-wrapped.
    assert!(!super::is_resource_limited_read_tool("query"));
    assert!(!super::is_resource_limited_read_tool("get_node"));
    assert!(!super::is_resource_limited_read_tool("database_stats"));
}

/// A `traverse` under a 1 ms wall-clock timeout is terminated
/// with a retriable RESOURCE_EXHAUSTED whose `details.dimension` is
/// `wall_clock_timeout`, and the timeout counter is bumped exactly once.
#[test]
fn traverse_wall_clock_timeout_is_resource_exhausted() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let root = seed_star(&db, 10);
    let server =
        AletheiaMcpServer::new(Arc::clone(&db)).with_query_limits(super::QueryLimitsConfig {
            default_timeout_ms: 1,
            ..super::QueryLimitsConfig::default()
        });
    assert_eq!(server.limit_termination_counts().wall_clock_timeout, 0);

    // Hold the historical write lock, so the traverse worker blocks and
    // the deadline always fires first. A fast host or a late timer wake
    // cannot let the worker finish in time.
    let historical = db.historical.write();
    let result = server.dispatch_tool(
        "traverse",
        serde_json::json!({
            "start_node_id": root,
            "edge_label": "LINK",
            "depth": 1,
        }),
    );
    drop(historical);
    assert_eq!(result.is_error, Some(true), "expected a timeout error");
    let val = parse(result);
    let err = &val["error"];
    assert_eq!(err["code"].as_str(), Some("RESOURCE_EXHAUSTED"), "{val}");
    assert_eq!(err["retriable"].as_bool(), Some(true), "{val}");
    assert_eq!(
        err["details"]["dimension"].as_str(),
        Some("wall_clock_timeout"),
        "{val}"
    );
    // Tool-agnostic envelope (Issue #3368 residue): NO query-tool `kind` /
    // `language` fields (a wrapped read tool is not a query language), and
    // no unactionable `limits.timeout_ms` remediation (these tools have no
    // per-call override).
    assert!(err.get("kind").is_none(), "no kind field: {val}");
    assert!(err.get("language").is_none(), "no language field: {val}");
    let msg = err["message"].as_str().unwrap_or_default();
    assert!(
        !msg.contains("limits.timeout_ms"),
        "message must not reference limits.timeout_ms: {val}"
    );
    assert!(
        msg.contains("traverse"),
        "message must name the tool: {val}"
    );
    assert_eq!(server.limit_termination_counts().wall_clock_timeout, 1);
}

/// A `traverse` response that exceeds the result-byte cap fails closed with
/// a non-retriable RESOURCE_EXHAUSTED / `result_bytes` error whose
/// `details.consumed` exceeds the cap, bumping the byte-cap counter. Uses
/// the inline (unlimited-timeout) path so only the post-hoc byte cap is
/// under test.
#[test]
fn traverse_result_byte_cap_fails_closed() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let root = seed_star(&db, 5);
    let server = AletheiaMcpServer::new(db).with_query_limits(super::QueryLimitsConfig {
        default_timeout_ms: 0,          // inline path (no timeout race)
        default_max_response_bytes: 64, // tiny cap the response exceeds
        max_response_bytes: 0,          // no ceiling to interfere
        ..super::QueryLimitsConfig::default()
    });
    assert_eq!(server.limit_termination_counts().result_bytes, 0);

    let result = server.dispatch_tool(
        "traverse",
        serde_json::json!({
            "start_node_id": root,
            "edge_label": "LINK",
            "depth": 1,
            "limit": 100,
        }),
    );
    assert_eq!(result.is_error, Some(true), "expected a byte-cap error");
    let val = parse(result);
    let err = &val["error"];
    assert_eq!(err["code"].as_str(), Some("RESOURCE_EXHAUSTED"), "{val}");
    assert_eq!(err["retriable"].as_bool(), Some(false), "{val}");
    assert_eq!(
        err["details"]["dimension"].as_str(),
        Some("result_bytes"),
        "{val}"
    );
    assert_eq!(err["details"]["limit"].as_u64(), Some(64), "{val}");
    assert!(
        err["details"]["consumed"].as_u64().unwrap_or(0) > 64,
        "consumed must exceed the cap: {val}"
    );
    // Tool-agnostic envelope (Issue #3368 residue): NO query-tool `kind` /
    // `language` fields, and no unactionable `limits.max_response_bytes`
    // remediation.
    assert!(err.get("kind").is_none(), "no kind field: {val}");
    assert!(err.get("language").is_none(), "no language field: {val}");
    let msg = err["message"].as_str().unwrap_or_default();
    assert!(
        !msg.contains("limits.max_response_bytes"),
        "message must not reference limits.max_response_bytes: {val}"
    );
    assert!(
        msg.contains("traverse"),
        "message must name the tool: {val}"
    );
    assert_eq!(server.limit_termination_counts().result_bytes, 1);
}

/// A large-but-within-limits result is a success that self-discloses
/// incompleteness via `has_more`/`next_offset` (row-cap breaches are the
/// tool's own `limit`, NOT a resource-limit termination): no counter moves.
#[test]
fn row_limited_result_is_success_and_uncounted() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let root = seed_star(&db, 5);
    // Default limits (generous timeout + byte cap) over the seeded db.
    let server = AletheiaMcpServer::new(db);

    let result = server.dispatch_tool(
        "traverse",
        serde_json::json!({
            "start_node_id": root,
            "edge_label": "LINK",
            "depth": 1,
            "limit": 1, // fewer than the 5 leaves -> a partial page
        }),
    );
    assert_ne!(result.is_error, Some(true), "row limit is not an error");
    let val = parse(result);
    assert_eq!(val["count"].as_u64(), Some(1), "{val}");
    assert_eq!(val["has_more"].as_bool(), Some(true), "{val}");
    assert!(val.get("next_offset").is_some(), "{val}");
    let counts = server.limit_termination_counts();
    assert_eq!(counts.wall_clock_timeout, 0);
    assert_eq!(counts.result_bytes, 0);
}

/// `database_stats` surfaces the over-limit termination counters under an
/// additive `resource_limits` block: zero on a fresh server, and reflecting
/// forced terminations afterwards.
#[test]
fn database_stats_surfaces_resource_limit_counters() {
    let server = make_server();

    // Fresh: block present, all zero.
    let val = parse(server.dispatch_tool("database_stats", serde_json::json!({})));
    let rl = &val["resource_limits"];
    assert_eq!(rl["timeout_terminations"].as_u64(), Some(0), "{val}");
    assert_eq!(rl["byte_cap_terminations"].as_u64(), Some(0), "{val}");
    assert_eq!(rl["memory_terminations"].as_u64(), Some(0), "{val}");
    assert_eq!(rl["override_rejections"].as_u64(), Some(0), "{val}");

    // Force one of each termination through the shared counters (the exact
    // tool-agnostic builders the wrapper invokes on TimedOut / over-cap).
    let _ = server.read_tool_timeout_error("traverse", 1);
    let _ = server.read_tool_byte_cap_error("traverse", 4096, 64);
    let _ = server.read_tool_memory_error("traverse", 4096, 64);

    let val = parse(server.dispatch_tool("database_stats", serde_json::json!({})));
    let rl = &val["resource_limits"];
    assert_eq!(rl["timeout_terminations"].as_u64(), Some(1), "{val}");
    assert_eq!(rl["byte_cap_terminations"].as_u64(), Some(1), "{val}");
    assert_eq!(rl["memory_terminations"].as_u64(), Some(1), "{val}");
}

/// A `traverse` response whose estimated working memory (serialized length ×
/// the documented expansion factor) exceeds a configured
/// `default_max_query_memory_bytes` fails closed with a non-retriable
/// RESOURCE_EXHAUSTED / `memory_bytes` error whose `details.consumed`
/// exceeds the cap, bumping the memory-termination counter. Uses the inline
/// (unlimited-timeout) path and no byte cap so only the post-hoc memory
/// budget is under test.
#[test]
fn traverse_memory_budget_fails_closed() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let root = seed_star(&db, 5);
    let server = AletheiaMcpServer::new(db).with_query_limits(super::QueryLimitsConfig {
        default_timeout_ms: 0,              // inline path (no timeout race)
        default_max_response_bytes: 0,      // no byte cap to interfere
        max_response_bytes: 0,              // no ceiling to interfere
        default_max_query_memory_bytes: 64, // tiny memory budget
        max_query_memory_bytes: 0,          // no ceiling to interfere
        ..super::QueryLimitsConfig::default()
    });
    assert_eq!(server.limit_termination_counts().memory_bytes, 0);

    let result = server.dispatch_tool(
        "traverse",
        serde_json::json!({
            "start_node_id": root,
            "edge_label": "LINK",
            "depth": 1,
            "limit": 100,
        }),
    );
    assert_eq!(
        result.is_error,
        Some(true),
        "expected a memory-budget error"
    );
    let val = parse(result);
    let err = &val["error"];
    assert_eq!(err["code"].as_str(), Some("RESOURCE_EXHAUSTED"), "{val}");
    assert_eq!(err["retriable"].as_bool(), Some(false), "{val}");
    assert_eq!(
        err["details"]["dimension"].as_str(),
        Some("memory_bytes"),
        "{val}"
    );
    assert_eq!(err["details"]["limit"].as_u64(), Some(64), "{val}");
    assert!(
        err["details"]["consumed"].as_u64().unwrap_or(0) > 64,
        "estimated consumed must exceed the cap: {val}"
    );
    // Tool-agnostic envelope: NO query-tool `kind` / `language` fields.
    assert!(err.get("kind").is_none(), "no kind field: {val}");
    assert!(err.get("language").is_none(), "no language field: {val}");
    assert!(
        err["message"]
            .as_str()
            .unwrap_or_default()
            .contains("traverse"),
        "message must name the tool: {val}"
    );
    assert_eq!(server.limit_termination_counts().memory_bytes, 1);
}

/// Default config is memory-budget-OFF: a normal `traverse` succeeds and the
/// memory-termination counter never moves (zero behavior change unless an
/// operator opts in).
#[test]
fn default_config_leaves_memory_budget_off() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let root = seed_star(&db, 5);
    let server = AletheiaMcpServer::new(db); // default config

    let result = server.dispatch_tool(
        "traverse",
        serde_json::json!({
            "start_node_id": root,
            "edge_label": "LINK",
            "depth": 1,
            "limit": 100,
        }),
    );
    assert_ne!(
        result.is_error,
        Some(true),
        "default config must not engage the memory budget"
    );
    // Self-evidently a non-trivial response (the five LINK leaves are
    // present) — so "a response that would exceed a small cap" needs no
    // cross-reference to the sibling fails-closed test.
    let text = AletheiaMcpServer::extract_text(result);
    assert!(
        text.contains("Leaf"),
        "response must carry the traversed leaf nodes: {text}"
    );
    assert_eq!(server.limit_termination_counts().memory_bytes, 0);
}

/// Pins the ×4 expansion factor itself (the actual novel arithmetic).
///
/// `enforce_memory_budget` is fed a synthetic success response of a *known*
/// text length N with a cap set STRICTLY BETWEEN N and N×4, so the budget
/// can only trip because of the expansion multiply: the raw serialized size
/// (N) is within cap, but the estimated working set (N×4) is not. The
/// assertions lock `consumed == N×4` and `limit == cap` to the literal
/// values, so this test goes red if the factor is changed to anything other
/// than 4 (e.g. 1 leaves the estimate within cap and no error is produced at
/// all; 2 or 3 likewise fail the strict-between trip; any factor still emits
/// a `consumed` that no longer equals 400).
#[test]
fn memory_budget_pins_expansion_factor() {
    // N = 100 raw bytes; cap = 250 is strictly between 100 and 100×4 = 400.
    const N: usize = 100;
    const CAP: usize = 250;
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::new(db);

    let synthetic = CallToolResult::success(vec![ContentBlock::text("a".repeat(N))]);
    assert_eq!(server.limit_termination_counts().memory_bytes, 0);

    let result = server.enforce_memory_budget("traverse", synthetic, CAP);
    assert_eq!(
        result.is_error,
        Some(true),
        "N×4 must exceed the strictly-between cap"
    );
    let val = parse(result);
    let details = &val["error"]["details"];
    assert_eq!(details["dimension"].as_str(), Some("memory_bytes"), "{val}");
    // The load-bearing assertion: consumed is EXACTLY N×4, locking factor 4.
    assert_eq!(details["consumed"].as_u64(), Some(400), "{val}");
    assert_eq!(details["limit"].as_u64(), Some(250), "{val}");
    assert_eq!(server.limit_termination_counts().memory_bytes, 1);

    // Control: the same response under a cap >= N×4 passes through untouched
    // (proves the trip above is the multiply, not an always-on rejection).
    let ok = server.enforce_memory_budget(
        "traverse",
        CallToolResult::success(vec![ContentBlock::text("a".repeat(N))]),
        N * super::MEMORY_WORKING_SET_EXPANSION,
    );
    assert_ne!(ok.is_error, Some(true), "estimate == cap must not trip");
    assert_eq!(server.limit_termination_counts().memory_bytes, 1);
}

/// Ordering + no-double-count invariant: when a single response would trip
/// BOTH the result-byte cap AND the memory budget, the byte cap runs first
/// (its error response short-circuits `enforce_memory_budget` via the
/// `is_error` guard), so the caller sees `dimension == "result_bytes"`, the
/// byte-cap counter increments, and the memory counter stays 0 — never
/// double-counted. Guards against a future reorder or guard-drop.
#[test]
fn byte_cap_precedes_memory_budget_no_double_count() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let root = seed_star(&db, 5);
    let server = AletheiaMcpServer::new(db).with_query_limits(super::QueryLimitsConfig {
        default_timeout_ms: 0,              // inline path (no timeout race)
        default_max_response_bytes: 64,     // byte cap trips (runs first)
        max_response_bytes: 0,              // no ceiling to interfere
        default_max_query_memory_bytes: 64, // memory budget would ALSO trip
        max_query_memory_bytes: 0,          // no ceiling to interfere
        ..super::QueryLimitsConfig::default()
    });
    assert_eq!(server.limit_termination_counts().result_bytes, 0);
    assert_eq!(server.limit_termination_counts().memory_bytes, 0);

    let result = server.dispatch_tool(
        "traverse",
        serde_json::json!({
            "start_node_id": root,
            "edge_label": "LINK",
            "depth": 1,
            "limit": 100,
        }),
    );
    assert_eq!(result.is_error, Some(true), "both caps would trip");
    let val = parse(result);
    assert_eq!(
        val["error"]["details"]["dimension"].as_str(),
        Some("result_bytes"),
        "byte cap runs first and wins: {val}"
    );
    // Exactly one termination recorded, on the byte-cap dimension only.
    assert_eq!(server.limit_termination_counts().result_bytes, 1, "{val}");
    assert_eq!(
        server.limit_termination_counts().memory_bytes,
        0,
        "memory budget must not double-count after the byte cap fired: {val}"
    );
}

/// Fast path: with limits disabled (unlimited timeout + no byte cap) the
/// wrapper runs the handler inline and returns a response byte-for-byte
/// identical to the unwrapped `dispatch_read_tool` — no behavior change.
#[test]
fn zero_timeout_fast_path_is_identical_to_unwrapped() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let root = seed_star(&db, 4);
    let server = AletheiaMcpServer::new(db).with_query_limits(super::QueryLimitsConfig::disabled());
    let args = serde_json::json!({
        "start_node_id": root,
        "edge_label": "LINK",
        "depth": 1,
        "limit": 100,
    });

    let wrapped = AletheiaMcpServer::extract_text(server.dispatch_tool("traverse", args.clone()));
    let bare = AletheiaMcpServer::extract_text(server.dispatch_read_tool("traverse", args));
    assert_eq!(
        wrapped, bare,
        "the disabled-limits fast path must not alter the response"
    );
}

// =====================================================================
// `query` tool: cooperative engine-lane enforcement (Issue #3368 residue)
//
// Unlike the wrapped read tools above (post-hoc, response-size-based
// `enforce_memory_budget`), the `query` tool threads its effective limits
// straight into the executor's `ResourceGuardIterator` via the `_limited`
// reconciled entry points, so a breach is caught mid-drain with real
// per-row accounting and surfaces through `map_query_error`'s
// `ResourceExhausted` arm (query-tool `kind`/`language` envelope, unlike
// the neutral read-tool envelope).
// =====================================================================

/// A tiny operator-configured `default_max_query_memory_bytes` trips the
/// engine-lane guard on the very first row of an otherwise-ordinary AQL
/// `query` tool call, surfacing as a non-retriable `RESOURCE_EXHAUSTED`
/// error whose `details.dimension == "memory_bytes"`. Uses the inline
/// (`timeout_ms: 0`) path so only the memory dimension is under test.
#[test]
fn query_tool_engine_memory_budget_fails_closed() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let _root = seed_star(&db, 5);
    let server = AletheiaMcpServer::new(db).with_query_limits(super::QueryLimitsConfig {
        default_timeout_ms: 0,             // inline path (no timeout race)
        default_max_response_bytes: 0,     // no byte cap to interfere
        max_response_bytes: 0,             // no ceiling to interfere
        default_max_query_memory_bytes: 1, // tiny budget -> trips on row 1
        max_query_memory_bytes: 0,         // no ceiling to interfere
        ..super::QueryLimitsConfig::default()
    });

    let result = server.handle_query(serde_json::json!({
        "language": "aql",
        "query": "MATCH (n:Leaf) RETURN n",
    }));
    assert_eq!(
        result.is_error,
        Some(true),
        "expected an engine-lane memory-budget error"
    );
    let val = parse(result);
    let err = &val["error"];
    assert_eq!(err["kind"].as_str(), Some("runtime_error"), "{val}");
    assert_eq!(err["code"].as_str(), Some("RESOURCE_EXHAUSTED"), "{val}");
    assert_eq!(err["retriable"].as_bool(), Some(false), "{val}");
    assert_eq!(
        err["details"]["dimension"].as_str(),
        Some("memory_bytes"),
        "{val}"
    );
    assert_eq!(err["details"]["limit"].as_u64(), Some(1), "{val}");
    assert!(
        err["details"]["consumed"].as_u64().unwrap_or(0) > 1,
        "consumed must exceed the 1-byte cap: {val}"
    );
    assert_eq!(err["language"].as_str(), Some("aql"), "{val}");
}

/// Default config leaves the engine-lane memory budget off (`0` =
/// unlimited): an ordinary `query` tool call over the same seeded graph
/// succeeds and returns real rows, with zero behavior change from before
/// this feature landed.
#[test]
fn query_tool_default_config_memory_budget_off_returns_normal_results() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let _root = seed_star(&db, 5);
    let server = AletheiaMcpServer::new(db); // default config

    let result = server.handle_query(serde_json::json!({
        "language": "aql",
        "query": "MATCH (n:Leaf) RETURN n",
    }));
    assert_ne!(
        result.is_error,
        Some(true),
        "default config must not engage the engine memory budget"
    );
    let val = parse(result);
    assert_eq!(val["row_count"].as_u64(), Some(5), "{val}");
    assert_eq!(val["truncated"].as_bool(), Some(false), "{val}");
}

// =====================================================================
// In-query `USE / IN NAMESPACE` clause through the MCP/HTTP `query` tool
// (Issue #3349 follow-up). The tool reconciles the `namespace` request
// parameter (programmatic scope `P`) with an in-statement clause (`C`):
//   (None,   None)   -> Single("default")        (fail-closed default)
//   (None,   Some C) -> C                         (honor the clause)
//   (Some P, None)   -> P                         (unchanged)
//   (Some P, Some C) -> P iff semantically equal to C, else INVALID_ARGUMENT
// Never widen past `P`. Covered for BOTH Cypher and AQL, incl. EXPLAIN /
// PROFILE, with an explicit cross-namespace leak sweep.
// =====================================================================
mod namespace_query_reconcile_tests {
    use super::*;

    /// Seed one Person per namespace: `Legacy` (default), `Alice`
    /// (agent:a), `Bob` (agent:b).
    fn seed(server: &AletheiaMcpServer) {
        use crate::core::property::PropertyMapBuilder;
        let mk = |name: &str| PropertyMapBuilder::new().insert("name", name).build();
        server.db.create_node("Person", mk("Legacy")).unwrap();
        server
            .db
            .create_node_in_namespace("Person", mk("Alice"), "agent:a")
            .unwrap();
        server
            .db
            .create_node_in_namespace("Person", mk("Bob"), "agent:b")
            .unwrap();
    }

    fn run(server: &AletheiaMcpServer, args: serde_json::Value) -> serde_json::Value {
        let text = AletheiaMcpServer::extract_text(server.handle_query(args));
        serde_json::from_str(&text).unwrap()
    }

    /// Sorted `name` properties across all returned entity rows.
    fn names(val: &serde_json::Value) -> Vec<String> {
        let mut out: Vec<String> = val["rows"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| {
                        r["entity"]["properties"]["name"]
                            .as_str()
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    fn assert_conflict(val: &serde_json::Value) {
        assert_eq!(
            val["error"]["code"].as_str(),
            Some("INVALID_ARGUMENT"),
            "a scope conflict is INVALID_ARGUMENT: {val}"
        );
        assert_eq!(
            val["error"]["retriable"].as_bool(),
            Some(false),
            "a scope conflict is never retriable: {val}"
        );
        assert_eq!(
            val["error"]["kind"].as_str(),
            Some("invalid_request"),
            "the clause IS supported now, so the kind is invalid_request, \
                 not unsupported_construct: {val}"
        );
        assert!(
            val.get("rows").is_none(),
            "a refused query returns no rows: {val}"
        );
        // The error message must NOT leak namespace contents.
        let msg = val["error"]["message"].as_str().unwrap_or_default();
        assert!(
            !msg.contains("agent:a") && !msg.contains("agent:b"),
            "the conflict message must not disclose namespace names: {val}"
        );
    }

    // ---- (1) no param + `USE NAMESPACE foo` -> only ns-foo data --------
    #[test]
    fn aql_omitted_param_honors_in_query_clause() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
            }),
        );
        assert!(val.get("error").is_none(), "clause must be honored: {val}");
        assert_eq!(names(&val), vec!["Alice".to_string()]);
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_omitted_param_honors_in_query_clause() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
            }),
        );
        assert!(val.get("error").is_none(), "clause must be honored: {val}");
        assert_eq!(names(&val), vec!["Alice".to_string()]);
    }

    // ---- (2) no param + no clause -> only default ----------------------
    #[test]
    fn aql_omitted_param_no_clause_is_default_only() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({ "language": "aql", "query": "MATCH (n:Person) RETURN n" }),
        );
        assert_eq!(names(&val), vec!["Legacy".to_string()]);
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_omitted_param_no_clause_is_default_only() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({ "language": "cypher", "query": "MATCH (n:Person) RETURN n" }),
        );
        assert_eq!(names(&val), vec!["Legacy".to_string()]);
    }

    // ---- (3) param=foo + no clause -> foo ------------------------------
    #[test]
    fn aql_param_only_scopes() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "MATCH (n:Person) RETURN n",
                "namespace": "agent:a",
            }),
        );
        assert_eq!(names(&val), vec!["Alice".to_string()]);
    }

    // ---- (4) param=foo + identical clause -> allow, foo ----------------
    #[test]
    fn aql_param_plus_identical_clause_allowed() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
                "namespace": "agent:a",
            }),
        );
        assert!(
            val.get("error").is_none(),
            "identical scope is allowed: {val}"
        );
        assert_eq!(names(&val), vec!["Alice".to_string()]);
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_param_plus_identical_clause_allowed() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
                "namespace": "agent:a",
            }),
        );
        assert!(
            val.get("error").is_none(),
            "identical scope is allowed: {val}"
        );
        assert_eq!(names(&val), vec!["Alice".to_string()]);
    }

    // ---- (5) param=foo + disjoint clause -> refuse ---------------------
    #[test]
    fn aql_param_plus_disjoint_clause_refused() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "USE NAMESPACE 'agent:b' MATCH (n:Person) RETURN n",
                "namespace": "agent:a",
            }),
        );
        assert_conflict(&val);
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_param_plus_disjoint_clause_refused() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "USE NAMESPACE 'agent:b' MATCH (n:Person) RETURN n",
                "namespace": "agent:a",
            }),
        );
        assert_conflict(&val);
    }

    // ---- (6) param=foo + wider `USE ALL NAMESPACES` -> refuse ----------
    #[test]
    fn aql_param_plus_wider_all_clause_refused() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "USE ALL NAMESPACES MATCH (n:Person) RETURN n",
                "namespace": "agent:a",
            }),
        );
        assert_conflict(&val);
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_param_plus_wider_all_clause_refused() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "USE ALL NAMESPACES MATCH (n:Person) RETURN n",
                "namespace": "agent:a",
            }),
        );
        assert_conflict(&val);
    }

    // ---- (7) param=ALL + narrower clause -> refuse (safest shape) ------
    #[test]
    fn aql_param_all_plus_narrower_clause_refused() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
                "namespace": "all",
            }),
        );
        assert_conflict(&val);
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_param_all_plus_narrower_clause_refused() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
                "namespace": "all",
            }),
        );
        assert_conflict(&val);
    }

    // ---- (8) no param + `USE ALL NAMESPACES` -> All, >= 2 namespaces ---
    #[test]
    fn aql_omitted_param_all_clause_spans_all_namespaces() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "USE ALL NAMESPACES MATCH (n:Person) RETURN n",
            }),
        );
        assert!(val.get("error").is_none(), "ALL clause is allowed: {val}");
        assert_eq!(
            names(&val),
            vec!["Alice".to_string(), "Bob".to_string(), "Legacy".to_string()],
        );
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_omitted_param_all_clause_spans_all_namespaces() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "USE ALL NAMESPACES MATCH (n:Person) RETURN n",
            }),
        );
        assert!(val.get("error").is_none(), "ALL clause is allowed: {val}");
        assert_eq!(
            names(&val),
            vec!["Alice".to_string(), "Bob".to_string(), "Legacy".to_string()],
        );
    }

    // ---- (9) List order-insensitive; strict-subset refused ------------
    #[test]
    fn aql_list_param_vs_clause_order_insensitive_allowed() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "USE NAMESPACE 'agent:b', 'agent:a' MATCH (n:Person) RETURN n",
                "namespace": ["agent:a", "agent:b"],
            }),
        );
        assert!(
            val.get("error").is_none(),
            "same set, any order -> allow: {val}"
        );
        assert_eq!(names(&val), vec!["Alice".to_string(), "Bob".to_string()]);
    }

    #[test]
    fn aql_list_param_strict_subset_clause_refused() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "USE NAMESPACE 'agent:a', 'agent:b' MATCH (n:Person) RETURN n",
                "namespace": ["agent:a"],
            }),
        );
        assert_conflict(&val);
    }

    // ---- (10) normalization: case is NOT a bypass ---------------------
    #[test]
    fn aql_case_differing_names_are_not_equal_refused() {
        let server = make_server();
        seed(&server);
        // `Agent:A` is a distinct (valid, case-sensitive) namespace name.
        let val = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "USE NAMESPACE 'Agent:A' MATCH (n:Person) RETURN n",
                "namespace": "agent:a",
            }),
        );
        assert_conflict(&val);
    }

    // ---- (11) EXPLAIN (cypher only) -----------------------------------
    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_explain_omitted_param_honors_clause_no_leak() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "EXPLAIN USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
            }),
        );
        assert!(
            val.get("error").is_none(),
            "scoped EXPLAIN must plan: {val}"
        );
        let rows = val["rows"].as_array().expect("plan rows");
        assert_eq!(rows.len(), 1, "EXPLAIN yields one plan row: {val}");
        let plan = rows[0]["plan"].as_str().unwrap_or_default();
        // The plan text must not surface other namespaces' data.
        assert!(
            !plan.contains("Bob") && !plan.contains("Legacy"),
            "EXPLAIN must not surface cross-namespace data: {plan}"
        );
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_explain_param_plus_conflicting_clause_refused() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "EXPLAIN USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
                "namespace": "agent:b",
            }),
        );
        assert_conflict(&val);
    }

    // ---- (12) PROFILE (cypher only): scoped counters, no leak ---------
    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_profile_omitted_param_honors_clause_scoped_counts() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "PROFILE USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
            }),
        );
        assert!(val.get("error").is_none(), "scoped PROFILE must run: {val}");
        let plan = val["rows"][0]["plan"].as_str().unwrap_or_default();
        assert!(
            plan.contains("actual rows: 1"),
            "scoped PROFILE reports the scoped count (1): {plan}"
        );
        // The unscoped total across the 3 seeded namespaces is 3; a scoped
        // PROFILE must never leak that cardinality side channel.
        assert!(
            !plan.contains("actual rows: 3"),
            "scoped PROFILE must not leak the unscoped total: {plan}"
        );
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_profile_param_plus_conflicting_clause_refused() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "PROFILE USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
                "namespace": "agent:b",
            }),
        );
        assert_conflict(&val);
    }

    // ---- (13) multi-pattern omitted scope stays rejected --------------
    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_multi_pattern_omitted_scope_still_rejected() {
        let server = make_server();
        seed(&server);
        let val = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "MATCH (a:Person),(b:Person) RETURN a,b",
            }),
        );
        // Default-only (fail-closed) is restricting; the multi-variable
        // evaluator cannot thread it -> unsupported_construct.
        assert_eq!(
            val["error"]["code"].as_str(),
            Some("INVALID_ARGUMENT"),
            "{val}"
        );
        assert_eq!(
            val["error"]["kind"].as_str(),
            Some("unsupported_construct"),
            "{val}"
        );
    }

    // ---- (14) HTTP `/query` shares handle_query (dispatch parity) -----
    #[test]
    fn http_dispatch_shares_reconcile_outcome_aql() {
        let server = make_server();
        seed(&server);
        let args = serde_json::json!({
            "language": "aql",
            "query": "USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
        });
        let via_handle = AletheiaMcpServer::extract_text(server.handle_query(args.clone()));
        let via_dispatch = server.dispatch_tool_json("query", args);
        assert_eq!(
            via_handle, via_dispatch,
            "the autumn-server /query dispatch path must be byte-identical to handle_query"
        );
        let val: serde_json::Value = serde_json::from_str(&via_dispatch).unwrap();
        assert_eq!(names(&val), vec!["Alice".to_string()]);
    }

    // ---- (15) cross-namespace leak sweep: scope A never returns B -----
    #[test]
    fn aql_scope_a_never_leaks_b_or_default() {
        let server = make_server();
        seed(&server);
        // Every composition path that resolves to agent:a.
        let via_clause = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
            }),
        );
        let via_param = run(
            &server,
            serde_json::json!({
                "language": "aql",
                "query": "MATCH (n:Person) RETURN n",
                "namespace": "agent:a",
            }),
        );
        for val in [&via_clause, &via_param] {
            assert_eq!(names(val), vec!["Alice".to_string()], "{val}");
            let all = serde_json::to_string(val).unwrap();
            assert!(
                !all.contains("Bob") && !all.contains("Legacy"),
                "leak: {val}"
            );
        }
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn cypher_scope_a_never_leaks_b_or_default() {
        let server = make_server();
        seed(&server);
        let via_clause = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n",
            }),
        );
        let via_param = run(
            &server,
            serde_json::json!({
                "language": "cypher",
                "query": "MATCH (n:Person) RETURN n",
                "namespace": "agent:a",
            }),
        );
        for val in [&via_clause, &via_param] {
            assert_eq!(names(val), vec!["Alice".to_string()], "{val}");
            let all = serde_json::to_string(val).unwrap();
            assert!(
                !all.contains("Bob") && !all.contains("Legacy"),
                "leak: {val}"
            );
        }
        // EXPLAIN + PROFILE scoped to agent:a must not surface B/Legacy.
        for directive in ["EXPLAIN", "PROFILE"] {
            let val = run(
                &server,
                serde_json::json!({
                    "language": "cypher",
                    "query": format!(
                        "{directive} USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n"
                    ),
                }),
            );
            let plan = val["rows"][0]["plan"].as_str().unwrap_or_default();
            assert!(
                !plan.contains("Bob") && !plan.contains("Legacy"),
                "{directive} leaked cross-namespace data: {plan}"
            );
        }
    }
}
