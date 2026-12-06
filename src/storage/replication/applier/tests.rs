use super::*;
use crate::core::error::{Error, StorageError};
use crate::core::hlc::HybridTimestamp;
use crate::storage::wal::{LSN, WalOperation};

fn opts() -> ReplicationOptions {
    ReplicationOptions {
        poll_interval: Duration::from_millis(50),
        persist_every: Some(Duration::from_secs(5)),
        persist_every_entries: 10,
        ..ReplicationOptions::default()
    }
}

fn disk_full() -> Error {
    Error::Storage(StorageError::PersistenceError("disk full".to_string()))
}

#[test]
fn failed_persist_keeps_counts_and_backs_off() {
    let (opts, progress, t0) = (opts(), ReplicaProgress::new(1), Instant::now());
    let mut s = PersistSchedule::new(t0);
    s.since_entries = 12;
    assert!(s.is_due(&opts, t0));

    s.settle(Err(disk_full()), 12, &opts, &progress, t0);

    assert_eq!(s.since_entries, 12, "pending count must survive a failure");
    assert!(!s.is_due(&opts, t0), "must back off after a failure");
    assert!(
        s.is_due(&opts, t0 + Duration::from_secs(6)),
        "must retry after the back-off"
    );
}

#[test]
fn failed_persist_is_visible_and_survives_fetch_clear() {
    let (opts, progress, t0) = (opts(), ReplicaProgress::new(1), Instant::now());
    let mut s = PersistSchedule::new(t0);
    s.since_entries = 12;

    s.settle(Err(disk_full()), 42, &opts, &progress, t0);
    progress.clear_error(); // a good fetch does this every poll

    let err = progress.snapshot().last_error.expect("error must show");
    assert!(
        err.contains("disk full") && err.contains("42"),
        "got: {err}"
    );
}

#[test]
fn retry_delay_uses_fallback_cap_and_poll_floor() {
    let (progress, t0) = (ReplicaProgress::new(1), Instant::now());
    let mut s = PersistSchedule::new(t0);

    let none = ReplicationOptions {
        persist_every: None,
        ..opts()
    };
    s.settle(Err(disk_full()), 1, &none, &progress, t0);
    assert_eq!(s.retry_not_before, Some(t0 + PERSIST_RETRY_FALLBACK));

    let long = ReplicationOptions {
        persist_every: Some(Duration::from_secs(3600)),
        ..opts()
    };
    s.settle(Err(disk_full()), 1, &long, &progress, t0);
    assert_eq!(s.retry_not_before, Some(t0 + PERSIST_RETRY_MAX));

    let slow_poll = ReplicationOptions {
        persist_every: Some(Duration::from_millis(10)),
        poll_interval: Duration::from_millis(200),
        ..opts()
    };
    s.settle(Err(disk_full()), 1, &slow_poll, &progress, t0);
    assert_eq!(s.retry_not_before, Some(t0 + Duration::from_millis(200)));
}

#[test]
fn is_due_boundaries() {
    let (opts, t0) = (opts(), Instant::now());
    let mut s = PersistSchedule::new(t0);
    assert!(!s.is_due(&opts, t0 + Duration::from_secs(60)), "no entries");

    s.since_entries = 1;
    assert!(!s.is_due(&opts, t0 + Duration::from_millis(4999)));
    assert!(s.is_due(&opts, t0 + Duration::from_secs(5)));

    s.retry_not_before = Some(t0 + Duration::from_secs(10));
    assert!(!s.is_due(&opts, t0 + Duration::from_millis(9999)));
    assert!(s.is_due(&opts, t0 + Duration::from_secs(10)));
}

#[test]
fn zero_entry_threshold_disables_count_trigger() {
    let (t0, mut s) = (Instant::now(), PersistSchedule::new(Instant::now()));
    let o = ReplicationOptions {
        persist_every: None,
        persist_every_entries: 0,
        ..opts()
    };
    s.since_entries = u64::MAX;
    assert!(!s.is_due(&o, t0 + Duration::from_secs(3600)));
}

