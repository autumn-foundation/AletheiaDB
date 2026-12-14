use super::*;
use std::sync::atomic::AtomicUsize;
use std::thread;

#[test]
fn test_completion_notifier_success() {
    let notifier = CompletionNotifier::new();
    assert!(!notifier.is_complete());

    notifier.notify_success();
    assert!(notifier.is_complete());

    // Wait should return immediately
    assert!(notifier.wait().is_ok());
}

#[test]
fn test_backpressure_config_equal_spins() {
    let config = BackpressureConfig {
        initial_spins: 10,
        max_spins: 10, // Equal is valid
        base_sleep_us: 1,
        max_sleep_us: 10,
    };
    // Should not panic
    let _ = WalRingBuffer::with_config(1024, config);
}

#[test]
fn test_completion_notifier_error() {
    let notifier = CompletionNotifier::new();

    notifier.notify_error("test error");
    assert!(notifier.is_complete());

    let result = notifier.wait();
    assert!(result.is_err());
    assert_eq!(result.unwrap_err(), "test error");
}

#[test]
fn test_completion_handle_wait() {
    let notifier = Arc::new(CompletionNotifier::new());
    let handle = CompletionHandle(Arc::clone(&notifier));

    // Spawn thread to notify after a short delay
    let notifier_clone = Arc::clone(&notifier);
    let t = thread::spawn(move || {
        thread::sleep(std::time::Duration::from_millis(10));
        notifier_clone.notify_success();
    });

    // Wait should block until notified
    assert!(handle.wait().is_ok());
    t.join().unwrap();
}

#[test]
fn test_ring_buffer_capacity_rounding() {
    let buf = WalRingBuffer::new(100);
    // Should round up to 128 (next power of 2)
    assert_eq!(buf.capacity(), 128);

    let buf = WalRingBuffer::new(64);
    assert_eq!(buf.capacity(), 64);

    let buf = WalRingBuffer::new(1);
    assert_eq!(buf.capacity(), 1);
}

#[test]
fn test_ring_buffer_single_thread() {
    let buf = WalRingBuffer::new(16);

    // Append some entries
    for i in 0..10 {
        let entry = PendingEntry::new_async(LSN(i), vec![i as u8]);
        assert!(buf.try_append(entry).is_ok());
    }

    assert_eq!(buf.len_approx(), 10);

    // Drain entries
    let entries = buf.drain();
    assert_eq!(entries.len(), 10);

    for (i, entry) in entries.iter().enumerate() {
        assert_eq!(entry.lsn, LSN(i as u64));
        assert_eq!(entry.data, vec![i as u8]);
    }

    assert!(buf.is_empty_approx());
}

#[test]
fn test_ring_buffer_full() {
    let buf = WalRingBuffer::new(4);

    // Fill the buffer
    for i in 0..4 {
        let entry = PendingEntry::new_async(LSN(i), vec![]);
        assert!(buf.try_append(entry).is_ok());
    }

    // Next append should fail
    let entry = PendingEntry::new_async(LSN(4), vec![]);
    assert!(buf.try_append(entry).is_err());
}

#[test]
fn test_ring_buffer_closed() {
    let buf = WalRingBuffer::new(16);

    buf.close();
    assert!(buf.is_closed());

    let entry = PendingEntry::new_async(LSN(0), vec![]);
    assert!(buf.try_append(entry).is_err());
}

#[test]
fn test_ring_buffer_drain_empty() {
    let buf = WalRingBuffer::new(16);

    let entries = buf.drain();
    assert!(entries.is_empty());
}

