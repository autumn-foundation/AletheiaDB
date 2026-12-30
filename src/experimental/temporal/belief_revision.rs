//! Belief-revision audit — when and why the database changed its mind (Issue #3362).
//!
//! A *belief-revision audit* walks a single node's or edge's already-stored
//! bi-temporal version history and classifies each transition, so a caller (or
//! an LLM) can answer *"why does the database now say Y when it used to say X,
//! and who says so?"* in one call instead of stitching `get_node_history` +
//! provenance lookups by hand.
//!
//! It is a **pure read**: it performs no writes, introduces no storage-format
//! change, and its result is fully determined by `(entity, options, as-of
//! transaction time)` — running the same audit twice at the same coordinate
//! returns byte-identical results.
//!
//! # Classification (deterministic, falsifiable)
//!
//! Each revision is classified purely from bi-temporal interval geometry and the
//! version's provenance (never from NLP over free-text — see the issue's
//! Out-of-Scope). For versions `v[0..n]` ordered oldest-first (after any
//! `as_of_transaction_time` filtering), revision `i` is:
//!
//! | Precedence | Class | Rule |
//! |---|---|---|
//! | 1 | [`RevisionClass::InitialAssertion`] | `i == 0` (first visible version). |
//! | 2 | [`RevisionClass::Retraction`] | this version's valid interval is **closed** (`valid_to != ∞`) and it is not a backfill — a delete tombstone (empty `[t,t)`) or a #3230 valid-time retraction. |
//! | 3 | [`RevisionClass::Reaffirmation`] | no value change vs the predecessor **and** this version's provenance `source` is present and **differs** from the predecessor's — AC2's "the same value re-asserted *by a different source*". If either side's source is absent/unknown, this is **not** a reaffirmation; it falls through to the valid-interval geometry (rules 4/5). |
//! | 4 | [`RevisionClass::WorldChange`] | value changed (or a same-source no-op) and `valid_from` advanced beyond every prior `valid_from` — the fact itself changed. |
//! | 5 | [`RevisionClass::Correction`] | value changed (or a same-source no-op) and `valid_from` did **not** advance — a later transaction-time rewrite **or backfill** of a same-or-earlier valid period. |
//!
//! "Predecessor" is the write that set the entity's current state just before this
//! one. That is the previous write, except after a backfill: a backfill changes
//! the past and leaves the current state alone, so it is no later write's
//! predecessor.
//!
//! Precedence is strict: a deletion or retraction is always a retraction; the
//! reaffirmation check (rule 3) runs **before** the `world_change`/`correction`
//! split, so a same-value re-assertion by a different source is a
//! `reaffirmation` even when its `valid_from` advanced (value-unchanged wins
//! over validity-advanced). The `world_change`/`correction` split uses a strict
//! `>` on the running-max `valid_from` so equal `valid_from` is a correction.
//!
//! **Backfill is a `correction` (documented AC2 interpretation).** A backdated
//! write asserting a *new, previously-unrecorded* earlier valid interval is
//! classified `correction` via the `valid_from <= running-max` proxy — there is
//! no interval-overlap check. So `correction` here means "a same-or-earlier
//! valid interval recorded by a later transaction — i.e. rewriting **or
//! backfilling** our record of a past validity period", a deliberate reading of
//! AC2's "rewrites an already-recorded valid interval" wording (AC2 fixes
//! exactly five categories, so no sixth `backfill` class is introduced).
//!
//! A backfill before a later value is stored closed, as `[t, successor)`
//! (ADR-0061). Its end is the `valid_from` of an earlier write, so it is at most
//! the running max. A retraction ends the latest value, so it ends after the
//! running max or is empty. This tells the two apart.
//!
//! **Retraction rendering.** A #3230 valid-time retraction and a hard delete
//! both render their `changes` as the predecessor's properties "removed"
//! (`(key, Some(old), None)`). For a valid-time retraction this means "no
//! longer asserted after `valid_to`", **not** that the stored values were
//! erased — the history remains readable `AS OF` a time before `valid_to`.
//!
//! v1 notes: a property-scoped audit reports each surviving revision with the
//! **entity-level** classification (not a per-property re-classification), and
//! `as_of_transaction_time` filtering relies on versions being appended in
//! transaction-time-monotonic order.
//!
//! # Decision review: was I wrong, or did the world move on?
//!
//! [`AletheiaDB::review_decision`] asks the correction-or-world-change question
//! of a *conclusion*. It walks the conclusion's derivation lineage and judges
//! every cited premise at the moment the citing version is about, with what was
//! on record when it was written and with what is on record now. See
//! [`PremiseVerdict`] for the verdicts and
//! `docs/plans/2026-12-23-decision-review.md` for the rule.
//!
//! # Source track record: how often has this source been right?
//!
//! `AletheiaDB::source_track_record` turns the same histories into a score
//! per provenance source. See the `track_record` submodule.
//!
//! # Worked example — correction vs world-change on the same entity
//!
//! ```rust,no_run
//! # #[cfg(feature = "semantic-temporal")]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::core::id::EntityId;
//! use aletheiadb::experimental::temporal::belief_revision::RevisionOptions;
//!
//! let db = AletheiaDB::new()?;
//! # let id = db.create_node("City", Default::default())?;
//! // ... writes: an initial assertion, a typo fix (same valid period => correction),
//! // and a later fact that became true later (advancing valid_from => world_change) ...
//! let log = db.belief_revisions(EntityId::Node(id), &RevisionOptions::default())?;
//! for rev in log.revisions() {
//!     println!("v{} {} — confidence {:?}",
//!         rev.version_number, rev.class.as_str(), rev.confidence);
//! }
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "semantic-temporal"))]
//! # fn main() {}
//! ```

