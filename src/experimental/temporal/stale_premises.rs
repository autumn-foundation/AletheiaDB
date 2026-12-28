//! Stale premises: which live conclusions rest on facts that have changed since.
//!
//! [Derivation lineage](crate::db::lineage) pins the exact version of every
//! fact a conclusion was computed from. Version history knows whether each of
//! those pinned versions has been superseded since, or whether its entity is
//! gone. This module joins the two into one audit: every conclusion that is
//! still in force but was derived from a premise that has since been revised
//! or retracted, or from another conclusion that is itself stale. The result is
//! a re-derivation queue, upstream conclusions first.
//!
//! # Rule
//!
//! Freshness of a pinned reference `(entity, v)`:
//!
//! - **absent**: the entity is gone from current state (the test
//!   [`FactStatus::Absent`](crate::db::lineage::FactStatus::Absent) uses);
//! - **superseded**: the entity's version chain holds a non-structural version
//!   written after `v` (structural carry-forward versions, ADR-0061, are not
//!   changes);
//! - **fresh** otherwise.
//!
//! A *conclusion in force* is a lineage record whose derived version is fresh.
//! It is *stale* when one of its direct sources is
//! [`Revised`](PremiseProblem::Revised) (superseded),
//! [`Retracted`](PremiseProblem::Retracted) (absent), or
//! [`Inherited`](PremiseProblem::Inherited) (fresh, but itself a stale
//! conclusion in force). Staleness flows downstream through live conclusions
//! only.
//!
//! Conclusions are ordered by derived version, ascending. A source is always
//! written before what is derived from it, so a conclusion is listed before
//! anything that inherits staleness from it.
//!
//! # As of a past time, and since a checkpoint
//!
//! [`StalePremiseQuery::as_of`] runs the same audit at a past transaction time
//! `t`: only lineage recorded at or before `t`, only versions committed at or
//! before `t`, and an entity counts as live when it was in current state at
//! `t`: the newest version of it committed by then is open-ended in valid
//! time. Valid time plays no other part, as in the audit now, so a fact valid
//! from tomorrow is live today and a fact retracted from tomorrow is not. The
//! result is the report the audit would have given at `t`.
//!
//! [`AletheiaDB::stale_premises_since`] diffs two of those audits: the one at
//! `since` and the one at the database's read point now. It answers the
//! question an agent asks when it comes back: which of my conclusions went
//! stale while I was away, and which of the stale ones I left have been dealt
//! with. Its [`StalenessDelta::until`] is the next call's `since`, so a chain of
//! calls misses nothing and repeats nothing.
//!
//! Read-only: one copy of the lineage records, then one `historical` read guard
//! (current-storage membership checks under it, as `upstream_lineage` does).
//! The read point comes from the commit clock's lock-free snapshot. No write,
//! no new lock, no on-disk state. Compiled only with `semantic-temporal`.
//!
//! Plans: `docs/plans/2026-12-10-stale-premises.md`,
//! `docs/plans/2026-12-18-stale-premises-since.md`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use crate::AletheiaDB;
use crate::core::error::Result;
use crate::core::id::{EntityId, VersionId};
use crate::core::lineage::{LineageRecord, LineageRef};
use crate::core::temporal::Timestamp;
use crate::storage::historical::HistoricalStorage;

use super::drift_alarm::invalid_argument;

/// Page size when the caller sets none.
pub const DEFAULT_STALE_PREMISE_LIMIT: usize = 100;
/// Largest page a caller may ask for.
pub const MAX_STALE_PREMISE_LIMIT: usize = 10_000;

/// Why a premise of a live conclusion is stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PremiseProblem {
    /// A newer non-structural version of the premise has been written.
    Revised {
        /// The first non-structural version written after the pinned one.
        /// `None` when the pinned version is no longer on the in-memory chain.
        superseded_by: Option<VersionId>,
        /// Commit time of `superseded_by`.
        since: Option<Timestamp>,
    },
    /// The premise's entity is gone from current state (deleted or retracted).
    Retracted {
        /// Commit time of the first non-structural version after the pinned
        /// one, when the chain holds one (the deletion or retraction write).
        since: Option<Timestamp>,
    },
    /// The premise is current, but it is itself a conclusion with a stale
    /// premise. It is listed earlier in the same report.
    Inherited,
}

