use super::*;

// ── Issue #3800: WAL backpressure timeout ─────────────────────────────

fn backpressure(drainer: WalDrainer, flusher_healthy: bool) -> WalBackpressureTimeout {
    WalBackpressureTimeout {
        stripe: 3,
        waited_ms: 120,
        bound_ms: 100,
        batch_len: 5,
        entries_placed: 4,
        ring_capacity: 8,
        drainer,
        flusher_healthy,
    }
}

#[test]
fn wal_backpressure_is_transient_follows_flusher_health() {
    for drainer in [
        WalDrainer::BackgroundFlusher,
        WalDrainer::BlockedFlusher,
        WalDrainer::CallingThread,
    ] {
        assert!(backpressure(drainer, true).is_transient(), "{drainer:?}");
        assert!(!backpressure(drainer, false).is_transient(), "{drainer:?}");
    }
}

#[test]
fn wal_drainer_drains_during_append_only_for_a_free_flusher() {
    assert!(WalDrainer::BackgroundFlusher.drains_during_append());
    assert!(!WalDrainer::BlockedFlusher.drains_during_append());
    assert!(!WalDrainer::CallingThread.drains_during_append());
}

#[test]
fn wal_backpressure_display_names_stripe_wait_and_cause() {
    let slow = backpressure(WalDrainer::BackgroundFlusher, true).to_string();
    assert!(slow.contains("ring buffer full"), "{slow}");
    assert!(slow.contains("stripe 3"), "{slow}");
    assert!(slow.contains("120 ms"), "{slow}");
    assert!(slow.contains("100 ms bound"), "{slow}");
    assert!(slow.contains("4/5 entries placed"), "{slow}");
    assert!(slow.contains("is_healthy"), "{slow}");

    let dead = backpressure(WalDrainer::BackgroundFlusher, false).to_string();
    assert!(dead.contains("dead or wedged"), "{dead}");

    let blocked = backpressure(WalDrainer::BlockedFlusher, true).to_string();
    assert!(blocked.contains("membership lock"), "{blocked}");

    let caller = backpressure(WalDrainer::CallingThread, true).to_string();
    assert!(caller.contains("no consumer"), "{caller}");
    assert!(!caller.contains("background flusher"), "{caller}");
}

#[test]
fn wal_backpressure_structured_details_shape() {
    let details = backpressure(WalDrainer::CallingThread, true).structured_details();
    assert_eq!(details["stripe"], 3);
    assert_eq!(details["waited_ms"], 120);
    assert_eq!(details["bound_ms"], 100);
    assert_eq!(details["batch_len"], 5);
    assert_eq!(details["entries_placed"], 4);
    assert_eq!(details["ring_capacity"], 8);
    assert_eq!(details["drainer"], "calling_thread");
    assert_eq!(details["flusher_healthy"], true);
    for (drainer, name) in [
        (WalDrainer::BackgroundFlusher, "background_flusher"),
        (WalDrainer::BlockedFlusher, "blocked_flusher"),
    ] {
        assert_eq!(
            backpressure(drainer, true).structured_details()["drainer"],
            name
        );
    }
}

#[test]
fn test_storage_error_display() {
    let err = StorageError::NodeNotFound(NodeId::new(42).unwrap());
    assert_eq!(format!("{err}"), "Node not found: Node(42)");

    let err = StorageError::InvalidProperty {
        key: "age".to_string(),
        reason: "must be positive".to_string(),
    };
    assert!(format!("{err}").contains("age"));
    assert!(format!("{err}").contains("must be positive"));
}

#[test]
fn test_temporal_error_display() {
    let err = TemporalError::NonMonotonicTransactionTime {
        previous: 100.into(),
        attempted: 50.into(),
    };
    assert!(format!("{err}").contains("monotonic"));
    assert!(format!("{err}").contains("100"));
    assert!(format!("{err}").contains("50"));

    let err = TemporalError::TemporalParadox {
        reason: "deleted before created".to_string(),
    };
    assert!(format!("{err}").contains("paradox"));
}

#[test]
fn test_query_error_display() {
    let err = QueryError::Timeout { duration_ms: 5000 };
    assert_eq!(format!("{err}"), "Query timeout after 5000 ms");

    let err = QueryError::TypeMismatch {
        expected: "int".to_string(),
        actual: "string".to_string(),
    };
    assert!(format!("{err}").contains("int"));
    assert!(format!("{err}").contains("string"));
}