use std::collections::{HashSet, VecDeque};

use crate::AletheiaDB;
use crate::core::error::{Error, QueryError, Result, StorageError};
use crate::core::history::{EntityHistory, VersionDiff, VersionInfo};
use crate::core::id::{EntityId, VersionId};
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::lineage::LineageRef;
use crate::core::namespace::ResolvedScope;
use crate::core::property::{PropertyMap, PropertyValue};
use crate::core::provenance::Provenance;
use crate::core::temporal::{BiTemporalInterval, Timestamp, time};
use crate::storage::historical::HistoricalStorage;

use super::hidden_premises::entity_namespace_id;

pub mod track_record;

pub use track_record::{
    Calibration, ClaimFate, Mistake, SourceTrackRecord, TrackRecordQuery, TrackRecordReport,
};

/// Default number of revisions returned when `RevisionOptions::limit` is unset.
pub const DEFAULT_REVISION_LIMIT: usize = 100;

/// Maximum number of revisions returnable in a single audit; larger `limit`
/// values are clamped down to this bound.
pub const MAX_REVISION_LIMIT: usize = 1000;

/// Deterministic classification of a single belief revision (Issue #3362, AC2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum RevisionClass {
    /// The first (oldest visible) version of the entity.
    InitialAssertion,
    /// A later transaction-time rewrite of an already-recorded valid period
    /// (the recorded value about the same real-world time was fixed).
    Correction,
    /// The fact itself changed: a new/later valid interval was asserted.
    WorldChange,
    /// A deletion tombstone or a #3230 valid-time retraction (valid interval
    /// closed).
    Retraction,
    /// The same value was re-asserted (no value delta vs the predecessor) **by a
    /// different, known source** (AC2). A same-source or unknown-source no-op is
    /// classified by valid-interval geometry instead, never as a reaffirmation.
    Reaffirmation,
}

impl RevisionClass {
    /// Lowercase `snake_case` token used in JSON / MCP responses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            RevisionClass::InitialAssertion => "initial_assertion",
            RevisionClass::Correction => "correction",
            RevisionClass::WorldChange => "world_change",
            RevisionClass::Retraction => "retraction",
            RevisionClass::Reaffirmation => "reaffirmation",
        }
    }
}

/// One audited property change within a revision: the prior and new value of a
/// key. `prior == None` means the key was added (or is being asserted for the
/// first time); `new == None` means the key was removed / retracted.
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyChange {
    /// The property key.
    pub key: String,
    /// The value before this revision (`None` = not previously present).
    pub prior: Option<PropertyValue>,
    /// The value after this revision (`None` = removed / retracted).
    pub new: Option<PropertyValue>,
}

/// A single revision entry in the belief-revision audit (Issue #3362, AC1).
#[derive(Debug, Clone, PartialEq)]
pub struct Revision {
    /// Sequential version number (1-based) of the version that introduced this
    /// revision.
    pub version_number: u64,
    /// Internal version id.
    pub version_id: VersionId,
    /// Transaction time at which this revision was recorded (commit time).
    pub transaction_time: Timestamp,
    /// Start of the valid-time interval asserted by this version.
    pub valid_from: Timestamp,
    /// End of the valid-time interval (`None` = open-ended / still valid).
    pub valid_to: Option<Timestamp>,
    /// Deterministic classification of the transition.
    pub class: RevisionClass,
    /// The prior/new values changed by this revision, sorted by key.
    pub changes: Vec<PropertyChange>,
    /// Provenance of the superseding write, if recorded (`source`, `confidence`,
    /// `note` — the AC's `reason` — and `principal`).
    pub provenance: Option<Provenance>,
    /// Convenience mirror of `provenance.confidence()` for the confidence
    /// trajectory (AC3): explicit `None` (JSON `null`) when the write carried no
    /// confidence.
    pub confidence: Option<f64>,
}

/// Options controlling a belief-revision audit.
#[derive(Debug, Clone, Default)]
pub struct RevisionOptions {
    /// Optionally scope the audit to a single property key. When set, only
    /// revisions that touched this key are emitted, and their `changes` are
    /// filtered to it. An unknown key (never present in any version) is an
    /// `INVALID_ARGUMENT` error.
    pub property_key: Option<String>,
    /// Optionally time-travel the audit itself: revisions recorded **after**
    /// this transaction time are excluded (AC5).
    pub as_of_transaction_time: Option<Timestamp>,
    /// Maximum number of revisions to return. `None` uses
    /// [`DEFAULT_REVISION_LIMIT`]; `Some(0)` is rejected; values above
    /// [`MAX_REVISION_LIMIT`] are clamped.
    pub limit: Option<usize>,
}

impl RevisionOptions {
    /// Empty options (identical to [`Default::default`]).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Scope the audit to a single property key.
    #[must_use]
    pub fn with_property_key(mut self, key: impl Into<String>) -> Self {
        self.property_key = Some(key.into());
        self
    }

    /// Time-travel the audit to a transaction-time coordinate (AC5).
    #[must_use]
    pub fn with_as_of_transaction_time(mut self, ts: Timestamp) -> Self {
        self.as_of_transaction_time = Some(ts);
        self
    }

