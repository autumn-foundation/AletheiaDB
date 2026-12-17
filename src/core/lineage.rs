//! Derivation lineage between facts (Issue #3371).
//!
//! Write-time *attributive* provenance ([`crate::core::provenance`]) answers
//! "where did this fact come from?" for a fact written directly from an
//! external source. It cannot answer the question that dominates real
//! knowledge pipelines: **"which facts was this fact computed from?"** When an
//! ETL job merges three records into one, when an agent summarizes ten
//! documents into a claim, or when entity resolution collapses duplicates, the
//! output fact's true provenance is *other facts in this database*, not a
//! source string.
//!
//! This module records that derivation structure at write time and makes it
//! queryable as a first-class, bi-temporally precise dimension. A
//! [`LineageRecord`] declares that a *derived* fact version was computed from a
//! set of *source* fact versions. Because every reference pins a specific
//! [`VersionId`] (not just an entity id), lineage refers to exactly the fact
//! that was read — later updates to an input never silently rewrite what a
//! derivation was based on (the failure mode of modelling lineage as ordinary
//! graph edges pointing at *current* nodes).
//!
//! # Version-space is a DAG
//!
//! A declared source must already exist when the derived version is written,
//! so its [`VersionId`] was always allocated by an *earlier* write than the
//! derived version's. Lineage edges therefore always point from a
//! higher-numbered version to lower-numbered versions, which makes the lineage
//! graph acyclic by construction. The cycle and self-derivation guards in
//! [`LineageStore::record`] are defence-in-depth (and directly unit-tested);
//! they cannot fire through the normal create/update write path.
//!
//! # Durability (v1 limitation)
//!
//! To avoid changing the WAL entry format (which is being restructured under
//! Issue #3413), the v1 [`LineageStore`] is an in-memory index. Lineage
//! records are immutable once written and survive supersession/retraction of
//! the facts they reference, but they do **not** yet survive a process
//! restart. Rehydrating lineage from a persisted log is a tracked follow-up;
//! the record shape is deliberately serialisation-friendly for that work.

use std::collections::{HashSet, VecDeque};

use dashmap::DashMap;

use crate::core::hasher::IdHashBuilder;
use crate::core::id::{EntityId, VersionId};
use crate::core::temporal::Timestamp;

/// A version-pinned reference to a single fact version — the unit of lineage.
///
/// Pins both *which* entity ([`EntityId`], a node or an edge) and *which
/// version* of it ([`VersionId`]) was read, so lineage stays precise across
/// later updates to that entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LineageRef {
    /// The entity (node or edge) the referenced version belongs to.
    pub entity: EntityId,
    /// The specific version that was read/derived.
    pub version: VersionId,
}

impl LineageRef {
    /// Construct a reference to a specific version of an entity.
    #[inline]
    pub fn new(entity: impl Into<EntityId>, version: VersionId) -> Self {
        Self {
            entity: entity.into(),
            version,
        }
    }
}

/// The current-state status of a fact version referenced by a lineage record.
///
/// Resolved at query time against current storage; a lineage record itself is
/// immutable and does not change when the fact it points at is superseded or
/// retracted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactStatus {
    /// The referenced version is the entity's live current version.
    Current,
    /// The entity still exists but has a newer version than the one
    /// referenced (the referenced version was superseded by an update).
    Superseded,
    /// The entity is absent from current state (deleted or retracted). The
    /// lineage reference still resolves against recorded history.
    Absent,
}

impl FactStatus {
    /// Lowercase string form for JSON/display surfaces.
    pub const fn as_str(self) -> &'static str {
        match self {
            FactStatus::Current => "current",
            FactStatus::Superseded => "superseded",
            FactStatus::Absent => "absent",
        }
    }
}

/// One entry in a resolved lineage closure: a referenced fact version, the
/// minimum hop distance from the query root, and the referenced fact's
/// current-state status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineageViewEntry {
    /// The reached fact version (entity + version).
    pub reference: LineageRef,
    /// Minimum hop distance from the query root (`1` = direct
    /// parent/child).
    pub depth: usize,
    /// Current-state status of the referenced fact.
    pub status: FactStatus,
}

/// A resolved lineage closure returned by the database API.
///
/// Like [`LineageClosure`] but with each entry's current-state
/// [`FactStatus`] resolved. Entries are ordered breadth-first (increasing
/// depth) and exclude the query root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageView {
    /// The fact the closure was computed from.
    pub root: LineageRef,
    /// The reachable fact versions with depth and status.
    pub entries: Vec<LineageViewEntry>,
    /// `true` if traversal stopped at the entry `limit` or `max_depth` bound
    /// with more of the graph unexplored (mirrors the `has_more` pagination
    /// convention, Issue #3226).
    pub has_more: bool,
}

