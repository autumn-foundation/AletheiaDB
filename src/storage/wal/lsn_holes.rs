//! Ledger of LSNs that no write will fill (Issue #3897).
//!
//! An append reserves its LSNs before it places any entry. When the append
//! fails, the unplaced LSNs stay empty for good. These are *holes*. The
//! replication feed skips a gap only when recorded holes cover all of it. A
//! gap that is not a recorded hole can be an entry that is still in a stripe
//! ring, or history that this WAL does not hold (after a promotion or a
//! truncation). The feed never skips such a gap.
//!
//! # Persistence
//!
//! The ledger writes its holes to a sidecar file (`lsn_holes.json` in the WAL
//! directory), so that a hole stays skippable after a restart. Before this
//! process allocates its first LSN, [`LsnHoleLedger::seal`] removes each
//! restored LSN at or above the allocator seed: this process can allocate
//! those LSNs again. Until the seal, restored holes are not used.
//!
//! # Locks
//!
//! `persist` comes before `state`. Both are leaf locks: no code takes another
//! AletheiaDB lock while it holds them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, Once};

use serde_json::{Value, json};

use super::LSN;

/// Maximum number of disjoint holes kept. Each failed append adds at most one.
/// When the ledger is full, the lowest hole is removed.
pub(crate) const MAX_RECORDED_HOLES: usize = 4096;

/// File name of the sidecar in the WAL directory.
pub(crate) const HOLES_FILE: &str = "lsn_holes.json";

const FILE_VERSION: u64 = 1;

#[derive(Default)]
struct State {
    /// Trusted holes: `start -> end` (half-open). Disjoint, not adjacent.
    holes: BTreeMap<u64, u64>,
    /// Holes read from the sidecar, not yet checked against the seed.
    restored: Vec<(u64, u64)>,
}

/// The set of recorded LSN holes. See the module docs.
pub(crate) struct LsnHoleLedger {
    /// Sidecar path. `None` keeps the ledger in memory only.
    path: Option<PathBuf>,
    state: Mutex<State>,
    /// Serializes sidecar writes.
    persist: Mutex<()>,
    sealed: Once,
    overflow_logged: AtomicBool,
    persist_error_logged: AtomicBool,
    /// Test only: make each sidecar write fail.
    #[cfg(test)]
    fail_persist: AtomicBool,
}

impl LsnHoleLedger {
    /// An empty ledger in memory only.
    pub(crate) fn new() -> Self {
        Self {
            path: None,
            state: Mutex::new(State::default()),
            persist: Mutex::new(()),
            sealed: Once::new(),
            overflow_logged: AtomicBool::new(false),
            persist_error_logged: AtomicBool::new(false),
            #[cfg(test)]
            fail_persist: AtomicBool::new(false),
        }
    }

    /// A ledger that persists to `{wal_dir}/lsn_holes.json`. It reads the
    /// holes that an earlier process wrote. A missing or bad file gives an
    /// empty ledger: the feed then waits at those holes, which is safe.
    pub(crate) fn open(wal_dir: &Path) -> Self {
        let path = wal_dir.join(HOLES_FILE);
        let restored = match std::fs::read(&path) {
            Ok(bytes) => parse_holes(&bytes).unwrap_or_else(|| {
                super::log_wal_diagnostic(&format!(
                    "ignored the LSN hole file {}: it is not valid. A replica can wait at \
                     an old hole (Issue #3897).",
                    path.display()
                ));
                Vec::new()
            }),
            Err(_) => Vec::new(),
        };
        let ledger = Self {
            path: Some(path),
            ..Self::new()
        };
        ledger.lock().restored = restored;
        ledger
    }

    /// Trust the restored holes below `seed`, the first LSN that this process
    /// can allocate. Remove the rest, also from the sidecar. Runs once; later
    /// calls do nothing. The WAL calls it before its first allocation.
    pub(crate) fn seal(&self, seed: impl FnOnce() -> u64) {
        self.sealed.call_once(|| {
            let seed = seed();
            let changed = {
                let mut state = self.lock();
                let restored = std::mem::take(&mut state.restored);
                let mut changed = false;
                for (start, end) in restored {
                    let clipped = end.min(seed);
                    changed |= clipped != end;
                    insert_merged(&mut state.holes, start, clipped);
                }
                changed
            };
            // A stale file could give a later process holes that this
            // process now fills. If the rewrite fails, delete the file.
            if changed
                && !self.persist()
                && let Some(path) = &self.path
                && let Err(e) = std::fs::remove_file(path)
            {
                super::log_wal_diagnostic(&format!(
                    "could not rewrite or remove the LSN hole file {}: {e}. Remove it by \
                     hand before the next start (Issue #3897).",
                    path.display()
                ));
            }
        });
    }

