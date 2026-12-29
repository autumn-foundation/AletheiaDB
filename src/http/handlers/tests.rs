use super::*;

/// Configurable interner cap (finding 1): a REAL HTTP `create_node` handler
/// call whose property KEY tips the interner over must render as the
/// structured `412 FAILED_PRECONDITION` envelope with `{resource,current,
/// limit}` details naming `persistence.max_interned_strings` — NOT the prior
/// `400 BadRequest`. Lowers the process-global interner cap, so it runs in a
/// SUBPROCESS to isolate the mutation from concurrent tests.
#[test]
fn interner_cap_property_key_breach_http_is_412_via_subprocess() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().expect("failed to locate current test binary");
    let mut child = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "http::handlers::tests::interner_cap_property_key_breach_http_helper",
        ])
        .spawn()
        .expect("failed to spawn subprocess for HTTP interner-cap test");

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "HTTP interner-cap helper failed");
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("HTTP interner-cap helper did not complete");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("failed while polling subprocess: {e}"),
        }
    }
}

#[tokio::test]
#[ignore]
async fn interner_cap_property_key_breach_http_helper() {
    use crate::core::GLOBAL_INTERNER;
    use std::collections::HashMap;

    let db = Arc::new(crate::AletheiaDB::new().expect("db init"));

    // Pin the cap at the live interner size so the NEXT new intern — the fresh
    // property KEY, interned by `json_to_property_map` inside the handler —
    // tips it over.
    let base = GLOBAL_INTERNER.len();
    GLOBAL_INTERNER.set_max_capacity(base);

    let mut props = HashMap::new();
    props.insert(
        "uniq_http_property_key_tips_over".to_string(),
        serde_json::json!("some_value"),
    );

    let err = handle_create_node(db, "TipLabel".to_string(), Some(props), None)
        .await
        .expect_err("a property-KEY interner breach must fail the create");

    // AFTER the fix: the structured 412 FAILED_PRECONDITION envelope.
    // (BEFORE the fix this was `AletheiaHttpError::BadRequest` → 400.)
    match &err {
        AletheiaHttpError::Structured {
            code,
            status,
            retriable,
            message,
            details,
        } => {
            assert_eq!(*code, "FAILED_PRECONDITION");
            assert_eq!(*status, axum::http::StatusCode::PRECONDITION_FAILED);
            assert!(!retriable);
            assert!(
                message.contains("persistence.max_interned_strings"),
                "message must name the knob, got: {message}"
            );
            let d = details.as_ref().expect("details must be present");
            assert_eq!(d["resource"], "string interner");
            assert!(d["limit"].is_number());
            assert!(d["current"].is_number());
        }
        other => panic!("expected Structured FAILED_PRECONDITION, got {other:?}"),
    }
}

#[test]
fn json_to_predicate_value_covers_supported_kinds() {
    assert_eq!(
        json_to_predicate_value(&Value::Null),
        Some(PredicateValue::Null)
    );
    assert_eq!(
        json_to_predicate_value(&Value::Bool(true)),
        Some(PredicateValue::Bool(true))
    );
    assert_eq!(
        json_to_predicate_value(&Value::Bool(false)),
        Some(PredicateValue::Bool(false))
    );
    assert_eq!(
        json_to_predicate_value(&Value::Number(42.into())),
        Some(PredicateValue::Int(42))
    );
    assert_eq!(
        json_to_predicate_value(&Value::Number(serde_json::Number::from_f64(42.5).unwrap())),
        Some(PredicateValue::Float(42.5))
    );
    assert_eq!(
        json_to_predicate_value(&Value::String("hello".to_string())),
        Some(PredicateValue::String("hello".to_string()))
    );
}

#[test]
fn json_to_predicate_value_rejects_composite_kinds() {
    assert_eq!(json_to_predicate_value(&Value::Array(vec![])), None);
    assert_eq!(
        json_to_predicate_value(&Value::Object(serde_json::Map::new())),
        None
    );
}

