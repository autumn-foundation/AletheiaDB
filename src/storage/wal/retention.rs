//! Which WAL segments the log can delete.
//!
//! A segment is the only copy of its entries until a saved index snapshot
//! holds them. `segments_to_retain` alone does not know that: a bulk load can
//! fill more segments than that before the first save. So the log deletes a
//! segment only when both are true:
//!
//! - Every entry in it is below the manifest LSN of the snapshot on disk.
//!   Recovery starts at that LSN, so it never reads the segment again.
//! - It does not hold the last record of a unique constraint. A snapshot does
//!   not hold the constraints, so recovery reads those records from the whole
//!   log.
//!
//! A key change deletes the segments of the old key whatever they hold. It
//! copies the constraint records to the active segment first.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

use super::flush_coordinator::SegmentMetadata;
use super::{LSN, WalEntry, WalOperation};
use crate::core::InternedString;

/// The manifest LSN of the index snapshot on disk: recovery needs no data entry
/// below it. The WAL reads it, and the index persistence manager moves it.
///
/// It starts at 0, which frees nothing. A database without index persistence
/// stays there, because its log is the only copy.
#[derive(Debug, Default)]
pub(crate) struct SnapshotLsn(AtomicU64);

impl SnapshotLsn {
    pub(crate) fn get(&self) -> LSN {
        LSN(self.0.load(Ordering::Acquire))
    }

    /// The manifest on disk has `lsn` now.
    pub(crate) fn set(&self, lsn: LSN) {
        self.0.store(lsn.0, Ordering::Release);
    }

    /// The manifest on disk can become one with `lsn` at any moment. A new
    /// manifest can be older than the last one, for example when a replica is
    /// bootstrapped again.
    pub(crate) fn lower_to(&self, lsn: LSN) {
        self.0.fetch_min(lsn.0, Ordering::AcqRel);
    }
}

/// The last declare or drop record of a unique constraint.
#[derive(Debug)]
struct ConstraintRecord {
    entry: WalEntry,
    segment_id: u64,
}

/// Decides which sealed segments nothing needs.
#[derive(Debug, Default)]
pub(crate) struct Retention {
    snapshot_lsn: Arc<SnapshotLsn>,
    /// By label and property. A leaf lock.
    constraints: Mutex<HashMap<(InternedString, InternedString), ConstraintRecord>>,
}

impl Retention {
    pub(crate) fn snapshot_lsn(&self) -> &Arc<SnapshotLsn> {
        &self.snapshot_lsn
    }

    /// Whether any segment can be free.
    pub(crate) fn has_snapshot(&self) -> bool {
        self.snapshot_lsn.get() > LSN(0)
    }

    /// Records an entry that is on disk in `segment_id`. Only constraint records
    /// matter. A copy of a record has the LSN of the record, and replaces it.
    pub(crate) fn note(&self, entry: &WalEntry, segment_id: u64) {
        let (WalOperation::DeclareUniqueConstraint { label, property }
        | WalOperation::DropUniqueConstraint { label, property }) = entry.operation
        else {
            return;
        };
        let mut constraints = self.constraints.lock();
        let last = constraints.get(&(label, property));
        if last.is_none_or(|last| last.entry.lsn <= entry.lsn) {
            let entry = entry.clone();
            constraints.insert((label, property), ConstraintRecord { entry, segment_id });
        }
    }

    /// Whether recovery needs nothing from the segment.
    pub(crate) fn frees(&self, segment_id: u64, metadata: &SegmentMetadata) -> bool {
        metadata.max_lsn < self.snapshot_lsn.get()
            && !self
                .constraints
                .lock()
                .values()
                .any(|record| record.segment_id == segment_id)
    }

    /// The constraint records that are in one of `segment_ids`, by LSN.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn constraint_records_in(&self, segment_ids: &[u64]) -> Vec<WalEntry> {
        let mut entries: Vec<WalEntry> = self
            .constraints
            .lock()
            .values()
            .filter(|record| segment_ids.contains(&record.segment_id))
            .map(|record| record.entry.clone())
            .collect();
        entries.sort_by_key(|entry| entry.lsn);
        entries
    }
}

#[cfg(test)]
mod tests;