#[test]
fn test_ring_buffer_concurrent_producers() {
    let buf = Arc::new(WalRingBuffer::new(1024));
    let num_threads = 8;
    let entries_per_thread = 100;
    let total_appended = Arc::new(AtomicUsize::new(0));

    let handles: Vec<_> = (0..num_threads)
        .map(|thread_id| {
            let buf = Arc::clone(&buf);
            let total = Arc::clone(&total_appended);

            thread::spawn(move || {
                for i in 0..entries_per_thread {
                    let lsn = LSN((thread_id * entries_per_thread + i) as u64);
                    let entry = PendingEntry::new_async(lsn, vec![thread_id as u8, i as u8]);

                    // Use blocking append to handle potential full buffer
                    if buf.append_blocking(entry).is_ok() {
                        total.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        })
        .collect();

    // Wait for all producers
    for h in handles {
        h.join().unwrap();
    }

    // Drain and verify
    let entries = buf.drain();
    let total = total_appended.load(Ordering::Relaxed);

    assert_eq!(entries.len(), total);
    assert_eq!(total, num_threads * entries_per_thread);
}

#[test]
fn test_pending_entry_sync_mode() {
    let (entry, handle) = PendingEntry::new_sync(LSN(42), vec![1, 2, 3]);

    assert_eq!(entry.lsn, LSN(42));
    assert_eq!(entry.data, vec![1, 2, 3]);
    assert!(entry.completion.is_some());
    assert!(!handle.is_complete());

    entry.notify_completion();
    assert!(handle.is_complete());
}

#[test]
fn test_ring_buffer_slot_reuse() {
    // Note: This tests SLOT reuse (cycling through buffer slots), NOT position
    // counter wraparound (u64 overflow). See module docs for position overflow
    // limitations.
    let buf = WalRingBuffer::new(4);

    // First cycle - fill and drain
    for i in 0..4 {
        let entry = PendingEntry::new_async(LSN(i), vec![i as u8]);
        assert!(buf.try_append(entry).is_ok());
    }
    let entries = buf.drain();
    assert_eq!(entries.len(), 4);

    // Second cycle - should reuse slots
    for i in 4..8 {
        let entry = PendingEntry::new_async(LSN(i), vec![i as u8]);
        assert!(buf.try_append(entry).is_ok());
    }
    let entries = buf.drain();
    assert_eq!(entries.len(), 4);

    for (i, entry) in entries.iter().enumerate() {
        assert_eq!(entry.lsn, LSN((i + 4) as u64));
    }
}

#[test]
fn test_ring_buffer_many_cycles() {
    // Test extensive slot reuse to verify sequence number progression is correct
    // over many cycles. This doesn't test u64 position overflow (which would
    // require 2^64 operations), but validates the sequence logic works for
    // realistic long-running scenarios.
    let buf = WalRingBuffer::new(4);

    // Run 1000 cycles (4000 operations total)
    for cycle in 0..1000u64 {
        for i in 0..4 {
            let lsn = LSN(cycle * 4 + i);
            let entry = PendingEntry::new_async(lsn, vec![(lsn.0 % 256) as u8]);
            assert!(
                buf.try_append(entry).is_ok(),
                "Failed at cycle {}, entry {}",
                cycle,
                i
            );
        }

        let entries = buf.drain();
        assert_eq!(entries.len(), 4, "Drain failed at cycle {}", cycle);

        // Verify LSNs are correct
        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(
                entry.lsn,
                LSN(cycle * 4 + i as u64),
                "Wrong LSN at cycle {}, entry {}",
                cycle,
                i
            );
        }
    }
}

#[test]
fn test_ring_buffer_interleaved_append_drain() {
    let buf = WalRingBuffer::new(8);

    // Interleave appends and drains
    for cycle in 0..10 {
        for i in 0..3 {
            let lsn = LSN((cycle * 3 + i) as u64);
            let entry = PendingEntry::new_async(lsn, vec![]);
            assert!(buf.try_append(entry).is_ok());
        }

        let entries = buf.drain();
        assert_eq!(entries.len(), 3);
    }
}

#[test]
fn test_backpressure_config_default() {
    let config = BackpressureConfig::default();
    assert_eq!(config.initial_spins, 10);
    assert_eq!(config.max_spins, 1000);
    assert_eq!(config.base_sleep_us, 1);
    assert_eq!(config.max_sleep_us, 1000);
}

#[test]
fn test_backpressure_config_presets() {
    let low_latency = BackpressureConfig::low_latency();
    assert!(low_latency.initial_spins > BackpressureConfig::default().initial_spins);
    assert!(low_latency.max_sleep_us < BackpressureConfig::default().max_sleep_us);

    let high_throughput = BackpressureConfig::high_throughput();
    assert!(high_throughput.initial_spins < BackpressureConfig::default().initial_spins);
    assert!(high_throughput.max_sleep_us > BackpressureConfig::default().max_sleep_us);
}

#[test]
fn test_ring_buffer_with_custom_backpressure() {
    let config = BackpressureConfig {
        initial_spins: 5,
        max_spins: 50,
        base_sleep_us: 10,
        max_sleep_us: 100,
    };
    let buf = WalRingBuffer::with_config(4, config);

    // Should work normally
    let entry = PendingEntry::new_async(LSN(1), vec![1, 2, 3]);
    assert!(buf.try_append(entry).is_ok());

    let entries = buf.drain();
    assert_eq!(entries.len(), 1);
}

#[test]
fn test_backpressure_exponential_spin() {
    // Create a buffer with very low spin limits to test backoff kicks in quickly
    let config = BackpressureConfig {
        initial_spins: 2,
        max_spins: 8, // 2 -> 4 -> 8 (3 rounds)
        base_sleep_us: 0,
        max_sleep_us: 0,
    };
    let buf = WalRingBuffer::with_config(2, config);

    // Fill the buffer
    buf.try_append(PendingEntry::new_async(LSN(1), vec![]))
        .unwrap();
    buf.try_append(PendingEntry::new_async(LSN(2), vec![]))
        .unwrap();

    // Next append should fail after exponential backoff
    let result = buf.try_append(PendingEntry::new_async(LSN(3), vec![]));
    assert!(result.is_err());
}

#[test]
fn test_concurrent_append_and_drain() {
    use std::sync::{Barrier, atomic::AtomicBool};

    // Setup: Small buffer to force contention and wraps
    let buf = Arc::new(WalRingBuffer::new(16));
    let num_producers = 4;
    let items_per_producer = 1000;
    let total_items = num_producers * items_per_producer;

    let barrier = Arc::new(Barrier::new(num_producers + 1));
    let producers_done = Arc::new(AtomicBool::new(false));

    let mut handles = Vec::new();

    // Spawn producers
    for p in 0..num_producers {
        let buf = Arc::clone(&buf);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for i in 0..items_per_producer {
                let val = (p * items_per_producer + i) as u64;
                let entry = PendingEntry::new_async(LSN(val), val.to_le_bytes().to_vec());
                buf.append_blocking(entry).unwrap();
            }
        }));
    }

    // Spawn consumer
    let buf_clone = Arc::clone(&buf);
    let barrier_clone = Arc::clone(&barrier);
    let done_flag = Arc::clone(&producers_done);

    let consumer_handle = thread::spawn(move || {
        let mut drained_count = 0;
        let mut checksum = 0u64;

        barrier_clone.wait();

        while drained_count < total_items {
            let entries = buf_clone.drain();
            if entries.is_empty() {
                // Check if producers are done when buffer is empty to avoid infinite loop
                // if for some reason we missed items (though logic below expects total_items)
                // This usage of done_flag is effectively just a liveness check/safety valve in this loop
                if done_flag.load(Ordering::Acquire) && drained_count < total_items {
                    // In a real test we expect to get everything, so just yield.
                    // But we use the flag to silence the unused variable warning
                    // and logically it makes sense to check if we should stop.
                }
                thread::yield_now();
                continue;
            }

            for entry in entries {
                drained_count += 1;
                // Verify data integrity
                // Access data by reference since Drop implementation prevents moving fields
                let val = u64::from_le_bytes(entry.data.as_slice().try_into().unwrap());
                checksum = checksum.wrapping_add(val);
            }
        }
        (drained_count, checksum)
    });

    // Wait for producers
    for h in handles {
        h.join().unwrap();
    }
    producers_done.store(true, Ordering::Release);

    // Wait for consumer
    let (drained, checksum) = consumer_handle.join().unwrap();

    assert_eq!(drained, total_items);

    // Calculate expected checksum
    let expected_checksum = (0..total_items as u64).fold(0u64, |sum, i| sum.wrapping_add(i));
    assert_eq!(checksum, expected_checksum);
}

