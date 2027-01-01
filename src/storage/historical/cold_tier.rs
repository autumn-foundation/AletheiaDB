//! Moving versions from the hot tier (memory) to the cold tier (disk), and
//! linking them again at startup (ADR-0089).
//!
//! # What moves
//!
//! Every version except the head of its entity can move. The head is the
//! version that writes supersede, and it is the first link of the chain, so it
//! stays in memory. A still-recorded valid-time slice (see `slices.rs`) can
//! move too. It stays in the open-slice index, and a write that closes it
//! first copies it back ([`HistoricalStorage::recall_node_version`]).
//!
//! # Rules
//!
//! - The hot copy of a version wins over the cold copy.
//! - A version leaves the hot tier only after the cold tier has it on disk, and
//!   only if it did not change since the copy was made.
//! - The version chain decides what is history. A cold version that no chain
//!   reaches is not used.

use std::hash::Hash;

use super::{
    BiTemporalInterval, ChainTables, ChangeCursor, EntityKind, FastHashMap, HistoricalStorage,
    Result, StorageError, VersionRef, is_open_slice,
};
use crate::core::id::{EdgeId, EntityId, NodeId, VersionId};
use crate::core::interning::InternedString;
use crate::core::temporal::{TIMESTAMP_MAX, TimeRange, Timestamp};
use crate::core::version::{EdgeVersion, EntityVersion, NodeVersion};

/// A version that can move to the cold tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FlushCandidate {
    pub(crate) kind: EntityKind,
    pub(crate) version: VersionId,
}

/// Which versions leave the hot tier. Without a limit, no version does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FlushRules {
    /// Move a version recorded at or before this time.
    pub(crate) recorded_until: Option<Timestamp>,
    /// Move the oldest versions of an entity that has more hot versions than
    /// this. The head counts, so 1 moves everything that can move.
    pub(crate) max_per_entity: Option<usize>,
    /// Move the oldest versions while the hot tier holds more bytes than this.
    pub(crate) max_bytes: Option<usize>,
    /// Move a version only if both of the first two limits select it. The
    /// default is that one is enough.
    pub(crate) require_both: bool,
}

impl FlushRules {
    /// Every version that can move.
    pub(crate) const ALL: Self = Self {
        recorded_until: None,
        max_per_entity: Some(1),
        max_bytes: None,
        require_both: false,
    };

    fn selects(&self, recorded: Timestamp, rank: usize) -> bool {
        let old = self.recorded_until.map(|until| recorded <= until);
        let excess = self.max_per_entity.map(|max| rank >= max);
        if self.require_both {
            old.unwrap_or(true) && excess.unwrap_or(true)
        } else {
            old.unwrap_or(false) || excess.unwrap_or(false)
        }
    }
}

/// What the cold tier holds, in the few facts that reads need without a disk
/// read.
#[derive(Debug, Default)]
pub(super) struct ColdSummary {
    /// Valid start of the first version of each node, when that version is
    /// cold: the creation time of the node.
    pub(super) node_roots: FastHashMap<NodeId, Timestamp>,
    /// Edge form of `node_roots`.
    pub(super) edge_roots: FastHashMap<EdgeId, Timestamp>,
    /// The hull of the intervals of the cold node versions, by label.
    node_labels: FastHashMap<InternedString, BiTemporalInterval>,
    /// Edge form of `node_labels`.
    edge_labels: FastHashMap<InternedString, BiTemporalInterval>,
}

/// The smallest range that has the same earliest start and latest closed end
/// (or start) as `a` and `b` together. An open range counts with its start.
fn hull(a: TimeRange, b: TimeRange) -> TimeRange {
    let latest = |r: TimeRange| {
        if r.end() == TIMESTAMP_MAX {
            r.start()
        } else {
            r.end()
        }
    };
    let (start, end) = (a.start().min(b.start()), latest(a).max(latest(b)));
    // `end` is never before `start`, so `new` does not fail.
    TimeRange::new(start, end).unwrap_or(a)
}

fn widen(
    labels: &mut FastHashMap<InternedString, BiTemporalInterval>,
    label: InternedString,
    seen: &BiTemporalInterval,
) {
    let base = labels.get(&label).copied().unwrap_or(*seen);
    labels.insert(
        label,
        BiTemporalInterval::new(
            hull(base.valid_time(), seen.valid_time()),
            hull(base.transaction_time(), seen.transaction_time()),
        ),
    );
}

