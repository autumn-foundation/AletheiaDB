use super::*;

#[test]
fn test_snapshot_visibility_committed_before() {
    let snapshot = TransactionSnapshot {
        snapshot_timestamp: 100.into(),
        active_transactions: None,
    };
    assert!(snapshot.is_visible(TxId::new(1), Some(50.into())));
}

#[test]
fn test_snapshot_visibility_committed_after() {
    let snapshot = TransactionSnapshot {
        snapshot_timestamp: 100.into(),
        active_transactions: None,
    };
    assert!(!snapshot.is_visible(TxId::new(1), Some(150.into())));
}

#[test]
fn test_snapshot_visibility_uncommitted() {
    let snapshot = TransactionSnapshot {
        snapshot_timestamp: 100.into(),
        active_transactions: None,
    };
    assert!(!snapshot.is_visible(TxId::new(1), None));
}

#[test]
fn test_snapshot_visibility_active_transaction() {
    let mut active = HashSet::new();
    active.insert(TxId::new(1));
    let snapshot = TransactionSnapshot {
        snapshot_timestamp: 100.into(),
        active_transactions: Some(Arc::new(active)),
    };
    assert!(!snapshot.is_visible(TxId::new(1), Some(50.into())));
}

#[test]
fn test_visibility_manager_creation() {
    let manager = TxVisibilityManager::new();
    assert_eq!(manager.active_count(), 0);
}

#[test]
fn test_register_active() {
    let manager = TxVisibilityManager::new();
    manager.register_active(TxId::new(1));
    manager.register_active(TxId::new(2));
    assert_eq!(manager.active_count(), 2);
}

#[test]
fn test_capture_snapshot() {
    let manager = TxVisibilityManager::new();
    manager.register_active(TxId::new(1));
    manager.register_active(TxId::new(2));
    let snapshot = manager.capture_snapshot(100.into());
    assert_eq!(snapshot.snapshot_timestamp, 100.into());
    assert_eq!(snapshot.active_len(), 2);
    assert!(snapshot.is_active(TxId::new(1)));
    assert!(snapshot.is_active(TxId::new(2)));
}

#[test]
fn test_register_commit() {
    let manager = TxVisibilityManager::new();
    manager.register_active(TxId::new(1));
    assert_eq!(manager.active_count(), 1);
    manager.register_commit(TxId::new(1));
    assert_eq!(manager.active_count(), 0);
}

#[test]
fn test_register_abort() {
    let manager = TxVisibilityManager::new();
    manager.register_active(TxId::new(1));
    assert_eq!(manager.active_count(), 1);
    manager.register_abort(TxId::new(1));
    assert_eq!(manager.active_count(), 0);
}

#[test]
fn test_concurrent_snapshots() {
    let manager = TxVisibilityManager::new();
    manager.register_active(TxId::new(1));
    let snapshot1 = manager.capture_snapshot(100.into());
    assert_eq!(snapshot1.active_len(), 1);

    manager.register_commit(TxId::new(1));
    manager.register_active(TxId::new(2));
    let snapshot2 = manager.capture_snapshot(120.into());

    assert!(snapshot2.is_active(TxId::new(2)));
    assert_eq!(snapshot1.active_len(), 1);
    assert!(snapshot1.is_active(TxId::new(1)));
}

#[test]
fn test_count_methods() {
    let manager = TxVisibilityManager::new();
    assert_eq!(manager.active_count(), 0);

    manager.register_active(TxId::new(1));
    manager.register_active(TxId::new(2));
    assert_eq!(manager.active_count(), 2);

    manager.register_commit(TxId::new(1));
    assert_eq!(manager.active_count(), 1);

    manager.register_abort(TxId::new(2));
    assert_eq!(manager.active_count(), 0);
}

#[test]
fn test_concurrent_visibility_checks() {
    use std::sync::Arc;
    use std::thread;

    let manager = Arc::new(TxVisibilityManager::new());
    for i in 1..=10u64 {
        manager.register_active(TxId::new(i));
        manager.register_commit(TxId::new(i));
    }
    let snapshot = manager.capture_snapshot(101.into());

    let handles: Vec<_> = (0..10u64)
        .map(|i| {
            let mgr = Arc::clone(&manager);
            let snap = snapshot.clone();
            thread::spawn(move || {
                for _ in 0..1000 {
                    let tx_id = TxId::new((i % 10) + 1);
                    let commit_ts: Option<crate::core::temporal::Timestamp> =
                        Some(((i * 10 + 1) as i64).into());
                    let _ = mgr.is_visible_with_embedded_ts(&snap, tx_id, commit_ts);
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }
}