    /// Bound the number of revisions returned.
    #[must_use]
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// The result of a belief-revision audit: an ordered revision sequence plus the
/// confidence trajectory and completeness signaling.
#[derive(Debug, Clone, PartialEq)]
pub struct BeliefRevisionLog {
    /// The audited entity.
    pub entity: EntityId,
    /// The property key the audit was scoped to, if any.
    pub property_key: Option<String>,
    /// The transaction-time coordinate the audit was scoped to, if any (AC5).
    pub as_of_transaction_time: Option<Timestamp>,
    /// Ordered revisions (oldest first), bounded by the effective `limit`.
    pub revisions: Vec<Revision>,
    /// `true` when more revisions exist than were returned (AC7).
    pub has_more: bool,
}

impl BeliefRevisionLog {
    /// The ordered revisions (oldest first).
    #[must_use]
    pub fn revisions(&self) -> &[Revision] {
        &self.revisions
    }

    /// The confidence trajectory: one entry per returned revision, in order,
    /// `None` (JSON `null`) where the write carried no confidence (AC3).
    #[must_use]
    pub fn confidence_trajectory(&self) -> Vec<Option<f64>> {
        self.revisions.iter().map(|r| r.confidence).collect()
    }
}

/// Read-only engine that classifies an entity's belief revisions.
///
/// Mirrors the [`TemporalDiff`](super::temporal_diff::TemporalDiff) "analysis
/// over history" shape: borrow the database, read, classify, return. No writes.
pub struct BeliefRevisions<'a> {
    db: &'a AletheiaDB,
}

impl<'a> BeliefRevisions<'a> {
    /// Create a new belief-revision engine over `db`.
    #[must_use]
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Audit the belief revisions of `entity` under `options`.
    ///
    /// # Errors
    ///
    /// - `NOT_FOUND` (`StorageError::NodeNotFound`/`EdgeNotFound`) for an unknown
    ///   entity (AC6).
    /// - `INVALID_ARGUMENT` (`QueryError::InvalidParameter`) for a `limit` of 0
    ///   or a `property_key` the entity never had (AC6).
    pub fn audit(&self, entity: EntityId, options: &RevisionOptions) -> Result<BeliefRevisionLog> {
        // Validate the limit up front (INVALID_ARGUMENT on 0).
        let effective_limit = resolve_limit(options.limit)?;

        // Fetch the full history (NOT_FOUND for an unknown entity).
        let history = self.fetch_history(entity)?;

        // Property-scope validation: the key must exist somewhere in history.
        if let Some(key) = options.property_key.as_deref()
            && !history_contains_key(&history, key)
        {
            return Err(invalid_argument(
                "property_key",
                format!("entity {entity} never had property '{key}'"),
            ));
        }

        let log = build_log(entity, &history, options, effective_limit);
        Ok(log)
    }

    fn fetch_history(&self, entity: EntityId) -> Result<EntityHistory> {
        match entity {
            EntityId::Node(id) => self.db.get_node_history(id),
            EntityId::Edge(id) => self.db.get_edge_history(id),
        }
    }
}

/// Resolve the effective revision limit, rejecting an explicit `0`.
fn resolve_limit(limit: Option<usize>) -> Result<usize> {
    match limit {
        None => Ok(DEFAULT_REVISION_LIMIT),
        Some(0) => Err(invalid_argument("limit", "limit must be greater than 0")),
        Some(n) => Ok(n.min(MAX_REVISION_LIMIT)),
    }
}

/// Build an `INVALID_ARGUMENT`-mapped error (`QueryError::InvalidParameter`).
fn invalid_argument(parameter: &str, reason: impl Into<String>) -> Error {
    Error::Query(QueryError::InvalidParameter {
        parameter: parameter.to_string(),
        reason: reason.into(),
    })
}

/// Whether `key` appears in the properties of any version in `history`.
fn history_contains_key(history: &EntityHistory, key: &str) -> bool {
    history
        .versions
        .iter()
        .any(|v| v.properties.get(key).is_some())
}

/// Core classifier: build the (bounded) revision log from an entity's history.
///
/// Pure over `(history, options)` — no I/O, no map-iteration-order leakage — so
/// the same inputs always yield byte-identical output (AC4).
fn build_log(
    entity: EntityId,
    history: &EntityHistory,
    options: &RevisionOptions,
    effective_limit: usize,
) -> BeliefRevisionLog {
    // Filter to versions visible at the as-of transaction-time coordinate (AC5).
    let visible: Vec<&VersionInfo> = history
        .versions
        .iter()
        .filter(|v| match options.as_of_transaction_time {
            Some(as_of) => v.temporal.transaction_time().start() <= as_of,
            None => true,
        })
        .collect();

    let mut revisions: Vec<Revision> = Vec::new();

    for write in classify_writes(visible) {
        let (v, class) = (write.version, write.class);
        let changes = build_changes(v, write.predecessor, class);

        // Property scope: only emit revisions that touched the scoped key.
        // Note: a reaffirmation has no value delta, so its `changes` are empty
        // and it is skipped under a property scope — a scoped audit reports the
        // *value* trajectory of the key, not every re-assertion of it (v1).
        if let Some(key) = options.property_key.as_deref() {
            let filtered: Vec<PropertyChange> =
                changes.into_iter().filter(|c| c.key == key).collect();
            if filtered.is_empty() {
                continue;
            }
            revisions.push(make_revision(v, class, filtered));
        } else {
            revisions.push(make_revision(v, class, changes));
        }
    }

    let has_more = revisions.len() > effective_limit;
    if has_more {
        revisions.truncate(effective_limit);
    }

    BeliefRevisionLog {
        entity,
        property_key: options.property_key.clone(),
        as_of_transaction_time: options.as_of_transaction_time,
        revisions,
        has_more,
    }
}

