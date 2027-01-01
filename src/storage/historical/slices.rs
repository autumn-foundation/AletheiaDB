//! Valid-time slice bookkeeping for updates (append-only supersession).
//!
//! # The problem
//!
//! The version chain records supersession on the **transaction-time** axis: an
//! update closes the previous version's transaction interval at the commit
//! timestamp. Issue #3504 deliberately stopped closing the previous version's
//! *valid* interval in place, because shrinking it would retroactively change
//! what earlier transaction-time snapshots observe.
//!
//! Closing only the transaction interval, however, loses the current belief
//! about the valid-time prefix the update did *not* touch. After
//! `create(valid_from = t1)` then `update(valid_from = t2)`, an as-of read at
//! `(valid = mid, tx = now)` with `t1 <= mid < t2` found no version at all.
//!
//! # The model
//!
//! The superseded version's full belief is an L-shaped region of the
//! bi-temporal plane:
//!
//! ```text
//!   tx [c1, c2) x valid [t1, inf)   -- what we believed before the update
//!   tx [c2, inf) x valid [t1, t2)   -- what we still believe after it
//! ```
//!
//! A version is one rectangle, so the update keeps the original version as-is
//! (transaction-closed at `c2`, valid interval untouched — #3504 holds) and
//! appends a **carry-forward** version with the predecessor's properties over
//! `[t1, t2)` recorded at `c2`. The *still-recorded* (transaction-open)
//! versions of a live entity — its **slices** — then partition valid time,
//! non-overlapping and gap-free, so every as-of valid-time read at the current
//! transaction time resolves to exactly one version.
//!
//! An update with `valid_from = t`:
//!
//! 1. finds the slice `P` whose valid interval contains `t`;
//! 2. transaction-closes `P` and, when `P` starts before `t`, appends the
//!    carry-forward `[P.start, t)`; when `P` starts exactly at `t` the update is
//!    a degenerate replacement and no carry-forward is needed;
//! 3. appends the new version over `[t, P.end)` — open-ended for an ordinary
//!    update, closed for a **backfill** landing before later slices, so the
//!    successor slices are never corrupted;
//! 4. after a backfill, re-asserts the open-ended head slice (transaction-close
//!    it, append an identical copy) so the head of the chain is always the
//!    entity's current-state version.
//!
//! Carry-forward and re-assertion versions are **structural**: their ids carry
//! the [`STRUCTURAL_VERSION_TAG`](crate::core::id::STRUCTURAL_VERSION_TAG) bit,
//! which survives every persistence format, so the pull changefeed can skip
//! them. A delete transaction-closes *every* slice so a deleted entity remains
//! absent at every valid time as of the deletion, exactly as before.

use super::{FastHashMap, HistoricalStorage, Result, StorageError};
use crate::core::history::VersionInfo;
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::interning::InternedString;
use crate::core::property::PropertyMap;
use crate::core::provenance::Provenance;
use crate::core::temporal::{BiTemporalInterval, Timestamp};
use std::sync::Arc;

/// `true` if `temporal` is a still-recorded slice of current belief: its
/// transaction interval is open and its valid interval is non-empty.
#[inline]
pub(crate) fn is_open_slice(temporal: &BiTemporalInterval) -> bool {
    temporal.is_currently_recorded() && temporal.valid_time().start() < temporal.valid_time().end()
}

/// Resolve `version` to the write it restates (see
/// [`HistoricalStorage::node_fact_version`]). `lookup(v)` gives the valid
/// start and `prev_version` of `v`, or `None` if `v` is not available.
///
/// Every structural version copies a version with the same valid start (a
/// carry-forward copies the slice it shortens, a re-assertion copies the
/// head), and that version is earlier on the chain, so the walk back ends at
/// the newest such write.
pub(crate) fn fact_version(
    version: VersionId,
    lookup: impl Fn(VersionId) -> Option<(Timestamp, Option<VersionId>)>,
) -> Option<VersionId> {
    if !version.is_structural() {
        return Some(version);
    }
    let (start, mut cursor) = lookup(version)?;
    while let Some(candidate) = cursor {
        let (candidate_start, prev) = lookup(candidate)?;
        if !candidate.is_structural() && candidate_start == start {
            return Some(candidate);
        }
        cursor = prev;
    }
    None
}

