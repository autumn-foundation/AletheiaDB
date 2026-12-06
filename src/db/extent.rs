//! Queryable bi-temporal extent of the dataset (Issue #3238).
//!
//! AletheiaDB lets a caller ask `AS OF <t>`, but nothing tells the caller what
//! time range the data actually covers: an `AS OF` before the earliest
//! recorded valid time returns an empty result that is indistinguishable from
//! "nothing existed then". [`AletheiaDB::temporal_extent`] closes that gap by
//! reporting the earliest and latest valid-time and transaction-time
//! coordinates observed across recorded history — including
//! expired/superseded versions and delete tombstones — so a caller (notably
//! an LLM over MCP) can calibrate `AS OF` queries to land inside real data.
//!
//! # Semantics
//!
//! - **Coverage**: bounds are computed over every version recorded during
//!   the current process lifetime, plus the hot-tier history restored at
//!   startup — not just the current state. A fact written for 2019 and
//!   later corrected still counts toward `earliest`. This is a calendar
//!   *range*, not a current-state count.
//! - **Cold storage (Issue #3389)**: on databases with cold-storage migration
//!   enabled, versions migrated to the cold tier are also reflected across
//!   restarts. The cold store persists min/max extent bounds per dimension in
//!   its metadata (maintained incrementally as versions migrate), and those
//!   bounds are merged back into the extent aggregate at startup — so a fact
//!   migrated to cold before a restart still counts toward `earliest`.
//! - **`earliest`**: the minimum interval start observed in that dimension.
//! - **`latest`**: the maximum *finite* coordinate observed in that
//!   dimension — the max over every interval start and every **closed**
//!   interval end. Open-ended intervals (still-valid facts / still-current
//!   records, `end == TIMESTAMP_MAX`) contribute only their start, so
//!   `latest` reports the newest recorded event coordinate and never the
//!   open-interval sentinel (+infinity).
//! - **Empty database**: all bounds are `None` — never `0`/epoch — so "no
//!   data" cannot be misread as "data starting at 1970".

use crate::core::error::Result;
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::temporal::{TIMESTAMP_MAX, TimeRange, Timestamp};
use crate::db::AletheiaDB;
use std::collections::HashMap;

/// Earliest/latest bounds observed in one temporal dimension.
///
/// Both fields are `None` when no versions have ever been recorded (empty
/// database); otherwise both are `Some`. See the [module docs](self) for the
/// exact `earliest`/`latest` convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TimeBounds {
    /// Minimum interval start observed, or `None` if no data was recorded.
    pub earliest: Option<Timestamp>,
    /// Maximum finite coordinate observed (max of interval starts and closed
    /// interval ends; open intervals contribute only their start), or `None`
    /// if no data was recorded.
    pub latest: Option<Timestamp>,
}

/// Bi-temporal bounds for a single node label or edge type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelExtent {
    /// The node label or edge/relationship type.
    pub label: String,
    /// Valid-time bounds across all recorded versions with this label/type.
    pub valid_time: TimeBounds,
    /// Transaction-time bounds across all recorded versions with this
    /// label/type.
    pub transaction_time: TimeBounds,
}

/// The dataset's queryable bi-temporal extent.
///
/// Returned by [`AletheiaDB::temporal_extent`] (overall bounds only) and
/// [`AletheiaDB::temporal_extent_by_label`] (overall bounds plus a per-label
/// / per-edge-type breakdown). See the [module docs](self) for field
/// semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemporalExtent {
    /// Valid-time bounds across all recorded history.
    pub valid_time: TimeBounds,
    /// Transaction-time bounds across all recorded history.
    pub transaction_time: TimeBounds,
    /// Per-node-label bounds, sorted by label. `None` unless requested via
    /// [`AletheiaDB::temporal_extent_by_label`].
    pub node_labels: Option<Vec<LabelExtent>>,
    /// Per-edge-type bounds, sorted by type. `None` unless requested via
    /// [`AletheiaDB::temporal_extent_by_label`].
    pub edge_types: Option<Vec<LabelExtent>>,
}

/// Accumulates min/max bounds for one temporal dimension.
#[derive(Debug, Clone, Copy, Default)]
struct DimAccumulator {
    earliest: Option<Timestamp>,
    latest: Option<Timestamp>,
}

impl DimAccumulator {
    /// Fold one interval into the accumulator, applying the documented
    /// convention: `earliest` tracks the min start; `latest` tracks the max
    /// of starts and closed ends, never the `TIMESTAMP_MAX` open sentinel.
    fn observe(&mut self, range: TimeRange) {
        let start = range.start();
        self.earliest = Some(self.earliest.map_or(start, |e| e.min(start)));

        // TimeRange guarantees end >= start, so a closed end is itself the
        // latest candidate; no max(start, end) needed.
        let end = range.end();
        let candidate = if end == TIMESTAMP_MAX { start } else { end };
        self.latest = Some(self.latest.map_or(candidate, |l| l.max(candidate)));
    }

    fn into_bounds(self) -> TimeBounds {
        TimeBounds {
            earliest: self.earliest,
            latest: self.latest,
        }
    }
}

/// Accumulates both temporal dimensions for one label/type (or overall).
#[derive(Debug, Clone, Copy, Default)]
struct BoundsAccumulator {
    valid: DimAccumulator,
    tx: DimAccumulator,
}

impl BoundsAccumulator {
    fn observe(&mut self, temporal: &crate::core::temporal::BiTemporalInterval) {
        self.valid.observe(temporal.valid_time());
        self.tx.observe(temporal.transaction_time());
    }
}

