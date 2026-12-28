//! Database-level trust propagation: computed confidence over lineage (Issue #3382).
//!
//! Wires the [`TrustRegistry`](crate::experimental::reasoning::trust_propagation::TrustRegistry)
//! into a lazy, read-time evaluator that walks a fact's derivation lineage
//! (Issue #3371) and combines its upstream confidences under the active
//! [`TrustPolicy`]. Computed confidence is **never stored**: every read
//! recomputes from current state, so a superseding write or an Issue #3230
//! retraction of an upstream fact flows downstream for free (AC4), and asking
//! `AS OF` transaction time `T` replays confidences as recorded at `T` (AC5).
//!
//! # Reactive-at-now, stable-as-of
//!
//! [`resolve_ref`](AletheiaDB::resolve_ref) resolves each version-pinned lineage
//! reference to the **visible** version at the evaluation transaction time
//! (the latest version whose transaction-time start `<= tt`) and reads that
//! version's provenance confidence. With `tt = now` the visible version is the
//! current head, so an upstream update is reflected immediately; with `tt = T`
//! the visible version is the head as recorded at `T`, so a historical read is
//! revision-stable.
//!
//! # Leaf & status rules
//!
//! - A fact with **no visible lineage** is a leaf: its computed confidence is
//!   its declared confidence (`computed == declared`), or the per-label
//!   [`MissingConfidencePolicy`] value when the writer asserted none (always
//!   flagged, AC6).
//! - A **retracted** (valid interval ended as of now) or **absent** (deleted /
//!   dangling) upstream contributes `0.0` and **dominates**: the node combine
//!   step explicitly checks each direct child's terminal status and forces its
//!   own value to `0.0` under BOTH combinators (never relying on `0.0` being a
//!   noisy-OR identity term, which would let a live sibling absorb it — Group 1
//!   fix). The two are distinct [`ConfidenceSource`] variants (review-fix #2).
//!
//! # Valid-time-aware terminality (Issue #3382 follow-up)
//!
//! Terminality is keyed on an explicit **valid-time evaluation coordinate**,
//! independent of the transaction-time `AS OF` scope (valid time and
//! transaction time are orthogonal axes): a fact whose valid interval has
//! *ended* at the coordinate (`valid_to <= valid_now`) is [`Retracted`], while a
//! fact retracted **effective-after** the coordinate or holding a
//! naturally-bounded interval that **contains** the coordinate is still **live**
//! and contributes its confidence. The coordinate flows through the whole
//! recursive lineage closure, so every upstream fact is judged terminal-or-not
//! at the same valid time.
//!
//! The coordinate is supplied by
//! [`computed_confidence_as_of_bitemporal`](AletheiaDB::computed_confidence_as_of_bitemporal)
//! and by [`TrustOptions::as_of_valid_time`]. When it is omitted it defaults to
//! wallclock `time::now()`, which reproduces the prior behavior **exactly**:
//! [`computed_confidence`](AletheiaDB::computed_confidence) evaluates at
//! `(now, now)` and
//! [`computed_confidence_as_of`](AletheiaDB::computed_confidence_as_of)
//! evaluates valid time at `now` while scoping transaction time to `tt`.
//!
//! A version that merely **predates** the as-of `tt` (not yet recorded at `T`)
//! is Absent and contributes `0.0`, but is NOT a retraction and does not flag
//! `has_retracted_inputs` (adversarial #7) — this tx-time carve-out is
//! unaffected by the valid-time coordinate.
//!
//! [`TrustOptions::as_of_valid_time`]: crate::experimental::reasoning::trust_propagation::TrustOptions::as_of_valid_time
//!
//! [`Retracted`]: ConfidenceSource::Retracted

#![cfg(feature = "semantic-reasoning")]

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::core::error::{Error, Result, StorageError};
use crate::core::id::{EdgeId, EntityId, NodeId, VersionId};
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::lineage::{LineageRecord, LineageRef};
use crate::core::provenance::Provenance;
use crate::core::temporal::{Timestamp, time};
use crate::db::AletheiaDB;
use crate::db::lineage::FactStatus;
use crate::experimental::reasoning::trust_propagation::{
    ComputedConfidence, ComputedConfidenceFilter, ConfidenceSource, MissingConfidencePolicy,
    NEUTRAL, SCALAR_MAX_DEPTH, TrustBreakdown, TrustCombinator, TrustOptions, TrustPolicy,
    TrustPolicyView, clamp01, combine_values,
};
use crate::storage::historical::HistoricalStorage;

/// The result of resolving a version-pinned [`LineageRef`] to the fact version
/// visible at a given transaction time.
struct ResolvedRef {
    /// The visible version (meaningful only when `terminal` is `None`).
    version: VersionId,
    /// Current-vs-superseded status of the pinned reference against the visible
    /// version (only meaningful when `terminal` is `None`).
    status: FactStatus,
    /// The visible version's declared provenance confidence, if any.
    confidence: Option<f64>,
    /// The visible version's entity label, used to resolve the per-label policy.
    label: String,
    /// `Some` when the fact is gone: [`ConfidenceSource::Retracted`] (valid-time
    /// closed) or [`ConfidenceSource::Absent`] (deleted / dangling). Both
    /// contribute `0.0` and dominate.
    terminal: Option<ConfidenceSource>,
    /// `true` when `terminal` is `Absent` **only because the fact predates the
    /// evaluation transaction time** (no version was recorded at or before `tt`)
    /// rather than because it was deleted / retracted. Such a fact contributes
    /// `0.0` but is NOT a retraction: it does not dominate and does not flag
    /// `has_retracted_inputs` (adversarial #7).
    not_yet_recorded: bool,
}

