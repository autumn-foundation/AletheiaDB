//! Confidence tripwire: which derived facts' computed confidence crossed a
//! line, and which upstream changes made them cross.
//!
//! Three read APIs that had not met before:
//!
//! - the changefeed ([`AletheiaDB::list_changes`], Issue #3216) names the facts
//!   that changed in a transaction-time window;
//! - derivation lineage ([`AletheiaDB::downstream_lineage`], Issue #3371) names
//!   the facts derived from a fact;
//! - trust propagation
//!   ([`AletheiaDB::computed_confidence_as_of`], Issue #3382) gives a fact's
//!   computed confidence as of any transaction time.
//!
//! Computed confidence is lazy and never stored, so nothing is told when it
//! moves. [`AletheiaDB::confidence_tripwire`] scans one changefeed page and, for
//! every fact that change could move, compares its computed confidence just
//! before and at the change. A fact whose value crossed the threshold is
//! reported with the changes that caused it.
//!
//! # Firing rule
//!
//! For a changefeed row `ch` committed at transaction time `t`:
//!
//! 1. `Created` rows are skipped: nothing is derived from a fact before it
//!    exists.
//! 2. The candidates are the changed fact itself (hop depth 0) for a
//!    `Modified` row, and the downstream lineage closure, `AS OF t`, of every
//!    version of the changed fact. Trust resolves a version-pinned reference
//!    to the visible head, so a fact that cites an old version still moves.
//! 3. A candidate counts only if it had a version recorded before `t`.
//! 4. `before` is the computed confidence at `t` minus one HLC tick, `after`
//!    is the computed confidence at `t` (both at valid time now).
//! 5. See [`classify_crossing`]: falling iff `before >= θ > after`, rising iff
//!    `before < θ <= after`.
//! 6. Rows of one transaction that move the same fact give one crossing with
//!    several causes.
//!
//! # Cost and safety
//!
//! Read-only: no write-path hook, no stored state, no background thread. A
//! call reads at most `limit` changefeed rows; the caller resumes with
//! [`TripwireReport::next_cursor`]. Gated behind `semantic-reasoning`.
//!
//! # Example
//!
//! ```rust
//! # #[cfg(feature = "semantic-reasoning")]
//! # fn main() -> aletheiadb::core::error::Result<()> {
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::core::temporal::time;
//! use aletheiadb::experimental::reasoning::confidence_tripwire::TripwireQuery;
//!
//! let db = AletheiaDB::new()?;
//! let since = time::now();
//! // ... sources are superseded or retracted ...
//! let report = db.confidence_tripwire(&TripwireQuery::new(0.5, since, time::now()))?;
//! for crossing in &report.crossings {
//!     println!(
//!         "{:?} fell from {} to {} because {} upstream change(s)",
//!         crossing.fact, crossing.before, crossing.after, crossing.causes.len()
//!     );
//! }
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "semantic-reasoning"))]
//! # fn main() {}
//! ```

use std::collections::HashMap;

use crate::AletheiaDB;
use crate::core::changefeed::{ChangeFeedQuery, ChangeRecord, ChangeType, EntityKind};
use crate::core::error::{Error, QueryError, Result};
use crate::core::history::EntityHistory;
use crate::core::id::{EdgeId, EntityId, NodeId, VersionId};
use crate::core::lineage::{LineageQueryOptions, LineageRef};
use crate::core::temporal::Timestamp;

/// Changefeed rows scanned per call when the caller sets no limit.
pub const DEFAULT_TRIPWIRE_SCAN_LIMIT: usize = 100;

/// Largest number of changefeed rows one call scans; larger limits clamp.
pub const MAX_TRIPWIRE_SCAN_LIMIT: usize = 1000;

/// Largest downstream closure followed for one version of a changed fact.
/// Hitting it sets [`TripwireReport::truncated`].
pub const MAX_DOWNSTREAM_PER_VERSION: usize = LineageQueryOptions::DEFAULT_LIMIT;

/// Which way a fact's computed confidence crossed the threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CrossingDirection {
    /// Was at or above the threshold, is now below it.
    Falling,
    /// Was below the threshold, is now at or above it.
    Rising,
}

impl CrossingDirection {
    /// Stable lowercase form for JSON and display.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Falling => "falling",
            Self::Rising => "rising",
        }
    }
}

/// Which crossings a [`TripwireQuery`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TripwireWatch {
    /// Only facts that fell below the threshold (the default).
    #[default]
    Falling,
    /// Only facts that rose to or above the threshold.
    Rising,
    /// Both directions.
    Both,
}

impl TripwireWatch {
    const fn accepts(self, direction: CrossingDirection) -> bool {
        matches!(
            (self, direction),
            (Self::Both, _)
                | (Self::Falling, CrossingDirection::Falling)
                | (Self::Rising, CrossingDirection::Rising)
        )
    }
}