#[test]
fn test_error_conversions() {
    let storage_err = StorageError::NodeNotFound(NodeId::new(1).unwrap());
    let err: Error = storage_err.into();
    assert!(matches!(err, Error::Storage(_)));

    let temporal_err = TemporalError::TemporalParadox {
        reason: "test".to_string(),
    };
    let err: Error = temporal_err.into();
    assert!(matches!(err, Error::Temporal(_)));

    let query_err = QueryError::Timeout { duration_ms: 1000 };
    let err: Error = query_err.into();
    assert!(matches!(err, Error::Query(_)));
}

#[test]
fn test_error_display() {
    let err = Error::Storage(StorageError::NodeNotFound(NodeId::new(42).unwrap()));
    assert!(format!("{err}").contains("Storage error"));
    assert!(format!("{err}").contains("Node not found"));

    let err = Error::Other("custom error".to_string());
    assert_eq!(format!("{err}"), "custom error");
}

#[test]
fn test_result_type() {
    fn returns_result() -> Result<i32> {
        Ok(42)
    }

    fn returns_error() -> Result<i32> {
        Err(StorageError::NodeNotFound(NodeId::new(1).unwrap()).into())
    }

    assert_eq!(returns_result().unwrap(), 42);
    assert!(returns_error().is_err());
}

#[test]
fn test_all_storage_error_variants() {
    // Test EdgeNotFound
    let err = StorageError::EdgeNotFound(EdgeId::new(1).unwrap());
    assert!(format!("{err}").contains("Edge not found"));

    // Test VersionNotFound
    let err = StorageError::VersionNotFound(VersionId::new(1).unwrap());
    assert!(format!("{err}").contains("Version not found"));

    // Test DuplicateId
    let err = StorageError::DuplicateId {
        id: "42".to_string(),
        kind: "node".to_string(),
    };
    assert!(format!("{err}").contains("Duplicate"));
    assert!(format!("{err}").contains("node"));

    // Test InconsistentState
    let err = StorageError::InconsistentState {
        reason: "test".to_string(),
    };
    assert!(format!("{err}").contains("Inconsistent"));

    // Test WalError
    let err = StorageError::WalError {
        reason: "flush failed".to_string(),
    };
    assert!(format!("{err}").contains("Write-ahead log"));
    assert!(format!("{err}").contains("flush failed"));

    // Test CheckpointError
    let err = StorageError::CheckpointError {
        reason: "save failed".to_string(),
    };
    assert!(format!("{err}").contains("Checkpoint"));
    assert!(format!("{err}").contains("save failed"));

    // Test IoError
    let err = StorageError::IoError("file not found".to_string());
    assert!(format!("{err}").contains("I/O error"));
    assert!(format!("{err}").contains("file not found"));

    // Test CorruptedData
    let err = StorageError::CorruptedData("bad checksum".to_string());
    assert!(format!("{err}").contains("Corrupted data"));
    assert!(format!("{err}").contains("bad checksum"));

    // Test PersistenceError
    let err = StorageError::PersistenceError("failed to save index".to_string());
    assert!(format!("{err}").contains("Persistence error"));
    assert!(format!("{err}").contains("failed to save index"));

    // Test PersistenceErrorWithKind
    let err = StorageError::PersistenceErrorWithKind {
        kind: PersistenceErrorKind::InvalidMagic,
        message: "bad header".to_string(),
    };
    assert!(format!("{err}").contains("invalid_magic"));
    assert!(format!("{err}").contains("bad header"));

    // Test PropertyNotFound
    let err = StorageError::PropertyNotFound("embedding".to_string());
    assert_eq!(format!("{err}"), "Property not found: embedding");
}