/// How an update with a given `valid_from` supersedes an entity's slices.
///
/// Computed read-only by [`HistoricalStorage::plan_node_update`] /
/// [`HistoricalStorage::plan_edge_update`] and executed by
/// [`HistoricalStorage::apply_node_update`] / [`HistoricalStorage::apply_edge_update`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct UpdatePlan {
    /// The slice whose valid interval contains the new `valid_from`; it is
    /// transaction-closed by the update.
    pub predecessor: Option<VersionId>,
    /// Start of the carry-forward slice `[carry_from, valid_from)`, when the
    /// predecessor starts strictly before `valid_from`.
    pub carry_from: Option<Timestamp>,
    /// Valid-time end of the new version; `None` means open-ended.
    pub new_valid_to: Option<Timestamp>,
    /// The open-ended head slice to re-assert after a backfill.
    pub reassert: Option<VersionId>,
}

#[cfg(test)]
impl UpdatePlan {
    /// Number of structural version ids executing this plan consumes.
    #[inline]
    pub(crate) fn structural_ids_needed(&self) -> usize {
        usize::from(self.carry_from.is_some()) + usize::from(self.reassert.is_some())
    }
}

/// What [`HistoricalStorage::apply_node_update`] /
/// [`HistoricalStorage::apply_edge_update`] appended.
#[derive(Debug, Clone, Default)]
pub(crate) struct AppliedUpdate {
    /// Every appended version, in chain order, with its bi-temporal interval
    /// (for temporal-index insertion by the caller).
    pub appended: Vec<(VersionId, BiTemporalInterval)>,
    /// When the head was re-asserted (backfill), the re-assertion version, its
    /// label and properties: current storage must point at it, because the
    /// entity's current state did not change.
    pub reasserted: Option<(VersionId, InternedString, PropertyMap)>,
}

/// Resolve an interned label for display (mirrors the history builders).
fn resolve_label(label: InternedString) -> String {
    crate::core::interning::GLOBAL_INTERNER
        .resolve_with(label, |s| s.to_string())
        .unwrap_or_else(|| label.to_string())
}

/// Plan an update from the head and the other still-recorded slices.
pub(crate) fn plan_update(
    head: Option<(VersionId, BiTemporalInterval)>,
    other_slices: impl Iterator<Item = (VersionId, BiTemporalInterval)>,
    valid_from: Timestamp,
) -> UpdatePlan {
    // Fast path (every ordinary update): the open-ended head contains
    // `valid_from`, so no other slice needs to be inspected.
    let head_slice = head.filter(|(_, t)| is_open_slice(t));
    let mut predecessor = head_slice.filter(|(_, t)| t.valid_time().contains(valid_from));
    let mut next_start: Option<Timestamp> = None;

    if predecessor.is_none() {
        for (id, temporal) in head_slice.into_iter().chain(other_slices) {
            if !is_open_slice(&temporal) {
                continue;
            }
            let valid = temporal.valid_time();
            if valid.contains(valid_from) {
                predecessor = Some((id, temporal));
                break;
            }
            if valid.start() > valid_from {
                next_start = Some(next_start.map_or(valid.start(), |n| n.min(valid.start())));
            }
        }
    }

    let new_valid_to = match predecessor {
        Some((_, t)) if !t.valid_time().is_current() => Some(t.valid_time().end()),
        Some(_) => None,
        None => next_start,
    };
    let carry_from = predecessor
        .map(|(_, t)| t.valid_time().start())
        .filter(|start| *start < valid_from);
    let reassert = match (new_valid_to, head_slice) {
        (Some(_), Some((head_id, head_t)))
            if head_t.valid_time().is_current() && predecessor.map(|p| p.0) != Some(head_id) =>
        {
            Some(head_id)
        }
        _ => None,
    };

    UpdatePlan {
        predecessor: predecessor.map(|(id, _)| id),
        carry_from,
        new_valid_to,
        reassert,
    }
}

/// Resolve the structural id for a plan step, failing loudly if the caller
/// did not supply one.
fn require_id(id: Option<VersionId>, what: &str) -> Result<VersionId> {
    id.ok_or_else(|| {
        StorageError::InconsistentState {
            reason: format!("update plan requires a {what} version id but none was supplied"),
        }
        .into()
    })
}

