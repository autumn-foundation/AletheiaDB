use super::*;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::thread;

/// Upper bound on how long any cross-thread probe may take to answer.
///
/// Every assertion in this module is a *fast* one (microseconds of real
/// work, or a deliberately shortened 200ms acquisition bound), so five
/// seconds is pure slack for a loaded CI runner.
const WATCHDOG: Duration = Duration::from_secs(5);

/// Run `f` on a detached worker thread and hand back its result channel.
///
/// WHY NOT `JoinHandle::join()`: the property under test is *"does this
/// call ever return?"*. A test that joined a thread stuck in
/// `Mutex::lock()` would hang the whole suite forever instead of failing,
/// so every cross-thread probe here goes through a channel with a
/// `recv_timeout`. Leaking a worker that never answers is deliberate and
/// acceptable: this is a test binary that exits when the suite finishes.
fn spawn_probe<T, F>(f: F) -> Receiver<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx
}

/// [`spawn_probe`] plus the watchdog wait, for the common case.
fn run_with_watchdog<T, F>(f: F) -> Result<T, RecvTimeoutError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    spawn_probe(f).recv_timeout(WATCHDOG)
}

/// Park a worker thread holding a [`StateGuard`] taken at `site`.
///
/// Returns `(release, holder)`: send on `release` to let the holder drop
/// the guard, then join `holder`. The call does not return until the guard
/// is genuinely held, so callers never need a sleep to avoid a race.
fn hold_state_guard(
    coord: &Arc<GroupCommitCoordinator>,
    site: LockSite,
) -> (mpsc::Sender<()>, thread::JoinHandle<()>) {
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (held_tx, held_rx) = mpsc::channel::<()>();
    let coord = Arc::clone(coord);
    let holder = thread::spawn(move || {
        let _guard = coord.lock_state(site).expect("holder acquires the guard");
        let _ = held_tx.send(());
        // Bounded so a failing test cannot wedge the suite: far longer
        // than WATCHDOG, so it never releases early either.
        let _ = release_rx.recv_timeout(Duration::from_secs(60));
    });
    held_rx
        .recv_timeout(WATCHDOG)
        .expect("holder thread never reported holding the guard");
    (release_tx, holder)
}

/// Errors can arrive out of epoch order (deferred finishes). An eviction
/// must not lower the "status unknown" threshold, or a failed epoch reads
/// as a success (Issue #3898 review).
#[test]
fn test_out_of_order_error_eviction_never_hides_a_failure() {
    let gc = GroupCommitCoordinator::with_config(GroupCommitConfig {
        recent_errors_capacity: 1,
        ..GroupCommitConfig::default()
    });
    for _ in 0..5 {
        gc.start_flush().unwrap();
    }
    // Epochs 1..=5 are open. Finish them out of order.
    gc.finish_flush(5, Err(Error::other("five"))).unwrap();
    gc.finish_flush(3, Err(Error::other("three"))).unwrap(); // evicts 5
    gc.finish_flush(4, Err(Error::other("four"))).unwrap(); // evicts 3
    gc.finish_flush(1, Ok(())).unwrap();
    gc.finish_flush(2, Ok(())).unwrap();

    let err = gc
        .wait_for_flush(5)
        .expect_err("epoch 5 failed; its record was evicted");
    assert!(err.to_string().contains("status unknown"), "{err}");
}

// ==================== Issue #3798: lock-acquisition hardening ====================
//
// These specs describe the coordinator AFTER #3798. Most of them fail
// today, by design; the two that pass are labelled in place, because a
// suite where "all new tests fail" is as untrustworthy as one where none
// do — the passing ones pin invariants the fix must NOT break.

