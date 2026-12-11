//! Retraction preview: which live conclusions lose trust, and by how much, if
//! a fact is retracted.
//!
//! Two read APIs answer the retraction question only in part:
//!
//! - derivation lineage ([`AletheiaDB::downstream_lineage`], Issue #3371)
//!   names every fact derived from a fact, the blast radius;
//! - trust propagation ([`AletheiaDB::computed_confidence`], Issue #3382)
//!   computes a derived fact's confidence from its upstream evidence, and a
//!   retracted input forces its direct dependents to `0.0`.
//!
//! The confidence tripwire and stale premises report what moved *after* a
//! write. [`AletheiaDB::preview_retraction`] answers before it: for every live
//! conclusion downstream of the targets, its computed confidence now and the
//! value it would have once the targets are retracted. Under weakest-link a
//! summary drops to zero; under noisy-OR a conclusion two hops away with
//! independent evidence keeps part of its trust. The preview says which.
//!
//! # Rule
//!
//! 1. Candidates are the downstream lineage closure of every version of every
//!    target (trust resolves a version-pinned reference to the visible head,
//!    so a conclusion citing an old version still moves), minus the targets,
//!    minus facts absent from current state (deleted or retracted).
//! 2. `before` is the candidate head's computed confidence now.
//! 3. `after` is the same evaluation with each target treated as a recorded
//!    retraction: `0.0`, dominating its direct dependents under both
//!    combinators. It runs through the scalar evaluator in `src/db/trust.rs`
//!    itself, so it is exactly the value `computed_confidence` reports once
//!    the targets are retracted (at valid time now).
//! 4. A candidate is reported iff `after < before`, largest drop first.
//!
//! # Cost and safety
//!
//! Read-only: no write, no new lock, no stored state. One downstream closure
//! per target version (bounded by the query) and two memoized trust
//! evaluations per candidate, under one `historical` read guard each. Gated
//! behind `semantic-reasoning`.
//!
//! Plan: `docs/plans/2026-12-11-retraction-preview.md`.
//!
//! # Example
//!
//! ```rust
//! # #[cfg(feature = "semantic-reasoning")]
//! # fn main() -> aletheiadb::core::error::Result<()> {
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::core::id::EntityId;
//! use aletheiadb::core::property::PropertyMap;
//! use aletheiadb::experimental::reasoning::retraction_preview::RetractionPreviewQuery;
//!
//! let db = AletheiaDB::new()?;
//! let source = db.create_node("Report", PropertyMap::new())?;
//! let query = RetractionPreviewQuery::new([EntityId::Node(source)]).with_threshold(0.5);
//! let preview = db.preview_retraction(&query)?;
//! for impact in &preview.impacts {
//!     println!(
//!         "{:?}: {} -> {} (crosses 0.5: {})",
//!         impact.fact, impact.before, impact.after, impact.crosses_threshold
//!     );
//! }
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "semantic-reasoning"))]
//! # fn main() {}
//! ```

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};

use crate::AletheiaDB;
use crate::core::error::{Error, QueryError, Result};
use crate::core::id::EntityId;
use crate::core::lineage::{LineageQueryOptions, LineageRef};
use crate::db::lineage::FactStatus;

/// Largest downstream closure followed for one version of a target. Hitting
/// it sets [`RetractionPreview::truncated`].
pub const MAX_DOWNSTREAM_PER_VERSION: usize = LineageQueryOptions::DEFAULT_LIMIT;

/// What to preview: the facts to retract and how far to look.
#[derive(Debug, Clone, PartialEq)]
pub struct RetractionPreviewQuery {
    /// The facts whose retraction is previewed. Duplicates are ignored.
    pub targets: Vec<EntityId>,
    /// Optional trust line. An impact whose confidence falls from at or above
    /// it to below it has [`ConclusionImpact::crosses_threshold`] set.
    pub threshold: Option<f64>,
    /// Lineage hops followed downstream from each target.
    pub max_depth: usize,
}

impl RetractionPreviewQuery {
    /// A preview of retracting `targets`, with default bounds and no threshold.
    #[must_use]
    pub fn new(targets: impl IntoIterator<Item = EntityId>) -> Self {
        Self {
            targets: targets.into_iter().collect(),
            threshold: None,
            max_depth: LineageQueryOptions::DEFAULT_MAX_DEPTH,
        }
    }

    /// Flag impacts that fall from at or above `threshold` to below it.
    #[must_use]
    pub fn with_threshold(mut self, threshold: f64) -> Self {
        self.threshold = Some(threshold);
        self
    }

    /// Follow at most `max_depth` lineage hops downstream.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }
}

/// One live conclusion whose computed confidence would fall.
#[derive(Debug, Clone, PartialEq)]
pub struct ConclusionImpact {
    /// The conclusion.
    pub fact: EntityId,
    /// The conclusion's current version, the one whose trust was evaluated.
    pub head: LineageRef,
    /// Minimum lineage hops from any target.
    pub depth: usize,
    /// Computed confidence now.
    pub before: f64,
    /// Computed confidence once the targets are retracted.
    pub after: f64,
    /// `after == 0.0`: no trust survives the retraction.
    pub loses_all_trust: bool,
    /// The query's threshold is set and `before >= threshold > after`.
    pub crosses_threshold: bool,
    /// The trust walk hit the evaluator's hard depth backstop (see
    /// `ComputedConfidence::truncated`); not reachable for lineage within it.
    pub truncated: bool,
}

