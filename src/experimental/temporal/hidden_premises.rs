//! Hidden premises: which conclusions a scope can see rest on facts it cannot.
//!
//! [Namespaces](crate::db::namespace_query) let several agents share one
//! database: a scoped read sees only entities whose namespace is in its scope.
//! [Derivation lineage](crate::db::lineage) records, per conclusion, the exact
//! fact versions it was computed from, and it ignores namespaces: a conclusion
//! in `shared` may be derived from a note in `agent:planner`'s private scratch.
//! An agent scoped to `shared` then sees the conclusion but can never read, or
//! check, what it rests on.
//!
//! This module joins the two into one audit. For a reader scope `S` it lists
//! every conclusion in force that `S` can see whose upstream lineage closure
//! reaches a fact outside `S`, with each hidden premise, its namespace and its
//! hop depth. The same call answers two questions:
//!
//! - *"Can agent X audit everything it sees?"*: scope `shared + agent:X`.
//! - *"Did a private note get promoted into the shared knowledge base?"*:
//!   scope `shared`.
//!
//! # Rule
//!
//! - A *conclusion in force* is a lineage record whose derived version is fresh,
//!   exactly as in [`stale_premises`](super::stale_premises): its entity is live
//!   and no non-structural version was written after it.
//! - It is *audited* when its entity's namespace is in `S`.
//! - Its closure is the transitive upstream lineage of the derived version over
//!   every recorded lineage record (no depth bound; lineage is acyclic because a
//!   source is always written before what is derived from it). Each reached
//!   version has its minimum hop depth.
//! - A closure entry is *hidden* when its entity's namespace is not in `S`. The
//!   walk continues through hidden entries, so a visible fact behind a hidden
//!   one counts as visible and a hidden fact behind a visible one is still
//!   found.
//! - A conclusion is reported when its closure has at least one hidden entry.
//!
//! A namespace is immutable for the life of an entity, so it is read from the
//! pinned version in history; a deleted premise still has one. If it cannot be
//! derived (a delta whose reconstruction fails), the entity resolves to the
//! reserved fail-closed sentinel, which no user scope contains, so it reports
//! as hidden rather than visible.
//!
//! Conclusions are ordered by derived version, ascending; hidden premises by
//! depth, then version.
//!
//! Read-only: one copy of the lineage records, then one `historical` read guard
//! (current-storage membership checks under it, as `upstream_lineage` does).
//! No write, no new lock, no on-disk state. Compiled only with
//! `semantic-temporal`.
//!
//! Namespaces are a visibility axis, not a security boundary: the report names
//! out-of-scope entities and their namespaces, so it is an operator's audit, not
//! a read to hand to the scoped agent itself.
//!
//! Plan: `docs/plans/2026-12-13-hidden-premises.md`.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use crate::AletheiaDB;
use crate::core::error::Result;
use crate::core::id::{EntityId, VersionId};
use crate::core::lineage::{LineageRecord, LineageRef};
use crate::core::namespace::{
    Namespace, NamespaceId, NamespaceScope, ResolvedScope, resolve_namespace_id,
    unresolved_namespace_id,
};
use crate::core::temporal::Timestamp;
use crate::storage::historical::HistoricalStorage;

use super::drift_alarm::invalid_argument;

/// Page size when the caller sets none.
pub const DEFAULT_HIDDEN_PREMISE_LIMIT: usize = 100;
/// Largest page a caller may ask for.
pub const MAX_HIDDEN_PREMISE_LIMIT: usize = 10_000;

/// One fact in a conclusion's upstream closure that the scope cannot see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenPremise {
    /// The pinned fact version.
    pub source: LineageRef,
    /// The namespace it lives in (never one of the scope's).
    pub namespace: Namespace,
    /// Minimum hop distance from the conclusion (`1` = a direct source).
    pub depth: usize,
}