    /// Remove all holes, also from the sidecar. Promotion calls this: holes
    /// from an earlier life of this WAL are in an LSN space that another node
    /// now holds.
    pub(crate) fn clear(&self) {
        let had_holes = {
            let mut state = self.lock();
            let had = !state.holes.is_empty() || !state.restored.is_empty();
            state.holes.clear();
            state.restored.clear();
            had
        };
        if had_holes {
            self.persist();
        }
    }

    /// Record `[start, end)` as a hole and persist it. An empty range does
    /// nothing.
    ///
    /// Merges with adjacent holes. When the ledger is full, the lowest hole
    /// is removed: a replica that still needs it then waits at it.
    pub(crate) fn record(&self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let evicted = {
            let mut state = self.lock();
            insert_merged(&mut state.holes, start, end);
            if state.holes.len() > MAX_RECORDED_HOLES {
                state.holes.pop_first()
            } else {
                None
            }
        };
        if let Some((s, e)) = evicted
            && !self.overflow_logged.swap(true, Ordering::Relaxed)
        {
            super::log_wal_diagnostic(&format!(
                "LSN hole ledger is full ({MAX_RECORDED_HOLES} holes): removed hole [{s}, {e}). \
                 A replica behind a removed hole waits at it. Later removals are not logged \
                 (Issue #3897)."
            ));
        }
        self.persist();
    }

    /// Whether recorded holes cover each LSN in `[start, end)`. An empty range
    /// is covered.
    pub(crate) fn is_settled(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return true;
        }
        // Holes are disjoint and not adjacent, so one hole must cover all of
        // the range.
        self.lock()
            .holes
            .range(..=start)
            .next_back()
            .is_some_and(|(_, &e)| e >= end)
    }

    /// Remove each hole that ends at or below `lsn`. The feed calls this with
    /// the lowest retained LSN: a replica below it must resync anyway.
    pub(crate) fn forget_below(&self, lsn: u64) {
        let removed = {
            let mut state = self.lock();
            let has_old = state
                .holes
                .first_key_value()
                .is_some_and(|(_, &e)| e <= lsn);
            if has_old {
                state.holes.retain(|_, &mut e| e > lsn);
            }
            has_old
        };
        if removed {
            self.persist();
        }
    }

    /// Number of trusted holes.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().holes.len()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Write the trusted holes to the sidecar. Return `false` on failure,
    /// which is logged once. The in-memory ledger stays correct; only a
    /// restart loses the holes.
    fn persist(&self) -> bool {
        let Some(path) = &self.path else {
            return true;
        };
        #[cfg(test)]
        if self.fail_persist.load(Ordering::Relaxed) {
            return false;
        }
        let _write = self.persist.lock().unwrap_or_else(|e| e.into_inner());
        // Take the snapshot under the write lock, so the last write has the
        // latest state.
        let holes: Vec<Value> = self
            .lock()
            .holes
            .iter()
            .map(|(&s, &e)| json!([s, e]))
            .collect();
        let doc = json!({ "version": FILE_VERSION, "holes": holes }).to_string();
        let Err(e) = crate::storage::index_persistence::atomic_write(path, doc.as_bytes()) else {
            return true;
        };
        if !self.persist_error_logged.swap(true, Ordering::Relaxed) {
            super::log_wal_diagnostic(&format!(
                "could not write the LSN hole file {}: {e}. After a restart, a replica can \
                 wait at a hole recorded now. Later failures are not logged (Issue #3897).",
                path.display()
            ));
        }
        false
    }
}

impl Default for LsnHoleLedger {
    fn default() -> Self {
        Self::new()
    }
}

/// Insert `[start, end)` and merge it with each hole it overlaps or touches.
fn insert_merged(holes: &mut BTreeMap<u64, u64>, start: u64, end: u64) {
    if start >= end {
        return;
    }
    let (mut start, mut end) = (start, end);
    // Holes are disjoint, so at most one starts before `start` and reaches it.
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
}

/// Parse the sidecar. `None` if it is not valid.
fn parse_holes(bytes: &[u8]) -> Option<Vec<(u64, u64)>> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    if v.get("version")?.as_u64()? != FILE_VERSION {
        return None;
    }
    v.get("holes")?
        .as_array()?
        .iter()
        .take(MAX_RECORDED_HOLES)
        .map(|pair| match pair.as_array()?.as_slice() {
            [s, e] => Some((s.as_u64()?, e.as_u64()?)),
            _ => None,
        })
        .collect()
}

/// A band of reserved LSNs. Call [`Self::placed`] after each entry goes into
/// a ring, in LSN order. When it drops, the LSNs not placed become a hole.
/// This includes an early return and a panic.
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
        self.next += 1;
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
}