impl LineageView {
    /// Number of distinct fact versions in the closure (excludes the root).
    #[inline]
    pub fn count(&self) -> usize {
        self.entries.len()
    }
}

/// An immutable record declaring that one fact version was derived from a set
/// of source fact versions, recorded at a transaction time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageRecord {
    /// The fact version that was produced.
    pub derived: LineageRef,
    /// The fact versions it was computed from (order preserved as declared;
    /// deduplicated).
    pub sources: Vec<LineageRef>,
    /// The transaction time at which this derivation was recorded. Used to
    /// answer `AS OF` lineage queries: a record is invisible to a query whose
    /// `as_of` transaction time precedes `recorded_at`.
    pub recorded_at: Timestamp,
}

/// Errors that can occur when recording a [`LineageRecord`].
///
/// Source-existence validation lives at the database layer (which owns the
/// historical store); the errors here are the structural guards the store
/// itself enforces.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LineageError {
    /// A declared source reference does not resolve to an existing fact
    /// version (unknown version, or a version whose entity does not match the
    /// reference). The write is rejected before any commit — no silent
    /// dangling lineage.
    #[error(
        "derivation source {entity} @ version {version} does not exist",
        entity = .reference.entity,
        version = .reference.version.as_u64()
    )]
    SourceNotFound {
        /// The unresolved source reference.
        reference: LineageRef,
    },

    /// A version was declared as derived from itself.
    #[error("fact {0} cannot be derived from itself")]
    SelfDerivation(VersionId),

    /// Recording the derivation would close a cycle: the derived version is
    /// already reachable by walking upstream from one of the declared
    /// sources. The path names the cycle, from the offending source up to the
    /// derived version.
    #[error("derivation would create a cycle: {}", format_cycle(.path))]
    CycleDetected {
        /// The upstream path from a declared source to the derived version
        /// that closes the cycle (source first, derived version last).
        path: Vec<VersionId>,
    },

    /// A derivation was already recorded for this derived version. Lineage is
    /// write-once per version (versions are immutable); re-declaring is
    /// rejected rather than silently overwriting recorded history.
    #[error("lineage already recorded for fact {0}")]
    AlreadyRecorded(VersionId),
}

fn format_cycle(path: &[VersionId]) -> String {
    path.iter()
        .map(|v| v.as_u64().to_string())
        .collect::<Vec<_>>()
        .join(" -> ")
}

/// Options bounding a lineage closure query.
#[derive(Debug, Clone, Copy)]
pub struct LineageQueryOptions {
    /// Maximum transitive depth to expand (hops from the root). Depth `0`
    /// returns an empty closure; depth `1` returns only direct
    /// parents/children.
    pub max_depth: usize,
    /// Maximum number of entries to return. When the traversal would exceed
    /// this, it stops and the closure's `has_more` flag is set.
    pub limit: usize,
    /// Optional `AS OF` transaction-time bound: only lineage records with
    /// `recorded_at <= as_of` are followed, so the closure reflects lineage as
    /// it was recorded by that transaction time. `None` uses all records.
    pub as_of: Option<Timestamp>,
}

impl LineageQueryOptions {
    /// Default depth cap used when a caller does not specify one.
    pub const DEFAULT_MAX_DEPTH: usize = 32;
    /// Default entry cap used when a caller does not specify one.
    pub const DEFAULT_LIMIT: usize = 1000;

    /// Options with the default depth and limit and no `AS OF` bound.
    pub fn new() -> Self {
        Self {
            max_depth: Self::DEFAULT_MAX_DEPTH,
            limit: Self::DEFAULT_LIMIT,
            as_of: None,
        }
    }

    /// Set the maximum transitive depth.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }

    /// Set the maximum number of returned entries.
    #[must_use]
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Set the `AS OF` transaction-time bound.
    #[must_use]
    pub fn with_as_of(mut self, as_of: Timestamp) -> Self {
        self.as_of = Some(as_of);
        self
    }
}

impl Default for LineageQueryOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// One node in a lineage closure: a referenced fact version and the minimum
/// number of hops at which it was reached from the query root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineageEntry {
    /// The reached fact version.
    pub reference: LineageRef,
    /// Minimum hop distance from the query root (`1` = direct
    /// parent/child).
    pub depth: usize,
}