#[test]
fn repeated_failure_moves_retry_forward_and_fetch_error_wins() {
    let (opts, progress, t0) = (opts(), ReplicaProgress::new(1), Instant::now());
    let mut s = PersistSchedule::new(t0);
    s.since_entries = 12;
    s.settle(Err(disk_full()), 12, &opts, &progress, t0);
    let t1 = t0 + Duration::from_secs(6);
    s.settle(Err(disk_full()), 12, &opts, &progress, t1);
    assert_eq!(s.retry_not_before, Some(t1 + Duration::from_secs(5)));

    progress.set_error("fetch failed: down".to_string());
    let err = progress.snapshot().last_error.expect("error must show");
    assert!(err.contains("fetch failed"), "got: {err}");
}

#[test]
fn successful_persist_resets_schedule_and_clears_error() {
    let (opts, progress, t0) = (opts(), ReplicaProgress::new(1), Instant::now());
    let mut s = PersistSchedule::new(t0);
    s.since_entries = 12;
    s.settle(Err(disk_full()), 12, &opts, &progress, t0);

    let t1 = t0 + Duration::from_secs(6);
    s.settle(Ok(()), 12, &opts, &progress, t1);

    assert_eq!(s.since_entries, 0);
    assert_eq!(s.last_at, t1);
    assert!(s.retry_not_before.is_none());
    assert!(progress.snapshot().last_error.is_none());
}

fn entry(lsn: u64) -> WalEntry {
    WalEntry {
        lsn: LSN(lsn),
        timestamp: HybridTimestamp::new_unchecked(1, 0),
        operation: WalOperation::BeginTx { tx_id: 1 },
        checksum: 0,
        framed: true,
        segment_version: None,
    }
}

fn skip(start: u64, end: u64) -> LsnRange {
    LsnRange { start, end }
}

/// Review finding #1 (Issue #3355): the applier must reject any batch
/// that is not a dense run starting exactly at the requested LSN, so a
/// non-conforming source can never make it skip or tear.
#[test]
fn conforming_batches_pass() {
    assert!(batch_continuity_error(&[], &[], 5).is_none());
    assert!(batch_continuity_error(&[entry(5)], &[], 5).is_none());
    assert!(batch_continuity_error(&[entry(5), entry(6), entry(7)], &[], 5).is_none());
}

#[test]
fn head_mismatch_is_rejected() {
    let err = batch_continuity_error(&[entry(6)], &[], 5).expect("must reject");
    assert!(err.contains("expected LSN 5"), "got: {err}");
}

#[test]
fn interior_gap_is_rejected() {
    let err = batch_continuity_error(&[entry(5), entry(7)], &[], 5).expect("must reject");
    assert!(err.contains("expected LSN 6"), "got: {err}");
}

/// Issue #3897: a gap that the source declares as skipped is accepted.
#[test]
fn declared_skips_pass() {
    assert!(batch_continuity_error(&[entry(5), entry(7)], &[skip(6, 7)], 5).is_none());
    assert!(batch_continuity_error(&[entry(8), entry(9)], &[skip(5, 8)], 5).is_none());
    assert!(
        batch_continuity_error(
            &[entry(5), entry(7), entry(10)],
            &[skip(6, 7), skip(8, 10)],
            5
        )
        .is_none()
    );
}

/// A skip must end at an entry. A trailing skip could cover LSNs that a
/// restarted primary hands out again.
#[test]
fn skip_after_the_last_entry_is_rejected() {
    let err = batch_continuity_error(&[entry(5)], &[skip(6, 8)], 5).expect("must reject");
    assert!(err.contains("skip"), "got: {err}");
    let err = batch_continuity_error(&[], &[skip(5, 8)], 5).expect("must reject");
    assert!(err.contains("skip"), "got: {err}");
}

/// A skip that does not match the gap, an empty skip, or skips out of
/// order are rejected.
#[test]
fn malformed_skips_are_rejected() {
    // Skip too short for the gap.
    assert!(batch_continuity_error(&[entry(5), entry(8)], &[skip(6, 7)], 5).is_some());
    // Skip over an LSN that the batch holds.
    assert!(batch_continuity_error(&[entry(5), entry(6)], &[skip(5, 6)], 5).is_some());
    // Empty and inverted skips.
    assert!(batch_continuity_error(&[entry(5), entry(6)], &[skip(6, 6)], 5).is_some());
    assert!(batch_continuity_error(&[entry(5), entry(6)], &[skip(7, 6)], 5).is_some());
    // Out of order.
    assert!(
        batch_continuity_error(
            &[entry(5), entry(7), entry(10)],
            &[skip(8, 10), skip(6, 7)],
            5
        )
        .is_some()
    );
}
