use super::*;
use axum::body::to_bytes;

async fn body_json(err: AletheiaHttpError) -> (StatusCode, Value) {
    let resp = err.into_response();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn timeout_maps_to_429_retriable_with_details() {
    let (status, body) = body_json(AletheiaHttpError::ResourceLimitExceeded(
        ResourceLimitExceeded {
            dimension: LimitDimension::WallClockTimeout,
            limit: 100,
            consumed: None,
            retriable: true,
        },
    ))
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        body.get("success").is_none(),
        "flat `success` field dropped"
    );
    assert_eq!(body["error"]["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(body["error"]["retriable"], true);
    assert_eq!(body["error"]["details"]["dimension"], "wall_clock_timeout");
    assert_eq!(body["error"]["details"]["limit_ms"], 100);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("timeout")
    );
}

#[tokio::test]
async fn byte_cap_maps_to_413_not_retriable_with_consumed() {
    let (status, body) = body_json(AletheiaHttpError::ResourceLimitExceeded(
        ResourceLimitExceeded {
            dimension: LimitDimension::ResultBytes,
            limit: 1024,
            consumed: Some(4096),
            retriable: false,
        },
    ))
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["error"]["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(body["error"]["retriable"], false);
    assert_eq!(body["error"]["details"]["dimension"], "result_bytes");
    assert_eq!(body["error"]["details"]["limit"], 1024);
    assert_eq!(body["error"]["details"]["consumed"], 4096);
}

#[tokio::test]
async fn row_reject_maps_to_413() {
    let (status, body) = body_json(AletheiaHttpError::ResourceLimitExceeded(
        ResourceLimitExceeded {
            dimension: LimitDimension::ResultRows,
            limit: 10,
            consumed: Some(25),
            retriable: false,
        },
    ))
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["error"]["details"]["dimension"], "result_rows");
    assert_eq!(body["error"]["details"]["consumed"], 25);
}

/// A write-class wall-clock timeout renders `429` but `retriable: false`
/// (the write may already have committed; a retry could duplicate it —
/// Issue #3368 review MUST-FIX 1).
#[tokio::test]
async fn write_timeout_maps_to_429_not_retriable() {
    let (status, body) = body_json(AletheiaHttpError::ResourceLimitExceeded(
        ResourceLimitExceeded {
            dimension: LimitDimension::WallClockTimeout,
            limit: 100,
            consumed: None,
            retriable: false,
        },
    ))
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(
        body["error"]["retriable"], false,
        "a write timeout must not invite a duplicate retry"
    );
    assert_eq!(body["error"]["details"]["dimension"], "wall_clock_timeout");
}

#[tokio::test]
async fn invalid_override_maps_to_422_invalid_argument() {
    let (status, body) = body_json(AletheiaHttpError::InvalidLimitOverride(
        LimitOverrideError {
            dimension: LimitDimension::WallClockTimeout,
            requested: 999,
            ceiling: 100,
        },
    ))
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "INVALID_ARGUMENT");
    assert_eq!(body["error"]["retriable"], false);
    assert_eq!(body["error"]["details"]["dimension"], "wall_clock_timeout");
    assert_eq!(body["error"]["details"]["requested"], 999);
    assert_eq!(body["error"]["details"]["ceiling"], 100);
}

/// The in-flight-capacity guard renders `503 UNAVAILABLE`, `retriable:
/// true`, names the cap in `details`, and carries `Retry-After` (Issue
/// #3368 DoS guard).
#[tokio::test]
async fn in_flight_cap_maps_to_503_unavailable_retriable() {
    let err = AletheiaHttpError::InFlightCapacityExceeded { cap: 64 };
    let resp = err.into_response();
    let status = resp.status();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.headers()
            .get(axum::http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("1"),
    );
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        body.get("success").is_none(),
        "flat `success` field dropped"
    );
    assert_eq!(body["error"]["code"], "UNAVAILABLE");
    assert_eq!(body["error"]["retriable"], true);
    assert_eq!(body["error"]["details"]["reason"], "in_flight_query_cap");
    assert_eq!(body["error"]["details"]["max_in_flight_queries"], 64);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cap of 64")
    );
}

