use super::*;
use crate::core::error::{ConstraintError, QueryError, TemporalError, VectorError};
use crate::core::id::NodeId;

#[test]
fn code_wire_representation_is_stable() {
    assert_eq!(McpErrorCode::NotFound.as_str(), "NOT_FOUND");
    assert_eq!(McpErrorCode::InvalidArgument.as_str(), "INVALID_ARGUMENT");
    assert_eq!(
        McpErrorCode::ConstraintViolation.as_str(),
        "CONSTRAINT_VIOLATION"
    );
    assert_eq!(
        McpErrorCode::FailedPrecondition.as_str(),
        "FAILED_PRECONDITION"
    );
    assert_eq!(McpErrorCode::Conflict.as_str(), "CONFLICT");
    assert_eq!(McpErrorCode::Unavailable.as_str(), "UNAVAILABLE");
    assert_eq!(McpErrorCode::Internal.as_str(), "INTERNAL");
    assert_eq!(McpErrorCode::Unauthenticated.as_str(), "UNAUTHENTICATED");
    assert_eq!(McpErrorCode::PermissionDenied.as_str(), "PERMISSION_DENIED");
    assert_eq!(
        McpErrorCode::ResourceExhausted.as_str(),
        "RESOURCE_EXHAUSTED"
    );
}

#[test]
fn test_wal_error_classification_is_non_retriable_internal() {
    // Issue #3798 AC11: the group-commit lock-acquisition failures stay on
    // `StorageError::WalError`. On the commit path that failure can leave
    // durability UNKNOWN, and a blind retry can apply the transaction
    // twice. So `WalError` stays INTERNAL and not retriable. The
    // ring-buffer-full timeout has its own variant (Issue #3800).
    let e: Error = crate::core::error::StorageError::WalError {
        reason: "Group commit lock acquisition timed out after 120000ms at \
                     group_commit_state site register_transaction (possible deadlock); \
                     durability status UNKNOWN"
            .to_string(),
    }
    .into();
    let json = McpError::from_db_error(&e).to_json();
    assert_eq!(json["code"], "INTERNAL");
    assert_eq!(json["retriable"], false);
}

fn wal_backpressure_error(drainer: crate::core::error::WalDrainer, flusher_healthy: bool) -> Error {
    crate::core::error::StorageError::WalBackpressureTimeout(
        crate::core::error::WalBackpressureTimeout {
            stripe: 7,
            waited_ms: 30_000,
            bound_ms: 30_000,
            batch_len: 3,
            entries_placed: 2,
            ring_capacity: 4,
            drainer,
            flusher_healthy,
        },
    )
    .into()
}

#[test]
fn wal_backpressure_timeout_is_unavailable_retriable_with_details() {
    // Issue #3800: a ring-buffer-full timeout is transient backpressure.
    // It is retry-safe: the torn prefix has no CommitTx, so recovery
    // discards it.
    use crate::core::error::WalDrainer;
    for drainer in [
        WalDrainer::BackgroundFlusher,
        WalDrainer::BlockedFlusher,
        WalDrainer::CallingThread,
    ] {
        let json = McpError::from_db_error(&wal_backpressure_error(drainer, true)).to_json();
        assert_eq!(json["code"], "UNAVAILABLE", "{drainer:?}");
        assert_eq!(json["retriable"], true, "{drainer:?}");
        assert_eq!(json["details"]["drainer"], drainer.as_str());
    }
    let e = wal_backpressure_error(WalDrainer::BackgroundFlusher, true);
    let json = McpError::from_db_error(&e).to_json();
    assert_eq!(json["details"]["stripe"], 7);
    assert_eq!(json["details"]["waited_ms"], 30_000);
    assert_eq!(json["details"]["bound_ms"], 30_000);
    assert_eq!(json["details"]["batch_len"], 3);
    assert_eq!(json["details"]["entries_placed"], 2);
    assert_eq!(json["details"]["ring_capacity"], 4);
    assert_eq!(json["details"]["flusher_healthy"], true);
    assert!(
        json["message"]
            .as_str()
            .is_some_and(|m| m.contains("ring buffer full")),
        "{json}"
    );
}

