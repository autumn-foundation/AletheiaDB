use super::tests::{test_operation, wedged_wal};
use super::*;
use crate::GLOBAL_INTERNER;
use crate::core::id::NodeId;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;
use crate::storage::wal::entry::MAX_WAL_ENTRY_SIZE;
use std::sync::Arc;
use std::thread;
use tempfile::tempdir;

/// 🎯 Target: MAX_WAL_ENTRY_SIZE boundary check
/// 💣 Risk: Off-by-one errors (e.g. `>` becoming `>=`) could reject valid max-size entries.
/// 🧪 Strategy: Construct an entry exactly at the size limit.
/// 🔬 Verification: Ensure append succeeds.
#[test]
fn test_append_entry_exactly_max_size_succeeds() {
    let dir = tempdir().unwrap();
    // Increase segment size to accommodate large entry
    let config = ConcurrentWalConfig::new(dir.path()).with_segment_size(MAX_WAL_ENTRY_SIZE * 2);
    let wal = ConcurrentWal::new(config).unwrap();

    // Calculate size needed for payload
    // CreateNode overhead:
    // Fixed: 24 bytes (LSN + Time + Checksum)
    // Variable: 1 (op) + 8 (node_id) + 8 (version_id, #4143) + 8 (label [len:4]["Test":4], #3506)
    //           + 12 (time) = 37 bytes
    // PropertyMap overhead:
    // 4 (count) + 4 (key_len) + key_bytes + 1 (tag_string) + 4 (val_len) + val_bytes

    // Let's use a key "k" (1 byte)
    // Overhead = 24 + 37 + 4 + 4 + 1 + 1 + 4 + 1 (provenance presence byte) = 76 bytes
    // Total = 76 + val_bytes
    // Target = MAX_WAL_ENTRY_SIZE
    // val_bytes = MAX_WAL_ENTRY_SIZE - 76

    let overhead = 76;
    let target_val_len = MAX_WAL_ENTRY_SIZE - overhead;

    // Create a string of target length
    // We use repeat to create it efficiently
    let big_string = "x".repeat(target_val_len);

    let properties = PropertyMapBuilder::new().insert("k", big_string).build();

    let op = WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(1).unwrap(),
        label: GLOBAL_INTERNER.intern("Test").unwrap(),
        properties,
        valid_from: time::now(),
        provenance: None,
    };

    // Verify our math was correct
    let estimated = crate::storage::wal::estimate_entry_capacity(&op);
    assert_eq!(
        estimated, MAX_WAL_ENTRY_SIZE,
        "Entry size calculation incorrect"
    );

    // Attempt append - should succeed
    let result = wal.append_async(op);
    assert!(
        result.is_ok(),
        "Failed to append entry of exactly MAX_WAL_ENTRY_SIZE: {:?}",
        result.err()
    );
}

/// 🎯 Target: MAX_WAL_ENTRY_SIZE boundary check
/// 💣 Risk: Missing check or loose check (e.g. removing check entirely) allows DoS.
/// 🧪 Strategy: Construct an entry 1 byte over the limit.
/// 🔬 Verification: Ensure append fails with CapacityExceeded.
#[test]
fn test_append_entry_exceeding_max_size_fails() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path()).with_segment_size(MAX_WAL_ENTRY_SIZE * 2);
    let wal = ConcurrentWal::new(config).unwrap();

    // Use same calculation as above but +1 byte
    let overhead = 76;
    let target_val_len = MAX_WAL_ENTRY_SIZE - overhead + 1;

    let big_string = "x".repeat(target_val_len);

    let properties = PropertyMapBuilder::new().insert("k", big_string).build();

    let op = WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(1).unwrap(),
        label: GLOBAL_INTERNER.intern("Test").unwrap(),
        properties,
        valid_from: time::now(),
        provenance: None,
    };

    // Verify size
    let estimated = crate::storage::wal::estimate_entry_capacity(&op);
    assert_eq!(
        estimated,
        MAX_WAL_ENTRY_SIZE + 1,
        "Entry size calculation incorrect"
    );

    // Attempt append - should fail
    let result = wal.append_async(op);
    assert!(result.is_err(), "Should have rejected oversized entry");

    match result {
        Err(Error::Storage(StorageError::CapacityExceeded { current, limit, .. })) => {
            assert_eq!(current, MAX_WAL_ENTRY_SIZE + 1);
            assert_eq!(limit, MAX_WAL_ENTRY_SIZE);
        }
        _ => panic!("Expected CapacityExceeded error, got {result:?}"),
    }
}