/// Conformance matrix: every `/query` operation maps to the expected
/// access class (Issue #3350). The match in `query_access_class` has no
/// wildcard arm, so new operations cannot silently skip classification.
#[test]
fn query_access_class_conformance_matrix() {
    use AccessClass::{Read, Write};

    let read_ops = [
        json!({"operation": "find_node", "label": "Person"}),
        json!({"operation": "get_node", "node_id": 1}),
        json!({"operation": "bulk_get_nodes", "node_ids": [1, 2]}),
        json!({"operation": "find_neighbors", "node_id": 1}),
        json!({"operation": "execute_query", "query": "MATCH (n:Person) RETURN n"}),
        json!({"operation": "bulk_execute_query", "queries": [
            {"query": "MATCH (n) RETURN n"},
            {"query": "MATCH (m:X) RETURN m"},
        ]}),
    ];
    for op in &read_ops {
        let req: QueryRequest = serde_json::from_value(op.clone()).expect("deserialize");
        assert_eq!(query_access_class(&req), Read, "expected Read for {op}");
    }

    let write_ops = [
        json!({"operation": "create_node", "label": "Person"}),
        json!({"operation": "bulk_create_nodes", "nodes": [{"label": "P"}]}),
        json!({"operation": "bulk_update_nodes", "updates": [{"node_id": 1}]}),
        json!({"operation": "bulk_delete_nodes", "node_ids": [1]}),
        json!({"operation": "execute_query", "query": "CREATE (n:Person {name: 'X'})"}),
        json!({"operation": "bulk_execute_query", "queries": [
            {"query": "MATCH (n) RETURN n"},
            {"query": "MATCH (n) DETACH DELETE n"},
        ]}),
    ];
    for op in &write_ops {
        let req: QueryRequest = serde_json::from_value(op.clone()).expect("deserialize");
        assert_eq!(query_access_class(&req), Write, "expected Write for {op}");
    }
}

/// Runtime route-inventory conformance (Issue #3350 Phase 2): every
/// route the HTTP server actually registers must be a route the auth
/// matrix classifies. `query_access_class` covers `/query`'s operation
/// enum exhaustively at compile time; this test closes the remaining
/// gap — a brand-new *route* (a new handler in `all_routes`) cannot ship
/// without an explicit classification decision here and in
/// `docs/guides/access-control-matrix.md`.
#[test]
fn all_registered_routes_are_classified() {
    // (method, path), mirroring docs/guides/access-control-matrix.md:
    //   GET /status              -> metrics
    //   POST /query              -> per-operation (query_access_class)
    //   POST/GET /admin/keys and POST /admin/keys/revoke -> admin
    //   POST /admin/promote      -> admin (replica promotion, #3355)
    let classified = [
        ("GET", "/status"),
        ("POST", "/query"),
        ("POST", "/admin/keys"),
        ("GET", "/admin/keys"),
        ("POST", "/admin/keys/revoke"),
        ("POST", "/admin/promote"),
    ];
    let routes = all_routes();
    assert_eq!(
        routes.len(),
        classified.len(),
        "route inventory changed — update the classification set (and the \
             documented matrix in docs/guides/access-control-matrix.md)"
    );
    for route in &routes {
        assert!(
            classified.contains(&(route.method.as_str(), route.path)),
            "unclassified HTTP route: {} {} — classify it in \
                 docs/guides/access-control-matrix.md and add it here",
            route.method,
            route.path
        );
    }
}

// ------------------------------------------------------------------
// Per-query resource limits (Issue #3368)
// ------------------------------------------------------------------

