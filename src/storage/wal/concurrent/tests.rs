use super::*;
use crate::GLOBAL_INTERNER;
use crate::core::id::NodeId;
use crate::core::property::PropertyMap;
use crate::core::temporal::time;
use std::sync::Arc;
use std::thread;
use tempfile::tempdir;

pub(super) fn test_operation() -> WalOperation {
    WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(1).unwrap(),
        label: GLOBAL_INTERNER.intern("Test").unwrap(),
        properties: PropertyMap::new(),
        valid_from: time::now(),
        provenance: None,
    }
}

// ============================================================
// TDD Tests - Written FIRST to define expected behavior
// ============================================================

#[test]
fn test_concurrent_wal_creation() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    assert_eq!(wal.num_stripes(), DEFAULT_NUM_STRIPES);
    assert_eq!(wal.current_lsn(), LSN(1));
    assert_eq!(wal.total_appends(), 0);
}

#[test]
fn test_concurrent_wal_custom_stripes() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(8);
    let wal = ConcurrentWal::new(config).unwrap();

    assert_eq!(wal.num_stripes(), 8);
}

#[test]
fn test_concurrent_wal_stripe_rounding() {
    let dir = tempdir().unwrap();
    // 10 should round up to 16
    let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(10);
    let wal = ConcurrentWal::new(config).unwrap();

    assert_eq!(wal.num_stripes(), 16);
}

#[test]
fn test_append_async_allocates_lsn() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    let lsn1 = wal.append_async(test_operation()).unwrap();
    let lsn2 = wal.append_async(test_operation()).unwrap();
    let lsn3 = wal.append_async(test_operation()).unwrap();

    assert_eq!(lsn1, LSN(1));
    assert_eq!(lsn2, LSN(2));
    assert_eq!(lsn3, LSN(3));
    assert_eq!(wal.total_appends(), 3);
}

#[test]
fn test_append_with_handle() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    let (lsn, handle) = wal.append_with_handle(test_operation()).unwrap();

    assert_eq!(lsn, LSN(1));
    assert!(!handle.is_complete());
}

#[test]
fn test_drain_all_sorted_by_lsn() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(4);
    let wal = ConcurrentWal::new(config).unwrap();

    // Append from multiple threads to different stripes
    let wal = Arc::new(wal);
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let wal = Arc::clone(&wal);
            thread::spawn(move || {
                for _ in 0..10 {
                    wal.append_async(test_operation()).unwrap();
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    // Drain should return entries sorted by LSN
    let entries = wal.drain_all();
    assert_eq!(entries.len(), 40);

    // Verify sorted order
    for i in 1..entries.len() {
        assert!(entries[i].lsn > entries[i - 1].lsn);
    }
}

#[test]
fn test_stripe_affinity() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(16);
    let wal = ConcurrentWal::new(config).unwrap();

    // Same thread should always use same stripe
    let stripe1 = wal.get_stripe().id();
    let stripe2 = wal.get_stripe().id();
    let stripe3 = wal.get_stripe().id();

    assert_eq!(stripe1, stripe2);
    assert_eq!(stripe2, stripe3);
}

#[test]
fn test_concurrent_appends() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(8);
    let wal = Arc::new(ConcurrentWal::new(config).unwrap());

    let num_threads = 8;
    let appends_per_thread = 100;

    let handles: Vec<_> = (0..num_threads)
        .map(|_| {
            let wal = Arc::clone(&wal);
            thread::spawn(move || {
                for _ in 0..appends_per_thread {
                    wal.append_async(test_operation()).unwrap();
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(
        wal.total_appends(),
        (num_threads * appends_per_thread) as u64
    );
    assert_eq!(
        wal.current_lsn(),
        LSN((num_threads * appends_per_thread + 1) as u64)
    );
}

#[test]
fn test_close_prevents_appends() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    wal.close();
    assert!(wal.is_closed());

    let result = wal.append_async(test_operation());
    assert!(result.is_err());
}

#[test]
fn test_metrics() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(4);
    let wal = ConcurrentWal::new(config).unwrap();

    // Append some entries
    for _ in 0..10 {
        wal.append_async(test_operation()).unwrap();
    }

    let metrics = wal.metrics();
    assert_eq!(metrics.total_appends, 10);
    assert_eq!(metrics.current_lsn, LSN(11));
    assert_eq!(metrics.stripes.len(), 4);
    assert_eq!(metrics.total_pending, 10);
}

#[test]
fn test_set_next_lsn() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    wal.set_next_lsn(LSN(1000));
    assert_eq!(wal.current_lsn(), LSN(1000));

    let lsn = wal.append_async(test_operation()).unwrap();
    assert_eq!(lsn, LSN(1000));
}

#[test]
fn test_drain_stripe() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path()).with_num_stripes(4);
    let wal = ConcurrentWal::new(config).unwrap();

    // Append and check which stripe got it
    wal.append_async(test_operation()).unwrap();

    // One stripe should have an entry
    let total: usize = (0..4).map(|i| wal.drain_stripe(i).len()).sum();
    assert_eq!(total, 1);
}