/// Issue #3678: a per-principal changefeed quota breach renders `429
/// RESOURCE_EXHAUSTED`, `retriable: true`, `Retry-After: 1`, and
/// `details {principal, current, limit}` — byte-shape-identical to the MCP
/// surface.
#[tokio::test]
async fn principal_quota_maps_to_429_resource_exhausted_retriable() {
    let err = AletheiaHttpError::PrincipalQuotaExceeded {
        principal: "alice".into(),
        current: 2,
        limit: 2,
    };
    let resp = err.into_response();
    let status = resp.status();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        resp.headers()
            .get(axum::http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("1"),
    );
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        body.get("success").is_none(),
        "flat `success` field dropped"
    );
    assert_eq!(body["error"]["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(body["error"]["retriable"], true);
    assert_eq!(body["error"]["details"]["principal"], "alice");
    assert_eq!(body["error"]["details"]["current"], 2);
    assert_eq!(body["error"]["details"]["limit"], 2);
}

#[tokio::test]
async fn bad_request_renders_nested_invalid_argument() {
    // The nested envelope now always carries code/message/retriable; a
    // plain bad-request has no `details` and is never retriable.
    let (status, body) = body_json(AletheiaHttpError::BadRequest("nope".into())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body.get("success").is_none(),
        "flat `success` field dropped"
    );
    assert_eq!(body["error"]["code"], "INVALID_ARGUMENT");
    assert_eq!(body["error"]["message"], "nope");
    assert_eq!(body["error"]["retriable"], false);
    assert!(body["error"].get("details").is_none());
}

/// Issue #3378: a schema type violation surfaced from a write handler is
/// classified into the unified #3234 envelope — `409 CONSTRAINT_VIOLATION`,
/// `retriable: false`, and structured `details` byte-shape-identical to the
/// MCP surface (`expected_type`/`actual_type`).
#[tokio::test]
async fn schema_type_violation_renders_nested_constraint_violation_with_details() {
    use crate::core::error::ConstraintError;
    let db_err: crate::core::error::Error = ConstraintError::TypeViolation {
        entity_kind: "node".into(),
        label: "Person".into(),
        property: "age".into(),
        expected_type: "int",
        actual_type: "string",
    }
    .into();
    let http_err = AletheiaHttpError::from_db_error(&db_err);
    let (status, body) = body_json(http_err).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body.get("success").is_none(),
        "flat `success` field dropped"
    );
    assert_eq!(body["error"]["code"], "CONSTRAINT_VIOLATION");
    assert_eq!(body["error"]["retriable"], false);
    // Message free text is preserved verbatim from the db error.
    assert_eq!(body["error"]["message"], db_err.to_string());
    assert_eq!(body["error"]["details"]["entity_kind"], "node");
    assert_eq!(body["error"]["details"]["label"], "Person");
    assert_eq!(body["error"]["details"]["property"], "age");
    assert_eq!(body["error"]["details"]["expected_type"], "int");
    assert_eq!(body["error"]["details"]["actual_type"], "string");
}