impl PremiseProblem {
    /// Lowercase token for JSON / display surfaces.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Revised { .. } => "revised",
            Self::Retracted { .. } => "retracted",
            Self::Inherited => "inherited",
        }
    }
}

/// One stale premise of a conclusion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StalePremise {
    /// The pinned source reference, as the conclusion declared it.
    pub source: LineageRef,
    /// How it went stale.
    pub problem: PremiseProblem,
}

/// A conclusion in force with at least one stale premise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleConclusion {
    /// The live derived version.
    pub conclusion: LineageRef,
    /// When its lineage was recorded (its commit time).
    pub recorded_at: Timestamp,
    /// Stale premises, in source-declaration order.
    pub stale: Vec<StalePremise>,
    /// Number of its premises that are still fresh.
    pub fresh_premises: usize,
}

/// Bounds for [`AletheiaDB::stale_premises`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StalePremiseQuery {
    /// Most stale conclusions to return (`1..=MAX_STALE_PREMISE_LIMIT`).
    pub limit: usize,
    /// Resume after this derived version (a previous `next_cursor`).
    pub after: Option<VersionId>,
    /// Audit as of this transaction time instead of current state (see the
    /// [module docs](self)). `None` audits current state.
    pub as_of: Option<Timestamp>,
}

impl Default for StalePremiseQuery {
    fn default() -> Self {
        Self::new()
    }
}

impl StalePremiseQuery {
    /// First page, default limit.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            limit: DEFAULT_STALE_PREMISE_LIMIT,
            after: None,
            as_of: None,
        }
    }

    /// Set the page size.
    #[must_use]
    pub const fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Resume after `cursor` (a previous report's `next_cursor`).
    #[must_use]
    pub const fn after(mut self, cursor: VersionId) -> Self {
        self.after = Some(cursor);
        self
    }

    /// Audit as of transaction time `at`, inclusive.
    #[must_use]
    pub const fn as_of(mut self, at: Timestamp) -> Self {
        self.as_of = Some(at);
        self
    }
}

/// Result of [`AletheiaDB::stale_premises`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StalePremiseReport {
    /// Stale conclusions on this page, by derived version ascending.
    pub conclusions: Vec<StaleConclusion>,
    /// Pass to [`StalePremiseQuery::after`] for the next page; `None` when
    /// this page is the last.
    pub next_cursor: Option<VersionId>,
    /// Conclusions in force, stale or not, across the whole store.
    pub conclusions_checked: usize,
}

/// Bounds for [`AletheiaDB::stale_premises_since`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StalenessSinceQuery {
    /// The checkpoint: compare the audit as of this transaction time with the
    /// audit now. A previous delta's [`StalenessDelta::until`].
    pub since: Timestamp,
    /// Most changes to return (`1..=MAX_STALE_PREMISE_LIMIT`).
    pub limit: usize,
    /// Resume after this derived version (a previous `next_cursor`).
    pub after: Option<VersionId>,
}

impl StalenessSinceQuery {
    /// First page since `since`, default limit.
    #[must_use]
    pub const fn new(since: Timestamp) -> Self {
        Self {
            since,
            limit: DEFAULT_STALE_PREMISE_LIMIT,
            after: None,
        }
    }

    /// Set the page size.
    #[must_use]
    pub const fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Resume after `cursor` (a previous delta's `next_cursor`).
    #[must_use]
    pub const fn after(mut self, cursor: VersionId) -> Self {
        self.after = Some(cursor);
        self
    }
}

/// What became of a conclusion that was stale at the checkpoint and is not
/// stale now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// A newer non-structural version of the conclusion was written (it was
    /// re-derived, or overwritten).
    Superseded {
        /// The first non-structural version after the stale one; `None` when
        /// the stale version is no longer on the in-memory chain.
        by: Option<VersionId>,
        /// Commit time of `by`.
        at: Option<Timestamp>,
    },
    /// The conclusion's entity is gone (deleted or retracted).
    Withdrawn {
        /// Commit time of the deletion or retraction write, when known.
        at: Option<Timestamp>,
    },
    /// Still in force, and none of its premises is stale any more.
    Refreshed,
}