/// Convert a per-label accumulator map into a sorted `Vec<LabelExtent>`.
fn into_label_extents(acc: HashMap<InternedString, BoundsAccumulator>) -> Vec<LabelExtent> {
    let mut extents: Vec<LabelExtent> = acc
        .into_iter()
        .map(|(label, bounds)| LabelExtent {
            label: GLOBAL_INTERNER.resolve_or_else(label, String::new),
            valid_time: bounds.valid.into_bounds(),
            transaction_time: bounds.tx.into_bounds(),
        })
        .collect();
    extents.sort_unstable_by(|a, b| a.label.cmp(&b.label));
    extents
}

impl AletheiaDB {
    /// Report the dataset's queryable bi-temporal extent: the earliest and
    /// latest valid-time and transaction-time coordinates across recorded
    /// history, including expired/superseded versions and delete tombstones.
    ///
    /// Use this to calibrate `AS OF` queries: an `AS OF` before
    /// `valid_time.earliest` (or after reconstructing a transaction-time
    /// coordinate outside `transaction_time`) is guaranteed to land outside
    /// recorded data, so its empty result means "out of recorded range", not
    /// "the fact never existed".
    ///
    /// # Conventions (see [module docs](self) for details)
    ///
    /// - `earliest` = min interval start per dimension.
    /// - `latest` = max of interval starts and *closed* interval ends;
    ///   open-ended (still-valid / still-current) intervals contribute only
    ///   their start, so the open-interval sentinel never leaks out.
    /// - An empty database yields `None` for every bound — never epoch 0.
    ///
    /// Bounds are read O(1) from a write-time maintained aggregate in the
    /// temporal indexes; no index traversal, no storage I/O. Bounds only
    /// ever widen while the process runs, so callers may cache the result
    /// for the duration of a session.
    ///
    /// # Coverage across restarts
    ///
    /// Bounds cover all history recorded during the current process lifetime
    /// plus the hot-tier history restored at startup. On databases with
    /// cold-storage migration enabled, history migrated to the cold tier is
    /// covered across restarts too (Issue #3389): the cold store persists its
    /// extent bounds and they are merged into the aggregate at startup, so a
    /// fact migrated to cold before a restart still bounds the extent. See the
    /// [module docs](self) for details.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::AletheiaDB;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let db = AletheiaDB::new()?;
    /// let extent = db.temporal_extent()?;
    /// if extent.valid_time.earliest.is_none() {
    ///     println!("no data recorded yet");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn temporal_extent(&self) -> Result<TemporalExtent> {
        let (valid_time, transaction_time) = self.overall_extent_bounds();
        Ok(TemporalExtent {
            valid_time,
            transaction_time,
            node_labels: None,
            edge_types: None,
        })
    }

    /// Like [`temporal_extent`](Self::temporal_extent), but additionally
    /// breaks the bounds down per node label and per edge/relationship type,
    /// so a caller can scope `AS OF` calibration to exactly the labels it
    /// queries.
    ///
    /// The overall bounds are identical to [`temporal_extent`](Self::temporal_extent)
    /// and, as of Issue #3389, reflect cold-migrated history across restarts.
    /// The **per-label breakdown**, however, is computed from the historical
    /// version store, which retains only versions **still resident in the hot
    /// tier**: on databases with cold-storage migration enabled, versions
    /// whose payload has been migrated to the cold tier are not attributed to
    /// a label (the persisted cold bounds are aggregate-only, not per-label).
    /// So after a restart a label's per-label bound can be narrower than the
    /// overall bound if that label's older history lives only in cold. On a
    /// hot-only database every per-label bound lies within the overall bounds.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn temporal_extent_by_label(&self) -> Result<TemporalExtent> {
        // Take the historical read lock FIRST, then read the overall bounds
        // while holding it: commits mutate the temporal indexes while
        // holding `historical.write()`, so holding the read lock across
        // both phases yields one consistent snapshot (a write can no longer
        // slip between "read overall bounds" and "scan per-label versions"
        // and make a per-label bound exceed the overall bounds). Lock order
        // is respected: `historical` (3) is acquired before the temporal
        // indexes' internal extent aggregate (4), and `extent()` acquires
        // nothing ordered before `historical`.
        let historical = self.historical.read();

        let (valid_time, transaction_time) = self.overall_extent_bounds();

        let mut node_acc: HashMap<InternedString, BoundsAccumulator> = HashMap::new();
        let mut edge_acc: HashMap<InternedString, BoundsAccumulator> = HashMap::new();
        historical.visit_node_versions(|version| {
            node_acc
                .entry(version.label)
                .or_default()
                .observe(&version.temporal);
        });
        historical.visit_edge_versions(|version| {
            edge_acc
                .entry(version.label)
                .or_default()
                .observe(&version.temporal);
        });
        drop(historical);

        Ok(TemporalExtent {
            valid_time,
            transaction_time,
            node_labels: Some(into_label_extents(node_acc)),
            edge_types: Some(into_label_extents(edge_acc)),
        })
    }

    /// Read the temporal indexes' O(1) extent aggregate as overall
    /// per-dimension bounds.
    ///
    /// The temporal indexes observe every committed write (and interval
    /// close) at write time and never remove entries while the process
    /// runs, making them the authoritative in-process source for recorded
    /// history. An empty database yields all-`None` bounds.
    fn overall_extent_bounds(&self) -> (TimeBounds, TimeBounds) {
        match self.temporal_indexes.extent() {
            Some(extent) => (
                TimeBounds {
                    earliest: Some(extent.valid_earliest),
                    latest: Some(extent.valid_latest),
                },
                TimeBounds {
                    earliest: Some(extent.tx_earliest),
                    latest: Some(extent.tx_latest),
                },
            ),
            None => (TimeBounds::default(), TimeBounds::default()),
        }
    }
}

#[cfg(test)]
mod tests;
