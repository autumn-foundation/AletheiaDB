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
/// a ring, in LSN order, or [`Self::placed_all`] after all of them are placed.
/// When it drops, the LSNs not placed become a hole. This includes an early
/// return and a panic.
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

    /// All reserved LSNs are now placed.
    pub(crate) fn placed_all(&mut self) {
        self.next = self.end;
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
mod tests;