/// A thread that already holds the state guard and calls back into the
/// coordinator must get a structured error, not a self-deadlock.
///
/// RED: today `register_transaction` calls `Mutex::lock()` on a mutex this
/// very thread owns, which blocks forever — the watchdog fires and this
/// test fails on the `expect` below.
///
/// The acquisition bound is shortened first so that an implementation
/// which only *bounds* acquisition (without detecting re-entrancy) still
/// fails here: the assertion is on the word "re-entrant", which a bare
/// timeout message does not contain. Re-entrancy is a caller bug that must
/// be reported immediately, not two minutes later.
///
/// The escalation policy is pinned OFF on this coordinator, so the test
/// asserts the `Err` contract even in a CI job that exports
/// `ALETHEIADB_WAL_REENTRANCY_PANIC=1`. The panic half has its own test
/// (`test_reentrancy_escalates_to_panic_when_enabled`).
#[test]
fn test_reentrant_acquisition_returns_structured_error() {
    let coord = Arc::new(GroupCommitCoordinator::with_defaults());
    coord.set_acquire_timeout_ms_for_test(200);
    coord.set_reentrancy_panic_for_test(false);

    let probe = Arc::clone(&coord);
    let outcome = run_with_watchdog(move || {
        let _held = probe
            .lock_state(LockSite::CurrentEpoch)
            .expect("first acquisition succeeds");
        // Same thread, guard still held: this is the re-entrant call.
        probe.register_transaction()
    });

    let result = outcome.expect(
        "current code self-deadlocks on re-entrant acquisition: the worker never \
             returned within the watchdog window",
    );
    let err = result.expect_err("re-entrant acquisition must be refused, not granted");
    let msg = err.to_string();
    assert!(
        msg.contains("re-entrant"),
        "error must name re-entrancy (a bare acquisition timeout is not good enough): {msg}"
    );
    assert!(
        msg.contains("group_commit_state"),
        "error must name the resource: {msg}"
    );
    assert!(
        msg.contains("thread token"),
        "error must report the offending thread token: {msg}"
    );
    assert_eq!(
        coord.reentrancy_detections(),
        1,
        "the refusal must be counted"
    );
}

/// Ownership tracking must not survive a condvar wait.
///
/// `Condvar::wait_timeout` consumes the guard and unlocks the mutex while
/// the thread parks. If the owner token were left armed across that wait,
/// the very next acquisition by the same thread would be misreported as
/// re-entrant — turning a correct commit path into a permanent error.
///
/// The first half of this test passes both before and after the fix (it is
/// the false-positive guard). The final step is the red-meaningful one: it
/// re-enters on purpose and demands the structured refusal, which today
/// deadlocks instead — hence the watchdog.
#[test]
fn test_owner_cleared_across_condvar_wait_then_same_thread_reacquires() {
    let config = GroupCommitConfig {
        max_delay_ms: 1,
        max_batch_size: 100,
        timeout_multiplier: 1,
        timeout_base_ms: 10,
        timeout_min_ms: 50,
        timeout_max_ms: 60,
        ..GroupCommitConfig::default()
    };
    let coord = Arc::new(GroupCommitCoordinator::with_config(config));
    // The final phase re-enters on purpose and demands the `Err`: pin the
    // escalation off so an ALETHEIADB_WAL_REENTRANCY_PANIC=1 job does not
    // turn that into a panic on the probe thread.
    coord.set_reentrancy_panic_for_test(false);

    let (epoch, _) = coord.register_transaction().unwrap();

    // Nobody flushes, so this parks in the condvar and times out (~50ms).
    let waited = coord.wait_for_flush(epoch);
    assert!(waited.is_err(), "expected the deadlock-detection timeout");
    assert!(waited.unwrap_err().to_string().contains("timeout"));

    // Same thread, immediately afterwards: both must be plain successes.
    assert!(
        coord.register_transaction().is_ok(),
        "the waiter's own next acquisition must not be seen as re-entrant"
    );
    assert!(coord.current_epoch().is_ok());
    assert_eq!(
        coord.reentrancy_detections(),
        0,
        "a condvar wait is not a re-entrant acquisition"
    );

    // Genuine re-entrancy, by contrast, must still be refused — proving
    // the clean pass above came from correct bookkeeping and not from the
    // check being absent entirely.
    let probe = Arc::clone(&coord);
    let outcome = run_with_watchdog(move || {
        let _held = probe
            .lock_state(LockSite::CurrentEpoch)
            .expect("acquisition succeeds");
        probe.current_batch_size()
    });
    let result = outcome
        .expect("current code self-deadlocks on re-entrant acquisition (no watchdog answer)");
    let err = result.expect_err("re-entrant acquisition must be refused");
    assert!(
        err.to_string().contains("re-entrant"),
        "expected a re-entrancy refusal, got: {err}"
    );
}

/// With escalation ON, a re-entrant acquisition panics instead of
/// returning — the CI-hardening half of the contract.
///
/// The coordinator here is a THROWAWAY: the panic unwinds while the outer
/// `StateGuard` is still held, which poisons that coordinator's mutex.
/// Sharing it with any other assertion would report the poison rather than
/// the re-entrancy.
#[test]
fn test_reentrancy_escalates_to_panic_when_enabled() {
    let coord = Arc::new(GroupCommitCoordinator::with_defaults());
    coord.set_acquire_timeout_ms_for_test(200);
    coord.set_reentrancy_panic_for_test(true);

    let probe = Arc::clone(&coord);
    // On a worker thread, and behind the watchdog: an escalation that
    // failed to fire would self-deadlock instead of panicking, and this
    // test must fail rather than hang.
    let outcome = run_with_watchdog(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = probe
                .lock_state(LockSite::CurrentEpoch)
                .expect("first acquisition succeeds");
            let _ = probe.register_transaction();
        }))
    })
    .expect("the re-entrant acquisition neither panicked nor returned within the watchdog");

    let payload = outcome.expect_err("re-entrancy must panic once escalation is enabled");
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_default();
    assert!(
        message.contains("re-entrant"),
        "the panic must name re-entrancy, got: {message}"
    );
    assert_eq!(
        coord.reentrancy_detections(),
        1,
        "the escalated refusal must still be counted"
    );
}