#[test]
fn test_drop_safety() {
    let buf = WalRingBuffer::new(16);
    // Fill partially
    for i in 0..5 {
        buf.try_append(PendingEntry::new_async(LSN(i as u64), vec![]))
            .unwrap();
    }
    assert_eq!(buf.len_approx(), 5);
    // Drop should not panic
    drop(buf);
}

#[test]
fn test_completion_notifier_multiple_waiters() {
    let notifier = Arc::new(CompletionNotifier::new());
    let handle = CompletionHandle(Arc::clone(&notifier));
    let num_waiters = 10;
    let mut handles = Vec::new();

    for _ in 0..num_waiters {
        let h = handle.clone();
        handles.push(thread::spawn(move || {
            h.wait().unwrap();
        }));
    }

    // Wait a bit to ensure they are all blocked
    thread::sleep(std::time::Duration::from_millis(10));

    // Notify
    notifier.notify_success();

    // Join all
    for h in handles {
        h.join().unwrap();
    }
}

#[test]
fn test_ring_buffer_getters() {
    let buf = WalRingBuffer::new(1024);
    assert_eq!(buf.capacity(), 1024);
    assert!(!buf.is_closed());
    buf.close();
    assert!(buf.is_closed());
}

#[cfg(test)]
impl WalRingBuffer {
    /// Helper to inject wraparound state for testing.
    ///
    /// This method is only available in test builds and allows tests to
    /// set up specific wraparound scenarios by directly manipulating the
    /// internal write/read positions and slot sequences.
    ///
    /// Needs `&mut self`, so no other thread can access the buffer. It uses
    /// `Ordering::Relaxed` and clears all slot entries.
    pub fn set_state_for_wraparound_test(&mut self, write_pos: u64, read_pos: u64) {
        // Set positions
        self.write_pos.store(write_pos, Ordering::Relaxed);
        self.read_pos.store(read_pos, Ordering::Relaxed);

        // Initialize slots to represent an empty buffer at this position.
        // For an empty buffer, each slot should be available for writing when
        // the write position reaches it.
        //
        // Key insight: For position P, slot[P % capacity] needs sequence == P
        // to be available for writing.
        //
        // We initialize the next `capacity` positions starting from write_pos,
        // ensuring proper handling of wraparound (e.g., u64::MAX -> 0).
        for i in 0..self.capacity {
            // Calculate the position that will write to this slot next
            let slot_pos = write_pos.wrapping_add(i as u64);

            // Determine which slot index this position maps to
            let slot_idx = (slot_pos % self.capacity as u64) as usize;

            // Make slot available for writing at its position
            self.slots[slot_idx]
                .sequence
                .store(slot_pos, Ordering::Relaxed);

            // Clear entries
            // SAFETY: `&mut self` gives exclusive access. No producer or
            // consumer can touch the slot during the reset.
            unsafe {
                *self.slots[slot_idx].entry.get() = None;
            }
        }
    }
}

