use super::*;

#[test]
fn test_is_visible_with_embedded_ts_committed_before_snapshot() {
    let manager = TxVisibilityManager::new();
    let snapshot = manager.capture_snapshot(100.into());

    // commit_timestamp < snapshot_timestamp → visible (no committed-map lookup)
    assert!(
        manager.is_visible_with_embedded_ts(&snapshot, TxId::new(1), Some(50.into())),
        "Version committed before snapshot should be visible via embedded timestamp"
    );
}

#[test]
fn test_is_visible_with_embedded_ts_committed_after_snapshot() {
    let manager = TxVisibilityManager::new();
    let snapshot = manager.capture_snapshot(100.into());

    // commit_timestamp >= snapshot_timestamp → not visible
    assert!(
        !manager.is_visible_with_embedded_ts(&snapshot, TxId::new(1), Some(150.into())),
        "Version committed after snapshot should not be visible"
    );
}

#[test]
fn test_is_visible_with_embedded_ts_concurrent_transaction() {
    let manager = TxVisibilityManager::new();
    manager.register_active(TxId::new(1));

    // Snapshot while tx1 is still active
    let snapshot = manager.capture_snapshot(100.into());
    manager.register_commit(TxId::new(1));

    // Even though commit_ts < snapshot_ts, tx1 was active at snapshot → not visible
    assert!(
        !manager.is_visible_with_embedded_ts(&snapshot, TxId::new(1), Some(90.into())),
        "Version from concurrent transaction should not be visible"
    );
}

#[test]
fn test_is_visible_with_embedded_ts_tx_zero_always_visible() {
    let manager = TxVisibilityManager::new();
    let snapshot = manager.capture_snapshot(100.into());

    // TxId(0) is reserved for pre-existing data and is always visible
    assert!(
        manager.is_visible_with_embedded_ts(&snapshot, TxId::new(0), Some(0.into())),
        "TxId(0) pre-existing data must always be visible"
    );
}

#[test]
fn test_is_visible_with_embedded_ts_matches_map_based_check() {
    // Both methods must agree: embedded-ts path and committed-map path
    let manager = TxVisibilityManager::new();
    manager.register_active(TxId::new(1));
    manager.register_commit(TxId::new(1));

    let snapshot = manager.capture_snapshot(100.into());

    // Direct snapshot check (the underlying primitive) and embedded-ts path must agree.
    let direct_result = snapshot.is_visible(TxId::new(1), Some(50.into()));
    let embedded_result =
        manager.is_visible_with_embedded_ts(&snapshot, TxId::new(1), Some(50.into()));

    assert_eq!(
        direct_result, embedded_result,
        "Embedded-ts visibility must match direct snapshot visibility check"
    );
}

#[test]
fn test_is_visible_with_embedded_ts_no_committed_map_required() {
    // The key property: is_visible_with_embedded_ts works even when
    // the transaction is NOT registered in the committed map.
    // This demonstrates the architecture: versions are self-describing.
    let manager = TxVisibilityManager::new();
    let snapshot = manager.capture_snapshot(100.into());

    // TxId(42) never registered — committed map has no entry for it.
    // But with an embedded commit_timestamp, visibility is still deterministic.
    let commit_ts: Option<Timestamp> = Some(50.into());
    assert!(
        manager.is_visible_with_embedded_ts(&snapshot, TxId::new(42), commit_ts),
        "Embedded-ts check must work without a committed-map entry"
    );
}