// ── Issue #3897: a failed append leaves a settled LSN hole ─────────────

fn oversized_operation() -> WalOperation {
    let properties = PropertyMapBuilder::new()
        .insert("k", "x".repeat(MAX_WAL_ENTRY_SIZE))
        .build();
    WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(1).unwrap(),
        label: GLOBAL_INTERNER.intern("Test").unwrap(),
        properties,
        valid_from: time::now(),
        provenance: None,
    }
}

/// A timed-out batch: the placed prefix is not a hole, the tail is.
#[test]
fn timed_out_batch_tail_is_a_settled_hole() {
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 50);
    wal.append_async(test_operation()).unwrap(); // LSN 1
    let err = wal
        .append_batch(vec![test_operation(), test_operation(), test_operation()])
        .unwrap_err(); // LSNs 2..=4; 2 is placed
    assert!(
        matches!(err, Error::Storage(StorageError::WalBackpressureTimeout(_))),
        "{err:?}"
    );
    assert!(!wal.lsn_gap_is_settled(LSN(1), LSN(2)), "LSN 1 is placed");
    assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)), "LSN 2 is placed");
    assert!(wal.lsn_gap_is_settled(LSN(3), LSN(5)));
    assert!(!wal.lsn_gap_is_settled(LSN(3), LSN(6)), "LSN 5 is free");
}

/// The handle-returning batch path records its tail too.
#[test]
fn timed_out_handle_batch_tail_is_a_settled_hole() {
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 50);
    wal.append_async(test_operation()).unwrap(); // LSN 1
    assert!(
        wal.append_batch_with_handles(vec![test_operation(), test_operation()])
            .is_err()
    ); // LSN 2 placed, 3 not
    assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)));
    assert!(wal.lsn_gap_is_settled(LSN(3), LSN(4)));
}

/// Single-entry timeouts: `append_async` and `append_with_handle`.
#[test]
fn timed_out_single_appends_are_settled_holes() {
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 50);
    wal.append_batch(vec![test_operation(), test_operation()])
        .unwrap(); // LSNs 1, 2 fill the ring
    assert!(wal.append_async(test_operation()).is_err()); // LSN 3
    assert!(wal.append_with_handle(test_operation()).is_err()); // LSN 4
    assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)));
    assert!(wal.lsn_gap_is_settled(LSN(3), LSN(5)));
}

/// A failure after allocation with nothing placed makes the whole band a
/// hole.
#[test]
fn timed_out_batch_with_nothing_placed_is_a_whole_hole() {
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 50);
    wal.append_batch(vec![test_operation(), test_operation()])
        .unwrap(); // LSNs 1, 2 fill the ring
    assert!(
        wal.append_batch(vec![test_operation(), test_operation()])
            .is_err()
    ); // LSNs 3, 4
    assert!(wal.lsn_gap_is_settled(LSN(3), LSN(5)));
    assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)));
}

/// An oversized entry fails its size check before allocation: it takes no
/// LSN and leaves no hole, on each append path.
#[test]
fn oversized_entry_takes_no_lsn() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalConfig::new(dir.path()).with_segment_size(MAX_WAL_ENTRY_SIZE * 2);
    let wal = ConcurrentWal::new(config).unwrap();
    wal.append_async(test_operation()).unwrap(); // LSN 1
    assert!(
        wal.append_batch(vec![test_operation(), oversized_operation()])
            .is_err()
    );
    assert!(wal.append_async(oversized_operation()).is_err());
    assert!(wal.append_with_handle(oversized_operation()).is_err());
    assert!(wal.append_sync(oversized_operation()).is_err());
    assert!(
        wal.append_batch_with_handles(vec![oversized_operation()])
            .is_err()
    );
    assert_eq!(wal.current_lsn(), LSN(2), "no LSN was taken");
    assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)));
}