#[test]
fn test_wraparound_append_no_panic() {
    // Test that appending near u64::MAX doesn't panic due to integer overflow
    let mut buf = WalRingBuffer::new(4);

    // Set write position to be just before u64::MAX
    let start_pos = u64::MAX - 2;
    buf.set_state_for_wraparound_test(start_pos, start_pos);

    // Appending should succeed and wrap around without panicking
    for i in 0..4 {
        let lsn = LSN(i);
        let entry = PendingEntry::new_async(lsn, vec![]);
        buf.try_append(entry)
            .expect("Append should not panic near wraparound");
    }

    // Verify write position has wrapped
    let expected_pos = start_pos.wrapping_add(4);
    assert_eq!(buf.write_pos.load(Ordering::Relaxed), expected_pos);
}

#[test]
fn test_wraparound_drain_no_panic() {
    // Test that drain uses wrapping_add (no panic in debug mode)
    let mut buf = WalRingBuffer::new(4);

    // Set read position to be just before u64::MAX
    let start_pos = u64::MAX - 2;
    buf.set_state_for_wraparound_test(start_pos, start_pos);

    // Fill the buffer
    for i in 0..4 {
        let lsn = LSN(i);
        let entry = PendingEntry::new_async(lsn, vec![]);
        buf.try_append(entry).expect("Should append");
    }

    // Draining should succeed and wrap around without panicking
    let entries = buf.drain();
    assert_eq!(entries.len(), 4, "Should drain all entries near wraparound");

    // Verify read position has wrapped
    let expected_pos = start_pos.wrapping_add(4);
    assert_eq!(buf.read_pos.load(Ordering::Relaxed), expected_pos);
}

