use super::*;

fn sealed() -> LsnHoleLedger {
    let ledger = LsnHoleLedger::new();
    ledger.seal(|| 1);
    ledger
}

#[test]
fn empty_ledger_covers_only_empty_ranges() {
    let ledger = sealed();
    assert!(ledger.is_settled(5, 5));
    assert!(!ledger.is_settled(5, 6));
}

#[test]
fn recorded_hole_is_settled_and_neighbors_are_not() {
    let ledger = sealed();
    ledger.record(10, 13);
    assert!(ledger.is_settled(10, 13));
    assert!(ledger.is_settled(11, 12));
    assert!(!ledger.is_settled(9, 13));
    assert!(!ledger.is_settled(10, 14));
}

#[test]
fn adjacent_holes_merge_and_cover_a_joint_gap() {
    let ledger = sealed();
    ledger.record(10, 12);
    ledger.record(12, 15);
    ledger.record(7, 10);
    assert_eq!(ledger.len(), 1);
    assert!(ledger.is_settled(7, 15));
}

#[test]
fn gap_with_a_live_lsn_inside_is_not_settled() {
    let ledger = sealed();
    ledger.record(10, 12);
    ledger.record(13, 15);
    assert!(!ledger.is_settled(10, 15), "LSN 12 can still be written");
}

#[test]
fn empty_record_does_nothing() {
    let ledger = sealed();
    ledger.record(5, 5);
    ledger.record(6, 4);
    assert_eq!(ledger.len(), 0);
}

#[test]
fn forget_below_removes_only_lower_holes() {
    let ledger = sealed();
    ledger.record(5, 7);
    ledger.record(10, 12);
    ledger.forget_below(7);
    assert_eq!(ledger.len(), 1);
    assert!(!ledger.is_settled(5, 7));
    assert!(ledger.is_settled(10, 12));
}

#[test]
fn ledger_is_bounded_and_drops_the_lowest_hole() {
    let ledger = sealed();
    for i in 0..=MAX_RECORDED_HOLES as u64 {
        ledger.record(i * 2 + 10, i * 2 + 11);
    }
    assert_eq!(ledger.len(), MAX_RECORDED_HOLES);
    assert!(!ledger.is_settled(10, 11), "the lowest hole is dropped");
    let top = MAX_RECORDED_HOLES as u64 * 2 + 10;
    assert!(ledger.is_settled(top, top + 1));
}

#[test]
fn reservation_records_the_unplaced_tail() {
    let ledger = sealed();
    {
        let mut r = LsnReservation::new(&ledger, LSN(20), 5);
        r.placed();
        r.placed();
    }
    assert!(ledger.is_settled(22, 25));
    assert!(!ledger.is_settled(21, 22), "placed LSNs are not holes");
}

#[test]
fn fully_placed_reservation_records_nothing() {
    let ledger = sealed();
    {
        let mut r = LsnReservation::new(&ledger, LSN(20), 2);
        r.placed();
        r.placed();
    }
    assert_eq!(ledger.len(), 0);
}

#[test]
fn reservation_records_on_panic() {
    let ledger = sealed();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _r = LsnReservation::new(&ledger, LSN(30), 3);
        panic!("appender failed");
    }));
    assert!(result.is_err());
    assert!(ledger.is_settled(30, 33));
}

/// Holes survive a restart through the sidecar.
#[test]
fn holes_persist_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ledger = LsnHoleLedger::open(dir.path());
        ledger.seal(|| 1);
        ledger.record(10, 12);
        ledger.record(20, 21);
    }
    let ledger = LsnHoleLedger::open(dir.path());
    assert!(!ledger.is_settled(10, 12), "not used before the seal");
    ledger.seal(|| 100);
    assert!(ledger.is_settled(10, 12));
    assert!(ledger.is_settled(20, 21));
}

