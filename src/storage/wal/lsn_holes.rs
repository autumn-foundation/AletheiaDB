//! Ledger of LSNs that no write will fill (Issue #3897).
//!
//! An append reserves its LSNs before it places any entry. When the append
//! fails, the unplaced LSNs stay empty for good. The replication feed needs
//! to know which gaps are permanent, so that it can skip them. A gap that is
//! not permanent (an entry still in a stripe ring) must never be skipped.
//!
//! A gap is *settled* when each LSN in it is one of:
//! - below the floor: this process never allocated it, so no write in this
//!   process can fill it;
//! - in a recorded hole: an append in this process reserved it and gave up.
//!
//! The ledger is in memory. After a restart, the floor covers each earlier
//! hole. The mutex is a leaf lock: no code takes another lock while it holds
//! it.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::LSN;

/// Maximum number of disjoint holes kept. Each failed append adds at most one.
/// When the ledger is full, the lowest hole is removed.
pub(crate) const MAX_RECORDED_HOLES: usize = 4096;

/// The set of settled LSN gaps. See the module docs.
pub(crate) struct LsnHoleLedger {
    /// LSNs below this value were not allocated by this process.
    floor: AtomicU64,
    /// Recorded holes: `start -> end` (half-open). Disjoint, not adjacent.
    holes: Mutex<BTreeMap<u64, u64>>,
    /// Set after the first removal for a full ledger is logged.
    overflow_logged: AtomicBool,
}

impl LsnHoleLedger {
    /// An empty ledger. The floor is LSN 1 (the first LSN).
    pub(crate) fn new() -> Self {
        Self {
            floor: AtomicU64::new(1),
            holes: Mutex::new(BTreeMap::new()),
            overflow_logged: AtomicBool::new(false),
        }
    }

    /// Raise the floor to `lsn`. Call only where the allocator is seeded,
    /// before any append (the `set_next_lsn` contract). The floor never goes
    /// down.
    pub(crate) fn raise_floor(&self, lsn: u64) {
        self.floor.fetch_max(lsn, Ordering::AcqRel);
    }

    /// Record `[start, end)` as a hole. An empty range does nothing.
    ///
    /// Merges with adjacent holes. When the ledger is full, the lowest hole
    /// is removed: a replica that still needs it then waits at it.
    pub(crate) fn record(&self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let mut holes = self.lock();
        let (mut start, mut end) = (start, end);
        // A hole that ends at or after `start` and starts at or before `end`
        // touches the new one. Holes are disjoint, so at most one starts
        // before `start`.
        if let Some((&s, &e)) = holes.range(..=start).next_back()
            && e >= start
        {
            start = s;
            end = end.max(e);
            holes.remove(&s);
        }
        while let Some((&s, &e)) = holes.range(start..=end).next() {
            end = end.max(e);
            holes.remove(&s);
        }
        holes.insert(start, end);
        if holes.len() > MAX_RECORDED_HOLES
            && let Some((s, e)) = holes.pop_first()
            && !self.overflow_logged.swap(true, Ordering::Relaxed)
        {
            super::log_wal_diagnostic(&format!(
                "LSN hole ledger is full ({MAX_RECORDED_HOLES} holes): removed hole [{s}, {e}). \
                 A replica behind a removed hole waits at it until the primary restarts. \
                 Later removals are not logged (Issue #3897)."
            ));
        }
    }

    /// Whether each LSN in `[start, end)` is settled. An empty range is
    /// settled.
    pub(crate) fn is_settled(&self, start: u64, end: u64) -> bool {
        let cursor = start.max(self.floor());
        if cursor >= end {
            return true;
        }
        let holes = self.lock();
        // Holes are disjoint and not adjacent, so one hole must cover the
        // whole remainder.
        holes
            .range(..=cursor)
            .next_back()
            .is_some_and(|(_, &e)| e >= end)
    }

    /// Remove each hole that ends at or below `lsn`. The feed calls this with
    /// the lowest retained LSN: a replica below it must resync anyway.
    pub(crate) fn forget_below(&self, lsn: u64) {
        let mut holes = self.lock();
        holes.retain(|_, &mut e| e > lsn);
    }

    /// Number of recorded holes.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, u64>> {
        self.holes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn floor(&self) -> u64 {
        self.floor.load(Ordering::Acquire)
    }
}

impl Default for LsnHoleLedger {
    fn default() -> Self {
        Self::new()
    }
}

/// A band of reserved LSNs. Call [`Self::placed`] after each entry goes into
/// a ring, in LSN order. On drop, the LSNs not placed become a hole.
///
/// This covers every early return and a panic between the reservation and the
/// placement.
pub(crate) struct LsnReservation<'a> {
    ledger: &'a LsnHoleLedger,
    next: u64,
    end: u64,
}