#[test]
fn test_all_temporal_error_variants() {
    // Test InvalidTimeRange
    let err = TemporalError::InvalidTimeRange {
        start: 100.into(),
        end: 50.into(),
    };
    assert!(format!("{err}").contains("Invalid time range"));
    assert!(format!("{err}").contains("100"));
    assert!(format!("{err}").contains("50"));

    // Test ValidTimeBeforeCreation
    let err = TemporalError::ValidTimeBeforeCreation {
        valid_time: 50.into(),
        creation_time: 100.into(),
    };
    assert!(format!("{err}").contains("precedes creation"));

    // Test VersionAlreadyClosed
    let err = TemporalError::VersionAlreadyClosed {
        version_id: VersionId::new(42).unwrap(),
    };
    assert!(format!("{err}").contains("already closed"));
    assert!(format!("{err}").contains("42"));

    // Test CorruptedVersionChain
    let err = TemporalError::CorruptedVersionChain {
        entity_id: "node-123".to_string(),
        reason: "missing delta".to_string(),
    };
    assert!(format!("{err}").contains("Corrupted version chain"));
    assert!(format!("{err}").contains("node-123"));
    assert!(format!("{err}").contains("missing delta"));

    // Test MissingAnchor
    let err = TemporalError::MissingAnchor {
        entity_id: "edge-456".to_string(),
    };
    assert!(format!("{err}").contains("Missing anchor"));
    assert!(format!("{err}").contains("edge-456"));

    // Test MaxDepthExceeded
    let err = TemporalError::MaxDepthExceeded {
        max_depth: 100,
        entity_id: "node-789".to_string(),
    };
    assert!(format!("{err}").contains("Maximum recursion depth"));
    assert!(format!("{err}").contains("100"));
    assert!(format!("{err}").contains("node-789"));
    assert!(format!("{err}").contains("corrupted version chain"));
}

#[test]
fn test_all_query_error_variants() {
    // Test SyntaxError
    let err = QueryError::SyntaxError {
        message: "unexpected token".to_string(),
    };
    assert!(format!("{err}").contains("syntax error"));
    assert!(format!("{err}").contains("unexpected token"));

    // Test InvalidParameter
    let err = QueryError::InvalidParameter {
        parameter: "limit".to_string(),
        reason: "must be positive".to_string(),
    };
    assert!(format!("{err}").contains("Invalid query parameter"));
    assert!(format!("{err}").contains("limit"));
    assert!(format!("{err}").contains("must be positive"));

    // Test LimitExceeded
    let err = QueryError::LimitExceeded { limit: 1000 };
    assert!(format!("{err}").contains("limit"));
    assert!(format!("{err}").contains("1000"));
    assert!(format!("{err}").contains("exceeded"));

    // Test InvalidTraversal
    let err = QueryError::InvalidTraversal {
        reason: "edge doesn't connect nodes".to_string(),
    };
    assert!(format!("{err}").contains("Invalid graph traversal"));
    assert!(format!("{err}").contains("edge doesn't connect nodes"));

    // Test IndexNotFound without hint
    let err = QueryError::IndexNotFound {
        index_type: "vector".to_string(),
        property_name: "embedding".to_string(),
        hint: None,
    };
    let display = format!("{err}");
    assert!(display.contains("vector index"));
    assert!(display.contains("embedding"));
    assert!(display.contains("not enabled"));

    // Test IndexNotFound with hint
    let err = QueryError::IndexNotFound {
        index_type: "vector".to_string(),
        property_name: "embedding".to_string(),
        hint: Some("Call db.vector_index(\"embedding\").hnsw(...).enable() first".to_string()),
    };
    let display = format!("{err}");
    assert!(display.contains("vector index"));
    assert!(display.contains("embedding"));
    assert!(display.contains("vector_index(\"embedding\").hnsw"));
}

#[test]
fn test_index_persistence_error_conversion_preserves_kind() {
    let io_err = crate::storage::index_persistence::IndexPersistenceError::Serialization(
        "decode failed".to_string(),
    );
    let converted: StorageError = io_err.into();
    match converted {
        StorageError::PersistenceErrorWithKind { kind, message } => {
            assert_eq!(kind, PersistenceErrorKind::Serialization);
            assert!(message.contains("decode failed"));
        }
        other => panic!("expected PersistenceErrorWithKind, got {other:?}"),
    }
}

#[cfg(feature = "sql")]
#[test]
fn test_sql_error_conversion_preserves_semantics() {
    let converted: Error = crate::sql::SqlError::UnsupportedFeature("MATCH".to_string()).into();
    assert!(matches!(
        converted,
        Error::Query(QueryError::UnsupportedFeature { feature }) if feature == "MATCH"
    ));

    let converted: Error = crate::sql::SqlError::InvalidColumn("foo".to_string()).into();
    assert!(matches!(
        converted,
        Error::Query(QueryError::InvalidParameter { parameter, .. }) if parameter == "column"
    ));
}