/// Classify every version in `history` (oldest-first) into its
/// [`RevisionClass`], returning one class per version in input order.
///
/// Shared with contradiction genealogy (Issue #3352) so that a competing
/// claim's per-version `origin` is computed by the *same* classifier the
/// belief-revision audit uses (AC3) — the two analyses never disagree about
/// whether a given version was a correction, world-change, retraction, etc.
/// Pure over `history` (no I/O, no map-iteration-order leakage).
pub(crate) fn classify_history(history: &EntityHistory) -> Vec<RevisionClass> {
    classify_writes(&history.versions)
        .map(|write| write.class)
        .collect()
}

/// One write of an entity with its [`RevisionClass`].
#[derive(Clone, Copy)]
pub(crate) struct ClassifiedWrite<'a> {
    pub(crate) version: &'a VersionInfo,
    /// The write that set the entity's current state just before this one,
    /// `None` for the first. Updates are patches on that state.
    pub(crate) predecessor: Option<&'a VersionInfo>,
    pub(crate) class: RevisionClass,
    /// The write states a bounded past period and left the current state as it
    /// was (see [`is_backfill`]).
    pub(crate) backfill: bool,
}

/// Classify an entity's writes, given oldest first and from the first on.
///
/// Every analysis that needs classes goes through here, so they cannot
/// disagree about a write: the audit, contradiction genealogy (#3352), and
/// half-life (#3377), which reads the end of a lifespan from the class.
pub(crate) fn classify_writes<'a>(
    versions: impl IntoIterator<Item = &'a VersionInfo>,
) -> impl Iterator<Item = ClassifiedWrite<'a>> {
    let mut predecessor: Option<&'a VersionInfo> = None;
    let mut max_prior_valid_from: Option<Timestamp> = None;
    versions.into_iter().map(move |version| {
        let write = ClassifiedWrite {
            version,
            predecessor,
            class: classify(version, predecessor, max_prior_valid_from),
            backfill: is_backfill(version, max_prior_valid_from),
        };
        if !write.backfill {
            predecessor = Some(version);
        }
        max_prior_valid_from =
            max_prior_valid_from.max(Some(version.temporal.valid_time().start()));
        write
    })
}

/// Whether `version` was written into the past, before a value already on
/// record (ADR-0061 stores it as `[t, successor)`).
///
/// The successor's start is the `valid_from` of an earlier write. A deletion is
/// empty, and a retraction ends the latest value, so neither can end at or
/// before the latest `valid_from` with time in between.
fn is_backfill(version: &VersionInfo, max_prior_valid_from: Option<Timestamp>) -> bool {
    let valid = version.temporal.valid_time();
    valid.start() < valid.end() && max_prior_valid_from.is_some_and(|max| valid.end() <= max)
}

/// Classify a single version. Pure function of the version, its predecessor, and
/// the max `valid_from` recorded before it — unit-testable in isolation.
///
/// This deliberately recomputes the property [`VersionDiff`] rather than
/// threading one in, so the classifier stays a self-contained pure predicate
/// (the value the design leans on for the table-driven fixture test). The diff
/// is cheap relative to the single `historical.read()` the audit already paid
/// for, and the audit is a cold read, not a hot path.
fn classify(
    version: &VersionInfo,
    predecessor: Option<&VersionInfo>,
    max_prior_valid_from: Option<Timestamp>,
) -> RevisionClass {
    // 1. First visible version (no predecessor). `predecessor.is_none()` holds
    //    exactly when the version is index 0 of the visible prefix, so this
    //    single guard subsumes the old `index == 0 || predecessor.is_none()`.
    let Some(pred) = predecessor else {
        return RevisionClass::InitialAssertion;
    };
    // 2. Closed valid interval => retraction / deletion (dominates value change),
    //    unless the write is a backfill, which ends where a later value begins.
    if version.temporal.valid_time().is_closed() && !is_backfill(version, max_prior_valid_from) {
        return RevisionClass::Retraction;
    }
    let diff = VersionDiff::compute(
        &pred.properties,
        &version.properties,
        pred.version_id,
        version.version_id,
    );
    // 3. No value change AND re-asserted by a *different, known* source =>
    //    reaffirmation (AC2). None-handling is explicit: if either side's source
    //    is absent/unknown we do NOT classify as reaffirmation — we fall through
    //    to the valid-interval geometry (rules 4/5) below. Checked before the
    //    world_change/correction split, so value-unchanged wins over
    //    validity-advanced (LOW-3 documented precedence).
    if !diff.has_changes() && sources_differ(pred, version) {
        return RevisionClass::Reaffirmation;
    }
    // 4/5. valid_from advanced beyond all prior => world_change, else correction.
    let vf = version.temporal.valid_time().start();
    match max_prior_valid_from {
        Some(max) if vf > max => RevisionClass::WorldChange,
        _ => RevisionClass::Correction,
    }
}