#[test]
fn test_completion_notification_via_drain() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    let (_lsn, handle) = wal.append_with_handle(test_operation()).unwrap();
    assert!(!handle.is_complete());

    // Drain and notify
    let entries = wal.drain_all();
    for entry in &entries {
        entry.notify_completion();
    }

    assert!(handle.is_complete());
}

// ============================================================
// Batch Append Tests (Issue #219)
// ============================================================

#[test]
fn test_append_batch_allocates_consecutive_lsns() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    let ops = vec![test_operation(), test_operation(), test_operation()];

    let lsns = wal.append_batch(ops).unwrap();

    assert_eq!(lsns.len(), 3);
    assert_eq!(lsns[0], LSN(1));
    assert_eq!(lsns[1], LSN(2));
    assert_eq!(lsns[2], LSN(3));
    assert_eq!(wal.total_appends(), 3);
}

#[test]
fn test_append_batch_empty_operations() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    let ops: Vec<WalOperation> = vec![];
    let lsns = wal.append_batch(ops).unwrap();

    assert_eq!(lsns.len(), 0);
    assert_eq!(wal.total_appends(), 0);
}

#[test]
fn test_append_batch_single_operation() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    let ops = vec![test_operation()];
    let lsns = wal.append_batch(ops).unwrap();

    assert_eq!(lsns.len(), 1);
    assert_eq!(lsns[0], LSN(1));
    assert_eq!(wal.total_appends(), 1);
}

#[test]
fn test_append_batch_many_operations() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    // Create 100 operations to test batch efficiency
    let now = time::now();
    let ops: Vec<WalOperation> = (0..100)
        .map(|i| WalOperation::CreateNode {
            version_id: None,
            node_id: NodeId::new(i + 1).unwrap(),
            label: GLOBAL_INTERNER.intern(format!("Node{i}")).unwrap(),
            properties: PropertyMap::new(),
            valid_from: now,
            provenance: None,
        })
        .collect();

    let lsns = wal.append_batch(ops).unwrap();

    assert_eq!(lsns.len(), 100);
    assert_eq!(lsns[0], LSN(1));
    assert_eq!(lsns[99], LSN(100));
    assert_eq!(wal.total_appends(), 100);
}

#[test]
fn test_append_batch_with_drain() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    let ops = vec![test_operation(), test_operation()];
    let lsns = wal.append_batch(ops).unwrap();

    let entries = wal.drain_all();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].lsn, lsns[0]);
    assert_eq!(entries[1].lsn, lsns[1]);
}

#[test]
fn test_append_batch_interleaved_with_single() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config).unwrap();

    // Single append
    let lsn1 = wal.append_async(test_operation()).unwrap();

    // Batch append
    let batch_lsns = wal
        .append_batch(vec![test_operation(), test_operation()])
        .unwrap();

    // Another single append
    let lsn4 = wal.append_async(test_operation()).unwrap();

    assert_eq!(lsn1, LSN(1));
    assert_eq!(batch_lsns[0], LSN(2));
    assert_eq!(batch_lsns[1], LSN(3));
    assert_eq!(lsn4, LSN(4));
    assert_eq!(wal.total_appends(), 4);
}