#[test]
fn test_wraparound_logic() {
    // Test that wrapping arithmetic correctly handles sequence comparisons
    let capacity = 4;
    let mut buf = WalRingBuffer::new(capacity);

    // Set state to be near u64::MAX to force wraparound
    let start_pos = u64::MAX - (capacity as u64 / 2);
    buf.set_state_for_wraparound_test(start_pos, start_pos);

    // 1. Append `capacity` items, which should wrap around u64::MAX
    for i in 0..capacity {
        let lsn = LSN(i as u64);
        let entry = PendingEntry::new_async(lsn, vec![i as u8]);
        assert!(
            buf.try_append(entry).is_ok(),
            "Append should succeed when buffer has space"
        );
    }

    // 2. Buffer should now be full, next append should fail
    let full_entry = PendingEntry::new_async(LSN(capacity as u64), vec![]);
    assert!(
        buf.try_append(full_entry).is_err(),
        "Append should fail when buffer is full across wraparound"
    );

    // 3. Drain all `capacity` items, which should also wrap around
    let entries = buf.drain();
    assert_eq!(
        entries.len(),
        capacity,
        "Should drain all appended entries across wraparound"
    );
    for (i, entry) in entries.iter().enumerate() {
        assert_eq!(entry.data, vec![i as u8]);
    }

    // 4. Buffer should be empty now
    assert!(
        buf.drain().is_empty(),
        "Buffer should be empty after draining"
    );

    // 5. Test one more append/drain cycle to ensure state is correct
    let final_entry = PendingEntry::new_async(LSN(100), vec![100]);
    assert!(buf.try_append(final_entry).is_ok());
    let final_drained = buf.drain();
    assert_eq!(final_drained.len(), 1);
    assert_eq!(final_drained[0].data, vec![100]);
}

#[test]
fn test_havoc_ring_buffer_len_approx_wraparound() {
    // 👺 HAVOC: Trigger u64 wraparound to prove len_approx underflows and breaks.
    let capacity = 4;
    let mut buf = WalRingBuffer::new(capacity);

    // Simulate being near u64::MAX
    let start_pos = u64::MAX - 2;
    buf.set_state_for_wraparound_test(start_pos, start_pos);

    // Append 3 items. write_pos will wrap around.
    for i in 0..3 {
        buf.try_append(PendingEntry::new_async(LSN(i), vec![]))
            .unwrap();
    }

    // At this point:
    // read_pos = u64::MAX - 2
    // write_pos = (u64::MAX - 2) + 3 = u64::MAX + 1 = 0
    //
    // Using saturating_sub: 0.saturating_sub(u64::MAX - 2) == 0
    // BUT there are 3 items in the buffer!

    let len = buf.len_approx();
    assert_eq!(
        len, 3,
        "👺 HAVOC SUCCESS: len_approx() failed on wraparound! Expected 3, got {}",
        len
    );
}

#[test]
#[should_panic(expected = "Ring buffer capacity must be > 0")]
fn test_ring_buffer_zero_capacity() {
    let _ = WalRingBuffer::new(0);
}

#[test]
#[should_panic(expected = "Invalid BackpressureConfig: \"max_spins must be >= initial_spins\"")]
fn test_backpressure_invalid_config() {
    let config = BackpressureConfig {
        initial_spins: 100,
        max_spins: 10, // Invalid: max < initial
        base_sleep_us: 1,
        max_sleep_us: 10,
    };
    let _ = WalRingBuffer::with_config(1024, config);
}

// ── Issue #3798: bounded blocking append ─────────────────────────────
//
// A writer that blocks forever on a full ring buffer (because the flush
// thread died) is indistinguishable from a hung process. These two tests
// pin the contract: the deadline is honored, and the closed-buffer
// semantics of BOTH entry points are unchanged.

/// A full buffer with no consumer must hand the entry back once the
/// caller's deadline elapses -- never block the writer forever.
#[test]
fn test_append_blocking_until_times_out_on_full_buffer() {
    use std::sync::mpsc;
    use std::time::Duration;

    // Capacity 2, filled to the brim, and deliberately never drained.
    let buf = Arc::new(WalRingBuffer::new(2));
    for i in 0..2 {
        buf.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
            .expect("filling a fresh capacity-2 buffer must succeed");
    }

    let (tx, rx) = mpsc::channel();
    let worker_buf = Arc::clone(&buf);
    // Detached on purpose: while the deadline is unenforced this worker
    // never returns, so the TEST must never join it -- the watchdog
    // recv_timeout below is what decides pass/fail.
    thread::spawn(move || {
        let entry = PendingEntry::new_async(LSN(99), vec![7, 7, 7]);
        let mut deadline = AppendDeadline::from_millis(100);
        let _ = tx.send(worker_buf.append_blocking_until(entry, &mut deadline));
    });

    let result = rx.recv_timeout(Duration::from_secs(5)).expect(
        "append_blocking_until(bounded deadline) never returned within 5s: a full ring \
             buffer with no consumer still blocks the writer forever (Issue #3798)",
    );

    let blocked = result.expect_err("append must not succeed against a full, undrained buffer");
    let AppendBlocked { entry, kind } = blocked;
    match kind {
        AppendBlockedKind::TimedOut { waited } => assert!(
            waited >= Duration::from_millis(100),
            "reported wait ({:?}) must cover the requested 100ms deadline",
            waited
        ),
        other => panic!("expected AppendBlockedKind::TimedOut, got {:?}", other),
    }
    assert_eq!(entry.lsn, LSN(99), "the entry must be handed back intact");
    assert_eq!(
        entry.data,
        vec![7, 7, 7],
        "the payload must be handed back intact"
    );
}

