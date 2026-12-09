//! Drift lineage: explain a drift alarm by the upstream facts that moved.
//!
//! A [drift alarm](super::drift_alarm) says *that* an entity's embedding moved
//! past a threshold and pins the two compared versions (`from_version`,
//! `to_version`). [Derivation lineage](crate::db::lineage) says which fact
//! versions each version was derived from. This module joins them: it diffs
//! the upstream lineage closures of the two compared versions and names every
//! upstream fact that was revised, added or dropped between them, with its hop
//! depth. "The summary changed meaning because it was regenerated from
//! `design-doc@v2` (it cited `@v1` before), one hop up."
//!
//! # Rule
//!
//! Let `P` be the upstream closure of `from_version` and `N` the upstream
//! closure of `to_version`, both under the caller's [`LineageQueryOptions`].
//! Group each closure by entity; `P(e)` and `N(e)` are the version sets of
//! entity `e` reached on each side.
//!
//! - [`DriftCauseKind::Revised`]: both non-empty and different.
//! - [`DriftCauseKind::Added`]: only `N(e)` non-empty.
//! - [`DriftCauseKind::Dropped`]: only `P(e)` non-empty.
//! - equal non-empty sets are unchanged and only counted.
//!
//! A cause's `depth` is its minimum hop depth on the `N` side (`P` side for
//! `Dropped`). Causes are ordered by `(depth, entity)`, nearest first.
//!
//! Read-only: two lineage closures and one node read; no lock beyond what
//! those public reads take, no write, no on-disk state. Compiled only with
//! `semantic-temporal`, like drift alarms.
//!
//! Plan: `docs/plans/2026-12-09-drift-lineage.md`.

use std::collections::BTreeMap;

use crate::AletheiaDB;
use crate::core::error::Result;
use crate::core::id::{EntityId, NodeId, VersionId};
use crate::core::lineage::{LineageQueryOptions, LineageRef};
use crate::db::lineage::{FactStatus, LineageView, LineageViewEntry};

use super::drift_alarm::{DRIFT_ALARM_LABEL, alarm_from_node, invalid_argument, not_found};

/// How an upstream fact differs between the two compared versions' lineage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DriftCauseKind {
    /// Reached from both versions, at different versions of the fact: the
    /// drifted version was re-derived from a revised source.
    Revised,
    /// Reached only from the drifted (`to_version`) side: a new source.
    Added,
    /// Reached only from the past (`from_version`) side: a source no longer
    /// cited.
    Dropped,
}

impl DriftCauseKind {
    /// Lowercase token for JSON / display surfaces.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Revised => "revised",
            Self::Added => "added",
            Self::Dropped => "dropped",
        }
    }
}

/// One upstream fact whose lineage changed between the compared versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftCause {
    /// The upstream fact (node or edge).
    pub entity: EntityId,
    /// How it changed.
    pub kind: DriftCauseKind,
    /// Versions of `entity` reached from `from_version`, ascending.
    pub before_versions: Vec<VersionId>,
    /// Versions of `entity` reached from `to_version`, ascending.
    pub after_versions: Vec<VersionId>,
    /// Minimum hop depth from the drifted entity (`1` = cited directly). Taken
    /// from the `to_version` side, or the `from_version` side for `Dropped`.
    pub depth: usize,
    /// Current-state status of the entry at `depth` (the newest version when
    /// several share that depth).
    pub status: FactStatus,
}

/// Result of [`compare_lineage`]: the changed upstream facts and how many
/// upstream facts were reached unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LineageComparison {
    /// Changed upstream facts, ordered by `(depth, entity)`.
    pub causes: Vec<DriftCause>,
    /// Upstream facts reached at the same version set from both sides.
    pub unchanged_sources: usize,
}

/// Why a drift alarm's entity moved, in terms of its derivation lineage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftExplanation {
    /// The explained alarm.
    pub alarm_id: NodeId,
    /// The drifted entity.
    pub entity: NodeId,
    /// The alarm's past endpoint version.
    pub from_version: Option<VersionId>,
    /// The alarm's drifted endpoint version.
    pub to_version: Option<VersionId>,
    /// Whether `from_version` has a direct lineage record.
    pub past_declares_lineage: bool,
    /// Whether `to_version` has a direct lineage record. `false` with
    /// `past_declares_lineage` means the drifted version was written without
    /// lineage, so every past source shows as `Dropped`.
    pub now_declares_lineage: bool,
    /// Changed upstream facts, nearest first.
    pub causes: Vec<DriftCause>,
    /// Upstream facts reached unchanged from both versions.
    pub unchanged_sources: usize,
    /// `true` if either closure stopped at the depth or entry bound.
    pub has_more: bool,
}