#[test]
fn test_concurrent_wal_accessors() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path());
    let wal = ConcurrentWal::new(config.clone()).unwrap();

    assert_eq!(wal.wal_dir(), dir.path());
    assert_eq!(wal.config().num_stripes, config.num_stripes);
    assert!(wal.stripe(0).is_some());
    assert!(wal.stripe(1000).is_none());
}

// ── Issue #3798 review round: the bound must cover EVERY blocking append,
//    and must bound the CALL rather than each entry inside it ───────────
//
// Every probe here runs on a detached worker behind a `recv_timeout`
// watchdog: the property under test is "does this call ever return?", so a
// test that joined the worker would hang the suite instead of failing it.

/// Upper bound on any cross-thread probe in this section.
const APPEND_WATCHDOG: std::time::Duration = std::time::Duration::from_secs(5);

/// A one-stripe WAL whose ring buffer holds `capacity` entries and whose
/// blocking appends give up after `bound_ms`.
pub(super) fn wedged_wal(
    dir: &std::path::Path,
    capacity: usize,
    bound_ms: u64,
) -> Arc<ConcurrentWal> {
    let config = ConcurrentWalConfig::new(dir)
        .with_num_stripes(1)
        .with_stripe_capacity(capacity)
        .with_max_append_block_ms(bound_ms);
    Arc::new(ConcurrentWal::new(config).expect("WAL construction must succeed"))
}

/// `append_with_handle` -- the Synchronous-mode append path -- must honor
/// the same bound `append_async` got: a full ring buffer that nobody is
/// draining hands back a diagnosable error instead of parking the writer
/// forever.
#[test]
fn test_append_with_handle_is_bounded_on_a_full_buffer() {
    use std::sync::mpsc;

    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 200);

    let (tx, rx) = mpsc::channel();
    let worker = Arc::clone(&wal);
    // Detached on purpose: while the sync path is unbounded this worker
    // never returns, so the watchdog below is what decides pass/fail.
    thread::spawn(move || {
        // Two slots, four attempts, and nothing ever drains: the third
        // append has nowhere to go.
        for _ in 0..4 {
            if let Err(e) = worker.append_with_handle(test_operation()) {
                let _ = tx.send(Some(e.to_string()));
                return;
            }
        }
        let _ = tx.send(None);
    });

    let outcome = rx.recv_timeout(APPEND_WATCHDOG).expect(
        "append_with_handle never returned: the Synchronous append path still blocks \
             forever on a full, undrained ring buffer (Issue #3798 review round)",
    );
    let message = outcome.expect(
        "every append succeeded against a 2-slot buffer that was never drained -- the \
             bound was not applied at all",
    );
    assert!(
        message.contains("ring buffer full"),
        "the error must name what filled up, got: {message}"
    );
    assert!(
        message.contains("no consumer"),
        "the Synchronous-path error must name the missing consumer (there is no \
             background flusher in this mode), got: {message}"
    );
}