impl ColdSummary {
    fn add_node(&mut self, link: &ColdLink<NodeId, ()>) {
        widen(&mut self.node_labels, link.label, &link.temporal);
        if link.prev.is_none() {
            let created = link.temporal.valid_time().start();
            self.node_roots.insert(link.entity, created);
        }
    }

    fn add_edge(&mut self, link: &ColdLink<EdgeId, (NodeId, NodeId)>) {
        widen(&mut self.edge_labels, link.label, &link.temporal);
        if link.prev.is_none() {
            let created = link.temporal.valid_time().start();
            self.edge_roots.insert(link.entity, created);
        }
    }
}

/// A cold version without its content.
#[derive(Debug, Clone, Copy)]
struct ColdLink<K, E> {
    entity: K,
    /// The endpoints, for an edge.
    ends: E,
    label: InternedString,
    temporal: BiTemporalInterval,
    prev: Option<VersionId>,
}

impl From<&NodeVersion> for ColdLink<NodeId, ()> {
    fn from(v: &NodeVersion) -> Self {
        Self {
            entity: v.node_id,
            ends: (),
            label: v.label,
            temporal: v.temporal,
            prev: v.prev_version,
        }
    }
}

impl From<&EdgeVersion> for ColdLink<EdgeId, (NodeId, NodeId)> {
    fn from(v: &EdgeVersion) -> Self {
        Self {
            entity: v.edge_id,
            ends: (v.source, v.target),
            label: v.label,
            temporal: v.temporal,
            prev: v.prev_version,
        }
    }
}

/// `true` if the hot version is still the one that was copied. The content of
/// a version never changes; its links and its interval ends do.
fn unchanged<V: EntityVersion>(hot: &V, copy: &V) -> bool {
    hot.temporal() == copy.temporal()
        && hot.next_version() == copy.next_version()
        && hot.prev_version() == copy.prev_version()
}

/// Remove `copy` from the tables if it is unchanged and not the head of its
/// entity `id`. Returns `true` if it was removed.
fn evict<K: Copy + Eq + Hash, V: EntityVersion>(
    tables: &mut ChainTables<'_, K, V>,
    id: K,
    copy: &V,
) -> bool {
    let version_id = copy.version_id();
    if tables.heads.get(&id) == Some(&version_id)
        || !tables
            .versions
            .get(&version_id)
            .is_some_and(|hot| unchanged(hot, copy))
    {
        return false;
    }
    tables.versions.remove(&version_id);
    let lower = |count: &mut usize| *count = count.saturating_sub(1);
    if let Some(count) = tables.counts.get_mut(&id) {
        lower(count);
    }
    if version_id.is_structural()
        && let Some(count) = tables.structural_counts.get_mut(&id)
    {
        lower(count);
    }
    lower(if copy.is_anchor() {
        &mut *tables.anchor_count
    } else {
        &mut *tables.delta_count
    });
    true
}

/// Put a cold version back into the tables. The heads do not change.
fn recall<K: Copy + Eq + Hash, V: EntityVersion>(
    tables: &mut ChainTables<'_, K, V>,
    id: K,
    version: V,
) {
    let version_id = version.version_id();
    let is_anchor = version.is_anchor();
    if tables.versions.insert(version_id, version).is_some() {
        return;
    }
    *tables.counts.entry(id).or_insert(0) += 1;
    if version_id.is_structural() {
        *tables.structural_counts.entry(id).or_insert(0) += 1;
    }
    *if is_anchor {
        &mut *tables.anchor_count
    } else {
        &mut *tables.delta_count
    } += 1;
}

/// One hot version in the planning pass.
struct Planned {
    recorded: Timestamp,
    candidate: FlushCandidate,
    entity: u64,
    bytes: usize,
}

impl HistoricalStorage {
    // --- Facts about the cold tier -----------------------------------------

    /// Call `f` with each label and the hull of its cold node versions.
    pub(crate) fn visit_cold_node_labels(
        &self,
        mut f: impl FnMut(InternedString, &BiTemporalInterval),
    ) {
        for (label, seen) in &self.cold_summary.node_labels {
            f(*label, seen);
        }
    }

    /// Edge form of [`visit_cold_node_labels`](Self::visit_cold_node_labels).
    pub(crate) fn visit_cold_edge_labels(
        &self,
        mut f: impl FnMut(InternedString, &BiTemporalInterval),
    ) {
        for (label, seen) in &self.cold_summary.edge_labels {
            f(*label, seen);
        }
    }