#[cfg(feature = "observability")]
#[test]
#[serial_test::serial(metrics)]
fn test_result_ext_records_storage_metric_once() {
    // Delta-based assertion (not absolute-count-after-`reset()`): the counter
    // is a process-global singleton shared across the whole test binary, so an
    // absolute assertion races any concurrent test that bumps the same counter.
    // Reading immediately before and after the single `record_error_metric()`
    // call and asserting the increment is exactly 1 preserves the "recorded
    // exactly once (not double-counted)" intent while being robust to concurrent
    // neighbors. The `metrics` serial group fences out the known same-counter
    // bumpers so the delta window is clean (de-flake, Wave-8 Lane P).
    let err: Result<()> = Err(StorageError::NodeNotFound(NodeId::new(1).unwrap()).into());
    let before = crate::observability::METRICS.snapshot().error_storage_total;
    let _ = err.record_error_metric();
    let after = crate::observability::METRICS.snapshot().error_storage_total;
    assert_eq!(
        after - before,
        1,
        "record_error_metric must record exactly one storage error"
    );
}

#[test]
fn test_all_transaction_error_variants() {
    // Test InvalidState
    let err = TransactionError::InvalidState {
        current: "Committed".to_string(),
        expected: "Active".to_string(),
    };
    assert!(format!("{err}").contains("invalid state"));
    assert!(format!("{err}").contains("Committed"));
    assert!(format!("{err}").contains("Active"));

    // Test AlreadyCommitted
    let err = TransactionError::AlreadyCommitted { tx_id: 123 };
    assert!(format!("{err}").contains("already been committed"));
    assert!(format!("{err}").contains("123"));

    // Test Aborted
    let err = TransactionError::Aborted { tx_id: 456 };
    assert!(format!("{err}").contains("aborted"));
    assert!(format!("{err}").contains("456"));

    // Test WriteConflict
    let err = TransactionError::WriteConflict {
        entity_id: "node-789".to_string(),
        reason: "concurrent modification".to_string(),
    };
    assert!(format!("{err}").contains("Write conflict"));
    assert!(format!("{err}").contains("node-789"));
    assert!(format!("{err}").contains("concurrent modification"));

    // Test ValidationFailed
    let err = TransactionError::ValidationFailed {
        reason: "referential integrity violated".to_string(),
    };
    assert!(format!("{err}").contains("validation failed"));
    assert!(format!("{err}").contains("referential integrity violated"));

    // Test CommitFailed
    let err = TransactionError::CommitFailed {
        reason: "WAL write failed".to_string(),
    };
    assert!(format!("{err}").contains("commit failed"));
    assert!(format!("{err}").contains("WAL write failed"));

    // Test RollbackFailed
    let err = TransactionError::RollbackFailed {
        reason: "cleanup failed".to_string(),
    };
    assert!(format!("{err}").contains("rollback failed"));
    assert!(format!("{err}").contains("cleanup failed"));
}

#[test]
fn test_transaction_error_conversions() {
    let err = TransactionError::ValidationFailed {
        reason: "test".to_string(),
    };
    let converted: Error = err.into();
    assert!(matches!(converted, Error::Transaction(_)));
}

#[test]
fn test_vector_error_display() {
    let err = VectorError::DimensionMismatch {
        expected: 128,
        actual: 256,
    };
    assert!(format!("{err}").contains("dimension mismatch"));
    assert!(format!("{err}").contains("128"));
    assert!(format!("{err}").contains("256"));

    let err = VectorError::ContainsNaN { count: 3 };
    assert!(format!("{err}").contains("NaN"));
    assert!(format!("{err}").contains("3"));

    let err = VectorError::ContainsInfinity { count: 2 };
    assert!(format!("{err}").contains("infinity"));
    assert!(format!("{err}").contains("2"));

    let err = VectorError::DimensionTooLarge {
        dimension: 200_000,
        max_allowed: 100_000,
    };
    assert!(format!("{err}").contains("200000"));
    assert!(format!("{err}").contains("100000"));

    let err = VectorError::IndexOutOfBounds { index: 10, len: 5 };
    assert_eq!(
        format!("{err}"),
        "Vector index 10 out of bounds for length 5"
    );

    let err = VectorError::NotFound {
        id: "vec_12345".to_string(),
    };
    assert_eq!(format!("{err}"), "Vector not found: vec_12345");

    let err = VectorError::InvalidVector {
        reason: "empty vector not allowed".to_string(),
    };
    assert_eq!(format!("{err}"), "Invalid vector: empty vector not allowed");
}

#[test]
fn test_vector_error_conversions() {
    let err = VectorError::ContainsNaN { count: 1 };
    let converted: Error = err.into();
    assert!(matches!(converted, Error::Vector(_)));

    // Test that Display works on converted error
    assert!(format!("{converted}").contains("Vector error"));
}