/// Regression guard (passes before AND after the bounded-append fix):
/// a closed buffer is reported as `Closed` on the bounded entry point, and
/// the legacy `append_blocking` keeps returning its legacy `Err(entry)`.
#[test]
fn test_append_blocking_preserves_closed_semantics() {
    let buf = WalRingBuffer::new(2);
    for i in 0..2 {
        buf.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
            .expect("filling a fresh capacity-2 buffer must succeed");
    }
    buf.close();

    let mut deadline = AppendDeadline::from_millis(100);
    let blocked = buf
        .append_blocking_until(PendingEntry::new_async(LSN(50), vec![1, 2]), &mut deadline)
        .expect_err("a closed buffer must refuse the append");
    assert!(
        matches!(blocked.kind, AppendBlockedKind::Closed),
        "a closed buffer must report Closed, not a timeout: {:?}",
        blocked.kind
    );
    assert_eq!(blocked.entry.lsn, LSN(50));
    assert_eq!(blocked.entry.data, vec![1, 2]);

    // Legacy entry point: unchanged signature, unchanged return value.
    let returned = buf
        .append_blocking(PendingEntry::new_async(LSN(51), vec![3]))
        .expect_err("a closed buffer must return the entry to the caller");
    assert_eq!(returned.lsn, LSN(51));
    assert_eq!(returned.data, vec![3]);
}

/// Closed beats TimedOut even when the deadline is ALREADY in the past.
///
/// The precedence is only really discriminated by this case: with a
/// deadline still in the future, a "check the cheap deadline first"
/// refactor would pass the test above unchanged while turning every
/// orderly shutdown into a spurious stall alarm.
#[test]
fn test_closed_beats_an_already_elapsed_deadline() {
    let buf = WalRingBuffer::new(2);
    for i in 0..2 {
        buf.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
            .expect("filling a fresh capacity-2 buffer must succeed");
    }
    buf.close();

    let mut spent = AppendDeadline::already_elapsed();
    let blocked = buf
        .append_blocking_until(PendingEntry::new_async(LSN(60), vec![9]), &mut spent)
        .expect_err("a closed buffer must refuse the append");
    assert!(
        matches!(blocked.kind, AppendBlockedKind::Closed),
        "shutdown is the permanent, actionable answer and must be reported even once the \
             deadline has run out, got: {:?}",
        blocked.kind
    );
    assert_eq!(blocked.entry.lsn, LSN(60));
}

/// An append that never has to wait must not read the clock.
///
/// The deadline arms itself on the first blocked turn, so "did it arm?" is
/// the observable proxy for "did the steady-state append pay for a bound
/// it never used?" (Issue #3798 review round).
#[test]
fn test_deadline_is_not_armed_by_an_append_that_never_blocks() {
    let buf = WalRingBuffer::new(4);

    let mut deadline = AppendDeadline::from_millis(30_000);
    buf.append_blocking_until(PendingEntry::new_async(LSN(1), vec![1]), &mut deadline)
        .expect("an append into a buffer with room must succeed");
    assert!(
        !deadline.is_armed(),
        "the success fast path armed the deadline: it is paying for clock reads it never \
             uses"
    );

    // ...and it does arm once an append actually has to wait.
    let full = WalRingBuffer::new(2);
    for i in 0..2 {
        full.try_append(PendingEntry::new_async(LSN(10 + i), vec![i as u8]))
            .expect("filling a fresh capacity-2 buffer must succeed");
    }
    let mut bounded = AppendDeadline::from_millis(20);
    let _ = full.append_blocking_until(PendingEntry::new_async(LSN(3), vec![3]), &mut bounded);
    assert!(
        bounded.is_armed(),
        "a blocked append must arm the deadline, otherwise the reported wait is meaningless"
    );
}