impl<'a> LsnReservation<'a> {
    /// Reserve `[first, first + count)`.
    pub(crate) fn new(ledger: &'a LsnHoleLedger, first: LSN, count: u64) -> Self {
        Self {
            ledger,
            next: first.0,
            end: first.0.saturating_add(count),
        }
    }

    /// The next reserved LSN is now in a ring.
    #[inline]
    pub(crate) fn placed(&mut self) {
        self.next = self.next.saturating_add(1).min(self.end);
    }
}

impl Drop for LsnReservation<'_> {
    fn drop(&mut self) {
        if self.next < self.end {
            self.ledger.record(self.next, self.end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_ledger_settles_only_empty_ranges() {
        let ledger = LsnHoleLedger::new();
        assert!(ledger.is_settled(5, 5));
        assert!(!ledger.is_settled(5, 6));
    }

    #[test]
    fn recorded_hole_is_settled_and_neighbors_are_not() {
        let ledger = LsnHoleLedger::new();
        ledger.record(10, 13);
        assert!(ledger.is_settled(10, 13));
        assert!(ledger.is_settled(11, 12));
        assert!(!ledger.is_settled(9, 13));
        assert!(!ledger.is_settled(10, 14));
    }

    #[test]
    fn adjacent_holes_merge_and_cover_a_joint_gap() {
        let ledger = LsnHoleLedger::new();
        ledger.record(10, 12);
        ledger.record(12, 15);
        ledger.record(7, 10);
        assert_eq!(ledger.len(), 1);
        assert!(ledger.is_settled(7, 15));
    }

    #[test]
    fn gap_with_a_live_lsn_inside_is_not_settled() {
        let ledger = LsnHoleLedger::new();
        ledger.record(10, 12);
        ledger.record(13, 15);
        assert!(!ledger.is_settled(10, 15), "LSN 12 can still be written");
    }

    #[test]
    fn floor_settles_lower_lsns_and_joins_holes_above_it() {
        let ledger = LsnHoleLedger::new();
        ledger.raise_floor(100);
        assert!(ledger.is_settled(1, 100));
        assert!(!ledger.is_settled(99, 101));
        ledger.record(100, 102);
        assert!(ledger.is_settled(90, 102));
        // The floor never goes down.
        ledger.raise_floor(50);
        assert!(ledger.is_settled(60, 100));
    }

    #[test]
    fn empty_record_does_nothing() {
        let ledger = LsnHoleLedger::new();
        ledger.record(5, 5);
        ledger.record(6, 4);
        assert_eq!(ledger.len(), 0);
    }

    #[test]
    fn forget_below_removes_only_lower_holes() {
        let ledger = LsnHoleLedger::new();
        ledger.record(5, 7);
        ledger.record(10, 12);
        ledger.forget_below(7);
        assert_eq!(ledger.len(), 1);
        assert!(!ledger.is_settled(5, 7));
        assert!(ledger.is_settled(10, 12));
    }

    #[test]
    fn ledger_is_bounded_and_drops_the_lowest_hole() {
        let ledger = LsnHoleLedger::new();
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
        let ledger = LsnHoleLedger::new();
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
        let ledger = LsnHoleLedger::new();
        {
            let mut r = LsnReservation::new(&ledger, LSN(20), 2);
            r.placed();
            r.placed();
        }
        assert_eq!(ledger.len(), 0);
    }

    #[test]
    fn reservation_records_on_panic() {
        let ledger = LsnHoleLedger::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _r = LsnReservation::new(&ledger, LSN(30), 3);
            panic!("appender failed");
        }));
        assert!(result.is_err());
        assert!(ledger.is_settled(30, 33));
    }

    mod model {
        use super::*;
        use proptest::prelude::*;
        use std::collections::BTreeSet;

        proptest! {
            /// The ledger agrees with a plain set of settled LSNs, for any
            /// mix of holes, floor raises, and prunes.
            #[test]
            fn ledger_matches_a_set_model(
                ops in prop::collection::vec((0u8..3, 1u64..60, 0u64..6), 0..40),
                queries in prop::collection::vec((1u64..70, 0u64..12), 1..40),
            ) {
                let ledger = LsnHoleLedger::new();
                let mut holes = BTreeSet::new();
                let mut floor = 1u64;
                for (kind, a, len) in ops {
                    match kind {
                        0 => {
                            ledger.record(a, a + len);
                            holes.extend(a..a + len);
                        }
                        1 => {
                            ledger.raise_floor(a);
                            floor = floor.max(a);
                        }
                        _ => {
                            ledger.forget_below(a);
                            // A hole goes only when all of it is below `a`.
                            let runs = runs_of(&holes);
                            for (s, e) in runs {
                                if e <= a {
                                    for l in s..e {
                                        holes.remove(&l);
                                    }
                                }
                            }
                        }
                    }
                }
                for (start, len) in queries {
                    let end = start + len;
                    let expected = (start..end).all(|l| l < floor || holes.contains(&l));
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
}