/// Remove `version_id` from `entity`'s open-slice list.
fn untrack<K: std::hash::Hash + Eq + Copy>(
    map: &mut FastHashMap<K, Vec<VersionId>>,
    entity: K,
    version_id: VersionId,
) {
    if let Some(slices) = map.get_mut(&entity) {
        slices.retain(|v| *v != version_id);
        if slices.is_empty() {
            map.remove(&entity);
        }
    }
}

impl HistoricalStorage {
    // --- Open-slice index maintenance --------------------------------------

    /// Track `version_id` as a non-head open slice of `node_id` if it is one.
    pub(super) fn track_node_slice_if_open(&mut self, node_id: NodeId, version_id: VersionId) {
        if self
            .node_versions
            .get(&version_id)
            .is_some_and(|v| is_open_slice(&v.temporal))
        {
            let slices = self.node_open_slices.entry(node_id).or_default();
            if !slices.contains(&version_id) {
                slices.push(version_id);
            }
        }
    }

    /// Track `version_id` as a non-head open slice of `edge_id` if it is one.
    pub(super) fn track_edge_slice_if_open(&mut self, edge_id: EdgeId, version_id: VersionId) {
        if self
            .edge_versions
            .get(&version_id)
            .is_some_and(|v| is_open_slice(&v.temporal))
        {
            let slices = self.edge_open_slices.entry(edge_id).or_default();
            if !slices.contains(&version_id) {
                slices.push(version_id);
            }
        }
    }

    /// Stop tracking `version_id` as an open slice of `node_id`.
    pub(super) fn untrack_node_slice(&mut self, node_id: NodeId, version_id: VersionId) {
        untrack(&mut self.node_open_slices, node_id, version_id);
    }

    /// Stop tracking `version_id` as an open slice of `edge_id`.
    pub(super) fn untrack_edge_slice(&mut self, edge_id: EdgeId, version_id: VersionId) {
        untrack(&mut self.edge_open_slices, edge_id, version_id);
    }

    /// Rebuild the open-slice indexes from the hot version maps (after a
    /// restore). A slice is any still-recorded, non-empty-valid version that is
    /// not its entity's head.
    pub(super) fn rebuild_open_slices(&mut self) {
        self.node_open_slices.clear();
        for (vid, v) in self.node_versions.iter() {
            if is_open_slice(&v.temporal) && self.node_version_heads.get(&v.node_id) != Some(vid) {
                self.node_open_slices
                    .entry(v.node_id)
                    .or_default()
                    .push(*vid);
            }
        }
        self.edge_open_slices.clear();
        for (vid, v) in self.edge_versions.iter() {
            if is_open_slice(&v.temporal) && self.edge_version_heads.get(&v.edge_id) != Some(vid) {
                self.edge_open_slices
                    .entry(v.edge_id)
                    .or_default()
                    .push(*vid);
            }
        }
    }

    /// The still-recorded valid-time slices of a node that are not its head.
    pub(crate) fn node_open_slices(&self, node_id: NodeId) -> &[VersionId] {
        self.node_open_slices
            .get(&node_id)
            .map_or(&[][..], Vec::as_slice)
    }

    /// The still-recorded valid-time slices of an edge that are not its head.
    pub(crate) fn edge_open_slices(&self, edge_id: EdgeId) -> &[VersionId] {
        self.edge_open_slices
            .get(&edge_id)
            .map_or(&[][..], Vec::as_slice)
    }

    /// Hot versions of a node that count against the per-entity cap: every
    /// version except structural ones.
    pub(super) fn node_logical_version_count(&self, node_id: NodeId) -> usize {
        let all = self.node_version_counts.get(&node_id).copied().unwrap_or(0);
        let structural = self
            .node_structural_counts
            .get(&node_id)
            .copied()
            .unwrap_or(0);
        all.saturating_sub(structural)
    }

    /// Capacity hint for collecting a node's version chain: the number of
    /// hot versions recorded for it (structural ones included). Only sizes an
    /// allocation, so a stale value costs a regrow, never correctness.
    pub(super) fn node_chain_len_hint(&self, node_id: NodeId) -> usize {
        self.node_version_counts.get(&node_id).copied().unwrap_or(0)
    }