/// Issue #3365: a tenant quota breach renders the unified #3234 envelope on
/// the HTTP surface byte-shape-identically to the MCP surface — `429
/// RESOURCE_EXHAUSTED`, `retriable: false`, structured `details`.
#[tokio::test]
async fn tenant_quota_breach_renders_resource_exhausted() {
    use crate::core::tenant::{QuotaDimension, TenantError};
    let db_err: crate::core::error::Error = TenantError::QuotaExceeded {
        tenant: "acme".into(),
        dimension: QuotaDimension::Nodes,
        current: 100,
        limit: 100,
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        body.get("success").is_none(),
        "flat `success` field dropped"
    );
    assert_eq!(body["error"]["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(body["error"]["retriable"], false);
    assert_eq!(body["error"]["details"]["tenant"], "acme");
    assert_eq!(body["error"]["details"]["dimension"], "nodes");
    assert_eq!(body["error"]["details"]["current"], 100);
    assert_eq!(body["error"]["details"]["limit"], 100);
}

/// Issue #3800: a WAL backpressure timeout renders the same code,
/// retriability, and details as the MCP surface.
#[tokio::test]
async fn wal_backpressure_timeout_matches_mcp_classification() {
    use crate::core::error::{StorageError, WalBackpressureTimeout, WalDrainer};
    let timeout = |flusher_healthy| -> crate::core::error::Error {
        StorageError::WalBackpressureTimeout(WalBackpressureTimeout {
            stripe: 2,
            waited_ms: 250,
            bound_ms: 200,
            batch_len: 3,
            entries_placed: 1,
            ring_capacity: 4,
            drainer: WalDrainer::BackgroundFlusher,
            flusher_healthy,
        })
        .into()
    };

    let resp = AletheiaHttpError::from_db_error(&timeout(true)).into_response();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.headers()
            .get(axum::http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("1"),
        "a transient 503 carries Retry-After"
    );
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "UNAVAILABLE");
    assert_eq!(body["error"]["retriable"], true);
    assert_eq!(body["error"]["details"]["stripe"], 2);
    assert_eq!(body["error"]["details"]["waited_ms"], 250);
    assert_eq!(body["error"]["details"]["drainer"], "background_flusher");
    assert_eq!(body["error"]["details"]["flusher_healthy"], true);

    let (status, body) = body_json(AletheiaHttpError::from_db_error(&timeout(false))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["code"], "INTERNAL");
    assert_eq!(body["error"]["retriable"], false);
    assert_eq!(body["error"]["details"]["flusher_healthy"], false);
}

/// Issue #3365: tenant lifecycle errors map to their HTTP statuses/codes.
#[tokio::test]
async fn tenant_lifecycle_errors_map_to_expected_statuses() {
    use crate::core::tenant::TenantError;
    let not_found: crate::core::error::Error = TenantError::NotFound { id: "ghost".into() }.into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&not_found)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "NOT_FOUND");

    let exists: crate::core::error::Error = TenantError::AlreadyExists { id: "dup".into() }.into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&exists)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "CONFLICT");

    let invalid: crate::core::error::Error = TenantError::InvalidId {
        id: "bad/id".into(),
        reason: "x".into(),
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&invalid)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "INVALID_ARGUMENT");
}

/// Parity guard: the HTTP `error.details` payload is exactly the shared
/// core [`ConstraintError::structured_details`] output — the same single
/// source of truth the MCP `from_db_error` mapping uses — so the two
/// surfaces can never drift. Also covers the `missing_keys`-is-an-array
/// contract and the `FAILED_PRECONDITION` (412) rung.
#[tokio::test]
async fn schema_constraint_http_details_match_shared_core_source() {
    use crate::core::error::ConstraintError;

    // MissingRequiredKey → CONSTRAINT_VIOLATION (409), details.missing_keys array.
    let missing: crate::core::error::Error = ConstraintError::MissingRequiredKey {
        entity_kind: "edge".into(),
        label: "KNOWS".into(),
        missing_keys: vec!["since".into()],
    }
    .into();
    let expected = missing.as_constraint().unwrap().structured_details();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&missing)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "CONSTRAINT_VIOLATION");
    assert!(body["error"]["details"]["missing_keys"].is_array());
    assert_eq!(Some(&body["error"]["details"]), expected.as_ref());

    // NonConformingOnEnable → FAILED_PRECONDITION (412), bounded report.
    let non_conforming: crate::core::error::Error = ConstraintError::NonConformingOnEnable {
        entity_kind: "node".into(),
        label: "Person".into(),
        violations: vec![],
        total_non_conforming: 3,
        sample_ids: vec![1, 2, 3],
    }
    .into();
    let expected = non_conforming.as_constraint().unwrap().structured_details();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&non_conforming)).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(body["error"]["code"], "FAILED_PRECONDITION");
    assert_eq!(body["error"]["retriable"], false);
    assert_eq!(body["error"]["details"]["total_non_conforming"], 3);
    assert_eq!(Some(&body["error"]["details"]), expected.as_ref());
}