/// The result of an upstream or downstream lineage closure query.
///
/// Entries are ordered by increasing depth (breadth-first), then by the order
/// they were discovered, and never include the query root itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageClosure {
    /// The fact the closure was computed from.
    pub root: LineageRef,
    /// The reachable fact versions with their minimum depth.
    pub entries: Vec<LineageEntry>,
    /// `true` if traversal stopped because it hit the entry `limit` or the
    /// `max_depth` bound while more of the graph remained unexplored — mirrors
    /// the `has_more` pagination convention (Issue #3226).
    pub has_more: bool,
}

impl LineageClosure {
    /// Number of distinct fact versions in the closure (excludes the root).
    #[inline]
    pub fn count(&self) -> usize {
        self.entries.len()
    }

    /// The greatest depth present in the closure (`0` for an empty closure).
    pub fn max_depth(&self) -> usize {
        self.entries.iter().map(|e| e.depth).max().unwrap_or(0)
    }
}

/// An immutable, in-memory index of fact-to-fact derivation lineage.
///
/// Maintains two adjacency maps keyed by the globally-unique [`VersionId`]:
/// `upstream` (a derived version -> the record naming its sources) and
/// `downstream` (a source version -> the versions derived from it). Closures
/// in either direction are breadth-first walks over these maps.
#[derive(Debug, Default)]
pub struct LineageStore {
    /// derived version -> its lineage record (one per version; write-once).
    ///
    /// `VersionId` is an already-unique, sequentially-allocated internal id
    /// (never derived from untrusted input), so this is keyed via
    /// [`IdHashBuilder`] to avoid SipHash overhead on every lookup — the same
    /// pattern already used for `NodeId`/`EdgeId`-keyed maps elsewhere (see
    /// its docs).
    upstream: DashMap<VersionId, LineageRecord, IdHashBuilder>,
    /// source version -> derived versions that declared it as a source.
    downstream: DashMap<VersionId, Vec<VersionId>, IdHashBuilder>,
    /// Serializes the check-then-act critical section of [`Self::record`] so
    /// the `contains_key` write-once check, the cycle scan, and the paired
    /// `upstream`/`downstream` inserts are one atomic step. Without it, two
    /// concurrent records of the *same* derived version could both pass the
    /// `contains_key` check and the second would silently overwrite the first
    /// (a lost update violating write-once). Reads (closure queries) never
    /// take this lock, so they stay fully concurrent — only the low-frequency
    /// write path is serialized.
    write_lock: parking_lot::Mutex<()>,
}

impl LineageStore {
    /// Create an empty lineage store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of derivation records held.
    pub fn len(&self) -> usize {
        self.upstream.len()
    }

    /// Whether any derivation has been recorded.
    pub fn is_empty(&self) -> bool {
        self.upstream.is_empty()
    }

    /// Record that `derived` was computed from `sources` at `recorded_at`.
    ///
    /// Sources are deduplicated preserving first-seen order. An empty (or
    /// entirely self-referential) source set is a no-op that records nothing
    /// and returns `Ok(())` — callers normalise "no lineage" to not calling
    /// this at all, but an all-duplicates-removed empty set must not fabricate
    /// a record.
    ///
    /// # Errors
    ///
    /// - [`LineageError::SelfDerivation`] if a source names the derived
    ///   version.
    /// - [`LineageError::CycleDetected`] if the derived version is already
    ///   reachable upstream from a source (structurally impossible via the
    ///   normal write path; see the module docs).
    /// - [`LineageError::AlreadyRecorded`] if a derivation was already
    ///   recorded for `derived.version` (lineage is write-once per version).
    pub fn record(
        &self,
        derived: LineageRef,
        sources: Vec<LineageRef>,
        recorded_at: Timestamp,
    ) -> Result<(), LineageError> {
        // Deduplicate sources, preserving declaration order, and reject
        // self-derivation. This is pure (touches no shared state) so it runs
        // outside the write lock.
        let mut seen: HashSet<VersionId, IdHashBuilder> =
            HashSet::with_hasher(IdHashBuilder::default());
        let mut deduped: Vec<LineageRef> = Vec::with_capacity(sources.len());
        for source in sources {
            if source.version == derived.version {
                return Err(LineageError::SelfDerivation(derived.version));
            }
            if seen.insert(source.version) {
                deduped.push(source);
            }
        }

        if deduped.is_empty() {
            return Ok(());
        }

        // Everything below mutates or reads-for-mutation the shared adjacency
        // maps and must be a single atomic step: two concurrent records of the
        // same derived version must not both pass the write-once check, and the
        // cycle scan must see a consistent graph. Hold the write lock across the
        // whole check-then-act region. (Reads never take this lock.)
        let _guard = self.write_lock.lock();

        if self.upstream.contains_key(&derived.version) {
            return Err(LineageError::AlreadyRecorded(derived.version));
        }

        // Cycle guard: for each source, ensure the derived version is not
        // already reachable by walking upstream from that source.
        for source in &deduped {
            if let Some(path) = self.upstream_path_to(source.version, derived.version) {
                return Err(LineageError::CycleDetected { path });
            }
        }

        for source in &deduped {
            self.downstream
                .entry(source.version)
                .or_default()
                .push(derived.version);
        }
        self.upstream.insert(
            derived.version,
            LineageRecord {
                derived,
                sources: deduped,
                recorded_at,
            },
        );
        Ok(())
    }