/// Heavy honest contention must never be mistaken for a deadlock.
///
/// NOTE: this test passed both before and after the #3798 hardening, on
/// purpose. It is the negative guard that keeps the bound from "detecting"
/// deadlocks that are really just eight threads doing their job, and would
/// catch an acquisition bound or owner bookkeeping that is too eager.
#[test]
fn test_no_false_reentrancy_or_timeout_under_concurrent_load() {
    const THREADS: usize = 8;
    const ITERS: usize = 2000;

    let coord = Arc::new(GroupCommitCoordinator::with_defaults());
    let barrier = Arc::new(Barrier::new(THREADS));

    let mut handles = Vec::with_capacity(THREADS);
    for thread_idx in 0..THREADS {
        let coord = Arc::clone(&coord);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<(), Error> {
            barrier.wait();
            for i in 0..ITERS {
                coord.register_transaction()?;
                coord.current_batch_size()?;
                // One thread also drives the flush path, so the observation
                // and flusher sites contend with the commit path too.
                if thread_idx == 0 && i % 100 == 0 {
                    let epoch = coord.start_flush()?;
                    coord.finish_flush(epoch, Ok(()))?;
                }
            }
            Ok(())
        }));
    }

    // Safe to join: none of these threads holds a guard across a call, so
    // no ordering of them can deadlock even on today's code.
    for handle in handles {
        handle
            .join()
            .expect("worker panicked")
            .expect("no acquisition may fail under honest contention");
    }

    assert_eq!(
        coord.reentrancy_detections(),
        0,
        "contention is not re-entrancy"
    );
    assert_eq!(
        coord.acquire_timeouts(),
        0,
        "contention is not a suspected deadlock"
    );
    // The counter that measures ordinary contention must be readable, and
    // must stay consistent with the deadlock counter: every abandoned
    // acquisition is by definition also a contended one.
    assert!(
        coord.contended_acquires() >= coord.acquire_timeouts(),
        "contended_acquires ({}) cannot be below acquire_timeouts ({})",
        coord.contended_acquires(),
        coord.acquire_timeouts()
    );
}

/// When another thread really is wedged holding the guard, the blocked
/// caller must be told enough to diagnose it without a debugger.
///
/// RED: today the second caller blocks in `Mutex::lock()` forever and the
/// watchdog fires.
///
/// `register_transaction` is on the commit path, so the message must also
/// say that the frame can still replay at recovery (Issue #3799).
#[test]
fn test_acquisition_returns_diagnosable_error_when_guard_held_elsewhere() {
    let coord = Arc::new(GroupCommitCoordinator::with_defaults());
    coord.set_acquire_timeout_ms_for_test(200);

    let (release, holder) = hold_state_guard(&coord, LockSite::StartFlush);

    let probe = Arc::clone(&coord);
    let outcome = run_with_watchdog(move || probe.register_transaction());

    let result = outcome
        .expect("current code blocks forever behind a wedged holder: the acquisition is unbounded");
    let err = result.expect_err("acquisition behind a wedged holder must fail, not hang");
    let msg = err.to_string();
    for needle in [
        "group_commit_state",
        "register_transaction",
        "possible deadlock",
        "waited",
        "holder thread token",
        "waiters",
        "contended_acquires",
        "current_epoch",
        "flushed_epoch",
        "batch_count",
        "can still become durable and replay at recovery",
        "final outcome",
    ] {
        assert!(
            msg.contains(needle),
            "diagnostic payload is missing {needle:?}: {msg}"
        );
    }
    assert_eq!(coord.acquire_timeouts(), 1, "the timeout must be counted");
    assert!(
        coord.contended_acquires() >= 1,
        "the acquisition went down the contended path, so the counter that measures \
             ordinary contention must be readable and non-zero here -- without it a rising \
             `contended_acquires` cannot be told apart from a suspected deadlock"
    );

    let _ = release.send(());
    holder.join().expect("holder panicked");
}