/// Per-entity summary of one closure side: sorted versions and the entry with
/// the smallest depth (newest version on a tie).
struct Side {
    versions: Vec<VersionId>,
    nearest: (usize, VersionId, FactStatus),
}

fn group(entries: &[LineageViewEntry]) -> BTreeMap<EntityId, Side> {
    let mut out: BTreeMap<EntityId, Side> = BTreeMap::new();
    for e in entries {
        let candidate = (e.depth, e.reference.version, e.status);
        let side = out.entry(e.reference.entity).or_insert_with(|| Side {
            versions: Vec::new(),
            nearest: candidate,
        });
        if !side.versions.contains(&e.reference.version) {
            side.versions.push(e.reference.version);
        }
        let (depth, version, _) = side.nearest;
        if e.depth < depth || (e.depth == depth && e.reference.version > version) {
            side.nearest = candidate;
        }
    }
    for side in out.values_mut() {
        side.versions.sort_unstable();
    }
    out
}

/// Diff two upstream closures entity by entity (the pure core of
/// [`AletheiaDB::explain_drift_alarm`]). `past` is the closure of the older
/// compared version, `now` that of the drifted one.
#[must_use]
pub fn compare_lineage(past: &[LineageViewEntry], now: &[LineageViewEntry]) -> LineageComparison {
    let mut past = group(past);
    let now = group(now);
    let mut out = LineageComparison::default();

    for (entity, after) in now {
        let (kind, before_versions) = match past.remove(&entity) {
            Some(before) if before.versions == after.versions => {
                out.unchanged_sources += 1;
                continue;
            }
            Some(before) => (DriftCauseKind::Revised, before.versions),
            None => (DriftCauseKind::Added, Vec::new()),
        };
        let (depth, _, status) = after.nearest;
        out.causes.push(DriftCause {
            entity,
            kind,
            before_versions,
            after_versions: after.versions,
            depth,
            status,
        });
    }
    for (entity, before) in past {
        let (depth, _, status) = before.nearest;
        out.causes.push(DriftCause {
            entity,
            kind: DriftCauseKind::Dropped,
            before_versions: before.versions,
            after_versions: Vec::new(),
            depth,
            status,
        });
    }
    out.causes.sort_by_key(|c| (c.depth, c.entity));
    out
}

impl AletheiaDB {
    /// Explain a per-entity drift alarm by the upstream facts whose lineage
    /// changed between its two compared versions.
    ///
    /// `options` bounds both upstream closures (depth, entry limit, `AS OF`).
    ///
    /// # Errors
    ///
    /// - `NOT_FOUND` if `alarm_id` is not a drift-alarm node.
    /// - `INVALID_ARGUMENT` (`alarm_id`) for a label-centroid alarm, which has
    ///   no single entity whose versions could be compared.
    pub fn explain_drift_alarm(
        &self,
        alarm_id: NodeId,
        options: LineageQueryOptions,
    ) -> Result<DriftExplanation> {
        let missing = || not_found(format!("drift alarm {}", alarm_id.as_u64()));
        if !self
            .scan_nodes_by_label(DRIFT_ALARM_LABEL)
            .any(|n| n == alarm_id)
        {
            return Err(missing());
        }
        let node = self.get_node(alarm_id)?;
        let alarm = alarm_from_node(alarm_id, &node.properties).ok_or_else(missing)?;
        let entity = alarm.entity.ok_or_else(|| {
            invalid_argument(
                "alarm_id",
                "a label-centroid alarm has no single entity; explain a per-entity alarm",
            )
        })?;

        let past = self.version_closure(entity, alarm.from_version, options);
        let now = self.version_closure(entity, alarm.to_version, options);
        let comparison = compare_lineage(
            past.as_ref().map_or(&[][..], |v| &v.entries),
            now.as_ref().map_or(&[][..], |v| &v.entries),
        );
        let declares = |v: Option<VersionId>| v.is_some_and(|v| self.lineage_record(v).is_some());

        Ok(DriftExplanation {
            alarm_id,
            entity,
            from_version: alarm.from_version,
            to_version: alarm.to_version,
            past_declares_lineage: declares(alarm.from_version),
            now_declares_lineage: declares(alarm.to_version),
            causes: comparison.causes,
            unchanged_sources: comparison.unchanged_sources,
            has_more: past.is_some_and(|v| v.has_more) || now.is_some_and(|v| v.has_more),
        })
    }

    fn version_closure(
        &self,
        entity: NodeId,
        version: Option<VersionId>,
        options: LineageQueryOptions,
    ) -> Option<LineageView> {
        version.map(|v| self.upstream_lineage(LineageRef::new(entity, v), options))
    }
}

#[cfg(test)]
mod tests;