    /// Call `f(entity, version, recorded)` for each version that only the cold
    /// tier holds and that the temporal index knows.
    ///
    /// # Errors
    ///
    /// Returns an error if the cold tier cannot be read.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn visit_cold_versions(
        &self,
        f: impl FnMut(EntityId, VersionId, Timestamp),
    ) -> Result<()> {
        let (Some(tiered), Some(indexes)) = (&self.tiered_storage, &self.temporal_indexes) else {
            return Ok(());
        };
        // Both closures below call it.
        let f = std::cell::RefCell::new(f);
        let visit = |hot: bool, entity: EntityId, id: VersionId, temporal: &BiTemporalInterval| {
            if !hot && indexes.contains_version(entity, id) {
                (f.borrow_mut())(entity, id, temporal.transaction_time().start());
            }
        };
        tiered.cold_storage().visit_links(
            &mut |v| {
                let hot = self.node_versions.contains_key(&v.id);
                visit(hot, v.node_id.into(), v.id, &v.temporal);
            },
            &mut |v| {
                let hot = self.edge_versions.contains_key(&v.id);
                visit(hot, v.edge_id.into(), v.id, &v.temporal);
            },
        )
    }

    /// The node version `version_id` of this history, from any tier.
    ///
    /// The cold tier can hold a version that the history does not have yet: the
    /// index snapshot is older than the flush, and the WAL replay makes the
    /// version again. This gives `None` for such a version. The normal readers
    /// do not need the check, because they start from a chain or an index.
    ///
    /// # Errors
    ///
    /// Returns an error if the cold tier cannot be read.
    pub(crate) fn linked_node_version(
        &self,
        version_id: VersionId,
    ) -> Result<Option<VersionRef<'_, NodeVersion>>> {
        Ok(self
            .find_node_version_any_tier(version_id)?
            .filter(|v| self.is_linked(v, v.node_id.into(), version_id)))
    }

    /// Edge form of [`linked_node_version`](Self::linked_node_version).
    pub(crate) fn linked_edge_version(
        &self,
        version_id: VersionId,
    ) -> Result<Option<VersionRef<'_, EdgeVersion>>> {
        Ok(self
            .find_edge_version_any_tier(version_id)?
            .filter(|v| self.is_linked(v, v.edge_id.into(), version_id)))
    }

    fn is_linked<V>(&self, found: &VersionRef<'_, V>, entity: EntityId, id: VersionId) -> bool {
        matches!(found, VersionRef::Hot(_))
            || self
                .version_directory
                .as_ref()
                .is_some_and(|known| known.contains_version(entity, id))
    }

    /// `true` if a node version of this history has the id. A cold tier that
    /// cannot be read counts as a yes, so that the id is not used a second time.
    pub(crate) fn node_version_id_in_use(&self, version_id: VersionId) -> bool {
        !matches!(self.linked_node_version(version_id), Ok(None))
    }

    /// Edge form of [`node_version_id_in_use`](Self::node_version_id_in_use).
    pub(crate) fn edge_version_id_in_use(&self, version_id: VersionId) -> bool {
        !matches!(self.linked_edge_version(version_id), Ok(None))
    }

    /// `true` if `version` is hot, or if the cold tier's link of it says what
    /// its record says. An open trusts the links (ADR-0089), so a verification
    /// must not. A link that cannot be read does not match.
    pub(crate) fn node_link_matches(&self, version: &NodeVersion) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(tiered) = &self.tiered_storage
            && !self.node_versions.contains_key(&version.id)
        {
            let link = tiered.cold_storage().node_link_matches(version);
            return link.unwrap_or(false);
        }
        let _ = version;
        true
    }

    /// Edge form of [`node_link_matches`](Self::node_link_matches).
    pub(crate) fn edge_link_matches(&self, version: &EdgeVersion) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(tiered) = &self.tiered_storage
            && !self.edge_versions.contains_key(&version.id)
        {
            let link = tiered.cold_storage().edge_link_matches(version);
            return link.unwrap_or(false);
        }
        let _ = version;
        true
    }

    /// Number of versions in the cold tier.
    pub(crate) fn cold_version_count(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(tiered) = &self.tiered_storage {
            let cold = tiered.cold_storage().stats();
            let stored = cold.node_versions_stored + cold.edge_versions_stored;
            return usize::try_from(stored).unwrap_or(usize::MAX);
        }
        0
    }

    /// Steps after which a chain walk must be in a cycle: more than all
    /// versions of both tiers. `hot` is the number of hot versions.
    pub(super) fn chain_walk_limit(&self, hot: usize) -> usize {
        hot.saturating_add(self.cold_version_count())
            .saturating_add(1)
    }

    // --- Moving out --------------------------------------------------------

    /// Hot versions that are not a head.
    pub(crate) fn movable_version_count(&self) -> usize {
        self.hot_version_count()
            .saturating_sub(self.node_version_heads.len() + self.edge_version_heads.len())
    }

    /// The versions that `rules` select, oldest first.
    ///
    /// It reads every hot version, so call it without a write lock.
    pub(crate) fn plan_flush(&self, rules: &FlushRules) -> Vec<FlushCandidate> {
        if self.movable_version_count() == 0 {
            return Vec::new();
        }
        let measure = rules.max_bytes.is_some();
        let mut hot_bytes = 0usize;
        let mut movable: Vec<Planned> = Vec::with_capacity(self.movable_version_count());
        for (id, v) in self.node_versions.iter() {
            let bytes = if measure { v.estimated_size() } else { 0 };
            hot_bytes = hot_bytes.saturating_add(bytes);
            if self.node_version_heads.get(&v.node_id) != Some(id) {
                movable.push(Planned {
                    recorded: v.temporal.transaction_time().start(),
                    candidate: FlushCandidate {
                        kind: EntityKind::Node,
                        version: *id,
                    },
                    entity: v.node_id.as_u64(),
                    bytes,
                });
            }
        }
        for (id, v) in self.edge_versions.iter() {
            let bytes = if measure { v.estimated_size() } else { 0 };
            hot_bytes = hot_bytes.saturating_add(bytes);
            if self.edge_version_heads.get(&v.edge_id) != Some(id) {
                movable.push(Planned {
                    recorded: v.temporal.transaction_time().start(),
                    candidate: FlushCandidate {
                        kind: EntityKind::Edge,
                        version: *id,
                    },
                    entity: v.edge_id.as_u64(),
                    bytes,
                });
            }
        }

        // Newest first, so that the rank of a version is the number of newer
        // hot versions of its entity. The head has rank 0.
        movable.sort_unstable_by_key(|p| std::cmp::Reverse((p.recorded, p.candidate.version)));
        let mut ranks: FastHashMap<u64, usize> = FastHashMap::default();
        let mut edge_ranks: FastHashMap<u64, usize> = FastHashMap::default();
        let mut selected = Vec::new();
        let mut kept = Vec::new();
        for planned in movable {
            let ranks = match planned.candidate.kind {
                EntityKind::Node => &mut ranks,
                EntityKind::Edge => &mut edge_ranks,
            };
            let rank = ranks.entry(planned.entity).or_insert(0);
            *rank += 1;
            if rules.selects(planned.recorded, *rank) {
                hot_bytes = hot_bytes.saturating_sub(planned.bytes);
                selected.push((planned.recorded, planned.candidate));
            } else {
                kept.push(planned);
            }
        }
        if let Some(max_bytes) = rules.max_bytes {
            // `kept` is newest first.
            while hot_bytes > max_bytes
                && let Some(planned) = kept.pop()
            {
                hot_bytes = hot_bytes.saturating_sub(planned.bytes);
                selected.push((planned.recorded, planned.candidate));
            }
        }
        selected.sort_unstable_by_key(|(recorded, candidate)| (*recorded, candidate.version));
        selected
            .into_iter()
            .map(|(_, candidate)| candidate)
            .collect()
    }

    /// Copies of the candidates that are still hot and not a head.
    pub(crate) fn copy_for_flush(
        &self,
        candidates: &[FlushCandidate],
    ) -> (Vec<NodeVersion>, Vec<EdgeVersion>) {
        let (mut nodes, mut edges) = (Vec::new(), Vec::new());
        for candidate in candidates {
            match candidate.kind {
                EntityKind::Node => nodes.extend(
                    self.node_versions
                        .get(&candidate.version)
                        .filter(|v| self.node_version_heads.get(&v.node_id) != Some(&v.id))
                        .cloned(),
                ),
                EntityKind::Edge => edges.extend(
                    self.edge_versions
                        .get(&candidate.version)
                        .filter(|v| self.edge_version_heads.get(&v.edge_id) != Some(&v.id))
                        .cloned(),
                ),
            }
        }
        (nodes, edges)
    }

    /// Remove the versions that the cold tier now holds from the hot tier.
    ///
    /// `nodes` and `edges` are the copies that are on disk. A version that
    /// changed since the copy stays hot, and a later flush stores it again.
    /// Returns the number of node and edge versions removed, and their bytes.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn finish_flush(
        &mut self,
        nodes: &[NodeVersion],
        edges: &[EdgeVersion],
    ) -> (usize, usize, u64) {
        // Issue #3677: the change directory must know a version before it
        // leaves the hot maps, so a changefeed never misses it.
        if let Some(tiered) = &self.tiered_storage {
            tiered.record_cold_cursors(nodes.iter().map(|v| {
                let recorded = v.temporal.transaction_time().start();
                let (entity, version) = (v.node_id.as_u64(), v.id.as_u64());
                ChangeCursor::for_version(recorded, EntityKind::Node, entity, version)
            }));
            tiered.record_cold_cursors(edges.iter().map(|v| {
                let recorded = v.temporal.transaction_time().start();
                let (entity, version) = (v.edge_id.as_u64(), v.id.as_u64());
                ChangeCursor::for_version(recorded, EntityKind::Edge, entity, version)
            }));
        }
        // The warm cache can hold a copy from before the version changed.
        if let Some(tiered) = &self.tiered_storage {
            tiered.forget_cached(nodes.iter().map(|v| v.id), edges.iter().map(|v| v.id));
        }
        let (mut moved_nodes, mut moved_edges, mut bytes) = (0, 0, 0u64);
        for copy in nodes {
            if self.index_before_move(copy.node_id.into(), copy)
                && evict(&mut self.node_tables(), copy.node_id, copy)
            {
                self.cold_summary.add_node(&copy.into());
                moved_nodes += 1;
                bytes += copy.estimated_size() as u64;
            }
        }
        for copy in edges {
            if self.index_before_move(copy.edge_id.into(), copy)
                && evict(&mut self.edge_tables(), copy.edge_id, copy)
            {
                self.cold_summary.add_edge(&copy.into());
                moved_edges += 1;
                bytes += copy.estimated_size() as u64;
            }
        }
        (moved_nodes, moved_edges, bytes)
    }

    /// Make sure that the temporal index has a version before it leaves memory. A
    /// replica indexes a batch in a later step than it applies the batch, and that
    /// step reads the versions in memory. Returns `false` if the index refuses it.
    fn index_before_move<V: EntityVersion>(&self, entity: EntityId, copy: &V) -> bool {
        let Some(indexes) = &self.temporal_indexes else {
            return true;
        };
        let version = copy.version_id();
        indexes.contains_version(entity, version)
            || (self.hot_interval(entity, version) == Some(*copy.temporal())
                && indexes
                    .sync_version(entity, version, *copy.temporal())
                    .is_ok())
    }

    fn hot_interval(&self, entity: EntityId, version: VersionId) -> Option<BiTemporalInterval> {
        match entity {
            EntityId::Node(_) => self.node_versions.get(&version).map(|v| v.temporal),
            EntityId::Edge(_) => self.edge_versions.get(&version).map(|v| v.temporal),
        }
    }

    /// Give the memory of removed versions back, at the end of a flush.
    pub(crate) fn shrink_hot_tier(&mut self) {
        self.node_versions.shrink();
        self.edge_versions.shrink();
    }

    // --- Moving back -------------------------------------------------------

    /// Copy a cold node version back to the hot tier, so that a write can close
    /// it. Does nothing if it is hot.
    ///
    /// # Errors
    ///
    /// Returns `VersionNotFound` if no tier holds the version, or the error of
    /// the cold read.
    pub(super) fn recall_node_version(&mut self, version_id: VersionId) -> Result<()> {
        if self.node_versions.contains_key(&version_id) {
            return Ok(());
        }
        let version = self
            .get_node_version_tiered(version_id)?
            .ok_or(StorageError::VersionNotFound(version_id))?;
        let id = version.node_id;
        recall(&mut self.node_tables(), id, (*version).clone());
        Ok(())
    }

    /// Edge form of [`recall_node_version`](Self::recall_node_version).
    pub(super) fn recall_edge_version(&mut self, version_id: VersionId) -> Result<()> {
        if self.edge_versions.contains_key(&version_id) {
            return Ok(());
        }
        let version = self
            .get_edge_version_tiered(version_id)?
            .ok_or(StorageError::VersionNotFound(version_id))?;
        let id = version.edge_id;
        recall(&mut self.edge_tables(), id, (*version).clone());
        Ok(())
    }

    // --- Startup -----------------------------------------------------------

    /// Link the cold versions to the history that the index snapshot restored.
    ///
    /// Call it after the snapshot load and before the WAL replay. It follows
    /// each chain from the hot tier into the cold tier and gives every version
    /// it reaches to `indexes`, to the temporal adjacency index, to the
    /// open-slice index and to the cold summary. A cold version that no chain
    /// reaches (the snapshot is older than the version) is left alone: the
    /// replay makes that version again.
    ///
    /// # Errors
    ///
    /// Returns an error if the cold tier cannot be read.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn link_cold_history(
        &mut self,
        indexes: &std::sync::Arc<crate::index::temporal::TemporalIndexes>,
    ) -> Result<()> {
        let Some(tiered) = self.tiered_storage.clone() else {
            return Ok(());
        };
        self.version_directory = Some(std::sync::Arc::clone(indexes));
        let mut nodes: FastHashMap<VersionId, ColdLink<NodeId, ()>> = FastHashMap::default();
        let mut edges: FastHashMap<VersionId, ColdLink<EdgeId, (NodeId, NodeId)>> =
            FastHashMap::default();
        tiered.cold_storage().visit_links(
            &mut |v| {
                if !self.node_versions.contains_key(&v.id)
                    && self.node_version_heads.contains_key(&v.node_id)
                {
                    nodes.insert(v.id, (&v).into());
                }
            },
            &mut |v| {
                if !self.edge_versions.contains_key(&v.id)
                    && self.edge_version_heads.contains_key(&v.edge_id)
                {
                    edges.insert(v.id, (&v).into());
                }
            },
        )?;

        let starts = chain_starts(self.node_versions.values());
        follow_chains(&starts, nodes, |vid, link, stale| {
            self.cold_summary.add_node(&link);
            if stale {
                self.recall_node_version(vid)?;
                if let Some(hot) = self.node_versions.get_mut(&vid) {
                    hot.temporal = link.temporal;
                }
            }
            if is_open_slice(&link.temporal) {
                let slices = self.node_open_slices.entry(link.entity).or_default();
                slices.push(vid);
            }
            indexes.sync_version(link.entity.into(), vid, link.temporal)
        })?;

        let starts = chain_starts(self.edge_versions.values());
        follow_chains(&starts, edges, |vid, link, stale| {
            self.cold_summary.add_edge(&link);
            if stale {
                self.recall_edge_version(vid)?;
                if let Some(hot) = self.edge_versions.get_mut(&vid) {
                    hot.temporal = link.temporal;
                }
            }
            if is_open_slice(&link.temporal) {
                let slices = self.edge_open_slices.entry(link.entity).or_default();
                slices.push(vid);
            }
            self.cold_edges.push(ColdEdge {
                edge: link.entity,
                version: vid,
                source: link.ends.0,
                target: link.ends.1,
                label: link.label,
                temporal: link.temporal,
            });
            indexes.sync_version(link.entity.into(), vid, link.temporal)
        })?;
        Ok(())
    }
}