/// Issue #3800: every bounded append path returns the typed timeout, with
/// the stripe, the wait, the batch size, the placed prefix, and the
/// drainer.
#[test]
fn bounded_append_paths_report_typed_backpressure_timeout() {
    use crate::core::error::{WalBackpressureTimeout, WalDrainer};

    const BOUND_MS: u64 = 50;

    fn timeout_of(e: Error) -> WalBackpressureTimeout {
        match e {
            Error::Storage(StorageError::WalBackpressureTimeout(t)) => t,
            other => panic!("expected WalBackpressureTimeout, got: {other:?}"),
        }
    }
    fn check(t: &WalBackpressureTimeout, drainer: WalDrainer, len: usize, placed: usize) {
        assert_eq!(t.drainer, drainer, "{t:?}");
        assert_eq!(t.batch_len, len, "{t:?}");
        assert_eq!(t.entries_placed, placed, "{t:?}");
        assert_eq!(t.ring_capacity, 2, "{t:?}");
        assert_eq!(t.stripe, 0, "{t:?}");
        assert_eq!(t.bound_ms, BOUND_MS, "{t:?}");
        assert!(t.waited_ms >= BOUND_MS, "{t:?}");
        assert!(t.flusher_healthy && t.is_transient(), "{t:?}");
    }
    let ops = |n: usize| -> Vec<WalOperation> { (0..n).map(|_| test_operation()).collect() };

    // Single-entry paths against a full ring: nothing placed.
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, BOUND_MS);
    wal.append_batch(ops(2)).unwrap();
    let t = timeout_of(wal.append_async(test_operation()).unwrap_err());
    check(&t, WalDrainer::BackgroundFlusher, 1, 0);
    let t = timeout_of(wal.append_with_handle(test_operation()).unwrap_err());
    check(&t, WalDrainer::CallingThread, 1, 0);

    // Batch paths: one slot is taken, so a 2-entry batch places 1.
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, BOUND_MS);
    wal.append_async(test_operation()).unwrap();
    let t = timeout_of(wal.append_batch(ops(2)).unwrap_err());
    check(&t, WalDrainer::BackgroundFlusher, 2, 1);

    for drainer in [WalDrainer::BlockedFlusher, WalDrainer::CallingThread] {
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, BOUND_MS);
        wal.append_async(test_operation()).unwrap();
        let result = match drainer {
            WalDrainer::CallingThread => wal.append_batch_with_handles(ops(2)).map(|_| ()),
            _ => wal.append_batch_drained_by(ops(2), drainer).map(|_| ()),
        };
        check(&timeout_of(result.unwrap_err()), drainer, 2, 1);
    }

    // A free background flusher can drain during the append, so a batch
    // larger than the ring waits for it.
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, BOUND_MS);
    let t = timeout_of(wal.append_batch(ops(3)).unwrap_err());
    check(&t, WalDrainer::BackgroundFlusher, 3, 2);
}

/// Issue #3898: `wait_for_room` stops on a closed ring, wakes the drainer before each nap, and returns
/// once a drain frees room.
#[test]
fn wait_for_room_contract() {
    use std::sync::atomic::AtomicUsize;
    let ops = |n: usize| -> Vec<WalOperation> { (0..n).map(|_| test_operation()).collect() };
    let no_wake = || {};

    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 5_000);

    // Full ring: a drainer frees it after some wake-ups.
    wal.append_batch(ops(2)).unwrap();
    let wakes = AtomicUsize::new(0);
    let wake = || {
        if wakes.fetch_add(1, Ordering::Relaxed) == 3 {
            drop(wal.drain_all());
        }
    };
    let mut deadline = wal.append_deadline();
    wal.wait_for_room(2, &mut deadline, &wake)
        .expect("the drain frees room");
    assert!(wakes.load(Ordering::Relaxed) >= 4);

    // Progress restarts the bound: each round frees one more slot, and
    // the whole wait (4 rounds of 60 ms) outlives the 200 ms bound. The
    // 140 ms gap margin absorbs sleep overshoot on slow CI hosts (macOS).
    let dir = tempdir().unwrap();
    let slow = wedged_wal(dir.path(), 4, 200);
    slow.append_batch(ops(4)).unwrap();
    let started = std::time::Instant::now();
    let last = std::cell::Cell::new(started);
    let round = std::cell::Cell::new(0usize);
    let wake = || {
        if last.get().elapsed() >= std::time::Duration::from_millis(60) {
            last.set(std::time::Instant::now());
            round.set(round.get() + 1);
            drop(slow.drain_all());
            // Free slots after this round: 1, 2, 3, then 4.
            if round.get() < 4 {
                slow.append_batch(ops(4 - round.get())).unwrap();
            }
        }
    };
    let mut deadline = slow.append_deadline();
    slow.wait_for_room(4, &mut deadline, &wake)
        .expect("each round is progress, so the bound restarts");
    assert!(started.elapsed() > std::time::Duration::from_millis(200));

    // Closed ring: stop at once.
    wal.append_batch(ops(2)).unwrap();
    wal.stripe(0).unwrap().close();
    let mut deadline = wal.append_deadline();
    let err = wal.wait_for_room(1, &mut deadline, &no_wake).unwrap_err();
    assert!(err.to_string().contains("WAL buffer closed"), "{err}");
}