impl Resolution {
    /// Lowercase token for JSON / display surfaces.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Superseded { .. } => "superseded",
            Self::Withdrawn { .. } => "withdrawn",
            Self::Refreshed => "refreshed",
        }
    }
}

/// One difference between the audit at the checkpoint and the audit now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StalenessChange {
    /// Stale now, and not stale at the checkpoint (fresh then, or not yet
    /// written). Carries the audit's entry as of now.
    NewlyStale(StaleConclusion),
    /// Stale at the checkpoint, and not stale now.
    Resolved {
        /// The conclusion version that was stale.
        conclusion: LineageRef,
        /// Its stale premises at the checkpoint.
        stale_then: Vec<StalePremise>,
        /// What became of it.
        fate: Resolution,
    },
}

impl StalenessChange {
    /// The conclusion version this change is about.
    #[must_use]
    pub const fn conclusion(&self) -> LineageRef {
        match self {
            Self::NewlyStale(stale) => stale.conclusion,
            Self::Resolved { conclusion, .. } => *conclusion,
        }
    }

    /// Lowercase token for JSON / display surfaces.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::NewlyStale(_) => "newly_stale",
            Self::Resolved { .. } => "resolved",
        }
    }
}

/// Result of [`AletheiaDB::stale_premises_since`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StalenessDelta {
    /// Changes on this page, by conclusion version ascending.
    pub changes: Vec<StalenessChange>,
    /// Pass to [`StalenessSinceQuery::after`] for the next page; `None` when
    /// this page is the last.
    pub next_cursor: Option<VersionId>,
    /// The read point the "now" side was audited at. Pass it as the next
    /// call's `since`.
    pub until: Timestamp,
    /// Stale conclusions at the checkpoint, across the whole store.
    pub stale_then: usize,
    /// Stale conclusions now, across the whole store.
    pub stale_now: usize,
}

/// Merge two audits (each ordered by conclusion version) into the changes
/// between them, ordered by conclusion version. A conclusion stale in both is
/// not a change. `fate` is asked once for each conclusion stale only `then`.
pub fn diff_staleness(
    then: Vec<StaleConclusion>,
    now: Vec<StaleConclusion>,
    mut fate: impl FnMut(LineageRef) -> Resolution,
) -> Vec<StalenessChange> {
    let mut by_version: BTreeMap<VersionId, (Option<StaleConclusion>, Option<StaleConclusion>)> =
        BTreeMap::new();
    for old in then {
        let version = old.conclusion.version;
        by_version.entry(version).or_default().0 = Some(old);
    }
    for new in now {
        let version = new.conclusion.version;
        by_version.entry(version).or_default().1 = Some(new);
    }
    by_version
        .into_values()
        .filter_map(|pair| match pair {
            (None, Some(new)) => Some(StalenessChange::NewlyStale(new)),
            (Some(old), None) => Some(StalenessChange::Resolved {
                conclusion: old.conclusion,
                fate: fate(old.conclusion),
                stale_then: old.stale,
            }),
            _ => None,
        })
        .collect()
}

/// One page of `items` after `after`, at most `limit` long, and the cursor for
/// the next page (`None` when this page is the last).
fn page<T>(
    items: Vec<T>,
    after: Option<VersionId>,
    limit: usize,
    key: impl Fn(&T) -> VersionId,
) -> (Vec<T>, Option<VersionId>) {
    let mut remaining = items
        .into_iter()
        .filter(|item| after.is_none_or(|after| key(item) > after))
        .peekable();
    let taken: Vec<T> = remaining.by_ref().take(limit).collect();
    let next_cursor = if remaining.peek().is_some() {
        taken.last().map(&key)
    } else {
        None
    };
    (taken, next_cursor)
}