    /// The recorded derivation for `version`, if any.
    pub fn record_for(&self, version: VersionId) -> Option<LineageRecord> {
        self.upstream.get(&version).map(|r| r.value().clone())
    }

    /// A copy of every derivation record held, in no particular order.
    ///
    /// For whole-store audits (stale premises). Reads never take the write
    /// lock, so a record committed concurrently may or may not appear.
    pub fn records(&self) -> Vec<LineageRecord> {
        self.upstream.iter().map(|r| r.value().clone()).collect()
    }

    /// Direct sources (parents) of `version`.
    pub fn direct_upstream(&self, version: VersionId) -> Vec<LineageRef> {
        self.upstream
            .get(&version)
            .map(|r| r.value().sources.clone())
            .unwrap_or_default()
    }

    /// If `derived` is reachable by walking upstream from `start`, return the
    /// path `[start, ..., derived]`; otherwise `None`. Used for cycle
    /// detection.
    fn upstream_path_to(&self, start: VersionId, target: VersionId) -> Option<Vec<VersionId>> {
        // BFS with parent tracking so we can reconstruct the path.
        let mut visited: HashSet<VersionId, IdHashBuilder> =
            HashSet::with_hasher(IdHashBuilder::default());
        let mut parents: std::collections::HashMap<VersionId, VersionId, IdHashBuilder> =
            std::collections::HashMap::with_hasher(IdHashBuilder::default());
        let mut queue = VecDeque::new();
        visited.insert(start);
        queue.push_back(start);
        while let Some(current) = queue.pop_front() {
            if current == target {
                // Reconstruct path from start to target.
                let mut path = vec![target];
                let mut node = target;
                while let Some(&parent) = parents.get(&node) {
                    path.push(parent);
                    node = parent;
                }
                path.reverse();
                return Some(path);
            }
            if let Some(record) = self.upstream.get(&current) {
                for source in &record.value().sources {
                    if visited.insert(source.version) {
                        parents.insert(source.version, current);
                        queue.push_back(source.version);
                    }
                }
            }
        }
        None
    }

    /// Compute the transitive upstream closure ("what was this derived
    /// from?") of `root`, bounded by `options`.
    pub fn upstream_closure(
        &self,
        root: LineageRef,
        options: LineageQueryOptions,
    ) -> LineageClosure {
        self.closure(root, options, Direction::Upstream)
    }

    /// Compute the transitive downstream closure ("what has been derived from
    /// this?") of `root`, bounded by `options` — the retraction blast-radius
    /// report.
    pub fn downstream_closure(
        &self,
        root: LineageRef,
        options: LineageQueryOptions,
    ) -> LineageClosure {
        self.closure(root, options, Direction::Downstream)
    }

    fn closure(
        &self,
        root: LineageRef,
        options: LineageQueryOptions,
        direction: Direction,
    ) -> LineageClosure {
        let mut entries = Vec::new();
        let mut visited: HashSet<VersionId, IdHashBuilder> =
            HashSet::with_hasher(IdHashBuilder::default());
        visited.insert(root.version);
        let mut has_more = false;

        // BFS frontier of (reference, depth).
        let mut frontier: Vec<LineageRef> = vec![root];
        let mut depth = 0usize;

        // Reused across every visited node so a walk allocates per buffer
        // doubling, not per node (see `NeighbourBuffers`).
        let mut buffers = NeighbourBuffers::default();

        'outer: while !frontier.is_empty() && depth < options.max_depth {
            depth += 1;
            let mut next: Vec<LineageRef> = Vec::new();
            for node in &frontier {
                self.neighbours(node.version, options.as_of, direction, &mut buffers);
                for &neighbour in &buffers.neighbours {
                    if !visited.insert(neighbour.version) {
                        continue;
                    }
                    if entries.len() >= options.limit {
                        has_more = true;
                        break 'outer;
                    }
                    entries.push(LineageEntry {
                        reference: neighbour,
                        depth,
                    });
                    next.push(neighbour);
                }
            }
            // If we stopped expanding because of the depth cap, flag has_more
            // only when the unexplored frontier actually has an unvisited
            // neighbour beyond the cap — a node whose one more hop would reveal
            // a new entry. A frontier of pure leaves (nothing further upstream/
            // downstream) means the closure is complete, so has_more stays
            // false (returning exactly the chain at its own length is not
            // "truncated").
            if depth == options.max_depth
                && self.frontier_has_unvisited_neighbour(
                    &next,
                    direction,
                    options.as_of,
                    &visited,
                    &mut buffers,
                )
            {
                has_more = true;
            }
            frontier = next;
        }