/// A restored hole at or above the seed can be allocated again, so the
/// seal removes it, also from the sidecar.
#[test]
fn seal_removes_restored_lsns_at_or_above_the_seed() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ledger = LsnHoleLedger::open(dir.path());
        ledger.seal(|| 1);
        ledger.record(10, 12);
        ledger.record(50, 60);
    }
    {
        let ledger = LsnHoleLedger::open(dir.path());
        ledger.seal(|| 55);
        assert!(ledger.is_settled(10, 12));
        assert!(ledger.is_settled(50, 55));
        assert!(!ledger.is_settled(55, 56));
    }
    // The next process with a higher seed must not get [55, 60) back.
    let ledger = LsnHoleLedger::open(dir.path());
    ledger.seal(|| 1000);
    assert!(ledger.is_settled(50, 55));
    assert!(!ledger.is_settled(55, 60));
}

/// The seal runs once.
#[test]
fn seal_runs_once() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ledger = LsnHoleLedger::open(dir.path());
        ledger.seal(|| 1);
        ledger.record(10, 20);
    }
    let ledger = LsnHoleLedger::open(dir.path());
    ledger.seal(|| 100);
    ledger.seal(|| 5);
    assert!(ledger.is_settled(10, 20));
}

/// If the seal cannot rewrite the sidecar, it deletes it: the next process
/// must not trust holes that this process can fill.
#[test]
fn seal_deletes_a_sidecar_it_cannot_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ledger = LsnHoleLedger::open(dir.path());
        ledger.seal(|| 1);
        ledger.record(50, 60);
    }
    let ledger = LsnHoleLedger::open(dir.path());
    ledger.fail_persist.store(true, Ordering::Relaxed);
    ledger.seal(|| 55);
    assert!(ledger.is_settled(50, 55), "memory stays correct");
    assert!(
        !dir.path().join(HOLES_FILE).exists(),
        "the stale file is gone"
    );
}

/// `clear` removes all holes, also from the sidecar.
#[test]
fn clear_removes_holes_from_memory_and_disk() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ledger = LsnHoleLedger::open(dir.path());
        ledger.seal(|| 1);
        ledger.record(10, 12);
        ledger.clear();
        assert!(!ledger.is_settled(10, 12));
    }
    let ledger = LsnHoleLedger::open(dir.path());
    ledger.seal(|| 100);
    assert!(!ledger.is_settled(10, 12));
}

/// A bad sidecar gives an empty ledger, never a wrong hole.
#[test]
fn bad_sidecar_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    for bad in [
        &b"not json"[..],
        br#"{"version":2,"holes":[[1,5]]}"#,
        br#"{"version":1,"holes":[[1]]}"#,
        br#"{"version":1,"holes":"x"}"#,
    ] {
        std::fs::write(dir.path().join(HOLES_FILE), bad).unwrap();
        let ledger = LsnHoleLedger::open(dir.path());
        ledger.seal(|| 100);
        assert!(!ledger.is_settled(1, 5), "{}", String::from_utf8_lossy(bad));
    }
}

mod model {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeSet;

    proptest! {
        /// The ledger agrees with a plain set of hole LSNs, for any mix
        /// of records and prunes.
        #[test]
        fn ledger_matches_a_set_model(
            ops in prop::collection::vec((any::<bool>(), 1u64..60, 0u64..6), 0..40),
            queries in prop::collection::vec((1u64..70, 0u64..12), 1..40),
        ) {
            let ledger = sealed();
            let mut holes = BTreeSet::new();
            for (is_record, a, len) in ops {
                if is_record {
                    ledger.record(a, a + len);
                    holes.extend(a..a + len);
                } else {
                    ledger.forget_below(a);
                    // A hole goes only when all of it is below `a`.
                    for (s, e) in runs_of(&holes) {
                        if e <= a {
                            for l in s..e {
                                holes.remove(&l);
                            }
                        }
                    }
                }
            }
            for (start, len) in queries {
                let end = start + len;
                let expected = (start..end).all(|l| holes.contains(&l));
                prop_assert_eq!(ledger.is_settled(start, end), expected, "[{}, {})", start, end);
            }
        }
    }

    /// Maximal runs `[s, e)` of consecutive LSNs in `set`.
    fn runs_of(set: &BTreeSet<u64>) -> Vec<(u64, u64)> {
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for &l in set {
            match runs.last_mut() {
                Some((_, e)) if *e == l => *e += 1,
                _ => runs.push((l, l + 1)),
            }
        }
        runs
    }
}
