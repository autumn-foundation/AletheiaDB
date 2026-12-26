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
//! 1. Candidates are the trust dependents of the targets
//!    ([`AletheiaDB::trust_dependents`]): every live fact whose computed
//!    confidence reads a target, directly or through other facts, following
//!    each reference to its visible head as the evaluator does. A conclusion
//!    that cites an old version of a target, or of an intermediate that was
//!    corrected with a target as its justification (Issue #4042), is one.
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
//! Read-only: no write, no new lock, no stored state. One pass over the
//! lineage records to build the trust-reach graph and two memoized trust
//! evaluations per candidate, under one `historical` read guard each. Gated
//! behind `semantic-reasoning`.
//!
//! Plan: `docs/plans/2026-12-11-retraction-preview.md`.
//!
//! # Source re-rating preview
//!
//! A retraction is the extreme answer to "this evidence is wrong". The usual
//! one is softer: an agent learns that a source (a scraper, a tool, a model,
//! a person) is less reliable than it thought, or more.
//! [`AletheiaDB::preview_source_rating`] answers "what if every claim from
//! this source had confidence `c`?" before anything is rewritten:
//!
//! 1. The **rated facts** are the facts some lineage record cites whose
//!    visible head is a live leaf with provenance source `source`. These are
//!    the only declared confidences of that source the trust evaluator
//!    reads: a derived fact's own declared confidence is never read, a
//!    retracted fact scores `0.0` whatever it declared, and an uncited fact
//!    feeds no conclusion.
//! 2. Candidates are the trust dependents of the rated facts, as above.
//! 3. `before` is the candidate head's computed confidence now; `after` is
//!    the same scalar evaluation with each rated head's declared confidence
//!    replaced by `c`. That is exactly what `computed_confidence` reports
//!    once each rated fact is updated to confidence `c`.
//! 4. A candidate is reported iff `after != before`, largest change first,
//!    with its threshold crossing (falling or rising) when a line is set.
//!
//! Plan: `docs/plans/2026-12-20-source-rating-preview.md`.
//!
//! # Verification priority
//!
//! The two previews start from evidence and look down at conclusions.
//! [`AletheiaDB::verification_priority`] starts from one conclusion an agent
//! is about to act on and looks up: which premise is worth re-checking
//! first?
//!
//! 1. The **premises** are the live leaves of the conclusion's trust
//!    closure, walked up through the graph the evaluator reads (each fact's
//!    visible head, then that head's visible lineage sources) for at most
//!    `max_depth` hops. A retracted or deleted fact is not a premise; a
//!    conclusion with no visible lineage is its own premise, at depth 0.
//! 2. `if_confirmed` re-rates the premise's head to declared confidence
//!    `1.0`; `if_refuted` treats the premise as retracted. Both run through
//!    the scalar evaluator, so each is exactly what `computed_confidence`
//!    reports after that real write.
//! 3. Checks are ordered by **swing**, `if_confirmed - if_refuted`, largest
//!    first, then depth, then entity. With a threshold, a check is
//!    **decisive** when `if_refuted < threshold <= if_confirmed`: its answer
//!    decides which side of the line the conclusion lands on.
//!
//! Plan: `docs/plans/2026-12-21-verification-priority.md`.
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
use std::collections::{BTreeMap, BTreeSet};

use crate::AletheiaDB;
use crate::core::error::{Error, QueryError, Result};
use crate::core::id::{EntityId, VersionId};
use crate::core::lineage::{LineageQueryOptions, LineageRef};
use crate::core::temporal::{Timestamp, time};

use super::confidence_tripwire::{CrossingDirection, TripwireWatch, classify_crossing};

/// What to preview: the facts to retract and how far to look.
#[derive(Debug, Clone, PartialEq)]
pub struct RetractionPreviewQuery {
    /// The facts whose retraction is previewed. Duplicates are ignored.
    pub targets: Vec<EntityId>,
    /// Optional trust line. An impact whose confidence falls from at or above
    /// it to below it has [`ConclusionImpact::crosses_threshold`] set.
    pub threshold: Option<f64>,
    /// Trust hops followed from each target.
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
    /// Live conclusions that read a target but whose confidence would not
    /// move.
    pub unchanged: usize,
    /// The walk stopped at `max_depth` with readers left unvisited; more
    /// conclusions may be affected than are listed.
    pub truncated: bool,
}