/// Whether `version`'s provenance `source` is present **and** differs from
/// `pred`'s present source. If either side has no provenance or no `source`
/// (absent/unknown), returns `false` — a reaffirmation requires two *known*
/// sources that disagree (AC2's "different source").
fn sources_differ(pred: &VersionInfo, version: &VersionInfo) -> bool {
    match (
        pred.provenance.as_ref().and_then(Provenance::source),
        version.provenance.as_ref().and_then(Provenance::source),
    ) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

/// Compute the sorted list of property changes for a revision given its class.
fn build_changes(
    version: &VersionInfo,
    predecessor: Option<&VersionInfo>,
    class: RevisionClass,
) -> Vec<PropertyChange> {
    let mut changes: Vec<PropertyChange> = match class {
        RevisionClass::InitialAssertion => version
            .properties
            .iter()
            .map(|(k, val)| PropertyChange {
                key: k.to_string(),
                prior: None,
                new: Some(val.clone()),
            })
            .collect(),
        RevisionClass::Retraction => match predecessor {
            Some(pred) => pred
                .properties
                .iter()
                .map(|(k, val)| PropertyChange {
                    key: k.to_string(),
                    prior: Some(val.clone()),
                    new: None,
                })
                .collect(),
            None => Vec::new(),
        },
        RevisionClass::Reaffirmation => Vec::new(),
        RevisionClass::Correction | RevisionClass::WorldChange => match predecessor {
            Some(pred) => diff_changes(pred, version),
            None => Vec::new(),
        },
    };
    changes.sort_by(|a, b| a.key.cmp(&b.key));
    changes
}

/// Turn a `VersionDiff` between `pred` and `version` into `PropertyChange`s.
fn diff_changes(pred: &VersionInfo, version: &VersionInfo) -> Vec<PropertyChange> {
    let diff = VersionDiff::compute(
        &pred.properties,
        &version.properties,
        pred.version_id,
        version.version_id,
    );
    let mut out = Vec::new();
    for (k, val) in diff.added.iter() {
        out.push(PropertyChange {
            key: k.to_string(),
            prior: None,
            new: Some(val.clone()),
        });
    }
    for (k, val) in diff.removed.iter() {
        out.push(PropertyChange {
            key: k.to_string(),
            prior: Some(val.clone()),
            new: None,
        });
    }
    for (k, old, new) in &diff.modified {
        out.push(PropertyChange {
            key: k.to_string(),
            prior: Some(old.clone()),
            new: Some(new.clone()),
        });
    }
    out
}

/// Assemble a `Revision` from a version, its class, and its (already filtered
/// and sorted) changes.
fn make_revision(
    version: &VersionInfo,
    class: RevisionClass,
    changes: Vec<PropertyChange>,
) -> Revision {
    let valid = version.temporal.valid_time();
    let valid_to = if valid.is_current() {
        None
    } else {
        Some(valid.end())
    };
    let confidence = version.provenance.as_ref().and_then(Provenance::confidence);
    Revision {
        version_number: version.version_number,
        version_id: version.version_id,
        transaction_time: version.temporal.transaction_time().start(),
        valid_from: valid.start(),
        valid_to,
        class,
        changes,
        provenance: version.provenance.clone(),
        confidence,
    }
}

impl AletheiaDB {
    /// Audit an entity's belief revisions — *when and why the database changed
    /// its mind* about a node or edge (Issue #3362).
    ///
    /// Convenience wrapper around [`BeliefRevisions::audit`]. See the module
    /// docs for the classification contract.
    ///
    /// # Errors
    ///
    /// - `NOT_FOUND` for an unknown entity.
    /// - `INVALID_ARGUMENT` for a `limit` of 0 or an unknown `property_key`.
    pub fn belief_revisions(
        &self,
        entity: EntityId,
        options: &RevisionOptions,
    ) -> Result<BeliefRevisionLog> {
        BeliefRevisions::new(self).audit(entity, options)
    }
}

/// Citations judged when the caller sets no limit.
pub const DEFAULT_REVIEW_LIMIT: usize = 1_000;
/// Most citations a caller may ask to have judged.
pub const MAX_REVIEW_LIMIT: usize = 10_000;

/// What the record says about a premise a decision cited, mildest first (the
/// order `Ord` uses).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PremiseVerdict {
    /// True of the moment the decision was about, and still true.
    Holds,
    /// Cannot be judged: a version the rule needs cannot be read, or the
    /// only difference is in crypto-shred erased values.
    Unresolved,
    /// True of the moment the decision was about; the world has changed since.
    Outdated,
    /// Agreed with the record when the decision was made; the entity has been
    /// deleted since (or retracted from its start), so the record no longer
    /// says anything in its place.
    Withdrawn,
    /// Agreed with the record when the decision was made; the record has been
    /// corrected since.
    Mistaken,
    /// Not true of the moment the decision was about, and the record already
    /// said so when the decision was written. This includes a revision that
    /// committed between the decider's read and its write.
    Overlooked,
}

impl PremiseVerdict {
    /// Lowercase token for JSON / display surfaces.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Holds => "holds",
            Self::Unresolved => "unresolved",
            Self::Outdated => "outdated",
            Self::Withdrawn => "withdrawn",
            Self::Mistaken => "mistaken",
            Self::Overlooked => "overlooked",
        }
    }
}

/// Bounds for [`AletheiaDB::review_decision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecisionReviewQuery {
    /// The derived version under review.
    pub conclusion: LineageRef,
    /// Most hops to walk upstream (`None` = the whole closure).
    pub max_depth: Option<usize>,
    /// Most citations to judge (`1..=MAX_REVIEW_LIMIT`), nearest first.
    pub limit: usize,
}

impl DecisionReviewQuery {
    /// Review `conclusion` over its whole upstream closure, default limit.
    #[must_use]
    pub const fn new(conclusion: LineageRef) -> Self {
        Self {
            conclusion,
            max_depth: None,
            limit: DEFAULT_REVIEW_LIMIT,
        }
    }

    /// Walk at most `max_depth` hops (`1` = the premises it cites itself).
    #[must_use]
    pub const fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = Some(max_depth);
        self
    }

    /// Judge at most `limit` citations.
    #[must_use]
    pub const fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }
}

