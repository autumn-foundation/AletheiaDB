//! Version-chain helpers shared by nodes and edges (Issue #3927).
//!
//! The node and edge write paths and the recovery rebuild use these helpers.
//! Each helper operates on one entity kind's tables, so the node and the
//! edge paths keep the same rules.

use std::collections::hash_map::Entry;
use std::hash::Hash;
use std::sync::Arc;

use quick_cache::sync::Cache;

use crate::core::error::{Error, Result, StorageError};
use crate::core::id::VersionId;
use crate::core::property::PropertyMap;
use crate::core::temporal::{BiTemporalInterval, TIMESTAMP_MAX, Timestamp};
use crate::core::version::{EntityVersion, FastHashMap};

/// The position of a new version in its entity's chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChainSlot {
    /// The first version of the entity: an anchor with no link.
    First,
    /// An anchor linked to the previous head.
    Anchor(VersionId),
    /// A delta from the previous head.
    Delta(VersionId),
}

impl ChainSlot {
    /// Pick the slot for a new version.
    ///
    /// `since_anchor` is the cached count of versions after the last anchor
    /// (Issue #208). Returns the slot and the new count. Write the new count
    /// only after the version is built: a failed delta read must not change
    /// it.
    pub(super) const fn pick(
        prev: Option<VersionId>,
        since_anchor: usize,
        anchor_interval: usize,
    ) -> (Self, usize) {
        let Some(prev) = prev else {
            return (Self::First, 0);
        };
        let next = since_anchor + 1;
        if next >= anchor_interval {
            (Self::Anchor(prev), 0)
        } else {
            (Self::Delta(prev), next)
        }
    }

    /// The previous head, if any.
    pub(super) const fn prev(self) -> Option<VersionId> {
        match self {
            Self::First => None,
            Self::Anchor(prev) | Self::Delta(prev) => Some(prev),
        }
    }
}

/// Pick the chain slot for a new version of entity `id`.
///
/// Returns the slot and the new since-anchor count. The caller writes the
/// count after it builds the version.
///
/// # Errors
///
/// Returns `VersionNotFound` if `prev` is set but not in `versions`.
pub(super) fn pick_slot<K: Copy + Eq + Hash, V>(
    versions: &FastHashMap<VersionId, V>,
    since_anchor: &FastHashMap<K, usize>,
    id: K,
    prev: Option<VersionId>,
    anchor_interval: usize,
) -> Result<(ChainSlot, usize)> {
    let since = since_anchor.get(&id).copied().unwrap_or(0);
    let (slot, count) = ChainSlot::pick(prev, since, anchor_interval);
    if let Some(prev_id) = slot.prev()
        && !versions.contains_key(&prev_id)
    {
        return Err(StorageError::VersionNotFound(prev_id).into());
    }
    Ok((slot, count))
}

/// Refuse `version_id` if `versions` already holds it (Issue #4072).
///
/// A second version with one id would replace the first, which can belong to
/// another entity. Call this before the first change of a write: a later
/// refusal leaves the previous head closed.
///
/// This looks at the hot tier only. A version that moved to cold storage is
/// not in `versions`.
///
/// # Errors
///
/// Returns `InconsistentState` if `versions` holds `version_id`.
pub(super) fn ensure_unused<V>(
    versions: &FastHashMap<VersionId, V>,
    version_id: VersionId,
) -> Result<()> {
    if versions.contains_key(&version_id) {
        return Err(reused_version_id(version_id));
    }
    Ok(())
}

/// The error for a version id that is already in use.
#[cold]
fn reused_version_id(version_id: VersionId) -> Error {
    StorageError::InconsistentState {
        reason: format!("version id {version_id} is already in use by a stored version"),
    }
    .into()
}

/// Mutable views of one entity kind's version tables.
pub(super) struct ChainTables<'a, K, V> {
    pub(super) versions: &'a mut FastHashMap<VersionId, V>,
    pub(super) heads: &'a mut FastHashMap<K, VersionId>,
    pub(super) counts: &'a mut FastHashMap<K, usize>,
    pub(super) structural_counts: &'a mut FastHashMap<K, usize>,
    pub(super) anchor_count: &'a mut usize,
    pub(super) delta_count: &'a mut usize,
    pub(super) property_cache: &'a Cache<VersionId, Arc<PropertyMap>>,
    pub(super) anchor_cache: &'a Cache<VersionId, Arc<PropertyMap>>,
}