/// The durability disclosure belongs ONLY to the commit-path sites.
///
/// `current_batch_size` is an observation: nothing was written, so telling
/// its caller that "durability is unknown" would be a false alarm that an
/// operator (or an LLM reading the error) would escalate for nothing.
///
/// RED: today the observation call blocks forever and the watchdog fires.
#[test]
fn test_acquisition_timeout_on_flush_side_site_has_no_durability_disclosure() {
    let coord = Arc::new(GroupCommitCoordinator::with_defaults());
    coord.set_acquire_timeout_ms_for_test(200);

    let (release, holder) = hold_state_guard(&coord, LockSite::StartFlush);

    let probe = Arc::clone(&coord);
    let outcome = run_with_watchdog(move || probe.current_batch_size());

    let result = outcome
        .expect("current code blocks forever behind a wedged holder: the acquisition is unbounded");
    let err = result.expect_err("acquisition behind a wedged holder must fail, not hang");
    let msg = err.to_string();
    assert!(
        !msg.contains("replay at recovery"),
        "an observation site wrote nothing, so it must not claim durability is at risk: {msg}"
    );
    assert!(
        msg.contains("group_commit_state"),
        "error must name the resource: {msg}"
    );
    assert!(
        msg.contains(LockSite::CurrentBatchSize.as_str()),
        "error must name the blocked site: {msg}"
    );

    let _ = release.send(());
    holder.join().expect("holder panicked");
}

/// An absurd `acquire_timeout_ms` must never panic a commit-path thread.
///
/// The bound is a plain `u64` of milliseconds an operator can set to
/// anything, and `Instant + Duration` PANICS on overflow. Whether
/// `u64::MAX` ms actually overflows is platform-dependent, so the portable
/// contract is the one asserted: the acquisition completes normally once
/// the holder lets go, rather than dying on the deadline computation
/// (Issue #3798 review round 2).
#[test]
fn test_absurd_acquire_timeout_does_not_panic_the_acquisition() {
    let coord = Arc::new(GroupCommitCoordinator::with_defaults());
    coord.set_acquire_timeout_ms_for_test(u64::MAX);

    // Hold the guard briefly so the probe is forced onto the contended
    // path, where the deadline is computed at all.
    let (release, holder) = hold_state_guard(&coord, LockSite::StartFlush);
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        let _ = release.send(());
    });

    let probe = Arc::clone(&coord);
    let outcome = run_with_watchdog(move || probe.register_transaction());

    let result =
        outcome.expect("the acquisition never returned: an absurd bound must behave as unbounded");
    result.expect("an absurd bound must acquire once the holder releases, not panic or fail");

    releaser.join().expect("releaser panicked");
    holder.join().expect("holder panicked");
}

/// The acquisition bound must never fire before the `wait_for_flush`
/// deadlock detector.
///
/// It pins the ordering invariant so a later "let's make the timeout
/// snappier" tweak cannot silently make a stuck flusher surface as an
/// inscrutable lock error instead of the purpose-built group-commit
/// timeout.
#[test]
fn test_acquire_timeout_default_strictly_exceeds_wait_timeout_max() {
    let config = GroupCommitConfig::default();
    assert!(
        config.acquire_timeout_ms > config.timeout_max_ms,
        "acquire_timeout_ms ({}) must strictly exceed timeout_max_ms ({})",
        config.acquire_timeout_ms,
        config.timeout_max_ms
    );
}

/// `acquire_timeout_ms = 0` is the documented escape hatch back to legacy
/// unbounded blocking.
///
/// It keeps the opt-out honest: an operator who disables the bound must
/// get genuine blocking, not a bound with a different number.
#[test]
fn test_acquire_timeout_zero_restores_unbounded_blocking() {
    let coord = Arc::new(GroupCommitCoordinator::with_defaults());
    coord.set_acquire_timeout_ms_for_test(0);

    let (release, holder) = hold_state_guard(&coord, LockSite::StartFlush);

    // The probe announces itself immediately BEFORE it starts acquiring:
    // without that handshake, `Empty` below could just mean the worker was
    // never scheduled, and the test would pass without ever entering the
    // `budget_ms == 0` branch.
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let probe = Arc::clone(&coord);
    let rx = spawn_probe(move || {
        let _ = started_tx.send(());
        probe.register_transaction()
    });
    started_rx
        .recv_timeout(WATCHDOG)
        .expect("the probe thread never started acquiring");

    // Longer than any plausible misfiring bound (the other tests use
    // 200ms), and the guard is still held throughout.
    thread::sleep(Duration::from_millis(400));
    assert!(
        matches!(rx.try_recv(), Err(TryRecvError::Empty)),
        "with the bound disabled the acquisition must still be blocking"
    );

    let _ = release.send(());
    holder.join().expect("holder panicked");

    let result = rx
        .recv_timeout(WATCHDOG)
        .expect("the blocked acquisition must complete once the guard is released");
    assert!(
        result.is_ok(),
        "a blocking acquisition that finally wins the mutex must succeed: {result:?}"
    );
}