        LineageClosure {
            root,
            entries,
            has_more,
        }
    }

    /// Whether any node in the (depth-capped) frontier has at least one
    /// neighbour, in `direction`, that has not already been visited — i.e.
    /// expanding one more hop would yield a genuinely new closure entry. Used
    /// to decide `has_more` precisely at the depth cap so a fully-returned
    /// chain is not falsely marked truncated.
    fn frontier_has_unvisited_neighbour(
        &self,
        frontier: &[LineageRef],
        direction: Direction,
        as_of: Option<Timestamp>,
        visited: &HashSet<VersionId, IdHashBuilder>,
        buffers: &mut NeighbourBuffers,
    ) -> bool {
        frontier.iter().any(|node| {
            self.neighbours(node.version, as_of, direction, buffers);
            buffers
                .neighbours
                .iter()
                .any(|nb| !visited.contains(&nb.version))
        })
    }

    /// Replace `buffers.neighbours` with the neighbours of `version` in
    /// `direction`, filtered by the optional `as_of` transaction-time bound,
    /// in recorded order.
    fn neighbours(
        &self,
        version: VersionId,
        as_of: Option<Timestamp>,
        direction: Direction,
        buffers: &mut NeighbourBuffers,
    ) {
        buffers.neighbours.clear();
        match direction {
            Direction::Upstream => {
                self.neighbours_upstream(version, as_of, &mut buffers.neighbours)
            }
            Direction::Downstream => self.neighbours_downstream(version, as_of, buffers),
        }
    }

    /// Append the upstream neighbours of `version` (its declared sources) to
    /// `out`, unless its record is later than `as_of`.
    fn neighbours_upstream(
        &self,
        version: VersionId,
        as_of: Option<Timestamp>,
        out: &mut Vec<LineageRef>,
    ) {
        if let Some(record) = self.upstream.get(&version) {
            let record = record.value();
            if as_of.is_some_and(|as_of| record.recorded_at > as_of) {
                return;
            }
            out.extend_from_slice(&record.sources);
        }
    }

    /// Append the downstream neighbours of `version` (versions derived from
    /// it) to `buffers.neighbours`, skipping records later than `as_of`.
    ///
    /// The derived-version list is copied into `buffers.derived` and the
    /// `downstream` guard dropped before any `upstream` lookup, so this never
    /// holds guards on both maps at once.
    fn neighbours_downstream(
        &self,
        version: VersionId,
        as_of: Option<Timestamp>,
        buffers: &mut NeighbourBuffers,
    ) {
        buffers.derived.clear();
        match self.downstream.get(&version) {
            Some(list) => buffers.derived.extend_from_slice(list.value()),
            None => return,
        }
        for dv in &buffers.derived {
            if let Some(record) = self.upstream.get(dv) {
                let record = record.value();
                if as_of.is_some_and(|as_of| record.recorded_at > as_of) {
                    continue;
                }
                buffers.neighbours.push(record.derived);
            }
        }
    }
}

/// Scratch buffers one closure walk reuses for every node it expands, so
/// reading a node's neighbours allocates only when a buffer must grow.
#[derive(Default)]
struct NeighbourBuffers {
    /// The current node's neighbours, filled by [`LineageStore::neighbours`].
    neighbours: Vec<LineageRef>,
    /// Copy of a node's derived-version list, read before the `upstream`
    /// lookups in [`LineageStore::neighbours_downstream`].
    derived: Vec<VersionId>,
}

#[derive(Debug, Clone, Copy)]
enum Direction {
    Upstream,
    Downstream,
}

#[cfg(test)]
mod tests;