#[test]
fn wal_backpressure_timeout_with_unhealthy_flusher_is_internal() {
    // A flusher that is down does not drain the ring: a retry cannot
    // succeed.
    let e = wal_backpressure_error(crate::core::error::WalDrainer::BackgroundFlusher, false);
    let json = McpError::from_db_error(&e).to_json();
    assert_eq!(json["code"], "INTERNAL");
    assert_eq!(json["retriable"], false);
    assert_eq!(json["details"]["flusher_healthy"], false);
}

#[test]
fn wal_batch_that_cannot_fit_is_failed_precondition() {
    // Issue #3800: a batch larger than a ring that nothing drains during
    // the append fails at once as CapacityExceeded. A retry cannot help.
    let e: Error = crate::core::error::StorageError::CapacityExceeded {
        resource: "WAL batch entries per stripe ring buffer".to_string(),
        current: 5,
        limit: 4,
    }
    .into();
    let json = McpError::from_db_error(&e).to_json();
    assert_eq!(json["code"], "FAILED_PRECONDITION");
    assert_eq!(json["retriable"], false);
    assert_eq!(json["details"]["current"], 5);
    assert_eq!(json["details"]["limit"], 4);
}

#[test]
fn principal_quota_breach_is_resource_exhausted_retriable_with_details() {
    // Issue #3678: a per-principal changefeed quota breach classifies to the
    // RESOURCE_EXHAUSTED envelope with retriable:true and structured
    // details {principal, current, limit}.
    let e: Error = crate::core::error::StorageError::PrincipalQuotaExceeded {
        principal: "alice".to_string(),
        current: 2,
        limit: 2,
    }
    .into();
    let err = McpError::from_db_error(&e);
    let json = err.to_json();
    assert_eq!(json["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(json["retriable"], true);
    assert_eq!(json["details"]["principal"], "alice");
    assert_eq!(json["details"]["current"], 2);
    assert_eq!(json["details"]["limit"], 2);
}

#[test]
fn tenant_errors_map_to_3234_codes() {
    use crate::core::tenant::{QuotaDimension, TenantError};
    // Quota breach → RESOURCE_EXHAUSTED, non-retriable, with structured
    // {tenant, dimension, current, limit} details (Issue #3365).
    let quota: Error = TenantError::QuotaExceeded {
        tenant: "acme".to_string(),
        dimension: QuotaDimension::Nodes,
        current: 100,
        limit: 100,
    }
    .into();
    let json = McpError::from_db_error(&quota).to_json();
    assert_eq!(json["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(json["retriable"], false);
    assert_eq!(json["details"]["tenant"], "acme");
    assert_eq!(json["details"]["dimension"], "nodes");
    assert_eq!(json["details"]["current"], 100);
    assert_eq!(json["details"]["limit"], 100);

    // Lifecycle errors map to their respective codes.
    let not_found: Error = TenantError::NotFound {
        id: "ghost".to_string(),
    }
    .into();
    assert_eq!(
        McpError::from_db_error(&not_found).to_json()["code"],
        "NOT_FOUND"
    );

    let exists: Error = TenantError::AlreadyExists {
        id: "dup".to_string(),
    }
    .into();
    assert_eq!(
        McpError::from_db_error(&exists).to_json()["code"],
        "CONFLICT"
    );

    let invalid: Error = TenantError::InvalidId {
        id: "bad/id".to_string(),
        reason: "x".to_string(),
    }
    .into();
    assert_eq!(
        McpError::from_db_error(&invalid).to_json()["code"],
        "INVALID_ARGUMENT"
    );
}

#[test]
fn resource_exhausted_defaults_non_retriable() {
    // The default is the conservative non-retriable; the read-only
    // wall-clock-timeout case opts into retriable at its call site (see
    // `server::wall_clock_timeout_error`), the byte-cap case does not.
    assert!(!McpErrorCode::ResourceExhausted.default_retriable());
}

#[test]
fn auth_codes_are_never_retriable_by_default() {
    assert!(!McpErrorCode::Unauthenticated.default_retriable());
    assert!(!McpErrorCode::PermissionDenied.default_retriable());
}

#[test]
fn to_json_carries_code_message_retriable_and_optional_details() {
    let plain = McpError::new(McpErrorCode::NotFound, "Node not found: Node(1)");
    let json = plain.to_json();
    assert_eq!(json["code"], "NOT_FOUND");
    assert_eq!(json["message"], "Node not found: Node(1)");
    assert_eq!(json["retriable"], false);
    assert!(json.get("details").is_none(), "details omitted when unset");

    let with_details = McpError::new(McpErrorCode::FailedPrecondition, "refused")
        .details(serde_json::json!({"connected_edges": 3}));
    let json = with_details.to_json();
    assert_eq!(json["details"]["connected_edges"], 3);
}

#[test]
fn interner_capacity_exceeded_maps_to_actionable_failed_precondition() {
    // Configurable interner cap: a string-interner CapacityExceeded must
    // surface as a structured FAILED_PRECONDITION (non-retriable) whose
    // message names `persistence.max_interned_strings` and whose details
    // carry {resource, current, limit} — NOT a panic/INTERNAL.
    let e: Error = StorageError::CapacityExceeded {
        resource: "string interner".into(),
        current: 200,
        limit: 200,
    }
    .into();
    let err = McpError::from_db_error(&e);
    assert_eq!(err.code(), McpErrorCode::FailedPrecondition);
    assert!(!err.is_retriable());
    assert!(
        err.message().contains("persistence.max_interned_strings"),
        "message must name the knob, got: {}",
        err.message()
    );
    let json = err.to_json();
    assert_eq!(json["code"], "FAILED_PRECONDITION");
    assert_eq!(json["details"]["resource"], "string interner");
    assert_eq!(json["details"]["current"], 200);
    assert_eq!(json["details"]["limit"], 200);
}

#[test]
fn pre_v13_wal_tail_maps_to_non_retriable_failed_precondition() {
    // Issue #3746: a refused pre-v13 WAL tail is a caller precondition
    // failure (drain/checkpoint on the old version first), never retriable.
    let e = StorageError::PreV13WalTailRequiresMigration {
        reason: "unreplayed pre-v13 tail; see docs/guides/migration-0.1-to-0.2.md".into(),
    };
    assert_eq!(
        classify_db_error(&Error::from(e)),
        (McpErrorCode::FailedPrecondition, false)
    );
}

#[test]
fn retriable_true_only_for_transient_classes() {
    // Transient: serialization failure, write conflict, timeout, clock skew.
    let transient: Vec<Error> = vec![
        TransactionError::SerializationFailure {
            entity: "node-1".into(),
            reason: "concurrent commit".into(),
        }
        .into(),
        TransactionError::WriteConflict {
            entity_id: "node-1".into(),
            reason: "concurrent modification".into(),
        }
        .into(),
        TransactionError::Aborted { tx_id: 7 }.into(),
        TransactionError::ClockSkew {
            wallclock: 1_000,
            previous: 2_000,
            drift_us: -1_000,
            max_allowed: 500,
        }
        .into(),
        QueryError::Timeout { duration_ms: 5000 }.into(),
    ];
    for e in &transient {
        let err = McpError::from_db_error(e);
        assert!(err.is_retriable(), "expected retriable for {e}");
    }

    // Caller-fault / persistent: never retriable.
    let not_retriable: Vec<Error> = vec![
        StorageError::NodeNotFound(NodeId::new(1).unwrap()).into(),
        StorageError::InvalidId {
            id: u64::MAX,
            id_type: "node",
        }
        .into(),
        StorageError::DuplicateId {
            id: "1".into(),
            kind: "node".into(),
        }
        .into(),
        StorageError::LockPoisoned {
            resource: "wal".into(),
        }
        .into(),
        ConstraintError::UniqueViolation {
            label: "Person".into(),
            property: "email".into(),
            value: "a".into(),
            existing_node_id: NodeId::new(1).unwrap(),
        }
        .into(),
        Error::not_implemented("feature", "reason"),
        Error::Io(std::io::Error::other("disk on fire")),
    ];
    for e in &not_retriable {
        let err = McpError::from_db_error(e);
        assert!(!err.is_retriable(), "expected non-retriable for {e}");
    }
}

#[test]
fn classification_covers_expected_codes() {
    let cases: Vec<(Error, McpErrorCode)> = vec![
        (
            StorageError::NodeNotFound(NodeId::new(1).unwrap()).into(),
            McpErrorCode::NotFound,
        ),
        (
            TemporalError::NodeNotFoundAtTime {
                node_id: NodeId::new(1).unwrap(),
                valid_time: 1_000.into(),
                transaction_time: 2_000.into(),
            }
            .into(),
            McpErrorCode::NotFound,
        ),
        (
            StorageError::InvalidId {
                id: u64::MAX,
                id_type: "node",
            }
            .into(),
            McpErrorCode::InvalidArgument,
        ),
        (
            TemporalError::ValidTimeTooFarInFuture {
                valid_from: 2_000.into(),
                current_time: 1_000.into(),
                max_future_offset_us: 1,
            }
            .into(),
            McpErrorCode::InvalidArgument,
        ),
        (
            ConstraintError::UniqueViolation {
                label: "Person".into(),
                property: "email".into(),
                value: "a".into(),
                existing_node_id: NodeId::new(1).unwrap(),
            }
            .into(),
            McpErrorCode::ConstraintViolation,
        ),
        (
            QueryError::IndexNotFound {
                index_type: "vector".into(),
                property_name: "embedding".into(),
                hint: None,
            }
            .into(),
            McpErrorCode::FailedPrecondition,
        ),
        (
            TransactionError::SerializationFailure {
                entity: "n".into(),
                reason: "r".into(),
            }
            .into(),
            McpErrorCode::Conflict,
        ),
        (
            QueryError::Timeout { duration_ms: 1 }.into(),
            McpErrorCode::Unavailable,
        ),
        (
            StorageError::CorruptedData("bad checksum".into()).into(),
            McpErrorCode::Internal,
        ),
        // TemporalParadox's only raise site is a system-clock-before-epoch
        // fault — a server-environment problem, not a caller fault.
        (
            TemporalError::TemporalParadox {
                reason: "System clock is before Unix epoch".into(),
            }
            .into(),
            McpErrorCode::Internal,
        ),
        // An unsupported constraint key type is a fault in the request.
        (
            ConstraintError::UnsupportedKeyType {
                label: "Person".into(),
                property: "avatar".into(),
                type_name: "Vector".into(),
            }
            .into(),
            McpErrorCode::InvalidArgument,
        ),
        // Enabling over existing duplicates is a state problem: fix the
        // data, then re-issue the enable.
        (
            ConstraintError::DuplicateOnEnable {
                label: "Person".into(),
                property: "email".into(),
                value: "dup".into(),
                node_ids: vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()],
            }
            .into(),
            McpErrorCode::FailedPrecondition,
        ),
        (
            VectorError::DimensionMismatch {
                expected: 4,
                actual: 3,
            }
            .into(),
            McpErrorCode::InvalidArgument,
        ),
    ];
    for (e, expected) in &cases {
        let err = McpError::from_db_error(e);
        assert_eq!(err.code(), *expected, "wrong code for {e}");
        assert_eq!(
            err.message(),
            e.to_string(),
            "free text must be preserved verbatim as message"
        );
    }
}

#[test]
fn query_kind_classification_matches_contract() {
    assert_eq!(
        query_kind_classification("invalid_request"),
        (McpErrorCode::InvalidArgument, false)
    );
    assert_eq!(
        query_kind_classification("read_only_violation"),
        (McpErrorCode::InvalidArgument, false)
    );
    assert_eq!(
        query_kind_classification("parse_error"),
        (McpErrorCode::InvalidArgument, false)
    );
    assert_eq!(
        query_kind_classification("unsupported_construct"),
        (McpErrorCode::InvalidArgument, false)
    );
    assert_eq!(
        query_kind_classification("invalid_params"),
        (McpErrorCode::InvalidArgument, false)
    );
    assert_eq!(
        query_kind_classification("language_unavailable"),
        (McpErrorCode::FailedPrecondition, false)
    );
    assert_eq!(
        query_kind_classification("runtime_error"),
        (McpErrorCode::Internal, false)
    );
}

#[test]
fn schema_constraint_errors_classify_per_contract() {
    // Issue #3378: type/required-key violations are CONSTRAINT_VIOLATION,
    // non-conformance on enable is FAILED_PRECONDITION; all non-retriable.
    let type_violation = ConstraintError::TypeViolation {
        entity_kind: "node".into(),
        label: "Person".into(),
        property: "age".into(),
        expected_type: "int",
        actual_type: "string",
    };
    let (code, retriable) = classify_db_error(&Error::from(type_violation));
    assert_eq!(code, McpErrorCode::ConstraintViolation);
    assert!(!retriable);

    let missing = ConstraintError::MissingRequiredKey {
        entity_kind: "edge".into(),
        label: "KNOWS".into(),
        missing_keys: vec!["since".into()],
    };
    let (code, retriable) = classify_db_error(&Error::from(missing));
    assert_eq!(code, McpErrorCode::ConstraintViolation);
    assert!(!retriable);

    let non_conforming = ConstraintError::NonConformingOnEnable {
        entity_kind: "node".into(),
        label: "Person".into(),
        violations: vec![],
        total_non_conforming: 3,
        sample_ids: vec![1, 2, 3],
    };
    let (code, retriable) = classify_db_error(&Error::from(non_conforming));
    assert_eq!(code, McpErrorCode::FailedPrecondition);
    assert!(!retriable);
}

#[test]
fn keyring_already_installed_errors_classify_as_failed_precondition() {
    // Issue #3708: the index and cold runtime keyring-install seams reject a
    // double-install with a distinguishable `*AlreadyInstalled` variant, each
    // of which must classify to FAILED_PRECONDITION (non-retriable): a second
    // install is a caller-fault precondition breach, never a transient retry.
    let index_err = StorageError::IndexKeyringAlreadyInstalled {
        reason: "None -> Some transition only".to_string(),
    };
    assert_eq!(
        classify_db_error(&Error::from(index_err)),
        (McpErrorCode::FailedPrecondition, false),
        "IndexKeyringAlreadyInstalled must be FAILED_PRECONDITION, non-retriable"
    );

    let cold_err = StorageError::ColdKeyringAlreadyInstalled {
        reason: "None -> Some transition only".to_string(),
    };
    assert_eq!(
        classify_db_error(&Error::from(cold_err)),
        (McpErrorCode::FailedPrecondition, false),
        "ColdKeyringAlreadyInstalled must be FAILED_PRECONDITION, non-retriable"
    );
}

#[test]
fn type_violation_carries_expected_and_actual_type_details() {
    // Issue #3378: a TypeViolation surfaces `expected_type`/`actual_type`
    // under `error.details` (CONSTRAINT_VIOLATION, non-retriable), so a
    // caller can self-repair without parsing the free-text message.
    let e: Error = ConstraintError::TypeViolation {
        entity_kind: "node".into(),
        label: "Person".into(),
        property: "age".into(),
        expected_type: "int",
        actual_type: "string",
    }
    .into();
    let err = McpError::from_db_error(&e);
    assert_eq!(err.code(), McpErrorCode::ConstraintViolation);
    assert!(!err.is_retriable());
    // Message free text is preserved verbatim.
    assert_eq!(err.message(), e.to_string());
    let json = err.to_json();
    assert_eq!(json["code"], "CONSTRAINT_VIOLATION");
    assert_eq!(json["retriable"], false);
    assert_eq!(json["details"]["entity_kind"], "node");
    assert_eq!(json["details"]["label"], "Person");
    assert_eq!(json["details"]["property"], "age");
    // The type tokens are the stable DeclaredType/PropertyValue names.
    assert_eq!(json["details"]["expected_type"], "int");
    assert_eq!(json["details"]["actual_type"], "string");
}

#[test]
fn missing_required_key_details_are_always_an_array() {
    // A single missing key must still serialize as a JSON array, so a
    // caller can iterate uniformly (Issue #3378).
    let single: Error = ConstraintError::MissingRequiredKey {
        entity_kind: "edge".into(),
        label: "KNOWS".into(),
        missing_keys: vec!["since".into()],
    }
    .into();
    let json = McpError::from_db_error(&single).to_json();
    assert_eq!(json["code"], "CONSTRAINT_VIOLATION");
    assert_eq!(json["retriable"], false);
    assert_eq!(json["details"]["entity_kind"], "edge");
    assert_eq!(json["details"]["label"], "KNOWS");
    assert!(
        json["details"]["missing_keys"].is_array(),
        "missing_keys must be an array even for one key"
    );
    assert_eq!(
        json["details"]["missing_keys"],
        serde_json::json!(["since"])
    );

    // Multiple missing keys are all reported, in order.
    let multi: Error = ConstraintError::MissingRequiredKey {
        entity_kind: "node".into(),
        label: "Person".into(),
        missing_keys: vec!["name".into(), "age".into()],
    }
    .into();
    let json = McpError::from_db_error(&multi).to_json();
    assert_eq!(
        json["details"]["missing_keys"],
        serde_json::json!(["name", "age"])
    );
}

#[test]
fn non_conforming_on_enable_details_are_bounded() {
    // Issue #3378: NonConformingOnEnable is FAILED_PRECONDITION and
    // surfaces a *bounded* structured report — a per-(property,reason)
    // aggregated violations list plus a capped id sample, never a raw
    // per-entity id dump.
    use crate::core::constraint::ConformanceViolation;
    let e: Error = ConstraintError::NonConformingOnEnable {
        entity_kind: "node".into(),
        label: "Person".into(),
        violations: vec![ConformanceViolation {
            entity_kind: "node".into(),
            label: "Person".into(),
            property: Some("age".into()),
            reason: "expected type int, got string".into(),
            sample_ids: vec![1, 2, 3],
        }],
        total_non_conforming: 42,
        sample_ids: vec![1, 2, 3, 4, 5],
    }
    .into();
    let err = McpError::from_db_error(&e);
    assert_eq!(err.code(), McpErrorCode::FailedPrecondition);
    assert!(!err.is_retriable());
    let json = err.to_json();
    assert_eq!(json["code"], "FAILED_PRECONDITION");
    assert_eq!(json["retriable"], false);
    assert_eq!(json["details"]["entity_kind"], "node");
    assert_eq!(json["details"]["label"], "Person");
    assert_eq!(json["details"]["total_non_conforming"], 42);
    assert_eq!(
        json["details"]["sample_ids"],
        serde_json::json!([1, 2, 3, 4, 5])
    );
    let violations = json["details"]["violations"].as_array().unwrap();
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0]["property"], "age");
    assert_eq!(violations[0]["reason"], "expected type int, got string");
    assert_eq!(violations[0]["sample_ids"], serde_json::json!([1, 2, 3]));
}

#[test]
fn unique_violation_details_are_not_built_by_from_db_error() {
    // The UniqueViolation `details` (existing_node_id + legacy top-level
    // fields) are built at the `server::db_error` call site, NOT here, so
    // `from_db_error` must leave `details` unset for it — the existing
    // behavior is unchanged by the schema-constraint work.
    let e: Error = ConstraintError::UniqueViolation {
        label: "Person".into(),
        property: "email".into(),
        value: "a".into(),
        existing_node_id: NodeId::new(1).unwrap(),
    }
    .into();
    let err = McpError::from_db_error(&e);
    assert_eq!(err.code(), McpErrorCode::ConstraintViolation);
    assert!(err.to_json().get("details").is_none());
}

#[test]
fn query_kind_classification_unknown_kind_is_internal() {
    // Fail-safe: a kind added in the future without updating the mapping
    // must surface as INTERNAL, never be blamed on the caller.
    assert_eq!(
        query_kind_classification("some_future_kind"),
        (McpErrorCode::Internal, false)
    );
}

#[test]
fn retriable_true_serializes_through_to_json() {
    // Transient classes must carry `retriable: true` all the way through
    // the JSON serialization path, not just in the in-memory struct.
    let timeout = McpError::from_db_error(&QueryError::Timeout { duration_ms: 5000 }.into());
    let json = timeout.to_json();
    assert_eq!(json["code"], "UNAVAILABLE");
    assert_eq!(json["retriable"], true);

    let serialization = McpError::from_db_error(
        &TransactionError::SerializationFailure {
            entity: "node-1".into(),
            reason: "concurrent commit".into(),
        }
        .into(),
    );
    let json = serialization.to_json();
    assert_eq!(json["code"], "CONFLICT");
    assert_eq!(json["retriable"], true);
}
