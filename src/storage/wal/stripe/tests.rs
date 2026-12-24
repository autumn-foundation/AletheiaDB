use super::*;
use std::sync::Arc;
use std::thread;

// ============================================================
// TDD Tests - Written FIRST to define expected behavior
// ============================================================

#[test]
fn test_stripe_creation() {
    let stripe = WalStripe::new(0);
    assert_eq!(stripe.id(), 0);
    assert!(stripe.is_empty());
    assert!(!stripe.is_closed());
}

#[test]
fn test_stripe_with_custom_capacity() {
    let stripe = WalStripe::with_capacity(5, 64);
    assert_eq!(stripe.id(), 5);
    // Capacity rounds to next power of 2
}

#[test]
fn test_stripe_append_async() {
    let stripe = WalStripe::new(0);

    let result = stripe.append_async(LSN(1), vec![1, 2, 3]);
    assert!(result.is_ok());

    assert_eq!(stripe.total_appends(), 1);
    assert_eq!(stripe.total_bytes(), 3);
    assert_eq!(stripe.pending_count(), 1);
}

#[test]
fn test_stripe_append_sync() {
    let stripe = WalStripe::new(0);

    let result = stripe.append_sync(LSN(1), vec![1, 2, 3, 4]);
    assert!(result.is_ok());

    let handle = result.unwrap();
    assert!(!handle.is_complete());

    assert_eq!(stripe.total_appends(), 1);
    assert_eq!(stripe.total_bytes(), 4);
}

#[test]
fn test_stripe_drain() {
    let stripe = WalStripe::new(0);

    // Append several entries
    for i in 0..5 {
        stripe.append_async(LSN(i), vec![i as u8]).unwrap();
    }

    assert_eq!(stripe.pending_count(), 5);

    // Drain
    let entries = stripe.drain();
    assert_eq!(entries.len(), 5);
    assert!(stripe.is_empty());

    // Verify LSNs
    for (i, entry) in entries.iter().enumerate() {
        assert_eq!(entry.lsn, LSN(i as u64));
    }
}

#[test]
fn test_stripe_close() {
    let stripe = WalStripe::new(0);

    stripe.close();
    assert!(stripe.is_closed());

    // Appends should fail after close
    let result = stripe.append_async(LSN(1), vec![]);
    assert!(result.is_err());
}

#[test]
fn test_stripe_metrics() {
    let stripe = WalStripe::new(42);

    stripe.append_async(LSN(1), vec![1, 2, 3]).unwrap();
    stripe.append_async(LSN(2), vec![4, 5]).unwrap();

    let metrics = stripe.metrics();
    assert_eq!(metrics.id, 42);
    assert_eq!(metrics.total_appends, 2);
    assert_eq!(metrics.total_bytes, 5);
    assert_eq!(metrics.pending_count, 2);
}

#[test]
fn test_stripe_concurrent_appends() {
    let stripe = Arc::new(WalStripe::with_capacity(0, 1024));
    let num_threads = 4;
    let appends_per_thread = 100;

    let handles: Vec<_> = (0..num_threads)
        .map(|t| {
            let stripe = Arc::clone(&stripe);
            thread::spawn(move || {
                for i in 0..appends_per_thread {
                    let lsn = LSN((t * appends_per_thread + i) as u64);
                    stripe.append_async(lsn, vec![t as u8]).unwrap();
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(
        stripe.total_appends(),
        (num_threads * appends_per_thread) as u64
    );
}

#[test]
fn test_stripe_sync_completion() {
    let stripe = WalStripe::new(0);

    let handle = stripe.append_sync(LSN(1), vec![1]).unwrap();

    // Drain and notify
    let entries = stripe.drain();
    assert_eq!(entries.len(), 1);

    // Notify completion
    entries[0].notify_completion();

    // Handle should now be complete
    assert!(handle.is_complete());
    assert!(handle.wait().is_ok());
}

#[test]
fn test_stripe_sync_error_notification() {
    let stripe = WalStripe::new(0);

    let handle = stripe.append_sync(LSN(1), vec![1]).unwrap();

    // Drain and notify with error
    let entries = stripe.drain();
    entries[0].notify_error("test error");

    // Handle should return error
    assert!(handle.is_complete());
    let result = handle.wait();
    assert!(result.is_err());
    assert_eq!(result.unwrap_err(), "test error");
}

#[test]
fn test_stripe_interleaved_append_drain() {
    let stripe = WalStripe::new(0);

    for cycle in 0..5 {
        // Append
        for i in 0..3 {
            stripe
                .append_async(LSN((cycle * 3 + i) as u64), vec![])
                .unwrap();
        }

        // Drain
        let entries = stripe.drain();
        assert_eq!(entries.len(), 3);

        // Metrics accumulate
        assert_eq!(stripe.total_appends(), ((cycle + 1) * 3) as u64);
    }
}

#[test]
fn test_stripe_metrics_on_failure() {
    // Capacity 2 means we can hold 2 items
    let stripe = WalStripe::with_capacity(0, 2);

    let mut successful_appends = 0;

    // Try to append 10 items
    for i in 0..10 {
        let payload = vec![i as u8];
        match stripe.append_async(LSN(i), payload) {
            Ok(()) => successful_appends += 1,
            Err(_) => {
                // Buffer is full
            }
        }
    }

    assert!(
        successful_appends < 10,
        "Expected some appends to fail due to full buffer"
    );
    assert_eq!(stripe.total_appends(), successful_appends);
}

#[test]
fn test_stripe_metrics_on_closed_failure() {
    let stripe = Arc::new(WalStripe::with_capacity(1, 10));

    // Append one success
    stripe.append_async(LSN(1), vec![1]).unwrap();

    // Close the stripe
    stripe.close();

    // Try to append (should fail)
    let result = stripe.append_blocking(LSN(2), vec![2]);
    assert!(result.is_err());

    // Metrics should only count the successful one
    assert_eq!(stripe.total_appends(), 1);
    assert_eq!(stripe.total_bytes(), 1);
}