/// What to preview: one source re-rated to one confidence.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceRatingQuery {
    /// The provenance source whose claims are re-rated, matched exactly.
    pub source: String,
    /// The declared confidence every rated claim is given, in `[0, 1]`.
    pub confidence: f64,
    /// Optional trust line. An impact that crosses it, either way, has
    /// [`RatingImpact::crossing`] set.
    pub threshold: Option<f64>,
    /// Trust hops followed from each rated fact.
    pub max_depth: usize,
}

impl SourceRatingQuery {
    /// A preview of giving every claim from `source` the declared
    /// `confidence`, with default bounds and no threshold.
    #[must_use]
    pub fn new(source: impl Into<String>, confidence: f64) -> Self {
        Self {
            source: source.into(),
            confidence,
            threshold: None,
            max_depth: LineageQueryOptions::DEFAULT_MAX_DEPTH,
        }
    }

    /// Flag impacts that cross `threshold`, falling or rising.
    #[must_use]
    pub fn with_threshold(mut self, threshold: f64) -> Self {
        self.threshold = Some(threshold);
        self
    }

    /// Follow at most `max_depth` trust hops from each rated fact.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }
}

/// One fact from the source whose declared confidence the preview replaces.
#[derive(Debug, Clone, PartialEq)]
pub struct RatedFact {
    /// The fact.
    pub fact: EntityId,
    /// Its visible head, the version whose declared confidence is replaced.
    pub head: LineageRef,
    /// The confidence declared on that head now (`None`: none was written,
    /// and the label's missing-confidence policy applies).
    pub declared: Option<f64>,
}

/// One live conclusion whose computed confidence would move.
#[derive(Debug, Clone, PartialEq)]
pub struct RatingImpact {
    /// The conclusion.
    pub fact: EntityId,
    /// The conclusion's current version, the one whose trust was evaluated.
    pub head: LineageRef,
    /// Minimum trust hops from any rated fact.
    pub depth: usize,
    /// Computed confidence now.
    pub before: f64,
    /// Computed confidence once the source is re-rated.
    pub after: f64,
    /// The way it crosses the query's threshold, if a threshold is set and
    /// it crosses.
    pub crossing: Option<CrossingDirection>,
    /// The trust walk hit the evaluator's hard depth backstop.
    pub truncated: bool,
}

impl RatingImpact {
    /// The signed change, `after - before`: negative when trust falls.
    #[must_use]
    pub fn change(&self) -> f64 {
        self.after - self.before
    }
}

/// The answer to [`AletheiaDB::preview_source_rating`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SourceRatingPreview {
    /// The source's facts whose declared confidence is replaced, in entity
    /// order.
    pub rated: Vec<RatedFact>,
    /// Conclusions whose confidence would move, largest change first, then
    /// smaller depth, then entity id.
    pub impacts: Vec<RatingImpact>,
    /// Live conclusions that read a rated fact but would not move.
    pub unchanged: usize,
    /// The walk stopped at `max_depth` with readers left unvisited.
    pub truncated: bool,
}

/// Largest absolute change first, then smaller depth, then entity id.
fn rating_order(a: &RatingImpact, b: &RatingImpact) -> Ordering {
    b.change()
        .abs()
        .total_cmp(&a.change().abs())
        .then(a.depth.cmp(&b.depth))
        .then(a.fact.cmp(&b.fact))
}

