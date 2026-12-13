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
//! Read-only: one copy of the lineage records, then one `historical` read guard
//! (current-storage membership checks under it, as `upstream_lineage` does).
//! No write, no new lock, no on-disk state. Compiled only with
//! `semantic-temporal`.
//!
//! Plan: `docs/plans/2026-12-10-stale-premises.md`.

use std::collections::{BTreeSet, HashMap, VecDeque};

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
fn successor_of(
    head: Option<VersionId>,
    pinned: VersionId,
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
        if !version.is_structural() {
            first_after = Some((version, committed));
        }
        cursor = prev;
    }
    Successor::Changed(None, None)
}

impl AletheiaDB {
    /// Audit every live conclusion for stale premises (see the
    /// [module docs](self) for the rule).
    ///
    /// # Errors
    ///
    /// `INVALID_ARGUMENT` on `limit` when it is `0` or above
    /// [`MAX_STALE_PREMISE_LIMIT`].
    pub fn stale_premises(&self, query: &StalePremiseQuery) -> Result<StalePremiseReport> {
        if query.limit == 0 || query.limit > MAX_STALE_PREMISE_LIMIT {
            return Err(invalid_argument(
                "limit",
                format!(
                    "must be between 1 and {MAX_STALE_PREMISE_LIMIT}, got {}",
                    query.limit
                ),
            ));
        }
        let records = self.lineage.records();
        let (all, conclusions_checked) = {
            let historical = self.historical.read();
            find_stale_conclusions(&records, |reference| {
                self.premise_problem(&historical, reference)
            })
        };

        let mut remaining = all
            .into_iter()
            .filter(|c| query.after.is_none_or(|after| c.conclusion.version > after))
            .peekable();
        let conclusions: Vec<StaleConclusion> = remaining.by_ref().take(query.limit).collect();
        let next_cursor = if remaining.peek().is_some() {
            conclusions.last().map(|c| c.conclusion.version)
        } else {
            None
        };
        Ok(StalePremiseReport {
            conclusions,
            next_cursor,
            conclusions_checked,
        })
    }

    /// `None` if `reference` is fresh, otherwise why it is not.
    pub(super) fn premise_problem(
        &self,
        historical: &HistoricalStorage,
        reference: LineageRef,
    ) -> Option<PremiseProblem> {
        let (live, successor) = match reference.entity {
            EntityId::Node(node_id) => (
                self.current.contains_node(node_id.as_u64()),
                successor_of(
                    historical.get_current_node_version(node_id),
                    reference.version,
                    |v| {
                        historical
                            .get_node_version(v)
                            .map(|n| (n.prev_version, n.commit_timestamp))
                    },
                ),
            ),
            EntityId::Edge(edge_id) => (
                self.current.get_edge(edge_id).is_ok(),
                successor_of(
                    historical.get_current_edge_version(edge_id),
                    reference.version,
                    |v| {
                        historical
                            .get_edge_version(v)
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