/// One cited premise that does not simply hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PremiseFinding {
    /// The cited version.
    pub premise: LineageRef,
    /// The version that cited it: the conclusion, or something upstream of it.
    pub cited_by: LineageRef,
    /// Hops from the conclusion (`1` = cited by the conclusion itself).
    pub depth: usize,
    /// The verdict, never [`PremiseVerdict::Holds`].
    pub verdict: PremiseVerdict,
    /// The valid time judged: the first instant both versions claim to hold.
    /// `None` when unresolved.
    pub about: Option<Timestamp>,
    /// The write that says otherwise: on record when the decision was made for
    /// `Overlooked`, on record now for `Mistaken` and `Outdated`. `None` when
    /// the record holds nothing in its place.
    pub on_record: Option<LineageRef>,
    /// Commit time of `on_record`.
    pub on_record_since: Option<Timestamp>,
}

/// Result of [`AletheiaDB::review_decision`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionReview {
    /// The version under review.
    pub conclusion: LineageRef,
    /// The most severe verdict over every citation judged. `None` when there
    /// was no premise to judge, which does not mean the conclusion is sound.
    pub verdict: Option<PremiseVerdict>,
    /// Citations that do not hold, nearest first, then in declaration order.
    pub findings: Vec<PremiseFinding>,
    /// Citations judged, holding or not.
    pub citations_judged: usize,
    /// `true` when `limit` or `max_depth` left citations unjudged: the verdict
    /// is then a lower bound.
    pub truncated: bool,
}

/// What the record says about an entity at one bi-temporal point.
struct Statement {
    /// The version visible there (possibly structural).
    version: VersionId,
    label: InternedString,
    properties: PropertyMap,
}