/// A record of one version that chain walks can use.
pub(crate) trait ChainRecord {
    /// The id type of the entity.
    type Entity: Copy + Eq + Hash;
    fn id_of_entity(&self) -> Self::Entity;
    fn previous(&self) -> Option<VersionId>;
    fn interval(&self) -> &BiTemporalInterval;
    fn interval_mut(&mut self) -> &mut BiTemporalInterval;
}

impl ChainRecord for NodeVersion {
    type Entity = NodeId;
    fn id_of_entity(&self) -> NodeId {
        self.node_id
    }
    fn previous(&self) -> Option<VersionId> {
        self.prev_version
    }
    fn interval(&self) -> &BiTemporalInterval {
        &self.temporal
    }
    fn interval_mut(&mut self) -> &mut BiTemporalInterval {
        &mut self.temporal
    }
}

impl ChainRecord for EdgeVersion {
    type Entity = EdgeId;
    fn id_of_entity(&self) -> EdgeId {
        self.edge_id
    }
    fn previous(&self) -> Option<VersionId> {
        self.prev_version
    }
    fn interval(&self) -> &BiTemporalInterval {
        &self.temporal
    }
    fn interval_mut(&mut self) -> &mut BiTemporalInterval {
        &mut self.temporal
    }
}

impl<K: Copy + Eq + Hash, E> ChainRecord for ColdLink<K, E> {
    type Entity = K;
    fn id_of_entity(&self) -> K {
        self.entity
    }
    fn previous(&self) -> Option<VersionId> {
        self.prev
    }
    fn interval(&self) -> &BiTemporalInterval {
        &self.temporal
    }
    fn interval_mut(&mut self) -> &mut BiTemporalInterval {
        &mut self.temporal
    }
}

