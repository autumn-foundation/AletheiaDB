use super::*;
use crate::core::temporal::time;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};

fn ts(wallclock: i64, logical: u32) -> Timestamp {
    HybridTimestamp::new_unchecked(wallclock, logical)
}

/// A commit as the write path performs one: derive strictly-greater from
/// whatever frontier we are handed.
fn commit_on(clock: &CommitClock) -> Timestamp {
    let mut guard = clock.lock().expect("clock");
    let commit = guard
        .advance_with(|base| {
            let now = time::now().wallclock();
            base.send(now).map_err(crate::core::error::Error::Temporal)
        })
        .expect("advance");
    guard.publish_applied(commit);
    commit
}

#[test]
fn packing_round_trips_including_the_extremes() {
    for case in [
        ts(0, 0),
        ts(1, 1),
        ts(-1, 0),
        ts(i64::MIN, 0),
        ts(i64::MAX, u32::MAX),
        ts(1_800_000_000_000_000, 4_096),
        time::now(),
    ] {
        assert_eq!(unpack(pack(case)), case, "round trip failed for {case}");
    }
}

#[test]
fn packed_order_matches_timestamp_order() {
    // Ordered ascending, and deliberately straddling zero so the sign-bias
    // is exercised rather than assumed.
    let ordered = [
        ts(i64::MIN, 0),
        ts(-5, 0),
        ts(-5, 7),
        ts(0, 0),
        ts(0, 1),
        ts(17, 0),
        ts(i64::MAX, u32::MAX),
    ];
    for pair in ordered.windows(2) {
        assert!(pair[0] < pair[1], "test data not ascending");
        assert!(
            pack(pair[0]) < pack(pair[1]),
            "packed order disagrees with Ord for {} vs {}",
            pair[0],
            pair[1]
        );
    }
}

#[test]
fn reports_whether_the_cell_is_lock_free() {
    // Not an assertion: correctness does not depend on it, but a silent
    // fallback to portable-atomic's own locking would quietly undo the
    // point of this type, so make it visible in test output.
    println!(
        "AtomicU128 lock-free on this target: {}",
        CommitClock::is_lock_free()
    );
}

#[test]
fn quiescent_reads_never_go_backwards_and_do_move_forward() {
    // Reads share a standing reservation within one clock tick, so
    // consecutive snapshots may be equal -- that is the optimization. What
    // must hold is that they never regress, and that they do advance once
    // the wallclock moves, or an idle database would freeze its snapshot
    // and never show a fact whose valid time starts later.
    let clock = CommitClock::new(time::now());
    let first = clock.snapshot_for_read().expect("snapshot");
    let mut previous = first;
    let mut shared = 0;
    for _ in 0..1_000 {
        let next = clock.snapshot_for_read().expect("snapshot");
        assert!(
            next >= previous,
            "snapshots must never regress: {next} < {previous}"
        );
        if next == previous {
            shared += 1;
        }
        previous = next;
    }
    assert!(
        shared > 0,
        "no snapshot was shared, so the fast path never engaged"
    );

    // Now let the wallclock move and confirm the reservation refreshes.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let after_idle = clock.snapshot_for_read().expect("snapshot");
    assert!(
        after_idle > previous,
        "a standing reservation must refresh once the wallclock passes it: \
             {after_idle} !> {previous}"
    );
}

#[test]
fn an_unapplied_commit_is_invisible_and_an_applied_one_is_visible() {
    let clock = CommitClock::new(time::now());

    let mut guard = clock.lock().expect("clock");
    let commit = guard
        .advance_with(|base| {
            base.send(time::now().wallclock())
                .map_err(crate::core::error::Error::Temporal)
        })
        .expect("advance");

    // Sequenced but not applied: a reader must land exactly ON the commit
    // stamp, which the strict-less-than visibility check treats as unseen.
    let during = clock.snapshot_for_read().expect("snapshot");
    assert_eq!(
        during, commit,
        "a reader must not be handed a stamp past an unapplied commit"
    );
    // Spelled as the MVCC predicate itself so the assertion reads the way
    // the visibility rule does, rather than as an inverted comparison.
    let visible = commit < during;
    assert!(!visible, "unapplied commit must not be visible");

    guard.publish_applied(commit);
    drop(guard);

    // Applied: now a reader must be able to see it.
    let after = clock.snapshot_for_read().expect("snapshot");
    assert!(
        commit < after,
        "an applied commit must be visible: {commit} !< {after}"
    );
}

#[test]
fn an_aborted_commit_leaves_the_clock_correct_not_merely_safe() {
    let clock = CommitClock::new(time::now());
    let applied_before = clock.applied();

    // Advance the frontier, then abort without publishing.
    {
        let mut guard = clock.lock().expect("clock");
        guard
            .advance_with(|base| {
                base.send(time::now().wallclock())
                    .map_err(crate::core::error::Error::Temporal)
            })
            .expect("advance");
    }

    // Readers park on the abandoned stamp. That is correct: every applied
    // commit is strictly below it, and no commit at it exists.
    assert!(
        !clock.commit_in_flight(),
        "dropping the guard must clear the in-flight bit, or every later \
             read parks forever on a stamp that will never apply"
    );

    let stranded = clock.snapshot_for_read().expect("snapshot");
    assert_eq!(stranded, clock.load());
    assert!(applied_before < stranded);
    assert_eq!(clock.applied(), applied_before, "abort must not publish");

    // And the next real commit closes the gap.
    let next = commit_on(&clock);
    assert!(
        next > stranded,
        "next commit must clear the abandoned stamp"
    );
    let after = clock.snapshot_for_read().expect("snapshot");
    assert!(next < after, "and become visible once applied");
}