    /// Edge counterpart of [`node_logical_version_count`](Self::node_logical_version_count).
    pub(super) fn edge_logical_version_count(&self, edge_id: EdgeId) -> usize {
        let all = self.edge_version_counts.get(&edge_id).copied().unwrap_or(0);
        let structural = self
            .edge_structural_counts
            .get(&edge_id)
            .copied()
            .unwrap_or(0);
        all.saturating_sub(structural)
    }

    // --- Fact versions -----------------------------------------------------

    /// The write whose fact a node version carries (Issue #4043).
    ///
    /// An ordinary version is its own write and is returned as is. A
    /// structural version (a carry-forward or a re-assertion) restates an
    /// earlier write over the same valid start; this returns that write, the
    /// newest one on the chain before it with the same valid start. That is
    /// the id history lists and the one to cite in derivation lineage.
    ///
    /// `None` when a structural version's write cannot be found or read.
    pub fn node_fact_version(&self, version_id: VersionId) -> Option<VersionId> {
        fact_version(version_id, |id| {
            self.node_version_any_tier(id)
                .map(|v| (v.temporal.valid_time().start(), v.prev_version))
        })
    }

    /// Edge counterpart of [`node_fact_version`](Self::node_fact_version).
    pub fn edge_fact_version(&self, version_id: VersionId) -> Option<VersionId> {
        fact_version(version_id, |id| {
            self.edge_version_any_tier(id)
                .map(|v| (v.temporal.valid_time().start(), v.prev_version))
        })
    }

    // --- Current-belief view -----------------------------------------------

    /// The node's current belief over valid time: every still-recorded slice
    /// (the head plus carry-forwards), sorted by valid start. For a live node
    /// the slices partition `[creation, inf)` with no gaps or overlaps.
    ///
    /// `version_number` is the 1-based position in this list (not a history
    /// number). Structural slices are included — they are exactly what records
    /// an earlier write's content over a now-bounded valid interval.
    pub fn get_node_valid_time_slices(&self, node_id: NodeId) -> Result<Vec<VersionInfo>> {
        self.node_slices(node_id, false)
    }

    /// Only the structural slices of [`get_node_valid_time_slices`](Self::get_node_valid_time_slices).
    /// Skips the property rebuild of every other slice (history export).
    #[cfg(feature = "parquet")]
    pub(crate) fn get_node_structural_slices(&self, node_id: NodeId) -> Result<Vec<VersionInfo>> {
        self.node_slices(node_id, true)
    }