/// The `#[serde(flatten)]` envelope keeps `operation` at the top level and
/// carries the optional `limits` override — and a body with no `limits`
/// key still parses (backward compatible).
#[test]
fn query_envelope_flattens_operation_and_optional_limits() {
    // With a limits override.
    let env: QueryEnvelope = serde_json::from_value(json!({
        "operation": "get_node",
        "node_id": 7,
        "limits": { "timeout_ms": 500, "max_result_rows": 3 }
    }))
    .expect("deserialize envelope with limits");
    assert!(matches!(
        env.request,
        QueryRequest::GetNode { node_id: 7, .. }
    ));
    let ov = env.limits.expect("limits present");
    assert_eq!(ov.timeout_ms, Some(500));
    assert_eq!(ov.max_result_rows, Some(3));

    // Without a limits key — unchanged legacy body.
    let env: QueryEnvelope = serde_json::from_value(json!({
        "operation": "get_node",
        "node_id": 9
    }))
    .expect("deserialize envelope without limits");
    assert!(matches!(
        env.request,
        QueryRequest::GetNode { node_id: 9, .. }
    ));
    assert!(env.limits.is_none());
}

fn effective(
    timeout_ms: u64,
    max_result_rows: usize,
    max_response_bytes: usize,
    row_overflow: RowOverflowPolicy,
) -> EffectiveQueryLimits {
    EffectiveQueryLimits {
        timeout_ms,
        max_result_rows,
        max_response_bytes,
        row_overflow,
    }
}

/// An unbounded in-flight counter (cap 0) for the limit tests that do not
/// exercise the Issue #3368 DoS guard — behavior is identical to the
/// pre-guard path.
fn no_cap() -> InFlightCounter {
    InFlightCounter::new()
}

/// A future that outlives the timeout produces a 429 timeout error, with
/// the underlying computation left running (documented caveat). Read-class
/// op → `retriable: true`. Uses paused time for determinism.
#[tokio::test(start_paused = true)]
async fn enforce_wall_clock_timeout_trips_429() {
    let limits = effective(10, 0, 0, RowOverflowPolicy::Truncate);
    let slow = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(json!([]))
    };
    let err = enforce_query_limits(no_cap(), 0, &limits, false, slow)
        .await
        .unwrap_err();
    match err {
        AletheiaHttpError::ResourceLimitExceeded(e) => {
            assert_eq!(e.dimension, LimitDimension::WallClockTimeout);
            assert_eq!(e.limit, 10);
            assert!(e.retriable, "a read-class timeout is retriable");
        }
        other => panic!("expected timeout, got {other:?}"),
    }
}

/// A write-class op that outlives the timeout is `retriable: false` — the
/// write may already have committed on the blocking pool (review MUST-FIX 1).
#[tokio::test(start_paused = true)]
async fn enforce_write_timeout_is_not_retriable() {
    let limits = effective(10, 0, 0, RowOverflowPolicy::Truncate);
    let slow = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(json!({ "id": 1 }))
    };
    let err = enforce_query_limits(no_cap(), 0, &limits, true, slow)
        .await
        .unwrap_err();
    match err {
        AletheiaHttpError::ResourceLimitExceeded(e) => {
            assert_eq!(e.dimension, LimitDimension::WallClockTimeout);
            assert!(
                !e.retriable,
                "a write-class timeout must not invite a duplicate retry"
            );
        }
        other => panic!("expected timeout, got {other:?}"),
    }
}

/// A fast future under the timeout passes through untouched.
#[tokio::test]
async fn enforce_fast_op_under_timeout_succeeds() {
    let limits = effective(1_000, 0, 0, RowOverflowPolicy::Truncate);
    let fast = async { Ok(json!({ "ok": true })) };
    let (data, truncated) = enforce_query_limits(no_cap(), 0, &limits, false, fast)
        .await
        .unwrap();
    assert_eq!(data, json!({ "ok": true }));
    assert!(!truncated);
}

/// Zero timeout means unlimited — a slow op is not interrupted.
#[tokio::test(start_paused = true)]
async fn enforce_zero_timeout_is_unlimited() {
    let limits = effective(0, 0, 0, RowOverflowPolicy::Truncate);
    let op = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        Ok(json!([1, 2, 3]))
    };
    let (data, truncated) = enforce_query_limits(no_cap(), 0, &limits, false, op)
        .await
        .unwrap();
    assert_eq!(data, json!([1, 2, 3]));
    assert!(!truncated);
}

// ------------------------------------------------------------------
// In-flight worker DoS guard (Issue #3368 hardening of #3446)
// ------------------------------------------------------------------