impl ConclusionImpact {
    /// How much confidence the conclusion loses, `before - after`.
    #[must_use]
    pub fn drop(&self) -> f64 {
        self.before - self.after
    }
}

/// The answer to [`AletheiaDB::preview_retraction`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RetractionPreview {
    /// Conclusions that would lose confidence, largest drop first, then
    /// smaller depth, then entity id.
    pub impacts: Vec<ConclusionImpact>,
    /// Live downstream conclusions whose confidence would not move.
    pub unchanged: usize,
    /// A downstream closure hit its entry or depth bound; more conclusions
    /// may be affected than are listed.
    pub truncated: bool,
}

/// `before >= threshold > after`, the tripwire's falling rule.
#[must_use]
pub fn falls_below(before: f64, after: f64, threshold: f64) -> bool {
    before >= threshold && after < threshold
}

/// Largest drop first, then smaller depth, then entity id.
fn impact_order(a: &ConclusionImpact, b: &ConclusionImpact) -> Ordering {
    b.drop()
        .total_cmp(&a.drop())
        .then(a.depth.cmp(&b.depth))
        .then(a.fact.cmp(&b.fact))
}

fn invalid(parameter: &str, reason: String) -> Error {
    Error::Query(QueryError::InvalidParameter {
        parameter: parameter.to_string(),
        reason,
    })
}

impl AletheiaDB {
    /// Preview which live conclusions would lose computed confidence, and how
    /// much, if `query.targets` were retracted. Nothing is written.
    ///
    /// See the [module docs](self) for the rule.
    ///
    /// # Errors
    ///
    /// - `QueryError::InvalidParameter` (`INVALID_ARGUMENT`) for an empty
    ///   target list, a threshold that is not a finite value in `[0, 1]`, or a
    ///   zero `max_depth`.
    /// - A not-found storage error if a target does not exist.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn preview_retraction(&self, query: &RetractionPreviewQuery) -> Result<RetractionPreview> {
        if query.targets.is_empty() {
            return Err(invalid("targets", "must name at least one fact".into()));
        }
        if let Some(threshold) = query.threshold
            && !(threshold.is_finite() && (0.0..=1.0).contains(&threshold))
        {
            return Err(invalid(
                "threshold",
                format!("must be a finite value in [0, 1], got {threshold}"),
            ));
        }
        if query.max_depth == 0 {
            return Err(invalid("max_depth", "must be at least 1".into()));
        }

        let targets: BTreeSet<EntityId> = query.targets.iter().copied().collect();
        let mut report = RetractionPreview::default();
        let candidates = self.retraction_candidates(&targets, query.max_depth, &mut report)?;

        let is_target = |entity: EntityId| targets.contains(&entity);
        for (fact, depth) in candidates {
            let Some(head) = self.current_lineage_ref(fact) else {
                continue;
            };
            let (before, after, truncated) =
                self.computed_confidence_if_retracted(head, &is_target)?;
            if after >= before {
                report.unchanged += 1;
                continue;
            }
            report.impacts.push(ConclusionImpact {
                fact,
                head,
                depth,
                before,
                after,
                loses_all_trust: after == 0.0,
                crosses_threshold: query
                    .threshold
                    .is_some_and(|threshold| falls_below(before, after, threshold)),
                truncated,
            });
        }
        report.impacts.sort_by(impact_order);
        Ok(report)
    }

    /// Every live fact downstream of any version of any target, with its
    /// minimum hop depth, targets and absent facts excluded, in entity order.
    fn retraction_candidates(
        &self,
        targets: &BTreeSet<EntityId>,
        max_depth: usize,
        report: &mut RetractionPreview,
    ) -> Result<Vec<(EntityId, usize)>> {
        let options = LineageQueryOptions::new()
            .with_max_depth(max_depth)
            .with_limit(MAX_DOWNSTREAM_PER_VERSION);
        let mut best: HashMap<EntityId, usize> = HashMap::new();
        for &target in targets {
            let history = match target {
                EntityId::Node(id) => self.get_node_history(id)?,
                EntityId::Edge(id) => self.get_edge_history(id)?,
            };
            for version in &history.versions {
                let root = LineageRef::new(target, version.version_id);
                let view = self.downstream_lineage(root, options);
                report.truncated |= view.has_more;
                for entry in view.entries {
                    let entity = entry.reference.entity;
                    if targets.contains(&entity) {
                        continue;
                    }
                    if entry.status == FactStatus::Absent {
                        // Gone from current state: no live trust to lose.
                        continue;
                    }
                    let depth = best.entry(entity).or_insert(entry.depth);
                    *depth = (*depth).min(entry.depth);
                }
            }
        }
        let mut candidates: Vec<_> = best.into_iter().collect();
        candidates.sort_unstable();
        Ok(candidates)
    }

    /// The lineage reference of `entity`'s current version, if it has one.
    fn current_lineage_ref(&self, entity: EntityId) -> Option<LineageRef> {
        match entity {
            EntityId::Node(id) => self.node_lineage_ref(id),
            EntityId::Edge(id) => self.edge_lineage_ref(id),
        }
    }
}

#[cfg(test)]
mod tests;