/// A refused batch (fail-fast, before allocation) leaves no hole, and a
/// successful append leaves none.
#[test]
fn successful_and_refused_appends_leave_no_hole() {
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 50);
    wal.append_batch(vec![test_operation()]).unwrap(); // LSN 1
    assert!(
        wal.append_batch_with_handles(vec![test_operation(); 3])
            .is_err()
    ); // refused, no LSN
    assert!(!wal.lsn_gap_is_settled(LSN(1), LSN(2)));
    assert!(!wal.lsn_gap_is_settled(LSN(2), LSN(3)));
    assert_eq!(wal.current_lsn(), LSN(2));
}

/// A seeded start LSN settles nothing: after a promotion or a truncation,
/// the LSNs below it are history that this WAL does not hold.
#[test]
fn set_next_lsn_settles_no_lower_lsn() {
    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 50);
    wal.set_next_lsn(LSN(100));
    wal.append_async(test_operation()).unwrap(); // LSN 100
    assert!(!wal.lsn_gap_is_settled(LSN(10), LSN(100)));
}

/// Holes persist in the WAL directory. A restart trusts those below the
/// new seed.
#[test]
fn holes_survive_a_wal_restart() {
    let dir = tempdir().unwrap();
    {
        let wal = wedged_wal(dir.path(), 2, 50);
        wal.append_batch(vec![test_operation(), test_operation()])
            .unwrap(); // LSNs 1, 2
        assert!(wal.append_async(test_operation()).is_err()); // LSN 3
    }
    let wal = wedged_wal(dir.path(), 2, 50);
    wal.set_next_lsn(LSN(10));
    wal.seal_lsn_holes();
    assert!(wal.lsn_gap_is_settled(LSN(3), LSN(4)));
    assert!(!wal.lsn_gap_is_settled(LSN(4), LSN(10)));
}