/// (a) At the cap, an extra TIMED query is REJECTED with `503 UNAVAILABLE`
/// and is NOT spawned — the discarded-but-running worker keeps its slot, so
/// admission control fires before any new worker starts.
#[tokio::test]
async fn enforce_in_flight_cap_rejects_extra_timed_query_without_spawning() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let counter = no_cap();
    let cap = 1;
    // Occupy the only slot, standing in for a still-running detached worker.
    let held = counter.try_acquire(cap).expect("first slot");

    let started = Arc::new(AtomicBool::new(false));
    let started_in_op = Arc::clone(&started);
    let op = async move {
        started_in_op.store(true, Ordering::SeqCst);
        Ok(json!({ "ran": true }))
    };
    // A finite timeout → the guarded, spawning path.
    let limits = effective(1_000, 0, 0, RowOverflowPolicy::Truncate);
    let err = enforce_query_limits(counter.clone(), cap, &limits, false, op)
        .await
        .unwrap_err();
    match err {
        AletheiaHttpError::InFlightCapacityExceeded { cap: c } => assert_eq!(c, 1),
        other => panic!("expected 503 in-flight capacity error, got {other:?}"),
    }
    // Give any (erroneously) spawned worker a chance to run.
    tokio::task::yield_now().await;
    assert!(
        !started.load(Ordering::SeqCst),
        "a rejected query must NOT be spawned"
    );
    drop(held);
}

/// (b) Slots are released after workers finish, so later timed queries
/// succeed. A completed worker drops its guard before its result is
/// observed, returning the pool to zero.
#[tokio::test]
async fn enforce_in_flight_slot_releases_after_worker_finishes() {
    let counter = no_cap();
    let cap = 1;
    let limits = effective(1_000, 0, 0, RowOverflowPolicy::Truncate);

    let (d1, _) = enforce_query_limits(counter.clone(), cap, &limits, false, async {
        Ok(json!({ "n": 1 }))
    })
    .await
    .expect("first timed query succeeds");
    assert_eq!(d1, json!({ "n": 1 }));
    assert_eq!(
        counter.live(),
        0,
        "the finished worker released its slot before completion was observed"
    );

    // A second timed query at the same cap now succeeds (slot free again).
    let (d2, _) = enforce_query_limits(counter.clone(), cap, &limits, false, async {
        Ok(json!({ "n": 2 }))
    })
    .await
    .expect("second timed query succeeds after release");
    assert_eq!(d2, json!({ "n": 2 }));
}

/// (c) The inline/unlimited path (`timeout_ms == 0`) never spawns and is
/// therefore unaffected by the cap: it runs even when the pool is full.
#[tokio::test]
async fn enforce_inline_zero_timeout_ignores_in_flight_cap() {
    let counter = no_cap();
    let cap = 1;
    // Saturate the pool.
    let held = counter.try_acquire(cap).expect("occupy the only slot");

    let limits = effective(0, 0, 0, RowOverflowPolicy::Truncate);
    let (data, truncated) = enforce_query_limits(counter.clone(), cap, &limits, false, async {
        Ok(json!("inline"))
    })
    .await
    .expect("inline path runs despite a full pool");
    assert_eq!(data, json!("inline"));
    assert!(!truncated);
    // The inline path never touched the counter.
    assert_eq!(counter.live(), 1, "inline path must not reserve a slot");
    drop(held);
}

#[tokio::test]
async fn enforce_row_cap_truncate_flags_truncated() {
    let limits = effective(0, 2, 0, RowOverflowPolicy::Truncate);
    let op = async { Ok(json!([1, 2, 3, 4, 5])) };
    let (data, truncated) = enforce_query_limits(no_cap(), 0, &limits, false, op)
        .await
        .unwrap();
    assert_eq!(data, json!([1, 2]));
    assert!(truncated);
}