/// A non-constraint db error keeps the prior write-path mapping unchanged:
/// a `400 BadRequest` with no `details` (no behavior change outside the
/// schema-constraint cases).
#[tokio::test]
async fn from_db_error_preserves_bad_request_for_non_constraint_errors() {
    let db_err = crate::core::error::Error::other("boom");
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "INVALID_ARGUMENT");
    assert_eq!(body["error"]["retriable"], false);
    assert!(body["error"].get("details").is_none());
}

/// Issue #3629/#3234: a uniqueness violation surfaced from a legacy
/// JSON-RPC write is classified into the unified envelope — `409
/// CONSTRAINT_VIOLATION`, `retriable: false`, and machine-readable
/// `details` (`label`/`property`/`value`/`existing_node_id`) mirroring the
/// MCP surface — instead of the pre-#3629 blanket `400 INVALID_ARGUMENT`.
#[tokio::test]
async fn unique_violation_renders_nested_constraint_violation_with_existing_id() {
    use crate::core::error::ConstraintError;
    use crate::core::id::NodeId;
    let db_err: crate::core::error::Error = ConstraintError::UniqueViolation {
        label: "Person".into(),
        property: "email".into(),
        value: "a@b.com".into(),
        existing_node_id: NodeId::new(7).unwrap(),
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.get("success").is_none());
    assert_eq!(body["error"]["code"], "CONSTRAINT_VIOLATION");
    assert_eq!(body["error"]["retriable"], false);
    assert_eq!(body["error"]["message"], db_err.to_string());
    assert_eq!(body["error"]["details"]["label"], "Person");
    assert_eq!(body["error"]["details"]["property"], "email");
    assert_eq!(body["error"]["details"]["value"], "a@b.com");
    assert_eq!(body["error"]["details"]["existing_node_id"], 7);
}

/// A pre-existing duplicate blocking a constraint enable is a state problem
/// the caller must fix first → `412 FAILED_PRECONDITION`, non-retriable.
#[tokio::test]
async fn duplicate_on_enable_renders_412_failed_precondition() {
    use crate::core::error::ConstraintError;
    use crate::core::id::NodeId;
    let db_err: crate::core::error::Error = ConstraintError::DuplicateOnEnable {
        label: "Person".into(),
        property: "email".into(),
        value: "a@b.com".into(),
        node_ids: vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()],
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(body["error"]["code"], "FAILED_PRECONDITION");
    assert_eq!(body["error"]["retriable"], false);
    // No shared structured details for this uniqueness variant.
    assert!(body["error"].get("details").is_none());
}

/// An unsupported key type in the *enable request itself* is genuine bad
/// input and stays `400 INVALID_ARGUMENT` (not reclassified as a
/// constraint) — guards against the classifier over-broadening.
#[tokio::test]
async fn unsupported_key_type_stays_400_invalid_argument() {
    use crate::core::error::ConstraintError;
    let db_err: crate::core::error::Error = ConstraintError::UnsupportedKeyType {
        label: "Person".into(),
        property: "email".into(),
        type_name: "vector".into(),
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "INVALID_ARGUMENT");
    assert_eq!(body["error"]["retriable"], false);
    assert!(body["error"].get("details").is_none());
}