fn ops(n: usize) -> Vec<WalOperation> {
    (0..n).map(|_| test_operation()).collect()
}

/// Issue #4106: a batch larger than the ring, with a drainer that cannot
/// drain during the append, is placed whole. One drain returns all of it, in
/// LSN order with the ring entries.
#[test]
fn oversized_batch_is_placed_whole_and_drained_with_the_ring() {
    use crate::core::error::WalDrainer;

    for drainer in [WalDrainer::BlockedFlusher, WalDrainer::CallingThread] {
        let dir = tempdir().unwrap();
        // A 60 s bound: a wait for it would hit the watchdog.
        let wal = wedged_wal(dir.path(), 2, 60_000);
        // A full ring does not matter to an oversized batch.
        wal.append_batch(ops(2)).unwrap();
        assert!(wal.has_room_for(3));

        let lsns = match drainer {
            WalDrainer::CallingThread => {
                let (lsns, handles) = wal.append_batch_with_handles(ops(3)).unwrap();
                assert_eq!(handles.len(), 3);
                lsns
            }
            _ => wal.append_batch_drained_by(ops(3), drainer).unwrap(),
        };
        assert_eq!(lsns, [LSN(3), LSN(4), LSN(5)], "{drainer:?}");
        assert_eq!(wal.metrics().total_pending, 5);
        assert_eq!(wal.total_appends(), 5);
        assert!(!wal.has_room_for(3), "the slot holds one batch");

        let drained: Vec<u64> = wal.drain_all().iter().map(|e| e.lsn.0).collect();
        assert_eq!(drained, [1, 2, 3, 4, 5], "{drainer:?}");
        assert!(wal.has_room_for(3), "the drain frees the slot");
        assert!(
            !wal.lsn_gap_is_settled(LSN(1), LSN(6)),
            "placed LSNs are not holes"
        );
    }
}

/// Issue #4106: a batch of exactly the ring size uses the ring. One more
/// entry uses the slot.
#[test]
fn only_a_batch_over_the_ring_capacity_uses_the_slot() {
    use crate::core::error::WalDrainer;
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 60_000);
    wal.append_batch_drained_by(ops(2), WalDrainer::BlockedFlusher)
        .unwrap();
    assert_eq!(wal.stripe(0).unwrap().pending_count(), 2);
    wal.append_batch_drained_by(ops(3), WalDrainer::BlockedFlusher)
        .unwrap();
    assert_eq!(wal.stripe(0).unwrap().pending_count(), 2);
    assert_eq!(wal.metrics().total_pending, 5);
}

/// Issue #4106: the slot holds one batch, so a second one is backpressure.
/// It waits for the bound, places nothing, and its LSNs become a hole.
#[test]
fn second_oversized_batch_times_out_without_a_prefix() {
    use crate::core::error::WalDrainer;
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 50);
    wal.append_batch_drained_by(ops(3), WalDrainer::CallingThread)
        .unwrap();
    match wal
        .append_batch_drained_by(ops(4), WalDrainer::CallingThread)
        .unwrap_err()
    {
        Error::Storage(StorageError::WalBackpressureTimeout(t)) => {
            assert_eq!((t.batch_len, t.entries_placed), (4, 0));
            assert_eq!(t.drainer, WalDrainer::CallingThread);
            assert!(t.waited_ms >= 50);
        }
        other => panic!("expected a backpressure timeout, got: {other:?}"),
    }
    assert!(wal.lsn_gap_is_settled(LSN(4), LSN(8)));
    assert_eq!(wal.drain_all().len(), 3, "only the first batch is there");
    wal.append_batch_drained_by(ops(4), WalDrainer::CallingThread)
        .expect("a retry after a drain succeeds");
}