#[tokio::test]
async fn enforce_row_cap_reject_errors() {
    let limits = effective(0, 2, 0, RowOverflowPolicy::Reject);
    let op = async { Ok(json!([1, 2, 3])) };
    let err = enforce_query_limits(no_cap(), 0, &limits, false, op)
        .await
        .unwrap_err();
    match err {
        AletheiaHttpError::ResourceLimitExceeded(e) => {
            assert_eq!(e.dimension, LimitDimension::ResultRows);
            assert_eq!(e.limit, 2);
            assert_eq!(e.consumed, Some(3));
        }
        other => panic!("expected row-reject, got {other:?}"),
    }
}

/// A WRITE op is exempt from the row cap: an over-cap array acknowledgement
/// is neither truncated nor rejected (review MUST-FIX 1).
#[tokio::test]
async fn enforce_write_op_is_exempt_from_row_cap() {
    // Reject policy with a cap of 1; a 3-element write ack must still pass.
    let limits = effective(0, 1, 0, RowOverflowPolicy::Reject);
    let op = async { Ok(json!([1, 2, 3])) };
    let (data, truncated) = enforce_query_limits(no_cap(), 0, &limits, true, op)
        .await
        .unwrap();
    assert_eq!(data, json!([1, 2, 3]), "write ack must not be truncated");
    assert!(!truncated);
}

/// Row cap only applies to arrays; a single-object result is untouched.
#[tokio::test]
async fn enforce_row_cap_ignores_non_arrays() {
    let limits = effective(0, 1, 0, RowOverflowPolicy::Reject);
    let op = async { Ok(json!({ "id": 1, "big": [1, 2, 3, 4] })) };
    let (data, truncated) = enforce_query_limits(no_cap(), 0, &limits, false, op)
        .await
        .unwrap();
    assert_eq!(data, json!({ "id": 1, "big": [1, 2, 3, 4] }));
    assert!(!truncated);
}

/// The byte cap now lives in `handle_query`, applied to the fully-serialized
/// response envelope. This unit test drives that same envelope serialization
/// and measurement step directly (the end-to-end path is covered in the
/// `tests/http_query_limits.rs` integration suite).
#[test]
fn envelope_byte_cap_measures_the_wire_body() {
    let max_response_bytes = 8usize;
    let data = json!(["a very long string that exceeds eight bytes"]);
    let body = ApiResponse::success_with_truncation(data, false);
    let bytes = serde_json::to_vec(&body).unwrap();
    // The serialized envelope wraps `data` in `{"success":true,"data":...}`,
    // so it is strictly larger than the raw data and far exceeds 8 bytes.
    assert!(bytes.len() > max_response_bytes);

    let over_cap = bytes.len() > max_response_bytes;
    assert!(over_cap, "envelope must trip the byte cap");

    // A generous cap does not trip.
    assert!(bytes.len() < 4096);
}

/// The span attribute counts the items of a list and of a bulk read, and one
/// for any other answer.
#[cfg(feature = "observability")]
#[test]
fn result_count_counts_lists_and_bulk_reads() {
    let nodes = |count: u64| -> Vec<Node> {
        let db = crate::AletheiaDB::new().expect("db init");
        (0..count)
            .map(|_| {
                let id = db
                    .create_node("Person", crate::core::PropertyMap::new())
                    .expect("create node");
                db.get_node(id).expect("read node")
            })
            .collect()
    };
    assert_eq!(result_count(&QueryData::Nodes(nodes(3))), 3);
    let no_rows = || CappedRows {
        rows: Vec::new(),
        truncated: false,
    };
    assert_eq!(result_count(&QueryData::Rows(no_rows())), 0);
    let statement = |_| StatementRows {
        query: String::new(),
        result: no_rows(),
    };
    let statements = QueryData::Statements((0..2).map(statement).collect());
    assert_eq!(result_count(&statements), 2);
    let found = QueryData::FoundNodes {
        nodes: nodes(2),
        missing_node_ids: vec![9],
    };
    assert_eq!(result_count(&found), 2);
    let deleted = QueryData::Json(json!({"deleted_count": 5}));
    assert_eq!(result_count(&deleted), 1);
}