fn check_unit(parameter: &str, value: f64) -> Result<()> {
    if value.is_finite() && (0.0..=1.0).contains(&value) {
        Ok(())
    } else {
        Err(invalid(
            parameter,
            format!("must be a finite value in [0, 1], got {value}"),
        ))
    }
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

/// What to plan: the conclusion whose premises are ranked, and how far up to
/// look.
#[derive(Debug, Clone, PartialEq)]
pub struct VerificationQuery {
    /// The conclusion the agent wants to firm up or test.
    pub conclusion: EntityId,
    /// Optional trust line. A check whose two outcomes land on opposite
    /// sides of it has [`PremiseCheck::decisive`] set.
    pub threshold: Option<f64>,
    /// Trust hops followed up from the conclusion.
    pub max_depth: usize,
}

impl VerificationQuery {
    /// A plan for `conclusion`, with default bounds and no threshold.
    #[must_use]
    pub fn new(conclusion: EntityId) -> Self {
        Self {
            conclusion,
            threshold: None,
            max_depth: LineageQueryOptions::DEFAULT_MAX_DEPTH,
        }
    }

    /// Flag checks whose answer decides the side of `threshold`.
    #[must_use]
    pub fn with_threshold(mut self, threshold: f64) -> Self {
        self.threshold = Some(threshold);
        self
    }

    /// Follow at most `max_depth` trust hops up from the conclusion.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }
}

/// One premise of the conclusion, and what checking it would tell.
#[derive(Debug, Clone, PartialEq)]
pub struct PremiseCheck {
    /// The premise: a live leaf the conclusion's trust reads.
    pub fact: EntityId,
    /// Its visible head, the version whose declared confidence is read.
    pub head: LineageRef,
    /// Minimum trust hops from the conclusion (0: the conclusion itself).
    pub depth: usize,
    /// The head's provenance source, if one was written.
    pub source: Option<String>,
    /// The head's declared confidence (`None`: the label's
    /// missing-confidence policy applies).
    pub declared: Option<f64>,
    /// The conclusion's computed confidence if a check confirms the premise
    /// (its declared confidence becomes `1.0`).
    pub if_confirmed: f64,
    /// The conclusion's computed confidence if a check refutes the premise
    /// (it is retracted).
    pub if_refuted: f64,
    /// The query's threshold is set and `if_refuted < threshold <=
    /// if_confirmed`: the answer decides which side of it the conclusion
    /// lands on.
    pub decisive: bool,
    /// A trust walk hit the evaluator's hard depth backstop.
    pub truncated: bool,
}

impl PremiseCheck {
    /// How far the answer can move the conclusion, `if_confirmed -
    /// if_refuted`.
    #[must_use]
    pub fn swing(&self) -> f64 {
        self.if_confirmed - self.if_refuted
    }
}

/// The answer to [`AletheiaDB::verification_priority`].
#[derive(Debug, Clone, PartialEq)]
pub struct VerificationPlan {
    /// The conclusion.
    pub conclusion: EntityId,
    /// Its visible head, or `None` when it is retracted or deleted.
    pub head: Option<LineageRef>,
    /// Its computed confidence now.
    pub confidence: f64,
    /// Its premises, largest swing first, then smaller depth, then entity id.
    pub checks: Vec<PremiseCheck>,
    /// The walk stopped at `max_depth` with sources left unvisited; premises
    /// above the cut are not listed.
    pub truncated: bool,
}

/// Largest swing first, then smaller depth, then entity id.
fn check_order(a: &PremiseCheck, b: &PremiseCheck) -> Ordering {
    b.swing()
        .total_cmp(&a.swing())
        .then(a.depth.cmp(&b.depth))
        .then(a.fact.cmp(&b.fact))
}

/// What [`AletheiaDB::premise_walk`] found above a conclusion.
#[derive(Debug, Default)]
struct PremiseWalk {
    /// The conclusion's visible head, `None` when it is terminal.
    head: Option<LineageRef>,
    /// Every fact reached that was not expanded (a leaf or a terminal head),
    /// with its minimum depth.
    leaves: BTreeMap<EntityId, usize>,
    /// Derived facts at `max_depth` had sources left unvisited.
    truncated: bool,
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
        if let Some(threshold) = query.threshold {
            check_unit("threshold", threshold)?;
        }
        if query.max_depth == 0 {
            return Err(invalid("max_depth", "must be at least 1".into()));
        }

        let targets: BTreeSet<EntityId> = query.targets.iter().copied().collect();
        let mut report = RetractionPreview::default();
        let candidates = self.retraction_candidates(&targets, query.max_depth, &mut report)?;

        let is_target = |entity: EntityId| targets.contains(&entity);
        for (fact, head, depth) in candidates {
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

    /// Preview which live conclusions would gain or lose computed confidence,
    /// and how much, if every claim from `query.source` had the declared
    /// confidence `query.confidence`. Nothing is written.
    ///
    /// See the [module docs](self#source-re-rating-preview) for the rule.
    ///
    /// # Errors
    ///
    /// `QueryError::InvalidParameter` (`INVALID_ARGUMENT`) for an empty
    /// source, a confidence or threshold that is not a finite value in
    /// `[0, 1]`, or a zero `max_depth`. A source with no cited claims is not
    /// an error: its preview is empty.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn preview_source_rating(&self, query: &SourceRatingQuery) -> Result<SourceRatingPreview> {
        if query.source.is_empty() {
            return Err(invalid("source", "must not be empty".into()));
        }
        check_unit("confidence", query.confidence)?;
        if let Some(threshold) = query.threshold {
            check_unit("threshold", threshold)?;
        }
        if query.max_depth == 0 {
            return Err(invalid("max_depth", "must be at least 1".into()));
        }

        // One transaction time for the rated set, the reach graph and every
        // evaluation, so a rated head is the head each evaluation resolves.
        let tt: Timestamp = time::now();
        let rated = self.cited_leaves_from_source(&query.source, tt);
        let mut report = SourceRatingPreview {
            rated: rated
                .iter()
                .map(|&(head, declared)| RatedFact {
                    fact: head.entity,
                    head,
                    declared,
                })
                .collect(),
            ..SourceRatingPreview::default()
        };
        if rated.is_empty() {
            return Ok(report);
        }

        let roots: BTreeSet<EntityId> = rated.iter().map(|(head, _)| head.entity).collect();
        let heads: BTreeSet<_> = rated.iter().map(|(head, _)| head.version).collect();
        let reach = self.trust_reach_index(tt).reach(&roots, query.max_depth);
        report.truncated = reach.truncated;
        let confidence = query.confidence;
        let rerated = |version| heads.contains(&version).then_some(confidence);
        for dependent in reach.dependents {
            let (before, after, truncated) =
                self.computed_confidence_if_rerated(dependent.head, tt, &rerated)?;
            if after == before {
                report.unchanged += 1;
                continue;
            }
            report.impacts.push(RatingImpact {
                fact: dependent.fact,
                head: dependent.head,
                depth: dependent.depth,
                before,
                after,
                crossing: query.threshold.and_then(|threshold| {
                    classify_crossing(before, after, threshold, TripwireWatch::Both)
                }),
                truncated,
            });
        }
        report.impacts.sort_by(rating_order);
        Ok(report)
    }

    /// Rank the premises of `query.conclusion` by how far checking each one
    /// could move the conclusion's computed confidence: up if the check
    /// confirms it, down if the check refutes it. Nothing is written.
    ///
    /// See the [module docs](self#verification-priority) for the rule.
    ///
    /// # Errors
    ///
    /// - `QueryError::InvalidParameter` (`INVALID_ARGUMENT`) for a threshold
    ///   that is not a finite value in `[0, 1]`, or a zero `max_depth`.
    /// - A not-found storage error if the conclusion does not exist.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn verification_priority(&self, query: &VerificationQuery) -> Result<VerificationPlan> {
        if let Some(threshold) = query.threshold {
            check_unit("threshold", threshold)?;
        }
        if query.max_depth == 0 {
            return Err(invalid("max_depth", "must be at least 1".into()));
        }
        match query.conclusion {
            EntityId::Node(id) => self.get_node_history(id)?,
            EntityId::Edge(id) => self.get_edge_history(id)?,
        };

        // One transaction time for the walk and every evaluation.
        let tt: Timestamp = time::now();
        let walk = self.premise_walk(query.conclusion, query.max_depth, tt);
        let mut plan = VerificationPlan {
            conclusion: query.conclusion,
            head: walk.head,
            confidence: 0.0,
            checks: Vec::new(),
            truncated: walk.truncated,
        };
        let Some(head) = walk.head else {
            return Ok(plan);
        };
        plan.confidence = self.computed_confidence_if_rerated(head, tt, &|_| None)?.0;

        for (premise, declared, source) in self.live_leaf_heads(walk.leaves.keys().copied(), tt) {
            let confirmed = |version| (version == premise.version).then_some(1.0);
            let (_, if_confirmed, truncated_up) =
                self.computed_confidence_if_rerated(head, tt, &confirmed)?;
            let refuted = |entity| entity == premise.entity;
            let (_, if_refuted, truncated_down) =
                self.computed_confidence_if_retracted_at(head, tt, &refuted)?;
            plan.checks.push(PremiseCheck {
                fact: premise.entity,
                head: premise,
                depth: walk.leaves.get(&premise.entity).copied().unwrap_or(0),
                source,
                declared,
                if_confirmed,
                if_refuted,
                decisive: query
                    .threshold
                    .is_some_and(|threshold| if_refuted < threshold && threshold <= if_confirmed),
                truncated: truncated_up || truncated_down,
            });
        }
        plan.checks.sort_by(check_order);
        Ok(plan)
    }

    /// Walk up from `conclusion` through the graph the trust evaluator reads
    /// at `tt`: each fact's visible head, then that head's visible lineage
    /// sources, breadth first, at most `max_depth` hops.
    ///
    /// Returns the conclusion's head (if live), every fact reached that was
    /// not expanded (a leaf or a terminal head) with its minimum depth, and
    /// whether derived facts at `max_depth` had sources left unvisited.
    fn premise_walk(&self, conclusion: EntityId, max_depth: usize, tt: Timestamp) -> PremiseWalk {
        let mut walk = PremiseWalk::default();
        let mut seen: BTreeSet<EntityId> = BTreeSet::from([conclusion]);
        let mut frontier = vec![conclusion];
        for depth in 0..=max_depth {
            if frontier.is_empty() {
                break;
            }
            // `trust_inputs_as_of` follows each entity to its head; the
            // pinned version is not used to pick it.
            let pins: Vec<LineageRef> = frontier
                .iter()
                .map(|&entity| LineageRef::new(entity, VersionId::new_unchecked(0)))
                .collect();
            let expanded = self.trust_inputs_as_of(&pins, tt);
            let derived: BTreeSet<EntityId> =
                expanded.iter().map(|(head, _)| head.entity).collect();
            for &entity in &frontier {
                if !derived.contains(&entity) {
                    walk.leaves.insert(entity, depth);
                }
            }
            let mut next = Vec::new();
            for (head, sources) in expanded {
                if depth == 0 {
                    walk.head = Some(head);
                }
                for source in sources {
                    if seen.contains(&source.entity) {
                        continue;
                    }
                    if depth == max_depth {
                        walk.truncated = true;
                        continue;
                    }
                    seen.insert(source.entity);
                    next.push(source.entity);
                }
            }
            frontier = next;
        }
        if walk.head.is_none() {
            // Not derived: the conclusion is its own premise if it is a live
            // leaf, and has no head if it is terminal.
            walk.head = self
                .live_leaf_heads([conclusion], tt)
                .first()
                .map(|(head, _, _)| *head);
        }
        walk
    }

    /// Every live fact whose computed confidence reads a target, with its
    /// minimum hop depth and visible head, targets excluded, in entity order.
    ///
    /// Uses [`AletheiaDB::trust_dependents`]'s walk, the graph the trust
    /// evaluator itself follows (head-following, Issue #4042), not the
    /// version-pinned lineage closure.
    fn retraction_candidates(
        &self,
        targets: &BTreeSet<EntityId>,
        max_depth: usize,
        report: &mut RetractionPreview,
    ) -> Result<Vec<(EntityId, LineageRef, usize)>> {
        for &target in targets {
            match target {
                EntityId::Node(id) => self.get_node_history(id)?,
                EntityId::Edge(id) => self.get_edge_history(id)?,
            };
        }
        let reach = self
            .trust_reach_index(time::now())
            .reach(targets, max_depth);
        report.truncated |= reach.truncated;
        let mut candidates: Vec<_> = reach
            .dependents
            .into_iter()
            .map(|d| (d.fact, d.head, d.depth))
            .collect();
        candidates.sort_unstable_by_key(|(fact, _, _)| *fact);
        Ok(candidates)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod source_rating_tests;

#[cfg(test)]
mod verification_tests;