/// A conclusion in force, visible in the scope, that rests on hidden facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenConclusion {
    /// The live derived version.
    pub conclusion: LineageRef,
    /// The conclusion's own namespace (one of the scope's).
    pub namespace: Namespace,
    /// When its lineage was recorded (its commit time).
    pub recorded_at: Timestamp,
    /// Hidden facts in its upstream closure, by depth then version.
    pub hidden: Vec<HiddenPremise>,
    /// Facts in its upstream closure that the scope can see.
    pub visible_premises: usize,
}

impl HiddenConclusion {
    /// Number of hidden facts among its direct sources.
    #[must_use]
    pub fn hidden_direct(&self) -> usize {
        self.hidden.iter().filter(|p| p.depth == 1).count()
    }
}

/// Bounds for [`AletheiaDB::hidden_premises`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenPremiseQuery {
    /// The reader scope to audit.
    pub scope: NamespaceScope,
    /// Most conclusions to return (`1..=MAX_HIDDEN_PREMISE_LIMIT`).
    pub limit: usize,
    /// Resume after this derived version (a previous `next_cursor`).
    pub after: Option<VersionId>,
}

impl HiddenPremiseQuery {
    /// First page for `scope`, default limit.
    #[must_use]
    pub const fn new(scope: NamespaceScope) -> Self {
        Self {
            scope,
            limit: DEFAULT_HIDDEN_PREMISE_LIMIT,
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

/// Result of [`AletheiaDB::hidden_premises`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HiddenPremiseReport {
    /// Conclusions on this page, by derived version ascending.
    pub conclusions: Vec<HiddenConclusion>,
    /// Pass to [`HiddenPremiseQuery::after`] for the next page; `None` when
    /// this page is the last.
    pub next_cursor: Option<VersionId>,
    /// Conclusions in force that the scope can see, hidden premises or not.
    pub conclusions_checked: usize,
}

/// Every audited conclusion among `records` with a hidden premise, ordered by
/// derived version, and the number of conclusions audited.
///
/// `in_force` answers whether a derived version is still the live fact.
/// `locate` answers a version's namespace and whether the scope contains it.
/// Each is called at most once per distinct version.
pub fn find_hidden_premises(
    records: &[LineageRecord],
    mut in_force: impl FnMut(LineageRef) -> bool,
    mut locate: impl FnMut(LineageRef) -> (Namespace, bool),
) -> (Vec<HiddenConclusion>, usize) {
    let mut located: HashMap<VersionId, (Namespace, bool)> = HashMap::new();
    let mut place = |reference: LineageRef| -> (Namespace, bool) {
        located
            .entry(reference.version)
            .or_insert_with(|| locate(reference))
            .clone()
    };

    let by_derived: HashMap<VersionId, &LineageRecord> = records
        .iter()
        .map(|record| (record.derived.version, record))
        .collect();
    let ordered: BTreeSet<VersionId> = by_derived.keys().copied().collect();

    let mut conclusions = Vec::new();
    let mut checked = 0;
    for version in ordered {
        let Some(record) = by_derived.get(&version) else {
            continue;
        };
        if !in_force(record.derived) {
            continue;
        }
        let (namespace, visible) = place(record.derived);
        if !visible {
            continue;
        }
        checked += 1;

        let mut hidden = Vec::new();
        let mut visible_premises = 0;
        let mut seen: HashSet<VersionId> = HashSet::from([version]);
        let mut queue: VecDeque<(LineageRef, usize)> = VecDeque::new();
        for source in &record.sources {
            if seen.insert(source.version) {
                queue.push_back((*source, 1));
            }
        }
        while let Some((reference, depth)) = queue.pop_front() {
            let (premise_namespace, premise_visible) = place(reference);
            if premise_visible {
                visible_premises += 1;
            } else {
                hidden.push(HiddenPremise {
                    source: reference,
                    namespace: premise_namespace,
                    depth,
                });
            }
            for source in by_derived
                .get(&reference.version)
                .map(|r| r.sources.as_slice())
                .unwrap_or_default()
            {
                if seen.insert(source.version) {
                    queue.push_back((*source, depth + 1));
                }
            }
        }
        if hidden.is_empty() {
            continue;
        }
        hidden.sort_by_key(|p| (p.depth, p.source.version));
        conclusions.push(HiddenConclusion {
            conclusion: record.derived,
            namespace,
            recorded_at: record.recorded_at,
            hidden,
            visible_premises,
        });
    }
    (conclusions, checked)
}

impl AletheiaDB {
    /// Audit every live conclusion `query.scope` can see for upstream facts it
    /// cannot (see the [module docs](self) for the rule).
    ///
    /// # Errors
    ///
    /// - `INVALID_ARGUMENT` on `limit` when it is `0` or above
    ///   [`MAX_HIDDEN_PREMISE_LIMIT`].
    /// - `NOT_FOUND` when the scope names an unregistered namespace, and
    ///   `INVALID_ARGUMENT` for an empty scope list (as every scoped read).
    pub fn hidden_premises(&self, query: &HiddenPremiseQuery) -> Result<HiddenPremiseReport> {
        if query.limit == 0 || query.limit > MAX_HIDDEN_PREMISE_LIMIT {
            return Err(invalid_argument(
                "limit",
                format!(
                    "must be between 1 and {MAX_HIDDEN_PREMISE_LIMIT}, got {}",
                    query.limit
                ),
            ));
        }
        self.validate_scope(&query.scope)?;
        let scope = query.scope.resolve();

        let records = self.lineage.records();
        let (all, conclusions_checked) = {
            let historical = self.historical.read();
            find_hidden_premises(
                &records,
                |reference| self.premise_problem(&historical, reference).is_none(),
                |reference| locate_in_scope(&historical, reference, &scope),
            )
        };

        let mut remaining = all
            .into_iter()
            .filter(|c| query.after.is_none_or(|after| c.conclusion.version > after))
            .peekable();
        let conclusions: Vec<HiddenConclusion> = remaining.by_ref().take(query.limit).collect();
        let next_cursor = if remaining.peek().is_some() {
            conclusions.last().map(|c| c.conclusion.version)
        } else {
            None
        };
        Ok(HiddenPremiseReport {
            conclusions,
            next_cursor,
            conclusions_checked,
        })
    }
}

/// The namespace of the entity behind `reference`, and whether `scope`
/// contains it.
fn locate_in_scope(
    historical: &HistoricalStorage,
    reference: LineageRef,
    scope: &ResolvedScope,
) -> (Namespace, bool) {
    let id = namespace_id_of(historical, reference);
    let visible = scope.contains_by(|member| member == id);
    let namespace = resolve_namespace_id(id).unwrap_or_else(Namespace::unresolved);
    (namespace, visible)
}

/// The interned namespace of the entity behind `reference`. The namespace is
/// immutable, so the pinned version answers; if no tier holds it, the entity's
/// head version does. Fails closed to the unresolved sentinel when neither is
/// available.
fn namespace_id_of(historical: &HistoricalStorage, reference: LineageRef) -> NamespaceId {
    let pinned = version_namespace_id(historical, reference.entity, reference.version);
    pinned.unwrap_or_else(|| entity_namespace_id(historical, reference.entity))
}

/// The interned namespace of `entity`, live or deleted, from its head version.
/// Fails closed to the unresolved sentinel, which no user scope contains.
pub(super) fn entity_namespace_id(historical: &HistoricalStorage, entity: EntityId) -> NamespaceId {
    let head = match entity {
        EntityId::Node(id) => historical.get_current_node_version(id),
        EntityId::Edge(id) => historical.get_current_edge_version(id),
    };
    head.and_then(|version| version_namespace_id(historical, entity, version))
        .unwrap_or_else(unresolved_namespace_id)
}

/// The interned namespace recorded with `version` of `entity`, or `None` if no
/// tier holds that version.
fn version_namespace_id(
    historical: &HistoricalStorage,
    entity: EntityId,
    version: VersionId,
) -> Option<NamespaceId> {
    match entity {
        EntityId::Node(_) => historical
            .node_version_any_tier(version)
            .map(|v| historical.node_version_namespace_id(&v)),
        EntityId::Edge(_) => historical
            .edge_version_any_tier(version)
            .map(|v| historical.edge_version_namespace_id(&v)),
    }
}

#[cfg(test)]
mod tests;