/// A tripwire scan over one transaction-time window of the changefeed.
#[derive(Debug, Clone, PartialEq)]
pub struct TripwireQuery {
    /// The confidence line, in `[0, 1]`.
    pub threshold: f64,
    /// Inclusive lower bound of the transaction-time window.
    pub tx_from: Timestamp,
    /// Exclusive upper bound of the transaction-time window.
    pub tx_to: Timestamp,
    /// Which crossings to report.
    pub watch: TripwireWatch,
    /// Changefeed rows to scan in this call; see [`Self::effective_limit`].
    pub limit: usize,
    /// Lineage hops followed downstream from a changed fact.
    pub max_depth: usize,
    /// Continuation token from a previous [`TripwireReport::next_cursor`].
    pub cursor: Option<String>,
}

impl TripwireQuery {
    /// A query for falling crossings of `threshold` in `[tx_from, tx_to)`.
    #[must_use]
    pub fn new(threshold: f64, tx_from: Timestamp, tx_to: Timestamp) -> Self {
        Self {
            threshold,
            tx_from,
            tx_to,
            watch: TripwireWatch::default(),
            limit: DEFAULT_TRIPWIRE_SCAN_LIMIT,
            max_depth: LineageQueryOptions::DEFAULT_MAX_DEPTH,
            cursor: None,
        }
    }

    /// Report crossings in the given direction(s).
    #[must_use]
    pub fn with_watch(mut self, watch: TripwireWatch) -> Self {
        self.watch = watch;
        self
    }

    /// Scan at most `limit` changefeed rows.
    #[must_use]
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Follow at most `max_depth` lineage hops downstream.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }

    /// Resume after a previous page.
    #[must_use]
    pub fn with_cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// The row limit actually used: `limit` clamped to
    /// `1..=MAX_TRIPWIRE_SCAN_LIMIT`.
    #[must_use]
    pub fn effective_limit(&self) -> usize {
        self.limit.clamp(1, MAX_TRIPWIRE_SCAN_LIMIT)
    }
}

/// One upstream change that moved a crossing fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TripwireCause {
    /// The changefeed row.
    pub change: ChangeRecord,
    /// Lineage hops from the changed fact to the crossing fact; `0` when the
    /// crossing fact itself changed.
    pub depth: usize,
}

/// A fact whose computed confidence crossed the threshold at one transaction.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfidenceCrossing {
    /// The crossing fact.
    pub fact: EntityId,
    /// Which way it crossed.
    pub direction: CrossingDirection,
    /// The threshold it crossed.
    pub threshold: f64,
    /// Computed confidence just before the transaction.
    pub before: f64,
    /// Computed confidence at the transaction.
    pub after: f64,
    /// Whether `after` includes a retracted or deleted input.
    pub has_retracted_inputs: bool,
    /// Transaction time of the change.
    pub at: Timestamp,
    /// The changes of that transaction that reach this fact, in changefeed
    /// order.
    pub causes: Vec<TripwireCause>,
}

/// The result of one [`AletheiaDB::confidence_tripwire`] call.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TripwireReport {
    /// Crossings in changefeed order, then by fact.
    pub crossings: Vec<ConfidenceCrossing>,
    /// Changefeed rows read in this call.
    pub changes_scanned: usize,
    /// Token for the next call, or `None` when the window is exhausted.
    pub next_cursor: Option<String>,
    /// A lineage walk stopped at `max_depth` or
    /// [`MAX_DOWNSTREAM_PER_VERSION`]; some facts may not have been checked.
    pub truncated: bool,
}

/// The crossing rule. Equality with the threshold counts as "at or above",
/// the side a `min_computed` filter keeps.
#[must_use]
pub fn classify_crossing(
    before: f64,
    after: f64,
    threshold: f64,
    watch: TripwireWatch,
) -> Option<CrossingDirection> {
    let direction = match (before >= threshold, after >= threshold) {
        (true, false) => CrossingDirection::Falling,
        (false, true) => CrossingDirection::Rising,
        _ => return None,
    };
    watch.accepts(direction).then_some(direction)
}

/// The HLC instant just before `t` (`t` itself at the origin).
pub(crate) fn just_before(t: Timestamp) -> Timestamp {
    match (t.logical(), t.wallclock()) {
        (0, 0) => t,
        (0, wallclock) => Timestamp::new_unchecked(wallclock - 1, u32::MAX),
        (logical, wallclock) => Timestamp::new_unchecked(wallclock, logical - 1),
    }
}

impl AletheiaDB {
    /// Scan one changefeed page for facts whose computed confidence crossed
    /// `query.threshold`, naming the changes that moved them.
    ///
    /// See the [module docs](self) for the firing rule.
    ///
    /// # Errors
    ///
    /// - `QueryError::InvalidParameter` (`INVALID_ARGUMENT`) if the threshold
    ///   is not a finite value in `[0, 1]` or the cursor is malformed.
    /// - `TemporalError::InvalidTimeRange` if `tx_from > tx_to`.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn confidence_tripwire(&self, query: &TripwireQuery) -> Result<TripwireReport> {
        if !(query.threshold.is_finite() && (0.0..=1.0).contains(&query.threshold)) {
            return Err(Error::Query(QueryError::InvalidParameter {
                parameter: "threshold".to_string(),
                reason: format!("must be a finite value in [0, 1], got {}", query.threshold),
            }));
        }
        let mut feed = ChangeFeedQuery::new(query.tx_from, query.tx_to, query.effective_limit());
        feed.cursor.clone_from(&query.cursor);
        let page = self.list_changes(&feed)?;