/// Consecutive blocked entries sharing one deadline are ONE stall window.
///
/// The structural form of the "shared across the batch" property: no
/// wall-clock ceiling, just the arm count (Issue #3798 review round 2).
#[test]
fn test_shared_deadline_arms_once_across_a_no_progress_sequence() {
    let full = WalRingBuffer::new(2);
    for i in 0..2 {
        full.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
            .expect("filling a fresh capacity-2 buffer must succeed");
    }

    let mut deadline = AppendDeadline::from_millis(20);
    for i in 0..4u64 {
        let blocked = full
            .append_blocking_until(
                PendingEntry::new_async(LSN(100 + i), vec![9]),
                &mut deadline,
            )
            .expect_err("nothing drains this buffer, so every attempt must be refused");
        assert!(matches!(blocked.kind, AppendBlockedKind::TimedOut { .. }));
    }

    assert_eq!(
        deadline.arm_count(),
        1,
        "a sequence with no progress between attempts must share one stall window, not \
             re-arm per entry"
    );
}

/// Progress restarts the stall window, so a slow-but-draining consumer
/// never trips the bound.
///
/// This is the semantic the bound exists for: it detects "nothing drained
/// this for `bound`", not "this call took longer than `bound`".
#[test]
fn test_note_progress_restarts_the_stall_window() {
    let buf = WalRingBuffer::new(2);
    let mut deadline = AppendDeadline::from_millis(20);

    // Fill it, then block once so the window is armed.
    for i in 0..2 {
        buf.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
            .expect("filling a fresh capacity-2 buffer must succeed");
    }
    let _ = buf.append_blocking_until(PendingEntry::new_async(LSN(70), vec![7]), &mut deadline);
    assert_eq!(deadline.arm_count(), 1, "the first stall must arm once");
    assert!(deadline.is_armed());

    // A placed entry ends the window...
    drop(buf.drain());
    buf.append_blocking_until(PendingEntry::new_async(LSN(71), vec![7]), &mut deadline)
        .expect("a drained buffer has room");
    deadline.note_progress();
    assert!(
        !deadline.is_armed(),
        "progress must close the stall window, otherwise a slow bulk import is judged \
             against the clock of its very first stall"
    );

    // ...and the next stall opens a fresh one.
    buf.try_append(PendingEntry::new_async(LSN(72), vec![7]))
        .expect("one slot is still free");
    let _ = buf.append_blocking_until(PendingEntry::new_async(LSN(73), vec![7]), &mut deadline);
    assert_eq!(
        deadline.arm_count(),
        2,
        "the stall after progress must be measured from its own start"
    );
}

/// An absurd configured bound must never panic the write path.
///
/// `Instant + Duration` PANICS on overflow, and `max_append_block_ms` is a
/// `u64` an operator can set to anything. A misconfigured number crashing
/// a writer would be strictly worse than the stall it guards against
/// (Issue #3798 review round 2).
///
/// Whether `u64::MAX` ms actually overflows is platform-dependent (a
/// Linux `Instant` has decades of headroom past it; a tick-counter one
/// does not), so the portable contract is asserted instead: asking for the
/// limit must not panic, and the answer must be either "unbounded" or a
/// limit far enough out to behave as one.
#[test]
fn test_absurd_bound_is_treated_as_unbounded_instead_of_panicking() {
    let mut absurd = AppendDeadline::from_millis(u64::MAX);
    if let Some(limit) = absurd.limit() {
        assert!(
            limit
                > std::time::Instant::now()
                    .checked_add(std::time::Duration::from_secs(3600))
                    .expect("an hour of headroom is representable everywhere"),
            "a representable absurd bound must still be effectively unbounded"
        );
    }

    // ...and it behaves that way against a real buffer: the append waits
    // for the drain rather than dying on an overflowing add.
    let buf = Arc::new(WalRingBuffer::new(2));
    for i in 0..2 {
        buf.try_append(PendingEntry::new_async(LSN(i), vec![i as u8]))
            .expect("filling a fresh capacity-2 buffer must succeed");
    }

    let drainer = Arc::clone(&buf);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(drainer.drain());
    });

    let mut deadline = AppendDeadline::from_millis(u64::MAX);
    buf.append_blocking_until(PendingEntry::new_async(LSN(80), vec![8]), &mut deadline)
        .expect("an absurd bound must block until room appears, not panic or time out");
    handle.join().expect("drainer panicked");
}