fn check_limit(limit: usize) -> Result<()> {
    if limit == 0 || limit > MAX_STALE_PREMISE_LIMIT {
        return Err(invalid_argument(
            "limit",
            format!("must be between 1 and {MAX_STALE_PREMISE_LIMIT}, got {limit}"),
        ));
    }
    Ok(())
}

/// Every stale conclusion in force among `records`, ordered by derived version,
/// and the number of conclusions in force.
///
/// `freshness` answers `None` for a fresh reference and the problem otherwise;
/// it must never answer [`PremiseProblem::Inherited`], which this function
/// derives. It is called at most once per distinct version.
pub fn find_stale_conclusions(
    records: &[LineageRecord],
    mut freshness: impl FnMut(LineageRef) -> Option<PremiseProblem>,
) -> (Vec<StaleConclusion>, usize) {
    let mut memo: HashMap<VersionId, Option<PremiseProblem>> = HashMap::new();
    let mut fresh = |reference: LineageRef| -> Option<PremiseProblem> {
        *memo
            .entry(reference.version)
            .or_insert_with(|| freshness(reference))
    };

    let in_force: HashMap<VersionId, &LineageRecord> = records
        .iter()
        .filter(|record| fresh(record.derived).is_none())
        .map(|record| (record.derived.version, record))
        .collect();

    // Directly stale conclusions seed the walk; `children` maps a live
    // conclusion to the live conclusions that cite it as a fresh source.
    let mut stale: BTreeSet<VersionId> = BTreeSet::new();
    let mut children: HashMap<VersionId, Vec<VersionId>> = HashMap::new();
    for (&version, record) in &in_force {
        for source in &record.sources {
            if fresh(*source).is_some() {
                stale.insert(version);
            } else if in_force.contains_key(&source.version) {
                children.entry(source.version).or_default().push(version);
            }
        }
    }

    let mut queue: VecDeque<VersionId> = stale.iter().copied().collect();
    while let Some(version) = queue.pop_front() {
        for &child in children.get(&version).into_iter().flatten() {
            if stale.insert(child) {
                queue.push_back(child);
            }
        }
    }

    let conclusions = stale
        .iter()
        .filter_map(|version| in_force.get(version))
        .map(|record| {
            let stale_premises: Vec<StalePremise> = record
                .sources
                .iter()
                .filter_map(|source| {
                    let problem = fresh(*source).or_else(|| {
                        stale
                            .contains(&source.version)
                            .then_some(PremiseProblem::Inherited)
                    })?;
                    Some(StalePremise {
                        source: *source,
                        problem,
                    })
                })
                .collect();
            StaleConclusion {
                conclusion: record.derived,
                recorded_at: record.recorded_at,
                fresh_premises: record.sources.len() - stale_premises.len(),
                stale: stale_premises,
            }
        })
        .collect();
    (conclusions, in_force.len())
}

/// What happened to an entity's chain after a pinned version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Successor {
    /// No non-structural version follows the pinned one.
    None,
    /// The first non-structural version after the pinned one, and its commit
    /// time; both `None` when the pinned version is not on the chain.
    Changed(Option<VersionId>, Option<Timestamp>),
}

/// Walk an entity's chain from `head` back to `pinned` and find the first
/// non-structural version written after `pinned`. `step(v)` returns
/// `(prev_version, commit_time)` of version `v`, or `None` if it is unknown.
#[cfg(test)]
fn successor_of(
    head: Option<VersionId>,
    pinned: VersionId,
    step: impl Fn(VersionId) -> Option<(Option<VersionId>, Timestamp)>,
) -> Successor {
    successor_of_at(head, pinned, None, step)
}