impl<K: Copy + Eq + Hash, V: EntityVersion> ChainTables<'_, K, V> {
    /// Store `version` as the head of entity `id`. Returns `true` if the
    /// version is an anchor.
    ///
    /// Caches the properties of every version (Issue #210), so the next delta
    /// does not reconstruct them. Anchors also go into the anchor cache.
    ///
    /// # Errors
    ///
    /// Same as [`insert`](Self::insert).
    pub(super) fn store(&mut self, id: K, version: V, properties: PropertyMap) -> Result<bool> {
        let version_id = version.version_id();
        let is_anchor = self.insert(id, version)?;
        let properties = Arc::new(properties);
        self.property_cache
            .insert(version_id, Arc::clone(&properties));
        if is_anchor {
            self.anchor_cache.insert(version_id, properties);
        }
        Ok(is_anchor)
    }

    /// Insert `version` as the head of entity `id`, with no property caching.
    /// Returns `true` if the version is an anchor.
    ///
    /// Updates the version counts and the stats counters (Issue #212).
    ///
    /// # Errors
    ///
    /// Returns `InconsistentState` if a version with this id is stored
    /// already. No table and no counter changes then.
    pub(super) fn insert(&mut self, id: K, version: V) -> Result<bool> {
        let version_id = version.version_id();
        let is_anchor = version.is_anchor();
        match self.versions.entry(version_id) {
            Entry::Occupied(_) => return Err(reused_version_id(version_id)),
            Entry::Vacant(slot) => {
                slot.insert(version);
            }
        }
        self.heads.insert(id, version_id);
        *self.counts.entry(id).or_insert(0) += 1;
        if version_id.is_structural() {
            *self.structural_counts.entry(id).or_insert(0) += 1;
        }
        if is_anchor {
            *self.anchor_count += 1;
        } else {
            *self.delta_count += 1;
        }
        Ok(is_anchor)
    }
}

/// Link the previous head `prev_id` to `new_id` and close its transaction
/// time at the start of `new_temporal`.
///
/// Returns the previous head's interval before and after the change, or
/// `None` if `prev_id` is not in `versions`.
///
/// The transaction time stays open if the previous head is not currently
/// recorded, or if the new start is not strictly later than its start.
///
/// The valid-time interval of the previous head stays open (#3504). The
/// version chain partitions transaction time: each write closes the prior
/// head's transaction time, so at most one version is visible at a
/// transaction-time point. If this closed the valid time too, a read with an
/// earlier snapshot would lose a version that it can still see (#3435,
/// #3437).
pub(super) fn supersede<V: EntityVersion>(
    versions: &mut FastHashMap<VersionId, V>,
    prev_id: VersionId,
    new_id: VersionId,
    new_temporal: &BiTemporalInterval,
) -> Result<Option<(BiTemporalInterval, BiTemporalInterval)>> {
    let Some(prev) = versions.get_mut(&prev_id) else {
        return Ok(None);
    };
    prev.set_next_version(Some(new_id));
    let old = *prev.temporal();
    let new_start = new_temporal.transaction_time().start();
    let mut closed = old;
    if old.is_currently_recorded() && new_start > old.transaction_time().start() {
        closed = old.close_transaction_time(new_start)?;
    }
    *prev.temporal_mut() = closed;
    Ok(Some((old, closed)))
}

/// Group the version ids in `versions` by entity.
pub(super) fn group_by_entity<K: Copy + Eq + Hash, V>(
    versions: &FastHashMap<VersionId, V>,
    entity_of: impl Fn(&V) -> K,
) -> FastHashMap<K, Vec<VersionId>> {
    let mut groups: FastHashMap<K, Vec<VersionId>> = FastHashMap::default();
    for (version_id, version) in versions {
        groups
            .entry(entity_of(version))
            .or_default()
            .push(*version_id);
    }
    groups
}

/// Rebuild the chain of entity `id` after a restore.
///
/// Sorts `version_ids` by transaction-time start, then by version id. The
/// tie-break makes the order deterministic (AC6 for counterfactual replay).
///
/// A current-format file (Issue #3387) persists exact links and
/// transaction-time closures. For such a file, this function only finds the
/// head: it follows `next_version` from the last sorted version, because a
/// structural version can sort after its same-transaction successor. If the
/// links lead to a version that is not in memory (it is in the cold tier), the
/// head is the last version with no next version. A legacy file has no links and open transaction times. For such a file,
/// this function sets the links, closes each transaction time at the next
/// version's start, and makes the last sorted version the head.
///
/// Also resets the since-anchor count of the entity (Issue #208).
pub(super) fn rebuild_chain<K: Copy + Eq + Hash, V: EntityVersion>(
    versions: &mut FastHashMap<VersionId, V>,
    heads: &mut FastHashMap<K, VersionId>,
    since_anchor: &mut FastHashMap<K, usize>,
    id: K,
    mut version_ids: Vec<VersionId>,
) {
    version_ids.sort_by_key(|vid| (tx_start(versions, *vid), *vid));
    let persisted = version_ids.iter().any(|vid| {
        versions
            .get(vid)
            .is_some_and(|v| v.prev_version().is_some() || v.next_version().is_some())
    });
    if !persisted {
        link_legacy(versions, &version_ids);
        close_legacy_tx(versions, &version_ids);
    }
    let Some(&last) = version_ids.last() else {
        return;
    };
    let head = if persisted {
        find_head(versions, &version_ids, last)
    } else {
        last
    };
    heads.insert(id, head);
    since_anchor.insert(id, count_since_anchor(versions, head));
}