#[test]
#[should_panic(
    expected = "Invalid BackpressureConfig: \"initial_spins must be > 0 to prevent infinite spin loops\""
)]
fn test_backpressure_zero_initial_spins() {
    let config = BackpressureConfig {
        initial_spins: 0, // Invalid
        max_spins: 10,
        base_sleep_us: 1,
        max_sleep_us: 10,
    };
    let _ = WalRingBuffer::with_config(1024, config);
}

/// Poison a mutex by panicking on another thread while holding it.
fn poison<T: Send>(mutex: &Mutex<T>) {
    thread::scope(|s| {
        let _ = s
            .spawn(|| {
                let _guard = mutex.lock().unwrap();
                panic!("poison the notifier lock");
            })
            .join();
    });
    assert!(mutex.is_poisoned());
}

/// A thread that panicked while holding a notifier lock must not wedge the
/// commit waiters: completion and its error message still get through.
#[test]
fn test_completion_notifier_survives_poisoned_locks() {
    let notifier = CompletionNotifier::new();
    poison(&notifier.wait_mutex);
    poison(&notifier.error);

    notifier.notify_error("disk full");
    assert_eq!(notifier.wait(), Err("disk full".to_string()));
    assert_eq!(
        notifier.wait_timeout(std::time::Duration::from_millis(10)),
        Err("disk full".to_string())
    );

    let ok = CompletionNotifier::new();
    poison(&ok.wait_mutex);
    ok.notify_success();
    assert_eq!(ok.wait(), Ok(()));
    assert_eq!(
        ok.wait_timeout(std::time::Duration::from_millis(10)),
        Ok(())
    );
}

/// Same as above, but the error arrives while the waiter is parked, so the
/// waiter reads it on the wake-up path rather than the early-return path.
#[test]
fn test_completion_notifier_parked_waiters_see_error_through_poisoned_locks() {
    for timed in [false, true] {
        let notifier = Arc::new(CompletionNotifier::new());
        poison(&notifier.wait_mutex);
        poison(&notifier.error);

        let waiter = {
            let notifier = Arc::clone(&notifier);
            thread::spawn(move || {
                if timed {
                    notifier.wait_timeout(std::time::Duration::from_secs(30))
                } else {
                    notifier.wait()
                }
            })
        };
        thread::sleep(std::time::Duration::from_millis(20));
        notifier.notify_error("fsync failed");
        assert_eq!(waiter.join().unwrap(), Err("fsync failed".to_string()));
    }
}

#[test]
fn test_completion_notifier_wait_timeout_reports_unknown_durability() {
    let notifier = CompletionNotifier::default();
    let err = notifier
        .wait_timeout(std::time::Duration::from_millis(5))
        .unwrap_err();
    assert!(err.contains("durability status UNKNOWN"), "{err}");
    assert!(!notifier.is_complete());
}

#[test]
fn test_with_default_capacity_uses_the_default() {
    let buf = WalRingBuffer::with_default_capacity();
    assert_eq!(buf.capacity(), DEFAULT_RING_BUFFER_CAPACITY);
}

/// A blocked append calls `wake` before each nap, so the consumer can drain
/// now instead of at its next timer tick. Here `wake` is the consumer: it
/// drains the full buffer, and the append then succeeds on its next retry.
/// Every nap is counted in `blocked_naps`; an append with room neither naps
/// nor wakes.
#[test]
fn test_blocked_append_wakes_the_consumer_before_each_nap() {
    let buf = WalRingBuffer::new(2);
    let woken = std::cell::Cell::new(0_u32);
    let wake = || {
        woken.set(woken.get() + 1);
        let _ = buf.drain();
    };

    let mut deadline = AppendDeadline::from_millis(5_000);
    for lsn in 1..=2 {
        buf.append_blocking_until_waking(
            PendingEntry::new_async(LSN(lsn), vec![1]),
            &mut deadline,
            &wake,
        )
        .expect("room");
    }
    assert_eq!((woken.get(), buf.blocked_naps()), (0, 0));

    buf.append_blocking_until_waking(
        PendingEntry::new_async(LSN(3), vec![3]),
        &mut deadline,
        &wake,
    )
    .expect("the woken consumer drained the buffer, so the retry has room");
    assert_eq!(woken.get(), 1, "one nap, one wake");
    assert_eq!(buf.blocked_naps(), 1);
    assert_eq!(buf.drain().len(), 1);
}