/// Issue #4106: a drain lets a waiting oversized batch in, and a close stops
/// the wait.
#[test]
fn waiting_oversized_batch_ends_on_a_drain_or_a_close() {
    use crate::core::error::WalDrainer;
    for close in [false, true] {
        let dir = tempdir().unwrap();
        let wal = wedged_wal(dir.path(), 2, 60_000);
        wal.append_batch_drained_by(ops(3), WalDrainer::CallingThread)
            .unwrap();
        std::thread::scope(|s| {
            let waiter = s.spawn(|| wal.append_batch_drained_by(ops(3), WalDrainer::CallingThread));
            std::thread::sleep(std::time::Duration::from_millis(20));
            if close {
                wal.close();
                let err = waiter.join().unwrap().unwrap_err();
                assert!(err.to_string().contains("WAL buffer closed"), "{err}");
            } else {
                assert_eq!(wal.drain_all().len(), 3);
                waiter.join().unwrap().expect("the drain frees the slot");
            }
        });
        assert_eq!(
            wal.drain_all().len(),
            3,
            "a close keeps the accepted batch for the final drain"
        );
    }
}

/// A closed buffer is not backpressure: it keeps the historical
/// `WalError` text (Issue #3800 leaves it unchanged).
#[test]
fn closed_buffer_stays_wal_error() {
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 50);
    for _ in 0..2 {
        wal.append_async(test_operation()).unwrap();
    }
    wal.stripe(0).unwrap().close();
    match wal.append_async(test_operation()).unwrap_err() {
        Error::Storage(StorageError::WalError { reason }) => {
            assert_eq!(reason, "WAL buffer closed");
        }
        other => panic!("expected WalError, got: {other:?}"),
    }
}

/// A batch larger than the ring must not self-deadlock: in Synchronous mode
/// the calling thread is the only drainer, and it does not drain until the
/// batch returns. The batch goes into the oversized slot (Issue #4106), and
/// its handles complete with the drained entries.
#[test]
fn test_append_batch_with_handles_accepts_a_batch_larger_than_the_ring() {
    use std::sync::mpsc;

    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 200);

    let (tx, rx) = mpsc::channel();
    let worker = Arc::clone(&wal);
    thread::spawn(move || {
        let _ = tx.send(worker.append_batch_with_handles(ops(6)));
    });

    let (lsns, handles) = rx
        .recv_timeout(APPEND_WATCHDOG)
        .expect("append_batch_with_handles never returned: it self-deadlocks")
        .expect("a batch larger than the ring must be accepted");
    assert_eq!(lsns.len(), 6);

    for entry in wal.drain_all() {
        entry.notify_completion();
    }
    for handle in handles {
        handle
            .wait_timeout(APPEND_WATCHDOG)
            .expect("each handle completes with its entry");
    }
}

/// The bound detects a STALL, and one stall is armed once no matter how
/// many entries the batch still has to place.
///
/// This is the structural half of what the old wall-clock assertion tried
/// to say. Nothing drains here, so the batch makes no progress at all: the
/// deadline must arm on the first blocked entry and never again, and the
/// call must return after ONE bound rather than after one per entry. The
/// upper bound is watchdog-scale on purpose -- a tight wall-clock ceiling
/// is a starvation flake on a loaded runner, and the arm count is the
/// property, not the clock (Issue #3798 review round 2).
#[test]
fn test_append_batch_arms_one_stall_window_for_the_whole_call() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const BOUND_MS: u64 = 200;

    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, BOUND_MS);

    // Fill the ring first, so entry 0 of the batch already has to wait,
    // and leave it full: no progress is possible for the whole call.
    for _ in 0..2 {
        wal.append_async(test_operation())
            .expect("filling a fresh 2-slot ring must succeed");
    }

    let (tx, rx) = mpsc::channel();
    let worker = Arc::clone(&wal);
    thread::spawn(move || {
        let ops: Vec<WalOperation> = (0..5).map(|_| test_operation()).collect();
        let started = Instant::now();
        let result = worker.append_batch(ops);
        let _ = tx.send((started.elapsed(), result.is_err()));
    });

    let (elapsed, failed) = rx
        .recv_timeout(APPEND_WATCHDOG)
        .expect("append_batch never returned against a ring nobody drains");

    assert!(
        failed,
        "nothing drained the ring, so the batch must report the stall rather than succeed"
    );
    assert_eq!(
        wal.last_batch_deadline_arms(),
        1,
        "a batch that never made progress must arm exactly ONE stall window, not one \
             per entry (Issue #3798 review round 2)"
    );
    assert!(
        elapsed >= Duration::from_millis(BOUND_MS),
        "append_batch gave up after {elapsed:?}, short of its own {BOUND_MS}ms bound"
    );
    assert!(
        elapsed < APPEND_WATCHDOG,
        "append_batch took {elapsed:?}: far past any plausible single stall window"
    );
}