/// A validation failure at commit (e.g. the #3416 concurrent-orphan guard)
/// is a caller-fault precondition → `412 FAILED_PRECONDITION`,
/// non-retriable (retrying the identical call cannot succeed).
#[tokio::test]
async fn validation_failed_renders_412_failed_precondition_not_retriable() {
    use crate::core::error::TransactionError;
    let db_err: crate::core::error::Error = TransactionError::ValidationFailed {
        reason: "delete would orphan a concurrently-created edge".into(),
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(body["error"]["code"], "FAILED_PRECONDITION");
    assert_eq!(body["error"]["retriable"], false);
    assert_eq!(body["error"]["message"], db_err.to_string());
}

/// A serialization failure / write conflict is transient → `409 CONFLICT`,
/// `retriable: true` (a fresh attempt can win the race).
#[tokio::test]
async fn serialization_failure_renders_409_conflict_retriable() {
    use crate::core::error::TransactionError;
    let db_err: crate::core::error::Error = TransactionError::SerializationFailure {
        entity: "node:5".into(),
        reason: "concurrent write committed after snapshot".into(),
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "CONFLICT");
    assert_eq!(
        body["error"]["retriable"], true,
        "a serialization conflict is retriable"
    );
}

/// Clock skew heals on its own → `503 UNAVAILABLE`, `retriable: true`.
#[tokio::test]
async fn clock_skew_renders_503_unavailable_retriable() {
    use crate::core::error::TransactionError;
    let db_err: crate::core::error::Error = TransactionError::ClockSkew {
        wallclock: 100,
        previous: 200,
        drift_us: -100,
        max_allowed: 50,
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "UNAVAILABLE");
    assert_eq!(body["error"]["retriable"], true);
}

/// A genuine internal transaction failure (commit failed) stays `500
/// INTERNAL`, non-retriable — never reclassified as a caller fault.
#[tokio::test]
async fn commit_failed_renders_500_internal() {
    use crate::core::error::TransactionError;
    let db_err: crate::core::error::Error = TransactionError::CommitFailed {
        reason: "wal fsync failed".into(),
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["code"], "INTERNAL");
    assert_eq!(body["error"]["retriable"], false);
}

/// Configurable interner cap: a string-interner `CapacityExceeded` surfaced
/// from a write handler renders as `412 FAILED_PRECONDITION`, `retriable:
/// false`, structured `details {resource, current, limit}`, and an actionable
/// message naming `persistence.max_interned_strings` — byte-shape-identical
/// to the MCP surface (mirrors `mcp::error`'s
/// `interner_capacity_exceeded_maps_to_actionable_failed_precondition`).
#[tokio::test]
async fn interner_capacity_exceeded_renders_412_failed_precondition_with_details() {
    use crate::core::error::StorageError;
    let db_err: crate::core::error::Error = StorageError::CapacityExceeded {
        resource: "string interner".into(),
        current: 200,
        limit: 200,
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert!(
        body.get("success").is_none(),
        "flat `success` field dropped"
    );
    assert_eq!(body["error"]["code"], "FAILED_PRECONDITION");
    assert_eq!(body["error"]["retriable"], false);
    assert_eq!(body["error"]["details"]["resource"], "string interner");
    assert_eq!(body["error"]["details"]["current"], 200);
    assert_eq!(body["error"]["details"]["limit"], 200);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("persistence.max_interned_strings"),
        "message must name the knob, got: {}",
        body["error"]["message"]
    );
}

/// Issue #3746: a refused pre-v13 WAL tail renders as `412
/// FAILED_PRECONDITION`, `retriable: false` (nested envelope) — not the
/// fallthrough `400 BadRequest` — matching the MCP surface.
#[tokio::test]
async fn pre_v13_wal_tail_renders_412_failed_precondition() {
    use crate::core::error::StorageError;
    let db_err: crate::core::error::Error = StorageError::PreV13WalTailRequiresMigration {
        reason: "unreplayed pre-v13 tail; see docs/guides/migration-0.1-to-0.2.md".into(),
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert!(
        body.get("success").is_none(),
        "flat `success` field dropped"
    );
    assert_eq!(body["error"]["code"], "FAILED_PRECONDITION");
    assert_eq!(body["error"]["retriable"], false);
}

/// A NON-interner `CapacityExceeded` (some other resource) still renders as
/// `412 FAILED_PRECONDITION` with `{resource,current,limit}` details, but the
/// message is the plain Display (it does NOT name the interner knob) — the
/// actionable message is interner-specific.
#[tokio::test]
async fn non_interner_capacity_exceeded_keeps_plain_message() {
    use crate::core::error::StorageError;
    let db_err: crate::core::error::Error = StorageError::CapacityExceeded {
        resource: "some other pool".into(),
        current: 5,
        limit: 5,
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(body["error"]["code"], "FAILED_PRECONDITION");
    assert_eq!(body["error"]["details"]["resource"], "some other pool");
    assert_eq!(body["error"]["message"], db_err.to_string());
    assert!(
        !body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("persistence.max_interned_strings")
    );
}

/// Envelope PARITY guard (configurable interner cap): the actionable message
/// and structured `details` for a string-interner capacity breach are
/// duplicated verbatim across `mcp/error.rs` and `http/error.rs`; this test
/// catches drift by asserting the two surfaces emit byte-identical
/// `code`/`message`/`retriable`/`details`.
#[cfg(feature = "mcp-server")]
#[tokio::test]
async fn interner_cap_envelope_matches_mcp_surface() {
    use crate::core::error::StorageError;
    use crate::mcp::McpError;

    let db_err: crate::core::error::Error = StorageError::CapacityExceeded {
        resource: "string interner".into(),
        current: 200,
        limit: 200,
    }
    .into();

    let mcp = McpError::from_db_error(&db_err).to_json();
    let (_status, http_body) = body_json(AletheiaHttpError::from_db_error(&db_err)).await;
    let http = &http_body["error"];

    assert_eq!(mcp["code"], http["code"], "code must match across surfaces");
    assert_eq!(
        mcp["message"], http["message"],
        "actionable message must match across surfaces"
    );
    assert_eq!(
        mcp["retriable"], http["retriable"],
        "retriable must match across surfaces"
    );
    assert_eq!(
        mcp["details"], http["details"],
        "structured details must match across surfaces"
    );
}

#[tokio::test]
async fn auth_error_renders_nested_unauthenticated() {
    let (status, body) = body_json(AletheiaHttpError::Unauthorized).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        body.get("success").is_none(),
        "flat `success` field dropped"
    );
    assert_eq!(body["error"]["code"], "UNAUTHENTICATED");
    assert_eq!(body["error"]["message"], "authentication required");
    assert_eq!(body["error"]["retriable"], false);
    assert!(body["error"].get("details").is_none());
}

/// Issue #3899: AQL errors keep the MCP code and retriable flag.
#[cfg(feature = "mcp-server")]
#[tokio::test]
async fn query_errors_match_mcp_classification() {
    use crate::core::error::{
        ConstraintError, Error, QueryError, StorageError, TransactionError, WalBackpressureTimeout,
        WalDrainer,
    };
    use crate::core::tenant::{QuotaDimension, TenantError};
    use crate::mcp::McpError;

    let samples: Vec<Error> = vec![
        StorageError::WalBackpressureTimeout(WalBackpressureTimeout {
            stripe: 0,
            waited_ms: 250,
            bound_ms: 200,
            batch_len: 1,
            entries_placed: 0,
            ring_capacity: 4,
            drainer: WalDrainer::BackgroundFlusher,
            flusher_healthy: true,
        })
        .into(),
        QueryError::SyntaxError {
            message: "bad".into(),
        }
        .into(),
        QueryError::IndexNotFound {
            index_type: "vector".into(),
            property_name: "embedding".into(),
            hint: None,
        }
        .into(),
        QueryError::Timeout { duration_ms: 5 }.into(),
        QueryError::ResourceExhausted {
            dimension: "result_rows",
            limit: 1,
            consumed: 2,
            retriable: false,
        }
        .into(),
        QueryError::ResourceExhausted {
            dimension: "wall_clock_timeout",
            limit: 10,
            consumed: 11,
            retriable: true,
        }
        .into(),
        crate::core::namespace::NamespaceError::NotFound {
            namespace: "ghost".into(),
        }
        .into(),
        crate::core::namespace::NamespaceError::InvalidName {
            name: String::new(),
            reason: "namespace must not be empty".into(),
        }
        .into(),
        // The hand-coded arms of `from_db_error` must agree with the table.
        TransactionError::WriteConflict {
            entity_id: "node-1".into(),
            reason: "concurrent write".into(),
        }
        .into(),
        TransactionError::ClockSkew {
            wallclock: 1,
            previous: 2,
            drift_us: -1,
            max_allowed: 0,
        }
        .into(),
        TransactionError::ReadOnlyReplica.into(),
        ConstraintError::UniqueViolation {
            label: "Person".into(),
            property: "email".into(),
            value: "a@b".into(),
            existing_node_id: crate::core::NodeId::new(1).unwrap(),
        }
        .into(),
        StorageError::CapacityExceeded {
            resource: "string interner".into(),
            current: 10,
            limit: 10,
        }
        .into(),
        StorageError::PrincipalQuotaExceeded {
            principal: "agent".into(),
            current: 2,
            limit: 2,
        }
        .into(),
        TenantError::QuotaExceeded {
            tenant: "acme".into(),
            dimension: QuotaDimension::Nodes,
            current: 5,
            limit: 5,
        }
        .into(),
        Error::other("boom"),
    ];

    for e in &samples {
        let mcp = McpError::from_db_error(e).to_json();
        let (_status, http) = body_json(AletheiaHttpError::from_query_error(e)).await;
        assert_eq!(mcp["code"], http["error"]["code"], "code for {e}");
        assert_eq!(
            mcp["retriable"], http["error"]["retriable"],
            "retriable for {e}"
        );
        if matches!(e, Error::Namespace(_)) {
            assert_eq!(mcp["details"], http["error"]["details"], "details for {e}");
        }
    }
}

/// Issue #3899: the status follows the code on the AQL path.
#[tokio::test]
async fn query_error_statuses_follow_the_code() {
    use crate::core::error::{Error, QueryError};

    let syntax: Error = QueryError::SyntaxError {
        message: "bad".into(),
    }
    .into();
    let (status, _) = body_json(AletheiaHttpError::from_query_error(&syntax)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let timeout: Error = QueryError::Timeout { duration_ms: 5 }.into();
    let resp = AletheiaHttpError::from_query_error(&timeout).into_response();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(resp.headers().contains_key(axum::http::header::RETRY_AFTER));

    let (status, _) = body_json(AletheiaHttpError::from_query_error(&Error::other("x"))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    let no_index: Error = QueryError::IndexNotFound {
        index_type: "vector".into(),
        property_name: "embedding".into(),
        hint: None,
    }
    .into();
    let (status, body) = body_json(AletheiaHttpError::from_query_error(&no_index)).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(body["error"]["code"], "FAILED_PRECONDITION");
}

/// Issue #3899: an engine limit uses the HTTP limit statuses and has details.
#[tokio::test]
async fn engine_resource_limits_follow_the_http_limit_contract() {
    use crate::core::error::{Error, QueryError};
    let limit = |dimension: &'static str, retriable| -> Error {
        QueryError::ResourceExhausted {
            dimension,
            limit: 10,
            consumed: 11,
            retriable,
        }
        .into()
    };

    let resp =
        AletheiaHttpError::from_query_error(&limit("wall_clock_timeout", true)).into_response();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(resp.headers().contains_key(axum::http::header::RETRY_AFTER));
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(body["error"]["retriable"], true);
    assert_eq!(body["error"]["details"]["dimension"], "wall_clock_timeout");

    for dimension in ["result_rows", "memory_bytes"] {
        let resp = AletheiaHttpError::from_query_error(&limit(dimension, false)).into_response();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE, "{dimension}");
        assert!(!resp.headers().contains_key(axum::http::header::RETRY_AFTER));
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["retriable"], false);
        assert_eq!(body["error"]["details"]["dimension"], dimension);
        assert_eq!(body["error"]["details"]["limit"], 10);
        assert_eq!(body["error"]["details"]["consumed"], 11);
    }
}