#[test]
fn a_reservation_never_collides_with_a_later_commit() {
    // The reservation exists to stop a same-tick commit from recomputing
    // the reader's exact stamp, which would close a superseded version's
    // interval at [C1, S) and hide it from the reader that reserved S.
    let clock = CommitClock::new(time::now());
    for _ in 0..2_000 {
        let snapshot = clock.snapshot_for_read().expect("snapshot");
        let commit = commit_on(&clock);
        assert!(
            commit > snapshot,
            "commit {commit} must sort strictly after reserved snapshot {snapshot}"
        );
    }
}

/// The invariant that makes the lock-free read path safe, stated directly:
/// a snapshot is never past the allocation frontier, and the frontier
/// always carries an in-flight commit's stamp. A single-frontier design --
/// reader computes `max(now, f+1)` unconditionally -- violates this and
/// this test is what catches it.
#[test]
fn concurrent_readers_never_outrun_an_in_flight_commit() {
    let clock = Arc::new(CommitClock::new(time::now()));
    let stop = Arc::new(AtomicBool::new(false));
    // The in-flight commit stamp, packed; 0 means "none in flight".
    let in_flight = Arc::new(portable_atomic::AtomicU128::new(0));
    let violations = Arc::new(AtomicU64::new(0));
    let observations = Arc::new(AtomicU64::new(0));

    let writer = {
        let clock = Arc::clone(&clock);
        let stop = Arc::clone(&stop);
        let in_flight = Arc::clone(&in_flight);
        std::thread::spawn(move || {
            let mut commits = 0u64;
            while !stop.load(AtomicOrdering::Relaxed) {
                let mut guard = clock.lock().expect("clock");
                let commit = guard
                    .advance_with(|base| {
                        base.send(time::now().wallclock())
                            .map_err(crate::core::error::Error::Temporal)
                    })
                    .expect("advance");
                in_flight.store(pack(commit), AtomicOrdering::Release);
                // Stand in for guards + WAL + fsync + apply: a window in
                // which the commit is sequenced but absent from storage.
                for _ in 0..64 {
                    std::hint::spin_loop();
                }
                in_flight.store(0, AtomicOrdering::Release);
                guard.publish_applied(commit);
                commits += 1;
            }
            commits
        })
    };

    let readers: Vec<_> = (0..4)
        .map(|_| {
            let clock = Arc::clone(&clock);
            let stop = Arc::clone(&stop);
            let in_flight = Arc::clone(&in_flight);
            let violations = Arc::clone(&violations);
            let observations = Arc::clone(&observations);
            std::thread::spawn(move || {
                while !stop.load(AtomicOrdering::Relaxed) {
                    let snapshot = clock.snapshot_for_read().expect("snapshot");
                    let packed = in_flight.load(AtomicOrdering::Acquire);
                    if packed != 0 {
                        observations.fetch_add(1, AtomicOrdering::Relaxed);
                        // A commit is in flight and NOT in storage. If our
                        // snapshot sorts after it, MVCC would call it
                        // visible and the read would find nothing.
                        if unpack(packed) < snapshot {
                            violations.fetch_add(1, AtomicOrdering::Relaxed);
                        }
                    }
                    // Frontier-bound invariant: holds unconditionally.
                    assert!(
                        snapshot <= clock.load(),
                        "snapshot {snapshot} outran the allocation frontier"
                    );
                }
            })
        })
        .collect();

    std::thread::sleep(std::time::Duration::from_millis(300));
    stop.store(true, AtomicOrdering::Relaxed);

    let commits = writer.join().expect("writer");
    for reader in readers {
        reader.join().expect("reader");
    }

    assert!(commits > 0, "writer made no progress");
    assert!(
        observations.load(AtomicOrdering::Relaxed) > 0,
        "test never observed an in-flight commit, so it proved nothing \
             (commits: {commits})"
    );
    assert_eq!(
        violations.load(AtomicOrdering::Relaxed),
        0,
        "readers were handed snapshots past an unapplied commit"
    );
}

#[test]
fn concurrent_reads_are_monotonic_and_a_later_commit_still_outranks_them_all() {
    // Readers deliberately SHARE a reservation now, so uniqueness is not the
    // property to test. What still has to hold -- and is what the
    // reservation exists for -- is that no commit ever lands on a stamp
    // already handed to a reader.
    let clock = Arc::new(CommitClock::new(time::now()));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let clock = Arc::clone(&clock);
            std::thread::spawn(move || {
                let mut seen = Vec::with_capacity(5_000);
                let mut previous: Option<Timestamp> = None;
                for _ in 0..5_000 {
                    let s = clock.snapshot_for_read().expect("snapshot");
                    if let Some(p) = previous {
                        assert!(s >= p, "a thread saw its snapshots regress: {s} < {p}");
                    }
                    previous = Some(s);
                    seen.push(s);
                }
                seen
            })
        })
        .collect();

    let all: Vec<Timestamp> = handles
        .into_iter()
        .flat_map(|h| h.join().expect("reader"))
        .collect();

    let highest = *all.iter().max().expect("snapshots");
    let commit = commit_on(&clock);
    assert!(
        commit > highest,
        "a commit landed at or below a snapshot already handed out: \
             {commit} !> {highest}"
    );
}

#[test]
fn reset_installs_both_frontiers() {
    let clock = CommitClock::new(time::now());
    commit_on(&clock);
    let target = ts(1_700_000_000_000_000, 0);
    clock.reset_to(target).expect("reset");
    assert_eq!(clock.load(), target);
    assert_eq!(clock.applied(), target);
    // And the clock is quiescent again, so reads reserve forward from it.
    let snapshot = clock.snapshot_for_read().expect("snapshot");
    assert!(snapshot > target);
}