        let mut report = TripwireReport {
            changes_scanned: page.changes.len(),
            next_cursor: page.next_cursor,
            ..TripwireReport::default()
        };
        // (transaction time, fact) -> index in `report.crossings`, or `None`
        // once evaluated without a crossing.
        let mut seen: HashMap<(Timestamp, EntityId), Option<usize>> = HashMap::new();
        for change in page.changes {
            if change.change_type == ChangeType::Created {
                continue;
            }
            let at = change.transaction_time();
            let candidates = self.tripwire_candidates(&change, query.max_depth, &mut report)?;
            for (reference, depth) in candidates {
                let cause = TripwireCause {
                    change: change.clone(),
                    depth,
                };
                match seen.get(&(at, reference.entity)) {
                    Some(Some(index)) => report.crossings[*index].causes.push(cause),
                    Some(None) => {}
                    None => {
                        let crossing = self.evaluate_crossing(reference, at, query, cause)?;
                        let slot = crossing.map(|crossing| {
                            report.crossings.push(crossing);
                            report.crossings.len() - 1
                        });
                        seen.insert((at, reference.entity), slot);
                    }
                }
            }
        }
        Ok(report)
    }

    /// The facts `change` can move, each with one reference and its minimum
    /// hop depth, in a deterministic order.
    fn tripwire_candidates(
        &self,
        change: &ChangeRecord,
        max_depth: usize,
        report: &mut TripwireReport,
    ) -> Result<Vec<(LineageRef, usize)>> {
        let at = change.transaction_time();
        let (entity, history) = match change.kind {
            EntityKind::Node => {
                let id = NodeId::new(change.entity_id)?;
                (EntityId::Node(id), self.get_node_history(id)?)
            }
            EntityKind::Edge => {
                let id = EdgeId::new(change.entity_id)?;
                (EntityId::Edge(id), self.get_edge_history(id)?)
            }
        };

        let mut best: HashMap<EntityId, (LineageRef, usize)> = HashMap::new();
        if change.change_type == ChangeType::Modified {
            let own = LineageRef::new(entity, VersionId::new(change.version_id)?);
            best.insert(entity, (own, 0));
        }
        let options = LineageQueryOptions::new()
            .with_max_depth(max_depth)
            .with_limit(MAX_DOWNSTREAM_PER_VERSION)
            .with_as_of(at);
        for version in recorded_by(&history, at) {
            let view = self.downstream_lineage(LineageRef::new(entity, version), options);
            report.truncated |= view.has_more;
            for entry in view.entries {
                let key = entry.reference.entity;
                if key == entity {
                    continue;
                }
                best.entry(key)
                    .and_modify(|slot| {
                        if entry.depth < slot.1 {
                            *slot = (entry.reference, entry.depth);
                        }
                    })
                    .or_insert((entry.reference, entry.depth));
            }
        }
        let mut candidates: Vec<_> = best.into_values().collect();
        candidates.sort_by_key(|(reference, depth)| (*depth, reference.entity));
        Ok(candidates)
    }

    /// Compare `reference`'s computed confidence just before and at `at`.
    fn evaluate_crossing(
        &self,
        reference: LineageRef,
        at: Timestamp,
        query: &TripwireQuery,
        cause: TripwireCause,
    ) -> Result<Option<ConfidenceCrossing>> {
        let before_at = just_before(at);
        if !self.fact_recorded_by(reference.entity, before_at)? {
            return Ok(None);
        }
        let before = self.computed_confidence_as_of(reference, before_at)?;
        let after = self.computed_confidence_as_of(reference, at)?;
        Ok(classify_crossing(
            before.computed,
            after.computed,
            query.threshold,
            query.watch,
        )
        .map(|direction| ConfidenceCrossing {
            fact: reference.entity,
            direction,
            threshold: query.threshold,
            before: before.computed,
            after: after.computed,
            has_retracted_inputs: after.has_retracted_inputs,
            at,
            causes: vec![cause],
        }))
    }

    /// Whether `entity` had any version recorded at or before `tt`.
    fn fact_recorded_by(&self, entity: EntityId, tt: Timestamp) -> Result<bool> {
        let history = match entity {
            EntityId::Node(id) => self.get_node_history(id)?,
            EntityId::Edge(id) => self.get_edge_history(id)?,
        };
        Ok(recorded_by(&history, tt).next().is_some())
    }
}

/// The versions of `history` recorded at or before transaction time `tt`.
fn recorded_by(history: &EntityHistory, tt: Timestamp) -> impl Iterator<Item = VersionId> + '_ {
    history
        .versions
        .iter()
        .filter(move |v| v.temporal.transaction_time().start() <= tt)
        .map(|v| v.version_id)
}

#[cfg(test)]
mod tests;
