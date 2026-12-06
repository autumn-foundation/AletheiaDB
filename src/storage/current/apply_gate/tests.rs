use super::*;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

#[test]
fn disarmed_gate_runs_reads_directly() {
    let gate = ApplyGate::new();
    assert!(!gate.is_armed());
    assert_eq!(gate.read(|| 7), 7);
    assert_eq!(gate.read_once(|| 8), 8);
}

#[test]
fn arm_and_disarm_flip_the_fast_path() {
    let gate = ApplyGate::new();
    gate.arm();
    assert!(gate.is_armed());
    assert_eq!(gate.read(|| 1), 1);
    gate.disarm();
    assert!(!gate.is_armed());
}

#[test]
fn publish_window_makes_seq_odd_then_even() {
    let gate = ApplyGate::new();
    gate.arm();
    assert_eq!(gate.seq.load(Ordering::Acquire) & 1, 0);
    {
        let _publish = gate.begin_publish();
        assert_eq!(gate.seq.load(Ordering::Acquire) & 1, 1);
    }
    assert_eq!(gate.seq.load(Ordering::Acquire) & 1, 0);
}

#[test]
fn publisher_can_read_its_own_in_progress_state() {
    // The replay engine's idempotency guards read current state while the
    // publish window is open. Without re-entrancy this deadlocks.
    let gate = ApplyGate::new();
    gate.arm();
    let _publish = gate.begin_publish();
    assert_eq!(gate.read(|| 42), 42);
    assert_eq!(gate.read_once(|| 43), 43);
}

#[test]
fn closing_a_window_resets_state_so_the_next_one_works() {
    let gate = ApplyGate::new();
    gate.arm();
    let first = gate.begin_publish();
    assert_eq!(gate.read(|| 1), 1);
    drop(first);
    // Both the publish depth and the exclusive lock are released, so the
    // applier's next batch opens a fresh window normally.
    let _second = gate.begin_publish();
    assert_eq!(gate.read(|| 2), 2);
}

#[test]
fn disarmed_read_append_appends_once() {
    let gate = ApplyGate::new();
    let mut out = vec![0_u32];
    assert_eq!(gate.read_append(&mut out, |o| o.extend([1, 2])), 2);
    assert_eq!(out, vec![0, 1, 2]);
}

/// A gated read re-runs its closure when a publish races it. The appends
/// of the failed attempt must not stay in the buffer (Issue #3808).
#[test]
fn read_append_keeps_one_attempt_when_a_publish_forces_a_retry() {
    let gate = ApplyGate::new();
    gate.arm();
    let attempts = AtomicUsize::new(0);
    let mut out = vec![0_u32];

    let added = gate.read_append(&mut out, |o| {
        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            // A full publish completes during the first attempt.
            gate.seq.fetch_add(2, Ordering::AcqRel);
            o.extend([7, 7, 7]);
        } else {
            o.push(1);
        }
    });

    assert_eq!(attempts.load(Ordering::SeqCst), 2, "no retry occurred");
    assert_eq!(added, 1, "the count must be from the kept attempt");
    assert_eq!(out, vec![0, 1], "a failed attempt left entries");
}

/// After `SPIN_LIMIT` failed attempts the read takes the blocking
/// fallback. That attempt must also start from a truncated buffer.
#[test]
fn read_append_truncates_before_the_blocking_fallback() {
    let gate = ApplyGate::new();
    gate.arm();
    let attempts = AtomicUsize::new(0);
    let mut out = vec![0_u32];

    let added = gate.read_append(&mut out, |o| {
        let n = attempts.fetch_add(1, Ordering::SeqCst);
        if n < SPIN_LIMIT as usize {
            // A publish completes during each spin attempt.
            gate.seq.fetch_add(2, Ordering::AcqRel);
        }
        o.extend([1, 2]);
    });

    assert_eq!(attempts.load(Ordering::SeqCst), SPIN_LIMIT as usize + 1);
    assert_eq!(added, 2);
    assert_eq!(out, vec![0, 1, 2]);
}

/// The core property: a reader never observes a publish's intermediate
/// state. The "state" here is two counters a publisher bumps one at a time;
/// a reader must never see them disagree.
#[test]
fn concurrent_reads_never_observe_a_partial_publish() {
    let gate = Arc::new(ApplyGate::new());
    gate.arm();
    let a = Arc::new(AtomicUsize::new(0));
    let b = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    let publisher = {
        let (gate, a, b, stop) = (
            Arc::clone(&gate),
            Arc::clone(&a),
            Arc::clone(&b),
            Arc::clone(&stop),
        );
        std::thread::spawn(move || {
            for _ in 0..2_000 {
                let _publish = gate.begin_publish();
                a.fetch_add(1, Ordering::SeqCst);
                std::thread::yield_now();
                b.fetch_add(1, Ordering::SeqCst);
            }
            stop.store(true, Ordering::SeqCst);
        })
    };

    let readers: Vec<_> = (0..3)
        .map(|_| {
            let (gate, a, b, stop) = (
                Arc::clone(&gate),
                Arc::clone(&a),
                Arc::clone(&b),
                Arc::clone(&stop),
            );
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let (seen_a, seen_b) = gate.read(|| {
                        let x = a.load(Ordering::SeqCst);
                        let y = b.load(Ordering::SeqCst);
                        (x, y)
                    });
                    assert_eq!(
                        seen_a, seen_b,
                        "a gated read observed a partially-published update"
                    );
                }
            })
        })
        .collect();

    publisher.join().expect("publisher thread");
    for reader in readers {
        reader.join().expect("reader thread");
    }
}