// ==================== Issue #3803: ladder fairness ====================

/// The probe ladder cap must be at most 2ms.
///
/// A waiter at the cap can sleep through a freed lock for one full cap.
/// In a standalone model with 64 threads and no think time, a 25ms cap
/// gave max waits of 77-200ms (Issue #3803).
#[test]
fn test_probe_ladder_cap_is_at_most_2ms() {
    assert!(
        ACQUIRE_PROBE_MAX <= Duration::from_millis(2),
        "ACQUIRE_PROBE_MAX is {ACQUIRE_PROBE_MAX:?}; the limit is 2ms (Issue #3803)"
    );
}

/// The ladder starts at 50µs, doubles, and stops at the cap.
#[test]
fn test_probe_ladder_schedule() {
    let mut schedule = vec![ACQUIRE_PROBE_INITIAL];
    while let Some(&last) = schedule.last() {
        if last == ACQUIRE_PROBE_MAX {
            break;
        }
        schedule.push(next_probe(last));
    }
    let micros: Vec<u128> = schedule.iter().map(Duration::as_micros).collect();
    assert_eq!(micros, [50, 100, 200, 400, 800, 1600, 2000]);
    assert_eq!(next_probe(ACQUIRE_PROBE_MAX), ACQUIRE_PROBE_MAX);
}

proptest::proptest! {
    /// The next sleep is not more than the cap. It is not less than the
    /// smaller of `current` and the cap. A large input does not cause a
    /// panic.
    #[test]
    fn prop_next_probe_is_monotone_and_capped(
        secs in proptest::prelude::any::<u64>(),
        nanos in 0u32..1_000_000_000,
    ) {
        let current = Duration::new(secs, nanos);
        let next = next_probe(current);
        proptest::prop_assert!(next <= ACQUIRE_PROBE_MAX);
        proptest::prop_assert!(next >= current.min(ACQUIRE_PROBE_MAX));
    }
}

/// A waiter at the ladder cap must get a freed lock in less than 6ms.
///
/// Each trial holds the guard long enough for the waiter to reach the
/// cap, then releases it. The test measures the time from release to
/// acquisition. The nine hold times are 3ms apart, so the releases fall
/// across one full 25ms sleep. The median of the trials must be less
/// than 6ms. With a 25ms cap the median is approximately 12ms.
///
/// Only Linux runs this test. Timer coalescing on macOS and Windows CI
/// runners can add many milliseconds to each wake. The two
/// deterministic tests above also pin the cap.
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "timer coalescing makes the timing unreliable"
)]
fn test_waiter_at_ladder_cap_takes_freed_lock_quickly() {
    const LIMIT: Duration = Duration::from_millis(6);
    let coord = Arc::new(GroupCommitCoordinator::with_defaults());
    let mut gaps = Vec::new();

    for hold_ms in (60u64..87).step_by(3) {
        // The holder sends the time at which it releases the guard. The
        // time is read before the drop, so a delay can only make the gap
        // larger.
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (held_tx, held_rx) = mpsc::channel::<()>();
        let (released_tx, released_rx) = mpsc::channel::<Instant>();
        let holder_coord = Arc::clone(&coord);
        let holder = thread::spawn(move || {
            let guard = holder_coord
                .lock_state(LockSite::StartFlush)
                .expect("holder acquires the guard");
            let _ = held_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(60));
            let released = Instant::now();
            drop(guard);
            let _ = released_tx.send(released);
        });
        held_rx.recv_timeout(WATCHDOG).expect("holder never held");

        let waiter_coord = Arc::clone(&coord);
        let acquired_rx =
            spawn_probe(move || waiter_coord.register_transaction().map(|_| Instant::now()));

        // Start the hold time when the waiter is on the contended path.
        let deadline = Instant::now() + WATCHDOG;
        while coord.waiters.load(Ordering::Relaxed) == 0 {
            assert!(Instant::now() < deadline, "waiter never contended");
            thread::sleep(Duration::from_micros(50));
        }
        thread::sleep(Duration::from_millis(hold_ms));
        let _ = release_tx.send(());

        let released = released_rx
            .recv_timeout(WATCHDOG)
            .expect("holder never released");
        let acquired = acquired_rx
            .recv_timeout(WATCHDOG)
            .expect("waiter never acquired")
            .expect("waiter acquisition failed");
        holder.join().expect("holder panicked");
        gaps.push(acquired.saturating_duration_since(released));
    }

    gaps.sort_unstable();
    let median = gaps[gaps.len() / 2];
    assert!(
        median < LIMIT,
        "median release-to-acquire gap {median:?} is not less than {LIMIT:?}; \
             all gaps {gaps:?} (Issue #3803)"
    );
}