/// 🎯 Target: Thread-local stripe affinity caching.
/// 💣 Risk: Cached stripe indices from a large WAL (e.g. 32 stripes) can be out of bounds
///          when reused by a thread accessing a small WAL (e.g. 4 stripes).
/// 🧪 Strategy: Spawn threads, force access to large WAL, then small WAL.
/// 🔬 Verification: Ensure no panic.
#[test]
fn test_thread_local_switching_between_sizes() {
    use std::thread;

    // Run multiple threads to ensure we hit a case where hash % 32 > 3
    let handles: Vec<_> = (0..10)
        .map(|_| {
            thread::spawn(|| {
                // 1. Large WAL (32 stripes)
                let dir_large = tempdir().unwrap();
                let config_large = ConcurrentWalConfig::new(dir_large.path()).with_num_stripes(32);
                let wal_large = ConcurrentWal::new(config_large).unwrap();

                let op = WalOperation::CreateNode {
                    version_id: None,
                    node_id: NodeId::new(1).unwrap(),
                    label: GLOBAL_INTERNER.intern("Test").unwrap(),
                    properties: PropertyMapBuilder::new().build(),
                    valid_from: time::now(),
                    provenance: None,
                };

                // This populates the thread-local cache with an index in [0, 31]
                wal_large.append_async(op.clone()).unwrap();

                // 2. Small WAL (4 stripes)
                let dir_small = tempdir().unwrap();
                let config_small = ConcurrentWalConfig::new(dir_small.path()).with_num_stripes(4);
                let wal_small = ConcurrentWal::new(config_small).unwrap();

                // This should reuse the cached index. If index > 3, it will panic
                // unless the implementation correctly re-checks or uses a hash.
                wal_small.append_async(op).unwrap();
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }
}

/// Issue #3801: `shutdown_graceful` must not deadlock on a wedged appender.
///
/// A writer parked in a blocking append (unbounded when
/// `max_append_block_ms == 0`) used to deadlock shutdown: the spinner
/// waited for the appender, the appender waited for buffer space or close,
/// and close never came because it ran after the spin. Now buffers close
/// first (the appender exits via the `Closed` path) and the wait has a
/// deadline.
///
/// Deterministic: the appender is wedged on a 2-slot buffer that is never
/// drained; the only way shutdown completes is via the close-first path.
#[test]
fn test_shutdown_graceful_unblocks_wedged_appender() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let dir = tempdir().unwrap();
    // 2-slot buffer, unbounded append: the third append parks forever
    // unless the buffers are closed.
    let wal = wedged_wal(dir.path(), 2, 0);

    // Fill the buffer.
    wal.append_batch(vec![test_operation(), test_operation()])
        .expect("initial fill succeeds");

    // Wedge an appender: it blocks on the full buffer.
    let (tx, rx) = mpsc::channel();
    let worker = Arc::clone(&wal);
    thread::spawn(move || {
        let result = worker.append_batch(vec![test_operation()]);
        let _ = tx.send(result.is_err());
    });

    // Give the worker time to park in the append.
    thread::sleep(Duration::from_millis(100));

    // Shutdown must complete within the bound, not hang forever.
    let start = Instant::now();
    let outcome = wal.shutdown_graceful();
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "shutdown_graceful deadlocked on a wedged appender (took {elapsed:?})"
    );
    assert_eq!(
        outcome,
        ShutdownOutcome::Completed,
        "the close should have unblocked the appender via the Closed path"
    );

    // The wedged appender must have exited with an error (via Closed).
    assert!(
        rx.recv_timeout(Duration::from_secs(1))
            .expect("appender thread alive"),
        "the wedged appender should have been unblocked by the close"
    );
}

/// Issue #3801 follow-up: closing the buffers must not cut a batch that a
/// healthy drainer is still making room for.
///
/// A 4-entry batch on a 2-slot buffer only completes as the drainer frees
/// slots. Shutdown is requested while the batch is still mid-flight; the
/// progress-aware drain must let it finish rather than close the buffers
/// under it and leave a partial prefix behind.
#[test]
fn test_shutdown_graceful_lets_progressing_batch_finish() {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 0);

    let running = Arc::new(AtomicBool::new(true));
    let drained = Arc::new(std::sync::Mutex::new(0usize));
    let drainer = {
        let wal = Arc::clone(&wal);
        let running = Arc::clone(&running);
        let drained = Arc::clone(&drained);
        thread::spawn(move || {
            while running.load(Ordering::SeqCst) {
                *drained.lock().unwrap() += wal.drain_all().len();
                // Slow drainer: the batch needs several rounds to finish.
                thread::sleep(Duration::from_millis(100));
            }
            *drained.lock().unwrap() += wal.drain_all().len();
        })
    };

    let writer = {
        let wal = Arc::clone(&wal);
        thread::spawn(move || wal.append_batch((0..4).map(|_| test_operation()).collect()))
    };

    // Wait until the batch is in flight but cannot yet have finished.
    while wal.total_appends() == 0 {
        thread::yield_now();
    }
    let outcome = wal.shutdown_graceful();

    running.store(false, Ordering::SeqCst);
    drainer.join().unwrap();
    let result = writer.join().unwrap();

    assert_eq!(outcome, ShutdownOutcome::Completed);
    assert!(
        result.is_ok(),
        "a batch the drainer was making room for must not be cut by shutdown: {result:?}"
    );
    assert_eq!(*drained.lock().unwrap(), 4, "expected the full batch");
}

/// The progress-aware drain only waits while batches are in flight: an
/// idle WAL must shut down immediately rather than sit out the
/// no-progress grace window (1 s with an unbounded `max_append_block_ms`).
#[test]
fn test_shutdown_graceful_idle_returns_without_waiting_out_grace() {
    use std::time::{Duration, Instant};

    let dir = tempdir().unwrap();
    let wal = wedged_wal(dir.path(), 2, 0);
    wal.append_batch(vec![test_operation()])
        .expect("append on an open WAL succeeds");

    let start = Instant::now();
    let outcome = wal.shutdown_graceful();
    let elapsed = start.elapsed();

    assert_eq!(outcome, ShutdownOutcome::Completed);
    assert!(
        elapsed < Duration::from_millis(500),
        "idle shutdown waited out the grace window (took {elapsed:?})"
    );
}