/// The transaction-time start of a version, or `TIMESTAMP_MAX` if missing.
fn tx_start<V: EntityVersion>(versions: &FastHashMap<VersionId, V>, vid: VersionId) -> Timestamp {
    versions
        .get(&vid)
        .map_or(TIMESTAMP_MAX, |v| v.temporal().transaction_time().start())
}

/// Set the prev/next links of a sorted legacy chain.
///
/// The caller calls this only when no version has a link. The `is_none`
/// checks are defensive: they never overwrite a restored link.
fn link_legacy<V: EntityVersion>(versions: &mut FastHashMap<VersionId, V>, sorted: &[VersionId]) {
    for (i, vid) in sorted.iter().enumerate() {
        let prev = i.checked_sub(1).map(|p| sorted[p]);
        let next = sorted.get(i + 1).copied();
        if let Some(version) = versions.get_mut(vid) {
            if version.prev_version().is_none() {
                version.set_prev_version(prev);
            }
            if version.next_version().is_none() {
                version.set_next_version(next);
            }
        }
    }
}

/// Close the transaction time of each non-last version of a sorted legacy
/// chain at the next version's start.
///
/// Legacy files store only the start, so every end is `TIMESTAMP_MAX`. A
/// version whose successor starts at the same time stays open: a
/// zero-width `[T, T)` interval is not valid.
fn close_legacy_tx<V: EntityVersion>(
    versions: &mut FastHashMap<VersionId, V>,
    sorted: &[VersionId],
) {
    for pair in sorted.windows(2) {
        let next_start = tx_start(versions, pair[1]);
        if let Some(version) = versions.get_mut(&pair[0])
            && version.temporal().transaction_time().is_current()
            && next_start > version.temporal().transaction_time().start()
            && let Ok(closed) = version.temporal().close_transaction_time(next_start)
        {
            *version.temporal_mut() = closed;
        }
    }
}

/// Find the head of a chain with persisted links. `last` is the last version
/// of `sorted`.
///
/// One transaction can write more than one version, and a flush can move a
/// version from between them to the cold tier. The links then end at a version
/// that has a successor and is not the head. The head never leaves memory, and
/// it is the only version with no successor.
fn find_head<V: EntityVersion>(
    versions: &FastHashMap<VersionId, V>,
    sorted: &[VersionId],
    last: VersionId,
) -> VersionId {
    let has_no_next = |vid: &VersionId| {
        versions
            .get(vid)
            .is_some_and(|v| v.next_version().is_none())
    };
    let end = follow_next(versions, last, sorted.len());
    if has_no_next(&end) {
        return end;
    }
    sorted
        .iter()
        .rev()
        .copied()
        .find(has_no_next)
        .unwrap_or(end)
}

/// Follow `next_version` links from `start` to the end of the chain. Stops
/// after `limit` steps, so a link cycle cannot loop forever.
fn follow_next<V: EntityVersion>(
    versions: &FastHashMap<VersionId, V>,
    start: VersionId,
    limit: usize,
) -> VersionId {
    let mut head = start;
    for _ in 0..limit {
        match versions.get(&head).and_then(EntityVersion::next_version) {
            Some(next) if versions.contains_key(&next) => head = next,
            _ => break,
        }
    }
    head
}

/// The count for a chain whose anchor is not in memory. The next version is
/// then an anchor, whatever the interval is.
pub(super) const ANCHOR_NOT_HOT: usize = usize::MAX - 1;

/// Count the versions from `head` back to the nearest anchor. Stops after
/// each version once, so a link cycle cannot loop forever.
///
/// Returns [`ANCHOR_NOT_HOT`] if the chain leaves `versions` before the
/// anchor: the rest is in the cold tier, and its length is unknown.
pub(super) fn count_since_anchor<V: EntityVersion>(
    versions: &FastHashMap<VersionId, V>,
    head: VersionId,
) -> usize {
    let mut count = 0;
    let mut current = head;
    while count < versions.len() {
        let Some(version) = versions.get(&current) else {
            return if current == head { 0 } else { ANCHOR_NOT_HOT };
        };
        if version.is_anchor() {
            return count;
        }
        count += 1;
        match version.prev_version() {
            Some(prev) => current = prev,
            None => break,
        }
    }
    count
}

#[cfg(test)]
mod tests;