/// `finish_flush` must release the state guard BEFORE notifying waiters.
///
/// RED: today the guard is still held at `notify_all`, so every woken
/// waiter immediately blocks again on the mutex the notifier owns — a
/// thundering herd against a held lock, and the probe records 2.
///
/// Fully deterministic and single-threaded: the probe try-locks from
/// inside `finish_flush` itself, so there is no timing window to lose.
#[test]
fn test_finish_flush_does_not_hold_state_guard_while_notifying() {
    let coord = GroupCommitCoordinator::with_defaults();
    coord
        .test_pre_notify_probe
        .store(true, std::sync::atomic::Ordering::Relaxed);

    let epoch = coord.start_flush().unwrap();
    coord.finish_flush(epoch, Ok(())).unwrap();

    assert_eq!(
        coord.test_pre_notify_try_lock_ok.load(Ordering::Relaxed),
        1,
        "finish_flush still held the state guard while calling notify_all \
             (probe: 1 = mutex free, 2 = would block, 0 = probe never ran)"
    );
}

// ==================== Original Tests (Updated for Result-based API) ====================

#[test]
fn test_new_coordinator() {
    let coord = GroupCommitCoordinator::new(10, 200);
    assert_eq!(coord.current_epoch().unwrap(), 1); // Start at 1 (flushed_epoch=0 means nothing flushed)
    assert_eq!(coord.flushed_epoch().unwrap(), 0);
    assert_eq!(coord.current_batch_size().unwrap(), 0);
}

#[test]
fn test_register_transaction() {
    let coord = GroupCommitCoordinator::new(10, 5);

    // Register transactions
    for i in 0..4 {
        let (epoch, should_flush) = coord.register_transaction().unwrap();
        assert_eq!(epoch, 1); // All in epoch 1
        assert!(!should_flush, "should not flush at batch size {}", i + 1);
    }

    // Fifth transaction should trigger flush
    let (epoch, should_flush) = coord.register_transaction().unwrap();
    assert_eq!(epoch, 1); // Still in epoch 1
    assert!(should_flush, "should flush when batch is full");
}

#[test]
fn test_mark_flushed_advances_epoch() {
    let coord = GroupCommitCoordinator::new(10, 100);

    coord.register_transaction().unwrap();
    coord.register_transaction().unwrap();

    assert_eq!(coord.current_epoch().unwrap(), 1); // Start at epoch 1
    assert_eq!(coord.current_batch_size().unwrap(), 2);

    coord.mark_flushed(Ok(())).unwrap();

    assert_eq!(coord.current_epoch().unwrap(), 2); // Advances to epoch 2
    assert_eq!(coord.flushed_epoch().unwrap(), 1); // Epoch 1 has been flushed
    assert_eq!(coord.current_batch_size().unwrap(), 0);
}

#[test]
fn test_wait_for_flush_success() {
    let coord = Arc::new(GroupCommitCoordinator::new(100, 100));
    let coord_clone = Arc::clone(&coord);

    let (epoch, _) = coord.register_transaction().unwrap();

    // Spawn a thread to mark flushed after a short delay
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(10));
        coord_clone.mark_flushed(Ok(())).unwrap();
    });

    // Wait should succeed
    let result = coord.wait_for_flush(epoch);
    assert!(result.is_ok());

    handle.join().unwrap();
}

#[test]
fn test_wait_for_flush_error_propagation() {
    let coord = Arc::new(GroupCommitCoordinator::new(100, 100));
    let coord_clone = Arc::clone(&coord);

    let (epoch, _) = coord.register_transaction().unwrap();

    // Spawn a thread to mark flushed with error
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(10));
        coord_clone
            .mark_flushed(Err(Error::Storage(StorageError::WalError {
                reason: "disk full".to_string(),
            })))
            .unwrap();
    });

    // Wait should return the error
    let result = coord.wait_for_flush(epoch);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("disk full"));

    handle.join().unwrap();
}

#[test]
fn test_wait_for_flush_timeout() {
    // Use a config with very short timeout for testing
    let config = GroupCommitConfig {
        max_delay_ms: 10,
        max_batch_size: 100,
        timeout_multiplier: 2, // 10 * 2 = 20ms
        timeout_base_ms: 10,   // + 10 = 30ms
        timeout_min_ms: 20,    // clamp min
        timeout_max_ms: 100,   // clamp max
        recent_errors_capacity: 1024,
        ..GroupCommitConfig::default()
    };
    let coord = GroupCommitCoordinator::with_config(config);

    let (epoch, _) = coord.register_transaction().unwrap();

    // Wait without anyone calling mark_flushed - should timeout quickly
    let start = std::time::Instant::now();
    let result = coord.wait_for_flush(epoch);
    let elapsed = start.elapsed();

    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("timeout"));

    // Verify it didn't take 10 seconds (default timeout)
    assert!(elapsed < Duration::from_millis(500));
}