/// Where a chain can leave the hot tier.
struct ChainStart<K> {
    entity: K,
    previous: VersionId,
    /// When the newest version of the entity was recorded.
    newest: Timestamp,
}

/// The links of the hot versions `hot` to a previous version.
fn chain_starts<'a, V: ChainRecord + 'a>(
    hot: impl Iterator<Item = &'a V> + Clone,
) -> Vec<ChainStart<V::Entity>> {
    let mut newest: FastHashMap<V::Entity, Timestamp> = FastHashMap::default();
    for v in hot.clone() {
        let recorded = v.interval().transaction_time().start();
        newest
            .entry(v.id_of_entity())
            .and_modify(|t| *t = recorded.max(*t))
            .or_insert(recorded);
    }
    hot.filter_map(|v| {
        let entity = v.id_of_entity();
        Some(ChainStart {
            entity,
            previous: v.previous()?,
            newest: *newest.get(&entity)?,
        })
    })
    .collect()
}

/// Call `visit(id, record, stale)` for every record of `cold` that a chain
/// reaches.
///
/// A record can be newer than the chains: every write of an entity makes a new
/// head, so a transaction time that ends after the newest hot version was ended
/// by a write that the hot tier does not hold. Such a record is `stale`, and
/// `visit` gets it with an open transaction time, as that write found it.
fn follow_chains<V: ChainRecord>(
    starts: &[ChainStart<V::Entity>],
    mut cold: FastHashMap<VersionId, V>,
    mut visit: impl FnMut(VersionId, V, bool) -> Result<()>,
) -> Result<()> {
    for start in starts {
        let mut next = Some(start.previous);
        while let Some(id) = next {
            let Some(mut record) = cold.remove(&id) else {
                break;
            };
            if record.id_of_entity() != start.entity {
                break;
            }
            next = record.previous();
            let recorded = record.interval().transaction_time();
            let stale = recorded.is_closed() && recorded.end() > start.newest;
            if stale {
                let valid = record.interval().valid_time();
                *record.interval_mut() =
                    BiTemporalInterval::new(valid, TimeRange::from(recorded.start()));
            }
            visit(id, record, stale)?;
        }
    }
    Ok(())
}

