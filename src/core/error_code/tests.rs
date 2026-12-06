use super::*;
use crate::core::error::{WalBackpressureTimeout, WalDrainer};

fn backpressure(flusher_healthy: bool) -> Error {
    StorageError::WalBackpressureTimeout(WalBackpressureTimeout {
        stripe: 0,
        waited_ms: 250,
        bound_ms: 200,
        batch_len: 1,
        entries_placed: 0,
        ring_capacity: 4,
        drainer: WalDrainer::BackgroundFlusher,
        flusher_healthy,
    })
    .into()
}

#[test]
fn transient_wal_backpressure_is_retriable_unavailable() {
    let e = backpressure(true);
    assert_eq!(e.code(), ErrorCode::Unavailable);
    assert!(e.is_retriable());
}

#[test]
fn wal_backpressure_with_flusher_down_is_internal() {
    let e = backpressure(false);
    assert_eq!(e.code(), ErrorCode::Internal);
    assert!(!e.is_retriable());
}

#[test]
fn caller_faults_are_not_retriable() {
    let not_found: Error = StorageError::NodeNotFound(crate::core::NodeId::new(1).unwrap()).into();
    assert_eq!(not_found.code(), ErrorCode::NotFound);
    assert!(!not_found.is_retriable());

    let syntax: Error = QueryError::SyntaxError {
        message: "bad".into(),
    }
    .into();
    assert_eq!(syntax.code(), ErrorCode::InvalidArgument);
    assert!(!syntax.is_retriable());

    let no_index: Error = QueryError::IndexNotFound {
        index_type: "vector".into(),
        property_name: "embedding".into(),
        hint: None,
    }
    .into();
    assert_eq!(no_index.code(), ErrorCode::FailedPrecondition);
}

#[test]
fn write_conflict_is_retriable_conflict() {
    let e: Error = TransactionError::WriteConflict {
        entity_id: "node-1".into(),
        reason: "concurrent write".into(),
    }
    .into();
    assert_eq!(e.code(), ErrorCode::Conflict);
    assert!(e.is_retriable());
}

#[test]
fn engine_resource_limit_keeps_its_retriable_flag() {
    let e: Error = QueryError::ResourceExhausted {
        dimension: "wall_clock_timeout",
        limit: 10,
        consumed: 11,
        retriable: true,
    }
    .into();
    assert_eq!(e.code(), ErrorCode::ResourceExhausted);
    assert!(e.is_retriable());
}

#[test]
fn other_is_internal() {
    let e = Error::other("boom");
    assert_eq!(e.code(), ErrorCode::Internal);
    assert!(!e.is_retriable());
}

#[test]
fn wire_strings_are_stable() {
    let all = [
        (ErrorCode::NotFound, "NOT_FOUND"),
        (ErrorCode::InvalidArgument, "INVALID_ARGUMENT"),
        (ErrorCode::ConstraintViolation, "CONSTRAINT_VIOLATION"),
        (ErrorCode::FailedPrecondition, "FAILED_PRECONDITION"),
        (ErrorCode::Conflict, "CONFLICT"),
        (ErrorCode::Unavailable, "UNAVAILABLE"),
        (ErrorCode::ResourceExhausted, "RESOURCE_EXHAUSTED"),
        (ErrorCode::Internal, "INTERNAL"),
    ];
    for (code, s) in all {
        assert_eq!(code.as_str(), s);
        assert_eq!(code.to_string(), s);
    }
}
