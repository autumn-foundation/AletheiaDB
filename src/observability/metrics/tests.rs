use super::*;
use std::sync::Arc;
use std::thread;

#[test]
fn error_category_string_values_are_stable() {
    assert_eq!(ErrorCategory::Storage.as_str(), "storage");
    assert_eq!(ErrorCategory::Temporal.as_str(), "temporal");
    assert_eq!(ErrorCategory::Query.as_str(), "query");
    assert_eq!(ErrorCategory::Transaction.as_str(), "transaction");
    assert_eq!(ErrorCategory::Vector.as_str(), "vector");
    assert_eq!(ErrorCategory::Io.as_str(), "io");
    assert_eq!(ErrorCategory::Other.as_str(), "other");
}

#[test]
fn metrics_initialization() {
    let metrics = Metrics::new();
    let snapshot = metrics.snapshot();

    assert_eq!(snapshot.lock_poison_count, 0);
    assert_eq!(snapshot.timestamp_violations, 0);
    assert_eq!(snapshot.wal_checksum_failures, 0);
    assert_eq!(snapshot.write_conflicts, 0);
    assert_eq!(snapshot.transaction_commits_total, 0);
}

#[test]
fn metrics_increment_through_contract() {
    let metrics = Metrics::new();

    metrics.record_critical_event(CriticalEvent::LockPoison);
    metrics.record_write_conflict();
    metrics.record_error(ErrorCategory::Storage);
    metrics.record_transaction_commit(0.001, 3, "Synchronous", "committed");

    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.lock_poison_count, 1);
    assert_eq!(snapshot.write_conflicts, 1);
    assert_eq!(snapshot.error_storage_total, 1);
    assert_eq!(snapshot.transaction_commits_total, 1);
}

#[test]
fn concurrent_increments() {
    let metrics = Arc::new(Metrics::new());
    let mut handles = vec![];

    for _ in 0..10 {
        let metrics_clone = Arc::clone(&metrics);
        let handle = thread::spawn(move || {
            for _ in 0..100 {
                metrics_clone.record_write_conflict();
            }
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }

    assert_eq!(metrics.snapshot().write_conflicts, 1000);
}

#[test]
fn has_critical_errors() {
    let metrics = Metrics::new();

    assert!(!metrics.snapshot().has_critical_errors());

    metrics.record_critical_event(CriticalEvent::LockPoison);
    assert!(metrics.snapshot().has_critical_errors());

    metrics.reset();
    metrics.record_critical_event(CriticalEvent::TimestampViolation);
    assert!(metrics.snapshot().has_critical_errors());

    metrics.reset();
    metrics.record_critical_event(CriticalEvent::WalChecksumFailure);
    assert!(metrics.snapshot().has_critical_errors());

    metrics.reset();
    metrics.record_write_conflict();
    assert!(!metrics.snapshot().has_critical_errors());
}

#[test]
fn global_metrics_singleton() {
    METRICS.record_critical_event(CriticalEvent::LockPoison);
    assert!(METRICS.snapshot().lock_poison_count >= 1);
}

#[test]
fn changefeed_active_gauge_rises_and_falls_and_rejection_counter_increments() {
    // Issue #3678: the active-subscription gauge rises on subscribe and falls
    // on drop; the quota-rejection counter only ever increments. Verified on a
    // fresh, isolated `Metrics` so the assertions are deterministic.
    let m = Metrics::new();
    assert_eq!(m.snapshot().changefeed_subscriptions_active, 0);
    m.inc_changefeed_active();
    m.inc_changefeed_active();
    assert_eq!(m.snapshot().changefeed_subscriptions_active, 2);
    m.dec_changefeed_active();
    assert_eq!(m.snapshot().changefeed_subscriptions_active, 1);
    m.dec_changefeed_active();
    assert_eq!(m.snapshot().changefeed_subscriptions_active, 0);
    // Saturating: an extra decrement never underflows below zero.
    m.dec_changefeed_active();
    assert_eq!(m.snapshot().changefeed_subscriptions_active, 0);

    assert_eq!(m.snapshot().changefeed_quota_rejections_total, 0);
    m.inc_changefeed_quota_rejection();
    m.inc_changefeed_quota_rejection();
    assert_eq!(m.snapshot().changefeed_quota_rejections_total, 2);
}