/// The versions of `cold` that belong to the history of `hot`, a copy of the
/// hot tier made before `cold` was read. See [`follow_chains`].
pub(crate) fn linked_cold_versions<'a, V>(
    hot: impl IntoIterator<Item = &'a V, IntoIter: Clone>,
    cold: Vec<V>,
) -> Vec<V>
where
    V: ChainRecord + EntityVersion + 'a,
{
    let hot = hot.into_iter();
    let starts = chain_starts(hot.clone());
    let mut cold: FastHashMap<VersionId, V> =
        cold.into_iter().map(|v| (v.version_id(), v)).collect();
    for v in hot {
        cold.remove(&v.version_id());
    }
    let mut linked = Vec::with_capacity(cold.len());
    // The closure cannot fail.
    let _ = follow_chains(&starts, cold, |_, version, _| {
        linked.push(version);
        Ok(())
    });
    linked
}

/// A linked cold edge version, kept from the link step until the temporal
/// adjacency index is built.
#[derive(Debug)]
pub(super) struct ColdEdge {
    pub(super) edge: EdgeId,
    pub(super) version: VersionId,
    pub(super) source: NodeId,
    pub(super) target: NodeId,
    pub(super) label: InternedString,
    pub(super) temporal: BiTemporalInterval,
}

#[cfg(test)]
mod tests;