/// The scalar result of evaluating a fact's computed confidence, plus the flags
/// propagated up the recursion.
#[derive(Clone)]
struct ScalarEval {
    /// The computed confidence value in `[0, 1]`.
    value: f64,
    /// `true` when this input should be dropped from its parent's contributing
    /// set (an [`MissingConfidencePolicy::Ignore`]-excluded missing leaf).
    excluded: bool,
    /// `true` when this eval is itself a directly-terminal, **dominating**
    /// retracted/absent contributor (contributes `0.0` and forces its parent's
    /// value to `0.0` under BOTH combinators). Set only on the terminal leaf,
    /// never propagated: a node capped to `0.0` by a dominating child reports
    /// `dominating == false`, so its `0.0` flows to *its* parent as an ordinary
    /// value. A fact that merely predates the evaluation time (not-yet-recorded)
    /// is NOT dominating (adversarial #7).
    dominating: bool,
    /// Whether any missing-confidence input was encountered in this subtree.
    has_missing: bool,
    /// Whether any retracted/absent input was encountered in this subtree.
    has_retracted: bool,
    /// Whether a hard depth/cycle bound truncated this subtree.
    truncated: bool,
}

/// One cited source of a derived fact, as the trust evaluator combined it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CombinationInput {
    /// The source as the derived fact's lineage record cites it.
    pub(crate) source: LineageRef,
    /// What it contributed; `None` when a missing confidence was dropped by
    /// [`MissingConfidencePolicy::Ignore`].
    pub(crate) contribution: Option<f64>,
    /// It is retracted or absent, which forces the combination to `0.0`.
    pub(crate) dominating: bool,
}

/// The top-level combination of one derived fact (see
/// [`AletheiaDB::trust_combination`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TrustCombination {
    /// The visible head whose lineage was combined.
    pub(crate) head: LineageRef,
    /// The combinator its label's policy applies.
    pub(crate) combinator: TrustCombinator,
    /// The computed confidence.
    pub(crate) value: f64,
    /// Its cited sources, in declaration order.
    pub(crate) inputs: Vec<CombinationInput>,
}

/// A what-if applied to one scalar evaluation (the retraction and source
/// re-rating previews). Nothing is written.
#[derive(Clone, Copy)]
struct Hypothesis<'a> {
    /// Facts treated as retracted: `0.0`, dominating their direct dependents.
    retracted: &'a dyn Fn(EntityId) -> bool,
    /// Leaf versions (no visible lineage) given this declared confidence in
    /// place of the recorded one.
    rerated: &'a dyn Fn(VersionId) -> Option<f64>,
}

impl<'a> Hypothesis<'a> {
    /// Treat every fact for which `retracted` holds as retracted.
    fn retracting(retracted: &'a dyn Fn(EntityId) -> bool) -> Self {
        Self {
            retracted,
            rerated: &|_| None,
        }
    }

    /// Give every leaf version for which `rerated` returns a value that
    /// declared confidence.
    fn rerating(rerated: &'a dyn Fn(VersionId) -> Option<f64>) -> Self {
        Self {
            retracted: &|_| false,
            rerated,
        }
    }
}

/// The empty hypothesis: evaluate the recorded state.
const NO_HYPOTHESIS: Hypothesis<'static> = Hypothesis {
    retracted: &|_| false,
    rerated: &|_| None,
};

fn intern_to_string(label: InternedString) -> String {
    GLOBAL_INTERNER
        .resolve_with(label, |s| s.to_string())
        .unwrap_or_else(|| label.to_string())
}

impl AletheiaDB {
    // ===================================================================
    // Policy management (durable sidecar registry)
    // ===================================================================

    /// The database-wide default trust policy (AC1 discoverable).
    #[must_use]
    pub fn trust_policy(&self) -> TrustPolicy {
        self.trust_policies.default_policy()
    }

    /// The trust policy governing facts with `label` — the per-label override
    /// if one is registered, else the database default.
    #[must_use]
    pub fn trust_policy_for_label(&self, label: &str) -> TrustPolicy {
        self.trust_policies.policy_for_label(label)
    }

    /// A stable, label-sorted view of every active trust policy (AC1).
    #[must_use]
    pub fn list_trust_policies(&self) -> TrustPolicyView {
        self.trust_policies.view()
    }