/// [`successor_of`] as of transaction time `as_of`: a version committed after
/// it is not a successor. `None` reads the whole chain.
fn successor_of_at(
    head: Option<VersionId>,
    pinned: VersionId,
    as_of: Option<Timestamp>,
    step: impl Fn(VersionId) -> Option<(Option<VersionId>, Timestamp)>,
) -> Successor {
    let mut first_after: Option<(VersionId, Timestamp)> = None;
    let mut cursor = head;
    while let Some(version) = cursor {
        if version == pinned {
            return first_after.map_or(Successor::None, |(by, at)| {
                Successor::Changed(Some(by), Some(at))
            });
        }
        let Some((prev, committed)) = step(version) else {
            break;
        };
        if !version.is_structural() && as_of.is_none_or(|at| committed <= at) {
            first_after = Some((version, committed));
        }
        cursor = prev;
    }
    Successor::Changed(None, None)
}

/// One version on an entity's chain, as [`in_current_state_at`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChainLink {
    /// The version written before this one.
    prev: Option<VersionId>,
    /// When this version committed.
    committed: Timestamp,
    /// Whether its valid interval is open-ended.
    open: bool,
}

/// Whether the entity was in current state at transaction time `at`.
///
/// Current state holds an entity until a delete or a retraction removes it,
/// whatever its valid interval says: a fact valid from tomorrow is in current
/// state today, and a fact retracted from tomorrow is out of it already
/// (`AletheiaDB::retract_node`). Every write that keeps the entity leaves an
/// open-ended head, and every write that removes it leaves a closed one (a
/// delete tombstone's empty interval, a retraction's `[from, valid_to)`). So
/// the entity was live at `at` when the newest version committed by then,
/// structural versions included, is open-ended.
fn in_current_state_at(
    head: Option<VersionId>,
    at: Timestamp,
    step: impl Fn(VersionId) -> Option<ChainLink>,
) -> bool {
    let mut cursor = head;
    while let Some(version) = cursor {
        let Some(link) = step(version) else {
            return false;
        };
        if link.committed <= at {
            return link.open;
        }
        cursor = link.prev;
    }
    false
}

impl AletheiaDB {
    /// Audit every live conclusion for stale premises (see the
    /// [module docs](self) for the rule), now or as of a past transaction
    /// time.
    ///
    /// # Errors
    ///
    /// `INVALID_ARGUMENT` on `limit` when it is `0` or above
    /// [`MAX_STALE_PREMISE_LIMIT`].
    pub fn stale_premises(&self, query: &StalePremiseQuery) -> Result<StalePremiseReport> {
        check_limit(query.limit)?;
        let records = self.lineage.records();
        let (all, conclusions_checked) = {
            let historical = self.historical.read();
            self.stale_conclusions_at(&historical, &records, query.as_of)
        };
        let (conclusions, next_cursor) =
            page(all, query.after, query.limit, |c| c.conclusion.version);
        Ok(StalePremiseReport {
            conclusions,
            next_cursor,
            conclusions_checked,
        })
    }

    /// Which conclusions went stale since `query.since`, and what became of
    /// the ones that were stale then (see the [module docs](self)). Both
    /// sides are audited as of a transaction time, under one read guard.
    ///
    /// # Errors
    ///
    /// `INVALID_ARGUMENT` on `limit` when it is `0` or above
    /// [`MAX_STALE_PREMISE_LIMIT`]; a commit-clock error if no read point can
    /// be taken.
    pub fn stale_premises_since(&self, query: &StalenessSinceQuery) -> Result<StalenessDelta> {
        check_limit(query.limit)?;
        // The read snapshot hides commits stamped at or after it, and a commit
        // stamped exactly there may still be applying. Every commit at or
        // before the instant just before it has applied, so that instant is a
        // checkpoint the next call can start from without a gap.
        let until = self.current_timestamp.snapshot_for_read()?.just_before();
        let records = self.lineage.records();
        let (changes, stale_then, stale_now) = {
            let historical = self.historical.read();
            let (then, _) = self.stale_conclusions_at(&historical, &records, Some(query.since));
            let (now, _) = self.stale_conclusions_at(&historical, &records, Some(until));
            let (stale_then, stale_now) = (then.len(), now.len());
            let changes = diff_staleness(then, now, |conclusion| {
                match self.premise_problem_at(&historical, conclusion, Some(until)) {
                    Some(PremiseProblem::Revised {
                        superseded_by,
                        since,
                    }) => Resolution::Superseded {
                        by: superseded_by,
                        at: since,
                    },
                    Some(PremiseProblem::Retracted { since }) => {
                        Resolution::Withdrawn { at: since }
                    }
                    Some(PremiseProblem::Inherited) | None => Resolution::Refreshed,
                }
            });
            (changes, stale_then, stale_now)
        };
        let (changes, next_cursor) = page(changes, query.after, query.limit, |c| {
            c.conclusion().version
        });
        Ok(StalenessDelta {
            changes,
            next_cursor,
            until,
            stale_then,
            stale_now,
        })
    }