/// A batch that keeps making progress must COMPLETE, however long it takes.
///
/// The bound is a stall detector, not a throughput SLA. Arming it once for
/// the whole call made a large bulk-import batch fail mid-flight against a
/// perfectly healthy, actively draining flusher -- and blame it for being
/// dead. Legacy backpressure completed here; so must this.
#[test]
fn test_append_batch_completes_while_the_drainer_keeps_making_room() {
    let run = slow_drain_batch(SLOW_DRAIN_ENTRIES);

    assert!(
        run.error.is_none(),
        "a {}-entry batch that was drained the whole way through failed anyway: {:?}. \
             The bound is measuring total call time instead of time WITHOUT progress, so a \
             slow bulk import is falsely reported as a dead flusher.",
        SLOW_DRAIN_ENTRIES,
        run.error
    );
    // Without this the harness could drift until the whole call fits
    // inside one window, and the test would pass against a plain
    // total-time bound -- covering nothing.
    assert!(
        run.elapsed > std::time::Duration::from_millis(SLOW_DRAIN_BOUND_MS),
        "the call finished in {:?}, inside its own {SLOW_DRAIN_BOUND_MS}ms bound: the \
             harness no longer exercises a call that outlives the bound",
        run.elapsed
    );
}

/// A batch the bound lets run must not run SILENTLY.
///
/// Keeping the progress-based bound means one call can hold the commit
/// path for many multiples of it against a degraded-but-alive drainer,
/// serializing every other writer while `is_healthy()` answers `true`.
/// That is the accepted tradeoff, so the duty is narration: the call must
/// emit a diagnostic for each stall window it outlives (Issue #3798 review
/// round 3). Asserted through a counter rather than by capturing stderr,
/// which is neither portable nor thread-safe here.
#[test]
fn test_a_slow_but_progressing_batch_narrates_each_stall_window() {
    let run = slow_drain_batch(SLOW_DRAIN_ENTRIES);

    assert!(
        run.error.is_none(),
        "harness precondition: the batch must complete, got {:?}",
        run.error
    );
    assert!(
        run.elapsed > std::time::Duration::from_millis(SLOW_DRAIN_BOUND_MS),
        "harness precondition: the call must outlive one {SLOW_DRAIN_BOUND_MS}ms window, \
             took {:?}",
        run.elapsed
    );
    assert!(
        run.diagnostics >= 1,
        "a batch that held the commit path for {:?} -- past its own \
             {SLOW_DRAIN_BOUND_MS}ms stall window -- emitted no diagnostic at all. A slow \
             drainer would be indistinguishable from a hang.",
        run.elapsed
    );
}

/// Stall bound for the slow-drainer harness.
///
/// 60x the drain interval: the flake this replaces used a 150ms bound
/// against the same 25ms drainer, so a single deschedule longer than six
/// drain rounds on a loaded runner failed the run. At 1500ms the drainer
/// has to lose sixty consecutive rounds before any window is at risk,
/// while `SLOW_DRAIN_ENTRIES` still keeps the whole call well past one
/// window (Issue #3798 review round 3).
const SLOW_DRAIN_BOUND_MS: u64 = 1500;
/// How often the harness drainer frees the ring.
const SLOW_DRAIN_EVERY: std::time::Duration = std::time::Duration::from_millis(25);
/// 200 entries through a 2-slot ring is ~100 drain rounds at ~25ms each
/// (~2.5s), so the CALL comfortably outlives the 1500ms bound while no
/// single STALL exceeds ~25ms.
const SLOW_DRAIN_ENTRIES: usize = 200;

/// What one slow-but-drained `append_batch` call did.
struct SlowDrainRun {
    error: Option<String>,
    elapsed: std::time::Duration,
    diagnostics: u64,
}