impl AletheiaDB {
    /// Review a past decision with what is known now: was each premise it was
    /// derived from true of the moment it was about, could the decider have
    /// known otherwise, and has the world changed since?
    ///
    /// Walks the upstream lineage of `query.conclusion`. Each citation is
    /// judged at the citing version's own time, so a sound intermediate note is
    /// not blamed for what happened after it. See [`PremiseVerdict`] and
    /// `docs/plans/2026-12-23-decision-review.md`.
    ///
    /// # Errors
    ///
    /// - `NOT_FOUND` if the conclusion's version is not in history, or
    ///   belongs to another entity.
    /// - `INVALID_ARGUMENT` for a `max_depth` of 0 or a `limit` outside
    ///   `1..=MAX_REVIEW_LIMIT`.
    /// - A storage error if a version's properties cannot be rebuilt.
    pub fn review_decision(&self, query: &DecisionReviewQuery) -> Result<DecisionReview> {
        if query.max_depth == Some(0) {
            return Err(invalid_argument("max_depth", "must be greater than 0"));
        }
        if query.limit == 0 || query.limit > MAX_REVIEW_LIMIT {
            return Err(invalid_argument(
                "limit",
                format!(
                    "must be between 1 and {MAX_REVIEW_LIMIT}, got {}",
                    query.limit
                ),
            ));
        }
        if self.recorded_interval(query.conclusion).is_none() {
            return Err(StorageError::VersionNotFound(query.conclusion.version).into());
        }

        // Every commit at or before `now_tx` has applied, so reads there are
        // repeatable without holding a guard over the walk.
        let now_tx = self.current_timestamp.snapshot_for_read()?.just_before();
        let now_valid = time::now().max(now_tx);

        let mut review = DecisionReview {
            conclusion: query.conclusion,
            verdict: None,
            findings: Vec::new(),
            citations_judged: 0,
            truncated: false,
        };
        let mut seen = HashSet::from([query.conclusion.version]);
        let mut queue = VecDeque::from([(query.conclusion, 0)]);
        'walk: while let Some((citer, hops)) = queue.pop_front() {
            let Some(record) = self.lineage.record_for(citer.version) else {
                continue;
            };
            if query.max_depth.is_some_and(|max| hops >= max) {
                review.truncated = true;
                continue;
            }
            let depth = hops + 1;
            for premise in record.sources {
                // An update that cites the version it replaces is not
                // contradicted by having replaced it.
                if premise.entity != citer.entity {
                    if review.citations_judged == query.limit {
                        review.truncated = true;
                        break 'walk;
                    }
                    let finding = self.judge_citation(citer, premise, depth, now_valid, now_tx)?;
                    review.citations_judged += 1;
                    review.verdict = review.verdict.max(Some(finding.verdict));
                    if finding.verdict != PremiseVerdict::Holds {
                        review.findings.push(finding);
                    }
                }
                if seen.insert(premise.version) {
                    queue.push_back((premise, depth));
                }
            }
        }
        Ok(review)
    }

    /// Judge one citation (see [`PremiseVerdict`]).
    fn judge_citation(
        &self,
        citer: LineageRef,
        premise: LineageRef,
        depth: usize,
        now_valid: Timestamp,
        now_tx: Timestamp,
    ) -> Result<PremiseFinding> {
        let mut finding = PremiseFinding {
            premise,
            cited_by: citer,
            depth,
            verdict: PremiseVerdict::Unresolved,
            about: None,
            on_record: None,
            on_record_since: None,
        };
        let (Some(citing), Some(cited)) = (
            self.recorded_interval(citer),
            self.recorded_interval(premise),
        ) else {
            return Ok(finding);
        };
        if !self.chain_reaches(premise) {
            return Ok(finding);
        }

        let entity = premise.entity;
        let start = cited.valid_time().start();
        let about = start.max(citing.valid_time().start());
        let decided = citing.transaction_time().start().just_before();
        // A deletion tombstone is valid nowhere, so this reads as no claim.
        let claim = self.statement_at(entity, start, cited.transaction_time().start())?;
        let now = self.statement_at(entity, about, now_tx)?;

        let Some(still_true) = self.same_claim(claim.as_ref(), now.as_ref()) else {
            return Ok(finding);
        };
        let (verdict, instead) = if still_true {
            let latest = self.statement_at(entity, now_valid.max(about), now_tx)?;
            match self.same_claim(claim.as_ref(), latest.as_ref()) {
                None => return Ok(finding),
                Some(true) => (PremiseVerdict::Holds, None),
                Some(false) => (PremiseVerdict::Outdated, latest),
            }
        } else {
            let then = self.statement_at(entity, about, decided)?;
            match self.same_claim(claim.as_ref(), then.as_ref()) {
                None => return Ok(finding),
                Some(false) => (PremiseVerdict::Overlooked, then),
                Some(true)
                    if now.is_none() && self.statement_at(entity, start, now_tx)?.is_none() =>
                {
                    (PremiseVerdict::Withdrawn, None)
                }
                Some(true) => (PremiseVerdict::Mistaken, now),
            }
        };

        finding.verdict = verdict;
        finding.about = Some(about);
        finding.on_record = instead.map(|s| LineageRef {
            entity,
            version: self.write_behind(entity, s.version),
        });
        finding.on_record_since = finding
            .on_record
            .and_then(|r| self.recorded_interval(r))
            .map(|interval| interval.transaction_time().start());
        Ok(finding)
    }

    /// Whether two points of the record make the same claim; `None` when they
    /// differ only in values that cannot be read any more (crypto-shred
    /// erased: ciphertexts of one value differ). Saying nothing is a claim too:
    /// a cited deletion holds while the entity stays deleted.
    fn same_claim(&self, a: Option<&Statement>, b: Option<&Statement>) -> Option<bool> {
        let (Some(a), Some(b)) = (a, b) else {
            return Some(a.is_none() && b.is_none());
        };
        let diff = VersionDiff::compute(&a.properties, &b.properties, a.version, b.version);
        if a.label == b.label && !diff.has_changes() {
            return Some(true);
        }
        #[cfg(feature = "audit-export")]
        if a.label == b.label
            && diff.added.is_empty()
            && diff.removed.is_empty()
            && diff
                .modified
                .iter()
                .all(|(_, old, new)| Self::is_sealed(old) || Self::is_sealed(new))
        {
            return None;
        }
        Some(false)
    }

    /// The write a version restates (itself, unless it is structural).
    fn write_behind(&self, entity: EntityId, version: VersionId) -> VersionId {
        match entity {
            EntityId::Node(_) => self.node_fact_version(version),
            EntityId::Edge(_) => self.edge_fact_version(version),
        }
        .unwrap_or(version)
    }

    /// The interval of `reference`'s version, if history holds it and it
    /// belongs to the entity named.
    fn recorded_interval(&self, reference: LineageRef) -> Option<BiTemporalInterval> {
        let historical = self.historical.read();
        match reference.entity {
            EntityId::Node(id) => historical
                .node_version_any_tier(reference.version)
                .filter(|v| v.node_id == id)
                .map(|v| v.temporal),
            EntityId::Edge(id) => historical
                .edge_version_any_tier(reference.version)
                .filter(|v| v.edge_id == id)
                .map(|v| v.temporal),
        }
    }

    /// Whether every version from the entity's head back to `reference` can be
    /// read. Across a gap, "not found" would not mean "nothing was on record".
    fn chain_reaches(&self, reference: LineageRef) -> bool {
        let historical = self.historical.read();
        let mut cursor = match reference.entity {
            EntityId::Node(id) => historical.get_current_node_version(id),
            EntityId::Edge(id) => historical.get_current_edge_version(id),
        };
        while let Some(version) = cursor {
            if version == reference.version {
                return true;
            }
            cursor = match reference.entity {
                EntityId::Node(_) => historical
                    .node_version_any_tier(version)
                    .and_then(|v| v.prev_version),
                EntityId::Edge(_) => historical
                    .edge_version_any_tier(version)
                    .and_then(|v| v.prev_version),
            };
        }
        false
    }

    /// What the record says about `entity` at `(valid, tx)`; `None` if nothing.
    /// Reads through the point-in-time API, which unseals crypto-shred
    /// designated properties: sealed bytes of equal values differ.
    fn statement_at(
        &self,
        entity: EntityId,
        valid: Timestamp,
        tx: Timestamp,
    ) -> Result<Option<Statement>> {
        // Look first, so that an expected absence is not counted as an error.
        match entity {
            EntityId::Node(id) => {
                let visible = self
                    .historical
                    .read()
                    .find_node_version_at_time(id, valid, tx);
                if visible.is_none() {
                    return Ok(None);
                }
                let node = self.get_node_at_time(id, valid, tx)?;
                Ok(Some(Statement {
                    version: node.current_version,
                    label: node.label,
                    properties: node.properties,
                }))
            }
            EntityId::Edge(id) => {
                let visible = self
                    .historical
                    .read()
                    .find_edge_version_at_time(id, valid, tx);
                if visible.is_none() {
                    return Ok(None);
                }
                let edge = self.get_edge_at_time(id, valid, tx)?;
                Ok(Some(Statement {
                    version: edge.current_version,
                    label: edge.label,
                    properties: edge.properties,
                }))
            }
        }
    }
}