    /// Set the database-wide default trust policy, persisting the change.
    ///
    /// # Errors
    ///
    /// Returns an error if the durable sidecar write fails (the in-memory
    /// change is rolled back).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn set_trust_policy(&self, policy: TrustPolicy) -> Result<()> {
        self.trust_policies.set_default(policy)
    }

    /// Set a per-label / per-edge-type override policy, persisting the change.
    ///
    /// # Errors
    ///
    /// Returns an error if the durable sidecar write fails (the in-memory
    /// change is rolled back).
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn set_trust_policy_for_label(&self, label: &str, policy: TrustPolicy) -> Result<()> {
        self.trust_policies.set_label(label, policy)
    }

    /// Remove a per-label override, reverting facts with that label to the
    /// database default. Dropping an absent label is a no-op.
    ///
    /// # Errors
    ///
    /// Returns an error if the durable sidecar write fails.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn drop_trust_policy_for_label(&self, label: &str) -> Result<()> {
        self.trust_policies.drop_label(label)
    }

    // ===================================================================
    // Computed confidence (lazy, AC2/AC4/AC5)
    // ===================================================================

    /// The computed confidence of `reference` as of now (AC2).
    ///
    /// Walks the fact's upstream derivation lineage and combines the upstream
    /// confidences under the active policy, keeping the writer-declared value
    /// (`declared`) distinct from the derived value (`computed`). A fact with no
    /// lineage keeps its declared confidence unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::VersionNotFound`] if `reference` does not resolve
    /// to an existing version of its entity.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn computed_confidence(&self, reference: LineageRef) -> Result<ComputedConfidence> {
        self.computed_confidence_as_of(reference, time::now())
    }

    /// The computed confidence of `reference` as recorded at transaction time
    /// `tt` (AC5) — "how confident were we then?".
    ///
    /// With `tt` at or after the latest transaction time this equals
    /// [`computed_confidence`](Self::computed_confidence) (review-fix #4).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::VersionNotFound`] if `reference` does not resolve
    /// to an existing version of its entity.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn computed_confidence_as_of(
        &self,
        reference: LineageRef,
        tt: Timestamp,
    ) -> Result<ComputedConfidence> {
        // Default the valid-time evaluation coordinate to wallclock now, which
        // reproduces the prior (single-axis `AS OF` tx-time) behavior exactly.
        self.computed_confidence_as_of_bitemporal(reference, time::now(), tt)
    }

    /// The computed confidence of `reference` at the bi-temporal coordinate
    /// `(valid_time, tt)` (Issue #3382 valid-time-aware follow-up).
    ///
    /// Valid time and transaction time are **independent** axes: `tt` scopes
    /// *which recorded version* is visible ("how confident were we then?"),
    /// while `valid_time` scopes *terminality* — a fact whose valid interval has
    /// ended at `valid_time` is [`Retracted`](ConfidenceSource::Retracted),
    /// whereas a future-dated retraction (or a naturally-bounded interval that
    /// still contains `valid_time`) is live and contributes its confidence. The
    /// coordinate flows through the whole recursive lineage closure, so every
    /// upstream fact is judged terminal-or-not at the same `valid_time`.
    ///
    /// [`computed_confidence_as_of`](Self::computed_confidence_as_of) is exactly
    /// this method with `valid_time = time::now()`, and
    /// [`computed_confidence`](Self::computed_confidence) is `(now, now)`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::VersionNotFound`] if `reference` does not resolve
    /// to an existing version of its entity.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn computed_confidence_as_of_bitemporal(
        &self,
        reference: LineageRef,
        valid_time: Timestamp,
        tt: Timestamp,
    ) -> Result<ComputedConfidence> {
        self.ensure_ref_exists(reference)?;
        let historical = self.historical.read();

        // Valid-time terminality is keyed on the explicit `valid_time`
        // coordinate, independent of the transaction-time `tt` scope (the two
        // axes are orthogonal): a fact retracted/bounded effective-after
        // `valid_time` is still LIVE at `valid_time`, and a naturally-bounded
        // interval that contains `valid_time` still contributes.
        let valid_now = valid_time;
        let resolved = self.resolve_ref(reference, tt, valid_now, &historical);
        let mut memo: HashMap<VersionId, ScalarEval> = HashMap::new();
        let mut stack: HashSet<VersionId> = HashSet::new();
        let eval = self.eval_scalar(
            reference,
            tt,
            valid_now,
            &historical,
            &mut memo,
            &mut stack,
            0,
            NO_HYPOTHESIS,
        );

        // Root lineage decides `has_lineage` / `combinator` for the response.
        let root_lineage = if resolved.terminal.is_none() {
            self.visible_lineage(resolved.version, tt)
        } else {
            None
        };
        let has_lineage = root_lineage.is_some();
        let combinator = if has_lineage {
            Some(self.trust_policy_for_label(&resolved.label).combinator)
        } else {
            None
        };

        Ok(ComputedConfidence {
            declared: resolved.confidence,
            computed: eval.value,
            has_lineage,
            combinator,
            has_missing_inputs: eval.has_missing,
            has_retracted_inputs: eval.has_retracted,
            truncated: eval.truncated,
        })
    }

    /// The computed confidence of a node's current version (AC2).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NodeNotFound`] if the node has no current
    /// version.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn node_computed_confidence(&self, node_id: NodeId) -> Result<ComputedConfidence> {
        let reference = self
            .node_lineage_ref(node_id)
            .ok_or_else(|| Error::from(StorageError::NodeNotFound(node_id)))?;
        self.computed_confidence(reference)
    }

    /// The computed confidence of an edge's current version (AC2).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::EdgeNotFound`] if the edge has no current
    /// version.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn edge_computed_confidence(&self, edge_id: EdgeId) -> Result<ComputedConfidence> {
        let reference = self
            .edge_lineage_ref(edge_id)
            .ok_or_else(|| Error::from(StorageError::EdgeNotFound(edge_id)))?;
        self.computed_confidence(reference)
    }

    // ===================================================================
    // Computed-confidence predicate & composition (AC7)
    // ===================================================================

    /// Whether `reference`'s computed confidence satisfies `filter` (AC7).
    ///
    /// An inactive filter matches every fact. Composes with the declared
    /// confidence [`ProvenanceFilter`](crate::core::provenance::ProvenanceFilter)
    /// via [`passes_confidence_filters`](Self::passes_confidence_filters).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::VersionNotFound`] if `reference` does not resolve.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn computed_confidence_matches(
        &self,
        reference: LineageRef,
        filter: &ComputedConfidenceFilter,
    ) -> Result<bool> {
        if !filter.is_active() {
            // Inactive filter still validates that the reference exists, so a
            // dangling ref is reported rather than silently "matching".
            self.ensure_ref_exists(reference)?;
            return Ok(true);
        }
        let cc = self.computed_confidence(reference)?;
        Ok(filter.matches(cc.computed))
    }

    /// Whether `reference` passes BOTH the declared-confidence
    /// [`ProvenanceFilter`](crate::core::provenance::ProvenanceFilter) (evaluated
    /// against the reference's pinned version) AND the computed-confidence
    /// [`ComputedConfidenceFilter`] (AC7). The two constraints AND together.
    ///
    /// A `None` declared filter (or an inactive one) imposes no declared
    /// constraint; an inactive computed filter imposes no computed constraint.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::VersionNotFound`] if `reference` does not resolve.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn passes_confidence_filters(
        &self,
        reference: LineageRef,
        declared: Option<&crate::core::provenance::ProvenanceFilter>,
        computed: &ComputedConfidenceFilter,
    ) -> Result<bool> {
        self.ensure_ref_exists(reference)?;
        if let Some(declared) = declared
            && declared.is_active()
        {
            let provenance = self.pinned_version_provenance(reference)?;
            if !declared.matches(provenance.as_ref()) {
                return Ok(false);
            }
        }
        self.computed_confidence_matches(reference, computed)
    }

    /// Retain only the references whose computed confidence satisfies `filter`,
    /// preserving input order (AC7 — filtering reads/traversal results).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::VersionNotFound`] if any reference does not
    /// resolve.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn filter_by_computed_confidence(
        &self,
        references: &[LineageRef],
        filter: &ComputedConfidenceFilter,
    ) -> Result<Vec<LineageRef>> {
        let mut kept = Vec::new();
        for reference in references {
            if self.computed_confidence_matches(*reference, filter)? {
                kept.push(*reference);
            }
        }
        Ok(kept)
    }

    /// The computed confidence of `reference` as a fusion signal for
    /// provenance-weighted retrieval (Issue #3372), or `None` if it cannot be
    /// evaluated. Gated behind both the `semantic-reasoning` and
    /// `semantic-retrieval-fusion` cohorts — #3372 owns the fusion mechanics;
    /// this only supplies the signal.
    #[cfg(feature = "semantic-retrieval-fusion")]
    #[must_use]
    pub fn computed_confidence_signal(&self, reference: LineageRef) -> Option<f64> {
        self.computed_confidence(reference)
            .ok()
            .map(|cc| cc.computed)
    }

    // ===================================================================
    // Internal evaluation helpers
    // ===================================================================

    /// The provenance bundle recorded on the reference's pinned version, if any.
    fn pinned_version_provenance(&self, reference: LineageRef) -> Result<Option<Provenance>> {
        let historical = self.historical.read();
        let provenance = match reference.entity {
            EntityId::Node(_) => historical
                .node_version_any_tier(reference.version)
                .and_then(|v| v.provenance.as_deref().cloned()),
            EntityId::Edge(_) => historical
                .edge_version_any_tier(reference.version)
                .and_then(|v| v.provenance.as_deref().cloned()),
        };
        Ok(provenance)
    }

    /// Validate that `reference` resolves to an existing version whose entity
    /// matches the reference.
    fn ensure_ref_exists(&self, reference: LineageRef) -> Result<()> {
        let historical = self.historical.read();
        let ok = match reference.entity {
            EntityId::Node(node_id) => historical
                .node_version_any_tier(reference.version)
                .is_some_and(|v| v.node_id == node_id),
            EntityId::Edge(edge_id) => historical
                .edge_version_any_tier(reference.version)
                .is_some_and(|v| v.edge_id == edge_id),
        };
        if ok {
            Ok(())
        } else {
            Err(StorageError::VersionNotFound(reference.version).into())
        }
    }

    /// The visible lineage record for `version` at transaction time `tt`: the
    /// record for that version, dropped if it was recorded after `tt`.
    pub(crate) fn visible_lineage(
        &self,
        version: VersionId,
        tt: Timestamp,
    ) -> Option<LineageRecord> {
        self.lineage
            .record_for(version)
            .filter(|record| record.recorded_at <= tt)
    }

    /// Resolve a version-pinned reference to the fact version visible at
    /// transaction time `tt`, classifying its terminality against the
    /// valid-time evaluation coordinate `valid_now` (the caller-supplied
    /// valid-time at which trust is evaluated, defaulting to wallclock now when
    /// unscoped; independent of `tt`).
    ///
    /// Walks the entity's version chain from its current head backward to the
    /// latest version whose transaction-time start `<= tt`. Its valid interval
    /// is then classified by [`classify_valid_interval`]: an **empty** interval
    /// is a delete tombstone ([`ConfidenceSource::Absent`]); an interval that
    /// has **ended** as of `valid_now` (`valid_to <= valid_now`) is a retraction
    /// ([`ConfidenceSource::Retracted`]); an interval still open or that
    /// currently **contains** `valid_now` is live and contributes its confidence
    /// (Group 2 fix — an effective-future retraction or a naturally-bounded
    /// interval containing now is NOT terminal).
    ///
    /// When no version was recorded at or before `tt`, the fact is absent: it is
    /// flagged `not_yet_recorded` when versions exist but were all recorded after
    /// `tt` (predates `tt`, not a retraction — adversarial #7), and a plain
    /// dangling absence otherwise.
    fn resolve_ref(
        &self,
        reference: LineageRef,
        tt: Timestamp,
        valid_now: Timestamp,
        historical: &HistoricalStorage,
    ) -> ResolvedRef {
        match reference.entity {
            EntityId::Node(node_id) => {
                let mut current = historical.get_current_node_version(node_id);
                let mut saw_any = false;
                while let Some(vid) = current {
                    let Some(version) = historical.node_version_any_tier(vid) else {
                        break;
                    };
                    saw_any = true;
                    if version.commit_timestamp <= tt {
                        let valid = version.temporal.valid_time();
                        let terminal =
                            classify_valid_interval(valid.start(), valid.end(), valid_now);
                        let status = if version.id == reference.version {
                            FactStatus::Current
                        } else {
                            FactStatus::Superseded
                        };
                        return ResolvedRef {
                            version: version.id,
                            status,
                            confidence: version
                                .provenance
                                .as_deref()
                                .and_then(Provenance::confidence),
                            label: intern_to_string(version.label),
                            terminal,
                            not_yet_recorded: false,
                        };
                    }
                    current = version.prev_version;
                }
                // No version at or before `tt`: dangling (no versions at all) vs
                // predates `tt` (versions exist but were all recorded after `tt`,
                // i.e. not yet recorded at `tt`). Only the former is a retraction.
                absent_ref(saw_any)
            }
            EntityId::Edge(edge_id) => {
                let mut current = historical.get_current_edge_version(edge_id);
                let mut saw_any = false;
                while let Some(vid) = current {
                    let Some(version) = historical.edge_version_any_tier(vid) else {
                        break;
                    };
                    saw_any = true;
                    if version.commit_timestamp <= tt {
                        let valid = version.temporal.valid_time();
                        let terminal =
                            classify_valid_interval(valid.start(), valid.end(), valid_now);
                        let status = if version.id == reference.version {
                            FactStatus::Current
                        } else {
                            FactStatus::Superseded
                        };
                        return ResolvedRef {
                            version: version.id,
                            status,
                            confidence: version
                                .provenance
                                .as_deref()
                                .and_then(Provenance::confidence),
                            label: intern_to_string(version.label),
                            terminal,
                            not_yet_recorded: false,
                        };
                    }
                    current = version.prev_version;
                }
                absent_ref(saw_any)
            }
        }
    }

    /// Recursively evaluate the computed confidence of `reference` at `tt`.
    ///
    /// Memoizes per visible [`VersionId`] so a diamond DAG evaluates each shared
    /// ancestor once, guards the DFS path with `stack` (belt-and-braces against
    /// the impossible cycle), and hard-caps recursion at [`SCALAR_MAX_DEPTH`].
    #[allow(clippy::too_many_arguments)]
    fn eval_scalar(
        &self,
        reference: LineageRef,
        tt: Timestamp,
        valid_now: Timestamp,
        historical: &HistoricalStorage,
        memo: &mut HashMap<VersionId, ScalarEval>,
        stack: &mut HashSet<VersionId>,
        depth: usize,
        hypothesis: Hypothesis<'_>,
    ) -> ScalarEval {
        let resolved = self.resolve_ref(reference, tt, valid_now, historical);

        // A hypothetically retracted fact (a retraction preview) is treated
        // exactly like a recorded retraction: 0.0, dominating. With no
        // hypothesis this branch never fires.
        if (hypothesis.retracted)(reference.entity) {
            return ScalarEval {
                value: 0.0,
                excluded: false,
                dominating: true,
                has_missing: false,
                has_retracted: true,
                truncated: false,
            };
        }

        // Retracted / absent dominates: 0.0, stop recursion (AC4). A fact that
        // merely predates `tt` (not yet recorded at the evaluation time) also
        // resolves terminal-absent but is NOT a retraction and does NOT dominate
        // or flag `has_retracted` (adversarial #7).
        if resolved.terminal.is_some() {
            let dominating = !resolved.not_yet_recorded;
            return ScalarEval {
                value: 0.0,
                excluded: false,
                dominating,
                has_missing: false,
                has_retracted: dominating,
                truncated: false,
            };
        }

        let vid = resolved.version;
        if let Some(cached) = memo.get(&vid) {
            return cached.clone();
        }

        // Hard depth backstop (review-fix #3): treat conservatively as a leaf,
        // never over-trusting the unreached subtree.
        if depth >= SCALAR_MAX_DEPTH || !stack.insert(vid) {
            return ScalarEval {
                value: resolved.confidence.map(clamp01).unwrap_or(0.0),
                excluded: false,
                dominating: false,
                has_missing: resolved.confidence.is_none(),
                has_retracted: false,
                truncated: true,
            };
        }

        let eval = match self.visible_lineage(vid, tt) {
            None => match (hypothesis.rerated)(vid) {
                // A re-rated leaf (a source re-rating preview) is evaluated
                // as if this confidence had been declared on it.
                Some(confidence) => ScalarEval {
                    value: clamp01(confidence),
                    excluded: false,
                    dominating: false,
                    has_missing: false,
                    has_retracted: false,
                    truncated: false,
                },
                None => self.leaf_eval(&resolved),
            },
            Some(record) => {
                let combinator = self.trust_policy_for_label(&resolved.label).combinator;
                let mut child_values: Vec<Option<f64>> = Vec::with_capacity(record.sources.len());
                let mut has_missing = false;
                let mut has_retracted = false;
                let mut truncated = false;
                let mut any_dominating = false;
                for source in &record.sources {
                    let child = self.eval_scalar(
                        *source,
                        tt,
                        valid_now,
                        historical,
                        memo,
                        stack,
                        depth + 1,
                        hypothesis,
                    );
                    has_missing |= child.has_missing;
                    has_retracted |= child.has_retracted;
                    truncated |= child.truncated;
                    any_dominating |= child.dominating;
                    child_values.push(if child.excluded {
                        None
                    } else {
                        Some(child.value)
                    });
                }
                if any_dominating {
                    // A directly-terminal (retracted / absent) contributor forces
                    // this node to 0.0 under BOTH combinators — an explicit
                    // terminal-child short-circuit, never relying on 0.0 being a
                    // noisy-OR identity term (Group 1 review fix). Domination is
                    // local: the resulting 0.0 flows to the parent as an ordinary
                    // value (`dominating: false`), while `has_retracted` bubbles up.
                    ScalarEval {
                        value: 0.0,
                        excluded: false,
                        dominating: false,
                        has_missing,
                        has_retracted: true,
                        truncated,
                    }
                } else {
                    let (value, all_excluded) = combine_values(&child_values, combinator);
                    if all_excluded {
                        has_missing = true;
                    }
                    ScalarEval {
                        value,
                        excluded: false,
                        dominating: false,
                        has_missing,
                        has_retracted,
                        truncated,
                    }
                }
            }
        };

        stack.remove(&vid);
        memo.insert(vid, eval.clone());
        eval
    }

    /// Evaluate a leaf fact (no visible lineage): its declared confidence, or
    /// the per-label missing-confidence policy value when none was written.
    fn leaf_eval(&self, resolved: &ResolvedRef) -> ScalarEval {
        match resolved.confidence {
            Some(c) => ScalarEval {
                value: clamp01(c),
                excluded: false,
                dominating: false,
                has_missing: false,
                has_retracted: false,
                truncated: false,
            },
            None => {
                let missing = self.trust_policy_for_label(&resolved.label).missing;
                let (value, excluded) = match missing {
                    MissingConfidencePolicy::Zero => (0.0, false),
                    MissingConfidencePolicy::Neutral => (NEUTRAL, false),
                    MissingConfidencePolicy::Ignore => (NEUTRAL, true),
                };
                ScalarEval {
                    value,
                    excluded,
                    dominating: false,
                    has_missing: true,
                    has_retracted: false,
                    truncated: false,
                }
            }
        }
    }

    /// A full-accuracy scalar evaluation of `reference` at `tt` with fresh memo
    /// and stack. The breakdown reads confidences from a single shared memo
    /// (Group 3); this is the defensive fallback for a node absent from that memo
    /// so a reported confidence stays full-accuracy regardless of the
    /// presentation depth / node-count cap (review-fix #1).
    fn eval_scalar_value(
        &self,
        reference: LineageRef,
        tt: Timestamp,
        valid_now: Timestamp,
        historical: &HistoricalStorage,
    ) -> f64 {
        let mut memo: HashMap<VersionId, ScalarEval> = HashMap::new();
        let mut stack: HashSet<VersionId> = HashSet::new();
        self.eval_scalar(
            reference,
            tt,
            valid_now,
            historical,
            &mut memo,
            &mut stack,
            0,
            NO_HYPOTHESIS,
        )
        .value
    }

    /// The computed confidence of `reference` now, and what it would be if
    /// every fact for which `retracted` holds were retracted, with whether
    /// either walk hit the hard depth backstop.
    ///
    /// Both values come from one evaluation coordinate and the same scalar
    /// evaluator, so the "after" value is exactly what
    /// [`computed_confidence`](Self::computed_confidence) would report once
    /// those facts are retracted (at valid time now). Nothing is written.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::VersionNotFound`] if `reference` does not resolve
    /// to an existing version of its entity.
    pub(crate) fn computed_confidence_if_retracted(
        &self,
        reference: LineageRef,
        retracted: &dyn Fn(EntityId) -> bool,
    ) -> Result<(f64, f64, bool)> {
        self.computed_confidence_if_retracted_at(reference, time::now(), retracted)
    }

    /// [`computed_confidence_if_retracted`](Self::computed_confidence_if_retracted)
    /// at transaction time and valid time `tt`, so a caller can pin one
    /// evaluation coordinate across several previews.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::VersionNotFound`] if `reference` does not resolve
    /// to an existing version of its entity.
    pub(crate) fn computed_confidence_if_retracted_at(
        &self,
        reference: LineageRef,
        tt: Timestamp,
        retracted: &dyn Fn(EntityId) -> bool,
    ) -> Result<(f64, f64, bool)> {
        self.computed_confidence_under(reference, tt, Hypothesis::retracting(retracted))
    }

    /// The computed confidence of `reference` at transaction time and valid
    /// time `tt`, and what it would be if every leaf version for which
    /// `rerated` returns a value had declared that confidence, with whether
    /// either walk hit the hard depth backstop (a source re-rating preview).
    ///
    /// The "after" value is exactly what
    /// [`computed_confidence`](Self::computed_confidence) would report once
    /// each such leaf is updated to that confidence. Nothing is written.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::VersionNotFound`] if `reference` does not resolve
    /// to an existing version of its entity.
    pub(crate) fn computed_confidence_if_rerated(
        &self,
        reference: LineageRef,
        tt: Timestamp,
        rerated: &dyn Fn(VersionId) -> Option<f64>,
    ) -> Result<(f64, f64, bool)> {
        self.computed_confidence_under(reference, tt, Hypothesis::rerating(rerated))
    }

    /// The computed confidence of `reference` at transaction time and valid
    /// time `tt`, and what it would be under `hypothesis`, with whether either
    /// walk hit the hard depth backstop. Both walks share one evaluation
    /// coordinate and the scalar evaluator itself. Nothing is written.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::VersionNotFound`] if `reference` does not resolve
    /// to an existing version of its entity.
    fn computed_confidence_under(
        &self,
        reference: LineageRef,
        tt: Timestamp,
        hypothesis: Hypothesis<'_>,
    ) -> Result<(f64, f64, bool)> {
        self.ensure_ref_exists(reference)?;
        let historical = self.historical.read();
        let eval = |hypothesis: Hypothesis<'_>| {
            let mut memo: HashMap<VersionId, ScalarEval> = HashMap::new();
            let mut stack: HashSet<VersionId> = HashSet::new();
            self.eval_scalar(
                reference,
                tt,
                tt,
                &historical,
                &mut memo,
                &mut stack,
                0,
                hypothesis,
            )
        };
        let before = eval(NO_HYPOTHESIS);
        let after = eval(hypothesis);
        Ok((
            before.value,
            after.value,
            before.truncated || after.truncated,
        ))
    }

    /// Every fact some lineage record cites whose visible head at transaction
    /// time and valid time `tt` is a live leaf (no visible lineage) with
    /// provenance source `source`, with that head and its declared
    /// confidence, in entity order.
    ///
    /// These are the facts whose declared confidence the trust evaluator
    /// reads when it scores a conclusion: a derived head's own declared
    /// confidence is never read, a terminal head scores `0.0` whatever was
    /// declared, and an uncited fact feeds no conclusion. One pass over the
    /// lineage records under one `historical` read guard.
    pub(crate) fn cited_leaves_from_source(
        &self,
        source: &str,
        tt: Timestamp,
    ) -> Vec<(LineageRef, Option<f64>)> {
        let cited: BTreeSet<EntityId> = self
            .lineage
            .records()
            .into_iter()
            .flat_map(|record| record.sources)
            .map(|reference| reference.entity)
            .collect();
        self.live_leaf_heads(cited, tt)
            .into_iter()
            .filter(|(_, _, leaf_source)| leaf_source.as_deref() == Some(source))
            .map(|(head, declared, _)| (head, declared))
            .collect()
    }

    /// Each of `entities` whose visible head at transaction time and valid
    /// time `tt` is a live leaf (no visible lineage), with that head, its
    /// declared confidence and its provenance source, in input order.
    ///
    /// A leaf's declared confidence is what the trust evaluator reads for it;
    /// a terminal head (retracted, deleted, not yet recorded) and a derived
    /// head are skipped. One `historical` read guard covers the batch.
    pub(crate) fn live_leaf_heads(
        &self,
        entities: impl IntoIterator<Item = EntityId>,
        tt: Timestamp,
    ) -> Vec<(LineageRef, Option<f64>, Option<String>)> {
        let historical = self.historical.read();
        entities
            .into_iter()
            .filter_map(|entity| {
                // `resolve_ref` follows the entity to its head; the pinned
                // version only sets the returned status, which is unused here.
                let pin = LineageRef::new(entity, VersionId::new_unchecked(0));
                let resolved = self.resolve_ref(pin, tt, tt, &historical);
                if resolved.terminal.is_some()
                    || self.visible_lineage(resolved.version, tt).is_some()
                {
                    return None;
                }
                let source = |provenance: Option<&Provenance>| {
                    provenance.and_then(Provenance::source).map(str::to_string)
                };
                let source = match entity {
                    EntityId::Node(_) => historical
                        .node_version_any_tier(resolved.version)
                        .and_then(|v| source(v.provenance.as_deref())),
                    EntityId::Edge(_) => historical
                        .edge_version_any_tier(resolved.version)
                        .and_then(|v| source(v.provenance.as_deref())),
                };
                Some((
                    LineageRef::new(entity, resolved.version),
                    resolved.confidence,
                    source,
                ))
            })
            .collect()
    }

    /// The inputs the trust evaluator reads for each fact in `facts` at
    /// transaction time `tt` (valid time now): the fact's visible head and the
    /// sources of that head's visible lineage record.
    ///
    /// This is the edge set [`computed_confidence_as_of`] walks, one hop at a
    /// time: a reference resolves to the visible head, and only the head's
    /// lineage is followed. A fact whose head is terminal (retracted, deleted,
    /// or not yet recorded at `tt`) evaluates to `0.0` without reading its
    /// sources, and a head with no visible lineage is a leaf; neither is
    /// returned. Each entry of `facts` only names an entity (its version is
    /// not used to pick the head). One `historical` read guard covers the
    /// batch.
    ///
    /// [`computed_confidence_as_of`]: Self::computed_confidence_as_of
    pub(crate) fn trust_inputs_as_of(
        &self,
        facts: &[LineageRef],
        tt: Timestamp,
    ) -> Vec<(LineageRef, Vec<LineageRef>)> {
        let now = time::now();
        let historical = self.historical.read();
        facts
            .iter()
            .filter_map(|reference| {
                let resolved = self.resolve_ref(*reference, tt, now, &historical);
                if resolved.terminal.is_some() {
                    return None;
                }
                let record = self.visible_lineage(resolved.version, tt)?;
                Some((
                    LineageRef::new(reference.entity, resolved.version),
                    record.sources,
                ))
            })
            .collect()
    }

    /// The top-level combination of `reference`'s visible head at transaction
    /// time `tt` (valid time now): the combinator applied, the resulting
    /// value, and each cited source's contribution, all from one scalar
    /// evaluation with one memo.
    ///
    /// `None` when the head is terminal (retracted, deleted, or not yet
    /// recorded at `tt`) or has no visible lineage (a leaf combines nothing).
    /// The returned `value` is what
    /// [`computed_confidence_as_of`](Self::computed_confidence_as_of) reports.
    pub(crate) fn trust_combination(
        &self,
        reference: LineageRef,
        tt: Timestamp,
    ) -> Option<TrustCombination> {
        let now = time::now();
        let historical = self.historical.read();
        let resolved = self.resolve_ref(reference, tt, now, &historical);
        if resolved.terminal.is_some() {
            return None;
        }
        let record = self.visible_lineage(resolved.version, tt)?;
        let head = LineageRef::new(reference.entity, resolved.version);
        let combinator = self.trust_policy_for_label(&resolved.label).combinator;
        let mut memo: HashMap<VersionId, ScalarEval> = HashMap::new();
        let mut stack: HashSet<VersionId> = HashSet::new();
        let value = self
            .eval_scalar(
                head,
                tt,
                now,
                &historical,
                &mut memo,
                &mut stack,
                0,
                NO_HYPOTHESIS,
            )
            .value;
        let inputs = record
            .sources
            .iter()
            .map(|source| {
                let eval = self.eval_scalar(
                    *source,
                    tt,
                    now,
                    &historical,
                    &mut memo,
                    &mut stack,
                    1,
                    NO_HYPOTHESIS,
                );
                CombinationInput {
                    source: *source,
                    contribution: (!eval.excluded).then_some(eval.value),
                    dominating: eval.dominating,
                }
            })
            .collect();
        Some(TrustCombination {
            head,
            combinator,
            value,
            inputs,
        })
    }

    // ===================================================================
    // Explainable breakdown (AC3)
    // ===================================================================

    /// The explainable computation tree for `reference` (AC3).
    ///
    /// Returns the per-fact breakdown: each upstream fact's contribution, its
    /// own confidence (declared or computed), the combinator applied at each
    /// node, and the resulting value — bounded by
    /// [`TrustOptions::max_depth`] and [`TrustOptions::max_nodes`] with the
    /// standard truncation signal ([`TrustBreakdown::truncated`], Issue #3226).
    ///
    /// The reported per-node `confidence` is always the **full-accuracy**
    /// computed value, even where the tree is truncated (review-fix #1): the
    /// caps govern how many nodes are serialized, never how many confidences are
    /// combined, so a truncated explanation never over- or under-trusts.
    #[must_use]
    pub fn trust_breakdown(&self, reference: LineageRef, options: &TrustOptions) -> TrustBreakdown {
        let tt = options.as_of.unwrap_or_else(time::now);
        // Valid-time terminality is keyed on the explicit valid-time coordinate
        // when supplied (Issue #3382), independent of the tx-time `as_of` scope;
        // omitting it defaults to wallclock now (prior behavior).
        let valid_now = options.as_of_valid_time.unwrap_or_else(time::now);
        let historical = self.historical.read();

        // Compute the full-accuracy scalar values for the WHOLE closure ONCE
        // (Group 3): a single `eval_scalar` from the root fills a shared memo the
        // breakdown then reads per node, turning the previous per-node fresh
        // subtree walk (O(n^2)) into O(n). The memo holds full values computed
        // independently of the presentation depth/node caps, so a truncated
        // breakdown still reports full-accuracy confidences (review-fix #1).
        let mut memo: HashMap<VersionId, ScalarEval> = HashMap::new();
        let mut scalar_stack: HashSet<VersionId> = HashSet::new();
        let _ = self.eval_scalar(
            reference,
            tt,
            valid_now,
            &historical,
            &mut memo,
            &mut scalar_stack,
            0,
            NO_HYPOTHESIS,
        );

        let mut budget = options.max_nodes;
        let mut stack: HashSet<VersionId> = HashSet::new();
        self.build_breakdown(
            reference,
            tt,
            valid_now,
            &historical,
            &memo,
            options.max_depth,
            0,
            &mut budget,
            &mut stack,
        )
    }

    /// Build one node of the breakdown tree, descending into children while the
    /// depth / node-count budget allows.
    #[allow(clippy::too_many_arguments)]
    fn build_breakdown(
        &self,
        reference: LineageRef,
        tt: Timestamp,
        valid_now: Timestamp,
        historical: &HistoricalStorage,
        memo: &HashMap<VersionId, ScalarEval>,
        max_depth: usize,
        depth: usize,
        budget: &mut usize,
        stack: &mut HashSet<VersionId>,
    ) -> TrustBreakdown {
        let resolved = self.resolve_ref(reference, tt, valid_now, historical);

        // Terminal: retracted / absent -> 0.0, no children.
        if let Some(terminal) = resolved.terminal {
            return TrustBreakdown {
                reference,
                status: FactStatus::Absent,
                confidence: 0.0,
                source: terminal,
                combinator: None,
                children: Vec::new(),
                truncated: false,
            };
        }

        let vid = resolved.version;
        let status = resolved.status;

        // Leaf: no visible lineage -> declared or missing-policy value.
        let Some(record) = self.visible_lineage(vid, tt) else {
            let (confidence, source) = leaf_confidence_source(self, &resolved);
            return TrustBreakdown {
                reference,
                status,
                confidence,
                source,
                combinator: None,
                children: Vec::new(),
                truncated: false,
            };
        };

        let combinator = self.trust_policy_for_label(&resolved.label).combinator;
        // The node's reported confidence is ALWAYS the full-accuracy value: read
        // it from the shared memo (Group 3, O(n)); fall back to a fresh scalar
        // eval only if the version was not memoized (defensive — not reached for
        // trees within the scalar depth cap).
        let confidence = memo
            .get(&vid)
            .map(|eval| eval.value)
            .unwrap_or_else(|| self.eval_scalar_value(reference, tt, valid_now, historical));

        // Stop descent at the depth cap or on the (impossible) cycle: keep the
        // full-accuracy confidence, drop the children, flag truncated.
        if depth >= max_depth || !stack.insert(vid) {
            return TrustBreakdown {
                reference,
                status,
                confidence,
                source: ConfidenceSource::Computed,
                combinator: Some(combinator),
                children: Vec::new(),
                truncated: true,
            };
        }

        let mut children = Vec::with_capacity(record.sources.len());
        let mut truncated = false;
        for source in &record.sources {
            if *budget == 0 {
                // Node budget exhausted: stop emitting siblings, flag truncated.
                truncated = true;
                break;
            }
            *budget -= 1;
            let child = self.build_breakdown(
                *source,
                tt,
                valid_now,
                historical,
                memo,
                max_depth,
                depth + 1,
                budget,
                stack,
            );
            truncated |= child.truncated;
            children.push(child);
        }

        stack.remove(&vid);

        TrustBreakdown {
            reference,
            status,
            confidence,
            source: ConfidenceSource::Computed,
            combinator: Some(combinator),
            children,
            truncated,
        }
    }
}