#[test]
fn test_multiple_waiters() {
    let coord = Arc::new(GroupCommitCoordinator::new(100, 100));

    // Register multiple transactions
    let mut epochs = Vec::new();
    for _ in 0..5 {
        let (epoch, _) = coord.register_transaction().unwrap();
        epochs.push(epoch);
    }

    // All should be same epoch (epoch 1)
    assert!(epochs.iter().all(|&e| e == 1));

    // Spawn multiple waiting threads
    let mut handles = Vec::new();
    for _ in 0..5 {
        let coord_clone = Arc::clone(&coord);
        handles.push(thread::spawn(move || coord_clone.wait_for_flush(1))); // Wait for epoch 1
    }

    // Let them start waiting
    thread::sleep(Duration::from_millis(10));

    // Mark flushed
    coord.mark_flushed(Ok(())).unwrap();

    // All should succeed
    for handle in handles {
        let result = handle.join().unwrap();
        assert!(result.is_ok());
    }
}

#[test]
fn test_multiple_epochs() {
    let coord = GroupCommitCoordinator::new(10, 100);

    // First batch at epoch 1
    coord.register_transaction().unwrap();
    coord.register_transaction().unwrap();
    coord.mark_flushed(Ok(())).unwrap();

    assert_eq!(coord.current_epoch().unwrap(), 2); // Advanced to epoch 2

    // Second batch at epoch 2
    let (epoch, _) = coord.register_transaction().unwrap();
    assert_eq!(epoch, 2);

    coord.mark_flushed(Ok(())).unwrap();
    assert_eq!(coord.current_epoch().unwrap(), 3); // Advanced to epoch 3
}

#[test]
fn test_should_flush() {
    let coord = GroupCommitCoordinator::new(10, 3);

    assert!(!coord.should_flush().unwrap());

    coord.register_transaction().unwrap();
    assert!(!coord.should_flush().unwrap());

    coord.register_transaction().unwrap();
    assert!(!coord.should_flush().unwrap());

    coord.register_transaction().unwrap();
    assert!(coord.should_flush().unwrap());
}

#[test]
fn test_max_delay() {
    let coord = GroupCommitCoordinator::new(42, 100);
    assert_eq!(coord.max_delay(), Duration::from_millis(42));
}

#[test]
fn test_with_defaults() {
    let coord = GroupCommitCoordinator::with_defaults();
    assert_eq!(
        coord.max_delay(),
        Duration::from_millis(DEFAULT_GROUP_COMMIT_MAX_DELAY_MS)
    );
    // Can't easily test max_batch_size without registering 200 transactions
}

#[test]
fn test_custom_timeout_config() {
    let config = GroupCommitConfig {
        max_delay_ms: 1,
        max_batch_size: 100,
        timeout_multiplier: 2,
        timeout_base_ms: 10,
        timeout_min_ms: 20,
        timeout_max_ms: 100,
        recent_errors_capacity: 1024,
        ..GroupCommitConfig::default()
    };
    let coord = GroupCommitCoordinator::with_config(config);

    let (epoch, _) = coord.register_transaction().unwrap();

    // Formula: clamp(1 * 2 + 10, 20, 100) = 20ms
    // Wait without anyone calling mark_flushed - should timeout quickly
    let start = std::time::Instant::now();
    let result = coord.wait_for_flush(epoch);
    let elapsed = start.elapsed();

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("timeout"));
    // Should be around 20ms. Let's check it's within a reasonable range.
    // We use a generous upper bound for slow CI.
    // We use a relaxed lower bound (5ms) to handle Windows CI scheduler jitter.
    assert!(elapsed >= Duration::from_millis(5));
    assert!(elapsed < Duration::from_millis(500));
}