    fn node_slices(&self, node_id: NodeId, structural_only: bool) -> Result<Vec<VersionInfo>> {
        let mut ids: Vec<VersionId> = self.node_open_slices(node_id).to_vec();
        ids.extend(self.node_version_heads.get(&node_id).copied());
        let mut slices = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(v) = self.find_node_version_any_tier(id)?
                && is_open_slice(&v.temporal)
            {
                slices.push((id, v));
            }
        }
        slices.sort_by_key(|(_, v)| v.temporal.valid_time().start());
        slices
            .into_iter()
            .enumerate()
            .filter(|(_, (id, _))| !structural_only || id.is_structural())
            .map(|(i, (id, v))| {
                Ok(VersionInfo {
                    version_number: (i + 1) as u64,
                    version_id: id,
                    temporal: v.temporal,
                    properties: self.reconstruct_node_properties(id)?,
                    label: resolve_label(v.label),
                    provenance: v.provenance.as_deref().cloned(),
                })
            })
            .collect()
    }

    /// Edge counterpart of [`get_node_valid_time_slices`](Self::get_node_valid_time_slices).
    pub fn get_edge_valid_time_slices(&self, edge_id: EdgeId) -> Result<Vec<VersionInfo>> {
        self.edge_slices(edge_id, false)
    }

    /// Only the structural slices of [`get_edge_valid_time_slices`](Self::get_edge_valid_time_slices).
    /// Skips the property rebuild of every other slice (history export).
    #[cfg(feature = "parquet")]
    pub(crate) fn get_edge_structural_slices(&self, edge_id: EdgeId) -> Result<Vec<VersionInfo>> {
        self.edge_slices(edge_id, true)
    }

    fn edge_slices(&self, edge_id: EdgeId, structural_only: bool) -> Result<Vec<VersionInfo>> {
        let mut ids: Vec<VersionId> = self.edge_open_slices(edge_id).to_vec();
        ids.extend(self.edge_version_heads.get(&edge_id).copied());
        let mut slices = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(v) = self.find_edge_version_any_tier(id)?
                && is_open_slice(&v.temporal)
            {
                slices.push((id, v));
            }
        }
        slices.sort_by_key(|(_, v)| v.temporal.valid_time().start());
        slices
            .into_iter()
            .enumerate()
            .filter(|(_, (id, _))| !structural_only || id.is_structural())
            .map(|(i, (id, v))| {
                Ok(VersionInfo {
                    version_number: (i + 1) as u64,
                    version_id: id,
                    temporal: v.temporal,
                    properties: self.reconstruct_edge_properties(id)?,
                    label: resolve_label(v.label),
                    provenance: v.provenance.as_deref().cloned(),
                })
            })
            .collect()
    }

    // --- Planning ----------------------------------------------------------

    /// Plan how an update of `node_id` with `valid_from` supersedes its slices.
    /// Read-only; see the module docs for the model.
    ///
    /// # Errors
    ///
    /// Returns the error of a cold read. Only a backfill reads slices.
    pub(crate) fn plan_node_update(
        &self,
        node_id: NodeId,
        valid_from: Timestamp,
    ) -> Result<UpdatePlan> {
        let head = self
            .node_version_heads
            .get(&node_id)
            .and_then(|id| self.node_versions.get(id).map(|v| (*id, v.temporal)));
        let mut others = Vec::new();
        if !head.is_some_and(|(_, t)| is_open_slice(&t) && t.valid_time().contains(valid_from)) {
            for id in self.node_open_slices(node_id) {
                let version = self.get_node_version_any_tier(*id)?;
                others.push((*id, version.temporal));
            }
        }
        Ok(plan_update(head, others.into_iter(), valid_from))
    }

    /// Plan how an update of `edge_id` with `valid_from` supersedes its slices.
    ///
    /// # Errors
    ///
    /// Returns the error of a cold read. Only a backfill reads slices.
    pub(crate) fn plan_edge_update(
        &self,
        edge_id: EdgeId,
        valid_from: Timestamp,
    ) -> Result<UpdatePlan> {
        let head = self
            .edge_version_heads
            .get(&edge_id)
            .and_then(|id| self.edge_versions.get(id).map(|v| (*id, v.temporal)));
        let mut others = Vec::new();
        if !head.is_some_and(|(_, t)| is_open_slice(&t) && t.valid_time().contains(valid_from)) {
            for id in self.edge_open_slices(edge_id) {
                let version = self.get_edge_version_any_tier(*id)?;
                others.push((*id, version.temporal));
            }
        }
        Ok(plan_update(head, others.into_iter(), valid_from))
    }

    // --- Execution ---------------------------------------------------------

    /// Reject the whole update up front if appending `needed` logical versions
    /// would exceed the per-entity cap, so a failure never leaves a
    /// half-applied update (the predecessor closed but the new version missing).
    fn check_update_capacity(&self, resource: String, count: usize, needed: usize) -> Result<()> {
        let limit = self.retention_policy.max_versions_per_entity;
        if count.saturating_add(needed) > limit {
            return Err(StorageError::CapacityExceeded {
                resource,
                current: count,
                limit,
            }
            .into());
        }
        Ok(())
    }

    /// Execute an [`UpdatePlan`] for a node: transaction-close the superseded
    /// slice(s), then append the carry-forward, the new version, and (after a
    /// backfill) the head re-assertion, in that chain order.
    ///
    /// `carry_id` / `reassert_id` must be supplied (structural ids) exactly when
    /// the plan needs them. Every append is recorded at `commit`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_node_update(
        &mut self,
        node_id: NodeId,
        plan: &UpdatePlan,
        valid_from: Timestamp,
        commit: Timestamp,
        version_id: VersionId,
        label: InternedString,
        properties: PropertyMap,
        provenance: Option<Arc<Provenance>>,
        carry_id: Option<VersionId>,
        reassert_id: Option<VersionId>,
    ) -> Result<AppliedUpdate> {
        // Only the logical write counts against the cap (structural versions
        // are exempt); checked before any mutation so a rejection never leaves
        // a half-applied update.
        let count = self.node_logical_version_count(node_id);
        self.check_update_capacity(format!("node {node_id} versions"), count, 1)?;
        for id in [Some(version_id), carry_id, reassert_id]
            .into_iter()
            .flatten()
        {
            self.ensure_node_version_id_unused(id)?;
        }

        // Gather the structural payloads before mutating anything.
        let carry = match (plan.predecessor, plan.carry_from) {
            (Some(pred), Some(from)) => {
                let v = self.get_node_version_any_tier(pred)?;
                let (pred_label, pred_prov) = (v.label, v.provenance.clone());
                let props = self.reconstruct_node_properties(pred)?;
                Some((
                    require_id(carry_id, "carry-forward")?,
                    from,
                    pred_label,
                    props,
                    pred_prov,
                ))
            }
            _ => None,
        };
        let reassert = match plan.reassert {
            Some(head) => {
                let v = self
                    .node_versions
                    .get(&head)
                    .ok_or(StorageError::VersionNotFound(head))?;
                let (h_label, h_prov, h_start) = (
                    v.label,
                    v.provenance.clone(),
                    v.temporal.valid_time().start(),
                );
                let props = self.reconstruct_node_properties(head)?;
                Some((
                    require_id(reassert_id, "re-assertion")?,
                    h_start,
                    h_label,
                    props,
                    h_prov,
                ))
            }
            None => None,
        };

        // Transaction-close the superseded slice(s). With no predecessor slice
        // the head (if still recorded) is superseded exactly as before.
        let head = self.node_version_heads.get(&node_id).copied();
        let mut to_close: Vec<VersionId> = Vec::with_capacity(2);
        to_close.extend(plan.predecessor);
        to_close.extend(plan.reassert);
        if plan.predecessor.is_none() && plan.reassert.is_none() {
            to_close.extend(head);
        }
        for vid in to_close {
            if self
                .find_node_version_any_tier(vid)?
                .is_some_and(|v| v.temporal.is_currently_recorded())
            {
                self.close_node_version_transaction_time(vid, commit)?;
            }
        }

        let mut applied = AppliedUpdate::default();
        if let Some((id, from, c_label, props, prov)) = carry {
            let temporal =
                BiTemporalInterval::with_valid_time(from, commit).close_valid_time(valid_from)?;
            self.add_node_version_with_interval(node_id, id, temporal, c_label, props, prov)?;
            applied.appended.push((id, temporal));
        }

        let mut temporal = BiTemporalInterval::with_valid_time(valid_from, commit);
        if let Some(end) = plan.new_valid_to {
            temporal = temporal.close_valid_time(end)?;
        }
        self.add_node_version_with_interval(
            node_id, version_id, temporal, label, properties, provenance,
        )?;
        applied.appended.push((version_id, temporal));

        if let Some((id, from, h_label, props, prov)) = reassert {
            let temporal = BiTemporalInterval::with_valid_time(from, commit);
            self.add_node_version_with_interval(
                node_id,
                id,
                temporal,
                h_label,
                props.clone(),
                prov,
            )?;
            applied.appended.push((id, temporal));
            applied.reasserted = Some((id, h_label, props));
        }
        Ok(applied)
    }

    /// Edge counterpart of [`apply_node_update`](Self::apply_node_update).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_edge_update(
        &mut self,
        edge_id: EdgeId,
        plan: &UpdatePlan,
        valid_from: Timestamp,
        commit: Timestamp,
        version_id: VersionId,
        label: InternedString,
        source: NodeId,
        target: NodeId,
        properties: PropertyMap,
        provenance: Option<Arc<Provenance>>,
        carry_id: Option<VersionId>,
        reassert_id: Option<VersionId>,
    ) -> Result<AppliedUpdate> {
        // Only the logical write counts against the cap (structural versions
        // are exempt); checked before any mutation so a rejection never leaves
        // a half-applied update.
        let count = self.edge_logical_version_count(edge_id);
        self.check_update_capacity(format!("edge {edge_id} versions"), count, 1)?;
        for id in [Some(version_id), carry_id, reassert_id]
            .into_iter()
            .flatten()
        {
            self.ensure_edge_version_id_unused(id)?;
        }

        let carry = match (plan.predecessor, plan.carry_from) {
            (Some(pred), Some(from)) => {
                let v = self.get_edge_version_any_tier(pred)?;
                let (pred_label, pred_prov) = (v.label, v.provenance.clone());
                let props = self.reconstruct_edge_properties(pred)?;
                Some((
                    require_id(carry_id, "carry-forward")?,
                    from,
                    pred_label,
                    props,
                    pred_prov,
                ))
            }
            _ => None,
        };
        let reassert = match plan.reassert {
            Some(head) => {
                let v = self
                    .edge_versions
                    .get(&head)
                    .ok_or(StorageError::VersionNotFound(head))?;
                let (h_label, h_prov, h_start) = (
                    v.label,
                    v.provenance.clone(),
                    v.temporal.valid_time().start(),
                );
                let props = self.reconstruct_edge_properties(head)?;
                Some((
                    require_id(reassert_id, "re-assertion")?,
                    h_start,
                    h_label,
                    props,
                    h_prov,
                ))
            }
            None => None,
        };

        let head = self.edge_version_heads.get(&edge_id).copied();
        let mut to_close: Vec<VersionId> = Vec::with_capacity(2);
        to_close.extend(plan.predecessor);
        to_close.extend(plan.reassert);
        if plan.predecessor.is_none() && plan.reassert.is_none() {
            to_close.extend(head);
        }
        for vid in to_close {
            if self
                .find_edge_version_any_tier(vid)?
                .is_some_and(|v| v.temporal.is_currently_recorded())
            {
                self.close_edge_version_transaction_time(vid, commit)?;
            }
        }

        let mut applied = AppliedUpdate::default();
        if let Some((id, from, c_label, props, prov)) = carry {
            let temporal =
                BiTemporalInterval::with_valid_time(from, commit).close_valid_time(valid_from)?;
            self.add_edge_version_with_interval(
                edge_id, id, temporal, c_label, source, target, props, false, prov,
            )?;
            applied.appended.push((id, temporal));
        }

        let mut temporal = BiTemporalInterval::with_valid_time(valid_from, commit);
        if let Some(end) = plan.new_valid_to {
            temporal = temporal.close_valid_time(end)?;
        }
        self.add_edge_version_with_interval(
            edge_id, version_id, temporal, label, source, target, properties, false, provenance,
        )?;
        applied.appended.push((version_id, temporal));

        if let Some((id, from, h_label, props, prov)) = reassert {
            let temporal = BiTemporalInterval::with_valid_time(from, commit);
            self.add_edge_version_with_interval(
                edge_id,
                id,
                temporal,
                h_label,
                source,
                target,
                props.clone(),
                false,
                prov,
            )?;
            applied.appended.push((id, temporal));
            applied.reasserted = Some((id, h_label, props));
        }
        Ok(applied)
    }

    /// Transaction-close the head and every other still-recorded slice of a
    /// node at `commit` (delete: the entity is withdrawn at every valid time).
    pub(crate) fn close_all_node_slices(
        &mut self,
        node_id: NodeId,
        commit: Timestamp,
    ) -> Result<()> {
        let mut ids: Vec<VersionId> = self.node_open_slices(node_id).to_vec();
        ids.extend(self.node_version_heads.get(&node_id).copied());
        for vid in ids {
            if self
                .find_node_version_any_tier(vid)?
                .is_some_and(|v| v.temporal.is_currently_recorded())
            {
                self.close_node_version_transaction_time(vid, commit)?;
            }
        }
        Ok(())
    }

    /// Edge counterpart of [`close_all_node_slices`](Self::close_all_node_slices).
    pub(crate) fn close_all_edge_slices(
        &mut self,
        edge_id: EdgeId,
        commit: Timestamp,
    ) -> Result<()> {
        let mut ids: Vec<VersionId> = self.edge_open_slices(edge_id).to_vec();
        ids.extend(self.edge_version_heads.get(&edge_id).copied());
        for vid in ids {
            if self
                .find_edge_version_any_tier(vid)?
                .is_some_and(|v| v.temporal.is_currently_recorded())
            {
                self.close_edge_version_transaction_time(vid, commit)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