// ==================== Error Coverage Tests ====================

#[test]
fn test_temporal_error_node_not_found_at_time() {
    let node_id = NodeId::new(42).unwrap();
    let err = TemporalError::NodeNotFoundAtTime {
        node_id,
        valid_time: 1000.into(),
        transaction_time: 2000.into(),
    };

    let display = format!("{err}");
    assert!(display.contains("Node"));
    assert!(display.contains("42"));
    assert!(display.contains("1000"));
    assert!(display.contains("2000"));
    assert!(display.contains("did not exist"));
}

#[test]
fn test_temporal_error_version_not_found() {
    let version_id = VersionId::new(123).unwrap();
    let err = TemporalError::VersionNotFound(version_id);

    let display = format!("{err}");
    assert!(display.contains("Version"));
    assert!(display.contains("123"));
    assert!(display.contains("not found"));
}

#[test]
fn test_temporal_error_node_not_found_at_time_conversion() {
    let node_id = NodeId::new(1).unwrap();
    let err = TemporalError::NodeNotFoundAtTime {
        node_id,
        valid_time: 1000.into(),
        transaction_time: 2000.into(),
    };

    let converted: Error = err.into();
    assert!(matches!(converted, Error::Temporal(_)));

    let display = format!("{converted}");
    assert!(display.contains("Temporal error"));
}

#[test]
fn test_temporal_error_version_not_found_conversion() {
    let version_id = VersionId::new(123).unwrap();
    let err = TemporalError::VersionNotFound(version_id);

    let converted: Error = err.into();
    assert!(matches!(converted, Error::Temporal(_)));

    let display = format!("{converted}");
    assert!(display.contains("Temporal error"));
}

// =========================================================================
// Phase 2: True Bi-Temporal Validation Error Tests
// =========================================================================

#[test]
fn test_valid_time_too_far_in_future_error_display() {
    use crate::core::hlc::HybridTimestamp;

    let err = TemporalError::ValidTimeTooFarInFuture {
        valid_from: HybridTimestamp::new(2000, 0).unwrap(),
        current_time: HybridTimestamp::new(1000, 0).unwrap(),
        max_future_offset_us: 31_536_000_000_000, // 1 year
    };

    let msg = format!("{err}");
    assert!(msg.contains("too far in future"));
    assert!(msg.contains("2000"));
    assert!(msg.contains("1000"));
    assert!(msg.contains("31536000000000"));
}

#[test]
fn test_valid_time_before_entity_creation_error_display() {
    use crate::core::hlc::HybridTimestamp;

    let err = TemporalError::ValidTimeBeforeEntityCreation {
        valid_from: HybridTimestamp::new(100, 0).unwrap(),
        entity_creation_time: HybridTimestamp::new(500, 0).unwrap(),
        entity_id: "node:123".to_string(),
    };

    let msg = format!("{err}");
    assert!(msg.contains("before entity creation"));
    assert!(msg.contains("100"));
    assert!(msg.contains("500"));
    assert!(msg.contains("node:123"));
}

#[test]
fn test_clock_skew_display_negative_drift_is_backward() {
    let err = TransactionError::ClockSkew {
        wallclock: 1_000,
        previous: 1_100,
        drift_us: -100,
        max_allowed: 50,
    };

    let msg = err.to_string();
    assert!(msg.contains("Clock skew too large"));
    assert!(msg.contains("backward"));
    assert!(msg.contains("100"));
    assert!(msg.contains("max allowed: 50"));
    assert!(msg.contains("Wallclock: 1000"));
    assert!(msg.contains("Previous: 1100"));
}

#[test]
fn test_clock_skew_display_zero_drift_is_forward() {
    let err = TransactionError::ClockSkew {
        wallclock: 500,
        previous: 500,
        drift_us: 0,
        max_allowed: 25,
    };

    let msg = err.to_string();
    assert!(msg.contains("Clock skew too large"));
    assert!(msg.contains("forward"));
    assert!(!msg.contains("backward"));
    assert!(msg.contains("by 0"));
}

#[test]
fn a_locked_database_names_its_holder() {
    let me = std::process::id();
    let message = |owner_pid| {
        StorageError::DatabaseLocked {
            path: "db".into(),
            owner_pid,
        }
        .to_string()
    };
    assert!(message(Some(me)).contains(" in this process"));
    assert!(message(Some(me + 1)).contains(&format!(" in process {}", me + 1)));
    assert!(!message(None).contains(" in "), "{}", message(None));
}