/// Run `entries` through a 2-slot ring that a background thread drains
/// every [`SLOW_DRAIN_EVERY`], i.e. a drainer that is alive and making
/// room but far slower than the writer.
///
/// The append runs on a detached worker behind a `recv_timeout`: the
/// property under test is "does this call ever return?", so joining it
/// would hang the suite instead of failing it. The watchdog is sized off
/// the expected duration with a wide multiplier rather than off
/// `APPEND_WATCHDOG`, which is far too tight for a deliberately slow run.
fn slow_drain_batch(entries: usize) -> SlowDrainRun {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::time::Instant;

    let expected = SLOW_DRAIN_EVERY * ((entries / 2) as u32);
    let watchdog = expected * 20;

    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, SLOW_DRAIN_BOUND_MS);

    let stop = Arc::new(AtomicBool::new(false));
    let drainer = Arc::clone(&wal);
    let drainer_stop = Arc::clone(&stop);
    let drain_thread = thread::spawn(move || {
        while !drainer_stop.load(Ordering::Relaxed) {
            thread::sleep(SLOW_DRAIN_EVERY);
            drop(drainer.drain_all());
        }
    });

    let (tx, rx) = mpsc::channel();
    let worker = Arc::clone(&wal);
    thread::spawn(move || {
        let ops: Vec<WalOperation> = (0..entries).map(|_| test_operation()).collect();
        let started = Instant::now();
        let error = worker.append_batch(ops).err().map(|e| e.to_string());
        let _ = tx.send((error, started.elapsed()));
    });

    let (error, elapsed) = rx
        .recv_timeout(watchdog)
        .expect("append_batch never returned against a slow but healthy drainer");
    stop.store(true, Ordering::Relaxed);
    let _ = drain_thread.join();

    SlowDrainRun {
        error,
        elapsed,
        diagnostics: wal.slow_batch_diagnostics(),
    }
}
/// In `Synchronous` mode there is NO background flusher, yet the real
/// write-transaction path appends through `append_batch_async`.
///
/// Hard-coding the flusher attribution there sends an operator to
/// `is_healthy()`, which that mode reports as `true` by construction (no
/// flush thread means no heartbeat that could ever go stale) -- a dead end
/// dressed up as a lead.
#[test]
fn test_synchronous_mode_async_append_blames_the_caller_not_a_flusher() {
    use crate::storage::wal::concurrent_system::{ConcurrentWalSystem, ConcurrentWalSystemConfig};
    use crate::storage::wal::durability::DurabilityMode;
    use std::sync::mpsc;

    let dir = tempdir().unwrap();
    let mut config = ConcurrentWalSystemConfig::new(dir.path())
        .with_durability_mode(DurabilityMode::Synchronous)
        .with_num_stripes(1)
        .with_max_append_block_ms(200);
    config.stripe_capacity = 2;

    let system = Arc::new(ConcurrentWalSystem::new(config).expect("system construction"));

    let (tx, rx) = mpsc::channel();
    let worker = Arc::clone(&system);
    // Detached behind a watchdog: the property is "does this ever answer?".
    thread::spawn(move || {
        // The first batch fills the 2-slot ring. Synchronous mode drains
        // only in `commit()`, so the second batch finds the ring full.
        let ops = || -> Vec<WalOperation> { (0..2).map(|_| test_operation()).collect() };
        let first = worker.append_batch_async(ops());
        let second = worker.append_batch_async(ops());
        let _ = tx.send(match (first, second) {
            (Ok(_), Err(e)) => e.to_string(),
            _ => String::new(),
        });
    });

    let message = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("append_batch_async never returned on a full, undrained ring");
    assert!(
        !message.is_empty(),
        "the second batch found a full ring that nothing drains, yet it succeeded"
    );
    assert!(
        message.contains("no consumer is draining the buffer"),
        "Synchronous mode has no flusher, so the async append must name the calling \
             thread as the drainer, got: {message}"
    );
    assert!(
        !message.contains("background flusher"),
        "the message blames a background flusher this durability mode never starts, \
             and points at is_healthy(), which is constitutionally true here: {message}"
    );
}