/// The displayed confidence and [`ConfidenceSource`] of a leaf fact (no visible
/// lineage): its declared confidence, or the per-label missing-confidence
/// policy value when none was written.
fn leaf_confidence_source(db: &AletheiaDB, resolved: &ResolvedRef) -> (f64, ConfidenceSource) {
    match resolved.confidence {
        Some(c) => (clamp01(c), ConfidenceSource::Declared),
        None => {
            let value = match db.trust_policy_for_label(&resolved.label).missing {
                MissingConfidencePolicy::Zero => 0.0,
                MissingConfidencePolicy::Neutral | MissingConfidencePolicy::Ignore => NEUTRAL,
            };
            (value, ConfidenceSource::Missing)
        }
    }
}

/// Classify a version's valid interval into a terminal source, if any, relative
/// to the valid-time evaluation coordinate `valid_now` (defaults to wallclock
/// now).
///
/// - An **empty** interval (`start == end`) is a delete tombstone
///   ([`ConfidenceSource::Absent`]).
/// - An interval that has **ended** as of `valid_now` (`end <= valid_now`) is an
///   Issue #3230 retraction / natural expiry ([`ConfidenceSource::Retracted`]).
/// - Otherwise the interval is live — open, or closed but still containing (or
///   entirely ahead of) `valid_now` — and contributes its confidence (`None`).
///
/// Keying terminality on `valid_now` rather than merely on `is_closed()` is the
/// Group 2 fix: a fact retracted **effective-future** (still valid now) and a
/// naturally-bounded interval that currently **contains** now are both LIVE, not
/// scored `0.0`.
///
/// **v1: terminality is END-only.** A not-yet-valid input (`start > valid_now`,
/// e.g. a #3221 future-dated create) is deliberately still classified live and
/// contributes its confidence at a coordinate before it is valid — the inverse
/// of the tx-time `not_yet_recorded` carve-out. This is a conscious v1 decision;
/// symmetric not-yet-valid (Absent-class) handling that gates on interval START
/// is a tracked follow-up.
fn classify_valid_interval(
    start: Timestamp,
    end: Timestamp,
    valid_now: Timestamp,
) -> Option<ConfidenceSource> {
    if start == end {
        return Some(ConfidenceSource::Absent);
    }
    if end <= valid_now {
        Some(ConfidenceSource::Retracted)
    } else {
        None
    }
}

/// A resolved reference for an absent fact.
///
/// `not_yet_recorded` is `true` when the absence is because the fact **predates**
/// the evaluation transaction time (versions exist but were all recorded later) —
/// not a retraction, so it must not flag `has_retracted_inputs` (adversarial #7).
/// It is `false` for a genuinely dangling / deleted-from-current-state fact.
fn absent_ref(not_yet_recorded: bool) -> ResolvedRef {
    ResolvedRef {
        version: VersionId::new_unchecked(0),
        status: FactStatus::Absent,
        confidence: None,
        label: String::new(),
        terminal: Some(ConfidenceSource::Absent),
        not_yet_recorded,
    }
}

#[cfg(test)]
mod tests;