impl AletheiaDB {
    /// Score every provenance source by what became of its claims: how many
    /// were corrected since, how that compares with the confidence it stated,
    /// and the confidence its record supports. See [`track_record`] for the
    /// rule and its limits.
    ///
    /// Reads across namespaces. Rebuilds the history of every entity in scope,
    /// taking the `historical` read guard once per entity, so an entity written
    /// during the scan is judged as of its own read.
    ///
    /// # Errors
    ///
    /// - `INVALID_ARGUMENT` for a `max_entities` of 0 or an empty filter.
    /// - A storage error if a version's properties cannot be rebuilt.
    pub fn source_track_record(&self, query: &TrackRecordQuery) -> Result<TrackRecordReport> {
        query.validate()?;
        let [(nodes, more_nodes), (edges, more_edges)] = self.labelled_entities(
            query.label.as_deref(),
            &ResolvedScope::All,
            query.max_entities,
        );
        let mut recorder = track_record::TrackRecorder::new(query);
        recorder.report.sampled = more_nodes || more_edges;
        for entity in nodes.into_iter().chain(edges) {
            let Some((history, gone)) = self.complete_history(entity)? else {
                recorder.report.entities_skipped += 1;
                continue;
            };
            #[cfg(feature = "audit-export")]
            recorder.add(entity, &history, gone, Self::is_sealed);
            #[cfg(not(feature = "audit-export"))]
            recorder.add(entity, &history, gone, |_| false);
        }
        Ok(recorder.finish())
    }

    /// Whether `entity` belongs to a namespace in `scope`, also if it is deleted.
    /// If its namespace cannot be derived, it does not.
    pub(super) fn entity_in_scope(
        &self,
        historical: &HistoricalStorage,
        entity: EntityId,
        scope: &ResolvedScope,
    ) -> bool {
        if scope.is_all() {
            return true;
        }
        // An index answers for live entities. A deleted one is only in history.
        let live = match entity {
            EntityId::Node(id) => self.current.contains_node(id.as_u64()),
            EntityId::Edge(id) => self.current.get_edge_label(id).is_ok(),
        };
        if live {
            return scope.contains_by(|namespace| match entity {
                EntityId::Node(id) => self.current.node_in_namespace_id(id, namespace),
                EntityId::Edge(id) => self.current.edge_in_namespace_id(id, namespace),
            });
        }
        let own = entity_namespace_id(historical, entity);
        scope.contains_by(|namespace| namespace == own)
    }

    /// The nodes, then the edges, in `scope` whose label is `label` (every one if
    /// `None`), each with whether the cap left any out.
    pub(super) fn labelled_entities(
        &self,
        label: Option<&str>,
        scope: &ResolvedScope,
        max_entities: usize,
    ) -> [(Vec<EntityId>, bool); 2] {
        let has_label = |found: Option<InternedString>| {
            label.is_none_or(|wanted| {
                found
                    .is_some_and(|l| GLOBAL_INTERNER.resolve_with(l, |s| s == wanted) == Some(true))
            })
        };
        let historical = self.historical.read();
        let mut nodes = historical.versioned_node_ids();
        let mut edges = historical.versioned_edge_ids();
        if label.is_some() {
            nodes.retain(|&id| {
                let head = historical.get_current_node_version(id);
                has_label(
                    head.and_then(|v| historical.get_node_version(v))
                        .map(|v| v.label),
                )
            });
            edges.retain(|&id| {
                let head = historical.get_current_edge_version(id);
                has_label(
                    head.and_then(|v| historical.get_edge_version(v))
                        .map(|v| v.label),
                )
            });
        }
        if !scope.is_all() {
            nodes.retain(|&id| self.entity_in_scope(&historical, id.into(), scope));
            edges.retain(|&id| self.entity_in_scope(&historical, id.into(), scope));
        }
        // As in the half-life scan, a configured cap of 0 is ignored.
        let cap = match historical.max_schema_as_of_entities() {
            0 => max_entities,
            configured => max_entities.min(configured),
        };
        drop(historical);

        let sampled = (nodes.len() > cap, edges.len() > cap);
        nodes.sort_unstable();
        nodes.truncate(cap);
        edges.sort_unstable();
        edges.truncate(cap);
        [
            (nodes.into_iter().map(EntityId::Node).collect(), sampled.0),
            (edges.into_iter().map(EntityId::Edge).collect(), sampled.1),
        ]
    }

    /// An entity's history with crypto-shred designated values unsealed, and
    /// whether its last write deleted or retracted it. `None` if its first
    /// version cannot be read.
    pub(super) fn complete_history(
        &self,
        entity: EntityId,
    ) -> Result<Option<(EntityHistory, bool)>> {
        let (history, gone) = {
            let historical = self.historical.read();
            // Every write that keeps an entity leaves an open-ended head.
            let (created, head, history) = match entity {
                EntityId::Node(id) => (
                    historical.node_creation_time(id),
                    historical
                        .get_current_node_version(id)
                        .and_then(|v| historical.get_node_version(v))
                        .map(|v| v.temporal),
                    historical.get_node_history(id),
                ),
                EntityId::Edge(id) => (
                    historical.edge_creation_time(id),
                    historical
                        .get_current_edge_version(id)
                        .and_then(|v| historical.get_edge_version(v))
                        .map(|v| v.temporal),
                    historical.get_edge_history(id),
                ),
            };
            let (Some(_), Some(head)) = (created, head) else {
                return Ok(None);
            };
            (history?, head.valid_time().is_closed())
        };
        #[cfg(feature = "audit-export")]
        let history = {
            let mut history = history;
            let raw_id = match entity {
                EntityId::Node(id) => id.as_u64(),
                EntityId::Edge(id) => id.as_u64(),
            };
            for version in &mut history.versions {
                let sealed = std::mem::take(&mut version.properties);
                version.properties = self.materialize_shred(raw_id, sealed).0;
            }
            history
        };
        Ok(Some((history, gone)))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod db_tests;

#[cfg(test)]
mod review_tests;
