use super::*;
use proptest::prelude::*;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// Upper limit for a call that must not hang. A failure means the bound
/// does not work.
const HANG: Duration = Duration::from_secs(10);

/// Hold the lock on a helper thread in `phase` until `release` fires.
fn hold_in_phase(
    lock: &Arc<WriterLock<u32>>,
    site: WriterSite,
    phase: WriterPhase,
) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let lock = Arc::clone(lock);
    let handle = std::thread::spawn(move || {
        let guard = lock.lock(site).expect("holder lock");
        guard.set_phase(phase);
        ready_tx.send(()).expect("ready");
        let _ = release_rx.recv();
        drop(guard);
    });
    ready_rx.recv_timeout(HANG).expect("holder ready");
    (release_tx, handle)
}

/// Run `f` on a thread. Fail if it does not finish within [`HANG`].
fn finishes<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(HANG)
        .expect("call hung: the acquisition is not bounded")
}

#[test]
fn uncontended_bounded_lock_succeeds() {
    let lock = WriterLock::new(7_u32);
    let mut guard = lock.lock_bounded(WriterSite::Flush, 50).expect("lock");
    *guard += 1;
    drop(guard);
    assert_eq!(*lock.lock(WriterSite::Flush).expect("lock"), 8);
    assert_eq!(lock.acquire_timeouts(), 0);
}

#[test]
fn guard_records_phase_and_holder() {
    let lock = WriterLock::new(0_u32);
    let guard = lock.lock(WriterSite::Flush).expect("lock");
    assert_eq!(lock.phase(), WriterPhase::Locked);
    assert_ne!(lock.holder(), 0);
    guard.set_phase(WriterPhase::Fsync);
    assert_eq!(lock.phase(), WriterPhase::Fsync);
    drop(guard);
    assert_eq!(lock.phase(), WriterPhase::Idle);
    assert_eq!(lock.holder(), 0);
}

#[test]
fn bounded_lock_times_out_behind_fsync_holder_and_names_phase() {
    let lock = Arc::new(WriterLock::new(0_u32));
    let (release, holder) = hold_in_phase(&lock, WriterSite::BackgroundFlush, WriterPhase::Fsync);

    let waiter = Arc::clone(&lock);
    let (result, waited) = finishes(move || {
        let start = Instant::now();
        let r = waiter.lock_bounded(WriterSite::Flush, 100).map(|_| ());
        (r, start.elapsed())
    });

    let err = result.expect_err("must time out behind a stuck holder");
    let text = err.to_string();
    for needle in [
        "'flush'",
        "'background_flush'",
        "'fsync'",
        "acquire_timeout_ms = 100",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in: {text}");
    }
    assert!(
        waited >= Duration::from_millis(100),
        "returned early: {waited:?}"
    );
    assert_eq!(lock.acquire_timeouts(), 1);

    release.send(()).expect("release");
    holder.join().expect("holder");
    assert!(lock.lock_bounded(WriterSite::Flush, 100).is_ok());
}

#[test]
fn zero_budget_waits_without_limit() {
    let lock = Arc::new(WriterLock::new(0_u32));
    let (release, holder) = hold_in_phase(&lock, WriterSite::AppendSync, WriterPhase::Write);
    let waiter = Arc::clone(&lock);
    let (tx, rx) = mpsc::channel();
    let join = std::thread::spawn(move || {
        let ok = waiter.lock_bounded(WriterSite::Flush, 0).is_ok();
        let _ = tx.send(ok);
    });
    // Still waiting well past any small bound.
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    release.send(()).expect("release");
    assert!(rx.recv_timeout(HANG).expect("waiter finishes"));
    holder.join().expect("holder");
    join.join().expect("waiter");
    assert_eq!(lock.acquire_timeouts(), 0);
}