    /// Stale conclusions in force among the `records` visible at `as_of`
    /// (all of them for `None`), and the number of conclusions in force.
    fn stale_conclusions_at(
        &self,
        historical: &HistoricalStorage,
        records: &[LineageRecord],
        as_of: Option<Timestamp>,
    ) -> (Vec<StaleConclusion>, usize) {
        let freshness = |reference| self.premise_problem_at(historical, reference, as_of);
        match as_of {
            None => find_stale_conclusions(records, freshness),
            Some(at) => {
                let visible: Vec<LineageRecord> = records
                    .iter()
                    .filter(|record| record.recorded_at <= at)
                    .cloned()
                    .collect();
                find_stale_conclusions(&visible, freshness)
            }
        }
    }

    /// `None` if `reference` is fresh, otherwise why it is not.
    pub(super) fn premise_problem(
        &self,
        historical: &HistoricalStorage,
        reference: LineageRef,
    ) -> Option<PremiseProblem> {
        self.premise_problem_at(historical, reference, None)
    }

    /// [`premise_problem`](Self::premise_problem) as of transaction time
    /// `as_of`: liveness is membership in current state at `as_of`
    /// ([`in_current_state_at`]), and only versions committed by then count
    /// as successors.
    fn premise_problem_at(
        &self,
        historical: &HistoricalStorage,
        reference: LineageRef,
        as_of: Option<Timestamp>,
    ) -> Option<PremiseProblem> {
        let (live, successor) = match reference.entity {
            EntityId::Node(node_id) => (
                as_of.map_or_else(
                    || self.current.contains_node(node_id.as_u64()),
                    |at| {
                        in_current_state_at(historical.get_current_node_version(node_id), at, |v| {
                            historical.node_version_any_tier(v).map(|n| ChainLink {
                                prev: n.prev_version,
                                committed: n.commit_timestamp,
                                open: n.temporal.valid_time().is_current(),
                            })
                        })
                    },
                ),
                successor_of_at(
                    historical.get_current_node_version(node_id),
                    reference.version,
                    as_of,
                    |v| {
                        historical
                            .node_version_any_tier(v)
                            .map(|n| (n.prev_version, n.commit_timestamp))
                    },
                ),
            ),
            EntityId::Edge(edge_id) => (
                as_of.map_or_else(
                    || self.current.get_edge(edge_id).is_ok(),
                    |at| {
                        in_current_state_at(historical.get_current_edge_version(edge_id), at, |v| {
                            historical.edge_version_any_tier(v).map(|e| ChainLink {
                                prev: e.prev_version,
                                committed: e.commit_timestamp,
                                open: e.temporal.valid_time().is_current(),
                            })
                        })
                    },
                ),
                successor_of_at(
                    historical.get_current_edge_version(edge_id),
                    reference.version,
                    as_of,
                    |v| {
                        historical
                            .edge_version_any_tier(v)
                            .map(|e| (e.prev_version, e.commit_timestamp))
                    },
                ),
            ),
        };
        match (live, successor) {
            (true, Successor::None) => None,
            (true, Successor::Changed(superseded_by, since)) => Some(PremiseProblem::Revised {
                superseded_by,
                since,
            }),
            (false, Successor::None) => Some(PremiseProblem::Retracted { since: None }),
            (false, Successor::Changed(_, since)) => Some(PremiseProblem::Retracted { since }),
        }
    }
}

#[cfg(test)]
mod tests;