#[test]
fn test_error_history_eviction() {
    // Config with very small history
    let config = GroupCommitConfig {
        max_delay_ms: 10,
        max_batch_size: 100,
        timeout_multiplier: 2,
        timeout_base_ms: 10,
        timeout_min_ms: 20,
        timeout_max_ms: 1000,
        recent_errors_capacity: 2, // Only keep 2 recent errors
        ..GroupCommitConfig::default()
    };
    let coord = GroupCommitCoordinator::with_config(config);

    // Epoch 1 fails
    let epoch1 = coord.start_flush().unwrap();
    coord
        .finish_flush(
            epoch1,
            Err(Error::Storage(StorageError::WalError {
                reason: "Fail 1".to_string(),
            })),
        )
        .unwrap();

    // Epoch 2 fails
    let epoch2 = coord.start_flush().unwrap();
    coord
        .finish_flush(
            epoch2,
            Err(Error::Storage(StorageError::WalError {
                reason: "Fail 2".to_string(),
            })),
        )
        .unwrap();

    // Epoch 3 fails (Evicts Epoch 1)
    let epoch3 = coord.start_flush().unwrap();
    coord
        .finish_flush(
            epoch3,
            Err(Error::Storage(StorageError::WalError {
                reason: "Fail 3".to_string(),
            })),
        )
        .unwrap();

    // Check Epoch 1 - Should be unknown/evicted
    let result1 = coord.wait_for_flush(epoch1);
    assert!(result1.is_err());
    assert!(
        result1
            .unwrap_err()
            .to_string()
            .contains("evicted from error history")
    );

    // Check Epoch 2 - Should be known error
    let result2 = coord.wait_for_flush(epoch2);
    assert!(result2.is_err());
    assert!(result2.unwrap_err().to_string().contains("Fail 2"));

    // Check Epoch 3 - Should be known error
    let result3 = coord.wait_for_flush(epoch3);
    assert!(result3.is_err());
    assert!(result3.unwrap_err().to_string().contains("Fail 3"));
}

#[test]
fn test_flush_race_condition() {
    let coord = GroupCommitCoordinator::new(100, 100);

    // 1. Transaction A registers (Epoch 1)
    let (epoch_a, _) = coord.register_transaction().unwrap();
    assert_eq!(epoch_a, 1);

    // 2. Flush starts (Epoch 1 is being flushed)
    // This advances current_epoch to 2
    let flushing_epoch = coord.start_flush().unwrap();
    assert_eq!(flushing_epoch, 1);
    assert_eq!(coord.current_epoch().unwrap(), 2);

    // 3. Transaction B registers (Should be Epoch 2)
    // Because start_flush advanced the epoch, B is not part of the current flush
    let (epoch_b, _) = coord.register_transaction().unwrap();
    assert_eq!(epoch_b, 2);

    // 4. Flush finishes successfully
    coord.finish_flush(flushing_epoch, Ok(())).unwrap();

    // 5. Transaction A should be done
    assert!(coord.wait_for_flush(epoch_a).is_ok());

    // 6. Transaction B should NOT be done (it needs Epoch 2 flush)
    // We expect it to timeout if we wait, but we can just check flushed_epoch
    assert_eq!(coord.flushed_epoch().unwrap(), 1);

    // 7. Flush Epoch 2
    let flushing_epoch_2 = coord.start_flush().unwrap();
    assert_eq!(flushing_epoch_2, 2);
    coord.finish_flush(flushing_epoch_2, Ok(())).unwrap();

    // 8. Transaction B should be done
    assert!(coord.wait_for_flush(epoch_b).is_ok());
}

#[test]
fn test_wait_for_flush_deadline_enforcement() {
    // Config: timeout ~100ms
    let config = GroupCommitConfig {
        max_delay_ms: 10,
        max_batch_size: 100,
        timeout_multiplier: 1, // 10ms
        timeout_base_ms: 10,   // + 10ms = 20ms
        timeout_min_ms: 50,    // clamp min -> 50ms
        timeout_max_ms: 200,   // clamp max -> 200ms
        recent_errors_capacity: 1024,
        ..GroupCommitConfig::default()
    };

    let coord = Arc::new(GroupCommitCoordinator::with_config(config));
    let coord_clone = Arc::clone(&coord);

    // Register a transaction for Epoch 1
    let (epoch, _) = coord.register_transaction().unwrap();

    // Spawn a thread that keeps triggering "spurious" wakeups every 10ms
    thread::spawn(move || {
        let start = std::time::Instant::now();
        // Run for 500ms (10x the timeout)
        while start.elapsed() < Duration::from_millis(500) {
            thread::sleep(Duration::from_millis(10));
            // Finish a future epoch (100) triggers notify_all but doesn't advance flushed_epoch
            let _ = coord_clone.finish_flush(100, Ok(()));
        }
    });

    let start = std::time::Instant::now();
    let result = coord.wait_for_flush(epoch);
    let elapsed = start.elapsed();

    // Should fail fast (~50ms) with timeout error
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("timeout"));

    // If bug exists, it will wait ~500ms (or whatever the thread runs for)
    // If fix works, it will timeout around 50ms.
    // We set threshold at 150ms to be safe for CI.
    assert!(
        elapsed < Duration::from_millis(150),
        "Wait took {elapsed:?}, expected < 150ms"
    );
}