#[test]
fn huge_budget_does_not_panic() {
    let lock = WriterLock::new(0_u32);
    assert!(lock.lock_bounded(WriterSite::Flush, u64::MAX).is_ok());
    let lock = Arc::new(WriterLock::new(0_u32));
    let (release, holder) = hold_in_phase(&lock, WriterSite::Commit, WriterPhase::Rotate);
    let waiter = Arc::clone(&lock);
    let join = std::thread::spawn(move || waiter.lock_bounded(WriterSite::Flush, u64::MAX).is_ok());
    std::thread::sleep(Duration::from_millis(50));
    release.send(()).expect("release");
    assert!(join.join().expect("no panic"));
    holder.join().expect("holder");
}

#[test]
fn reentrant_acquisition_is_refused() {
    let lock = Arc::new(WriterLock::new(0_u32));
    let inner = Arc::clone(&lock);
    let (bounded_refused, inner_err) = finishes(move || {
        let guard = inner.lock(WriterSite::KeyRotation).expect("outer");
        let bounded = inner.lock_bounded(WriterSite::Flush, 50).map(|_| ()).err();
        let unbounded = inner.lock(WriterSite::BackgroundFlush).map(|_| ()).err();
        drop(guard);
        (bounded.is_some(), unbounded)
    });
    assert!(bounded_refused, "bounded re-entry must fail");
    let text = inner_err.expect("unbounded re-entry must fail").to_string();
    assert!(text.contains("re-entrant"), "{text}");
    assert!(text.contains("'key_rotation'"), "{text}");
    // A refusal is not a timeout.
    assert_eq!(lock.acquire_timeouts(), 0);
}

#[test]
fn timeout_names_every_phase() {
    for phase in [
        WriterPhase::Locked,
        WriterPhase::Open,
        WriterPhase::Write,
        WriterPhase::Fsync,
        WriterPhase::Rotate,
    ] {
        let lock = Arc::new(WriterLock::new(0_u32));
        let (release, holder) = hold_in_phase(&lock, WriterSite::KeyRotation, phase);
        let waiter = Arc::clone(&lock);
        let text = finishes(move || waiter.lock_bounded(WriterSite::Commit, 20).map(|_| ()))
            .expect_err("must time out")
            .to_string();
        let needle = format!("phase '{}'", phase.as_str());
        assert!(text.contains(&needle), "missing {needle:?} in: {text}");
        assert!(text.contains("site 'key_rotation'"), "{text}");
        release.send(()).expect("release");
        holder.join().expect("holder");
    }
}

#[test]
fn panic_while_held_resets_holder_fields() {
    let lock = WriterLock::new(0_u32);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let guard = lock.lock(WriterSite::Flush).expect("lock");
        guard.set_phase(WriterPhase::Fsync);
        panic!("simulated failure while held");
    }));
    assert!(unwound.is_err());
    assert_eq!(lock.phase(), WriterPhase::Idle);
    assert_eq!(lock.holder(), 0);
    assert!(lock.lock_bounded(WriterSite::Flush, 50).is_ok());
}

fn any_phase() -> impl Strategy<Value = WriterPhase> {
    prop_oneof![
        Just(WriterPhase::Locked),
        Just(WriterPhase::Open),
        Just(WriterPhase::Write),
        Just(WriterPhase::Fsync),
        Just(WriterPhase::Rotate),
    ]
}

proptest! {
    /// Invariants I1 and I2: while held, the phase is the last one set and
    /// the holder is known; after the drop, the lock reads idle.
    #[test]
    fn phase_tracks_holder(rounds in prop::collection::vec(prop::collection::vec(any_phase(), 0..6), 1..8)) {
        let lock = WriterLock::new(0_u32);
        for phases in rounds {
            let guard = lock.lock(WriterSite::Flush).expect("lock");
            prop_assert_eq!(lock.phase(), WriterPhase::Locked);
            prop_assert_ne!(lock.holder(), 0);
            for p in phases {
                guard.set_phase(p);
                prop_assert_eq!(lock.phase(), p);
            }
            drop(guard);
            prop_assert_eq!(lock.phase(), WriterPhase::Idle);
            prop_assert_eq!(lock.holder(), 0);
        }
    }
}
