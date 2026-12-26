//! Counterfactual exclusion replay — *the world without source X* (Issue #3357).
//!
//! A **counterfactual view** materializes a read-only shadow of the database as
//! it would exist had a named source's writes never been recorded. Recorded
//! history is replayed in transaction-time order with writes matching an
//! *exclusion predicate* over provenance omitted, and the survivors are restored
//! into a fresh, physically separate shadow storage — so the real database is
//! never mutated (AC4) and the view is fully queryable through the existing
//! read surfaces, including `AS OF` and history reads with their bi-temporal
//! coordinates preserved (AC3).
//!
//! This answers questions no incumbent can even express: *"how much did the
//! poisoned feed contaminate?"*, *"does removing this low-confidence scraper
//! change any answers?"*, *"what does this expensive feed actually contribute?"*
//! — each in one materialization plus one divergence-report read.
//!
//! # Status
//!
//! Implemented (cohort `semantic-temporal`, Rust API). Materialization
//! shallow-clones the raw version records under a brief `historical` read guard,
//! then **off-lock** folds out the excluded writes and writes the survivors again
//! into a fresh shadow [`HistoricalStorage`] (backing `AS OF` and history reads)
//! and, for each surviving open-interval head, into a fresh shadow
//! [`CurrentStorage`] (backing current-state reads and adjacency). The shadow
//! current store gives current-state reads the real DB's current-state-index
//! semantics — present iff the head interval is open, **independent of
//! valid-time-at-now** — so a no-op view equals the real DB even for #3221
//! future-dated valid times; use the `get_*_at_time` surface for bi-temporal
//! `AS OF` reads. See `docs/plans/2026-07-19-counterfactual-replay.md` for the
//! full design, including the AC2 orphaned-update contract, the reconstruction
//! mechanism, and the hot-tier-only / version-cap / shared-value-reassertion
//! caveats. The MCP surface is a deferred follow-up (design §9).
//!
//! # Labeling scope (AC8)
//!
//! Every view is labeled via [`CounterfactualView::is_counterfactual`] (always
//! `true`) and its `name` surfaces in the handle. At this Rust-API level the
//! stronger guarantee is **type-level**: reads are only reachable through a
//! [`CounterfactualView`], never a real-DB handle. The AC8 per-response-envelope
//! `counterfactual: true` marker lands with the deferred MCP surface.
//!
//! # Exclusion-replay semantics (AC2, summary)
//!
//! Survivors keep their transaction time and the valid time their writer gave.
//! Where a survivor's valid interval *ends* depends on the writes around it
//! (ADR-0061), so the shadow store works that out again from the survivors: a
//! backdated update that ended where an excluded value began is open-ended in
//! the view. A later write by
//! a surviving source that targets an entity with no surviving prior version is
//! *unappliable*: it is dropped and counted as an orphaned update rather than
//! promoted to a create (promoting it would re-introduce the excluded source's
//! carried-forward properties — see the design doc). Writes recorded without
//! provenance never match a source predicate and are never excluded (AC7).
//!
//! # Example
//!
//! ```rust,no_run
//! # #[cfg(feature = "semantic-temporal")]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::experimental::temporal::counterfactual::{
//!     CounterfactualConfig, ExclusionPredicate,
//! };
//!
//! let db = AletheiaDB::new()?;
//! // "What would we believe if `poisoned-feed` had never written?"
//! let predicate = ExclusionPredicate::source("poisoned-feed");
//! let view = db.counterfactual_replay("no-poison", predicate, CounterfactualConfig::default())?;
//! assert!(view.is_counterfactual());
//! assert_eq!(view.handle().name(), "no-poison");
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "semantic-temporal"))]
//! # fn main() {}
//! ```

use crate::AletheiaDB;
use crate::core::graph::{Edge, Node};
use crate::core::history::{EntityHistory, VersionInfo};
use crate::core::id::{EdgeId, EntityId, NodeId, VersionId, strip_structural_tag};
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::property::PropertyMap;
use crate::core::provenance::{Provenance, ProvenanceFilter};
use crate::core::temporal::{BiTemporalInterval, Timestamp};
use crate::core::version::{AnchorConfig, EdgeVersion, NodeVersion, PropertyDelta};
use crate::experimental::temporal::belief_revision::classify_writes;
use crate::storage::current::CurrentStorage;
use crate::storage::historical::{HistoricalStorage, RetentionPolicy, UpdatePlan};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Default cap on the number of recorded versions a single counterfactual replay
/// will materialize before failing with [`CounterfactualError::HistoryTooLarge`].
///
/// Chosen larger than the point-in-time scan cap (`max_schema_as_of_entities`,
/// default 50,000) because replay materializes whole-history *version records*, a
/// categorically larger working set than an entity scan. See the design doc §8.
pub const DEFAULT_MAX_REPLAY_VERSIONS: usize = 5_000_000;

/// A predicate over write-time [`Provenance`] deciding which recorded writes are
/// *excluded* from a counterfactual replay (Issue #3357, AC1).
///
/// At minimum this expresses "source equals `S`" ([`ExclusionPredicate::source`])
/// and "source in `{S1..Sn}`" ([`ExclusionPredicate::sources`]), optionally
/// bounded to a transaction-time range
/// ([`ExclusionPredicate::within_transaction_time`]).
///
/// **Unattributed writes are never excluded** (AC7): a write with no provenance
/// bundle matches no source predicate. Internally this reuses [`ProvenanceFilter`]
/// (Issue #3348), whose `matches(None)` is `false`, so the caveat is enforced by
/// construction.
#[derive(Debug, Clone)]
pub struct ExclusionPredicate {
    /// The set of sources to exclude (any-of match), lifted into the shared
    /// [`ProvenanceFilter`] semantics. `None` means "no source constraint" — an
    /// inactive predicate that excludes nothing.
    filter: Option<ProvenanceFilter>,
    /// Inclusive lower bound on a write's transaction time for it to be excluded.
    tx_from: Option<Timestamp>,
    /// Exclusive upper bound on a write's transaction time for it to be excluded.
    tx_to: Option<Timestamp>,
}

impl ExclusionPredicate {
    /// Exclude all writes attributed to a single `source`.
    #[must_use]
    pub fn source(source: impl Into<String>) -> Self {
        let filter = ProvenanceFilter::validated(Some(source.into()), None, None, false)
            .ok()
            .flatten();
        Self {
            filter,
            tx_from: None,
            tx_to: None,
        }
    }

    /// Exclude all writes attributed to any source in the provided set
    /// (any-of match).
    #[must_use]
    pub fn sources(sources: impl IntoIterator<Item = String>) -> Self {
        let list: Vec<String> = sources.into_iter().collect();
        let filter = ProvenanceFilter::validated(None, Some(list), None, false)
            .ok()
            .flatten();
        Self {
            filter,
            tx_from: None,
            tx_to: None,
        }
    }

    /// Bound exclusion to writes whose transaction time falls in
    /// `[from, to)` (each bound optional; `from` inclusive, `to` exclusive).
    ///
    /// A write outside the bound is *kept* even if its source matches, so a
    /// caller can excise only the window a compromised source was active.
    #[must_use]
    pub fn within_transaction_time(
        mut self,
        from: Option<Timestamp>,
        to: Option<Timestamp>,
    ) -> Self {
        self.tx_from = from;
        self.tx_to = to;
        self
    }

    /// Whether the write bearing `provenance`, recorded at `tx_time`, is excluded
    /// by this predicate.
    ///
    /// Returns `false` for unattributed writes (`provenance.is_none()`), enforcing
    /// the AC7 caveat. A write is excluded iff its source matches **and** its
    /// transaction time falls within the optional `[tx_from, tx_to)` bound.
    #[must_use]
    pub(crate) fn excludes(&self, provenance: Option<&Provenance>, tx_time: Timestamp) -> bool {
        let Some(filter) = &self.filter else {
            return false;
        };
        if let Some(from) = self.tx_from
            && tx_time < from
        {
            return false;
        }
        if let Some(to) = self.tx_to
            && tx_time >= to
        {
            return false;
        }
        filter.matches(provenance)
    }
}

/// Guardrails for a counterfactual replay (Issue #3357, AC8).
#[derive(Debug, Clone, Copy)]
pub struct CounterfactualConfig {
    /// Maximum number of recorded versions to materialize before failing with a
    /// structured [`CounterfactualError::HistoryTooLarge`]. Defaults to
    /// [`DEFAULT_MAX_REPLAY_VERSIONS`].
    pub max_replay_versions: usize,
}

impl Default for CounterfactualConfig {
    fn default() -> Self {
        Self {
            max_replay_versions: DEFAULT_MAX_REPLAY_VERSIONS,
        }
    }
}

/// The blast-radius report produced when a counterfactual view is materialized
/// (Issue #3357, AC5).
///
/// Every field is a deterministic function of the recorded history and the
/// exclusion predicate, so two materializations with the same inputs produce
/// identical reports (AC6).
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct DivergenceReport {
    /// Number of recorded writes (versions) excluded by the predicate.
    excluded_writes: usize,
    /// Number of unattributed writes (no provenance) encountered during replay —
    /// surfaced so callers understand the AC7 unattributed-data caveat.
    unattributed_writes_encountered: usize,
    /// Number of later writes dropped as *unappliable* because their target had no
    /// surviving prior version at that point in the replay (AC2 orphaned updates).
    orphaned_updates: usize,
    /// Number of entities whose current state differs between the real and
    /// counterfactual views (but still exist).
    entities_changed: usize,
    /// Number of entities removed entirely (their whole version chain excluded).
    entities_removed: usize,
    /// The entities whose current state changed.
    #[cfg_attr(feature = "serde", serde(serialize_with = "serialize_entity_ids"))]
    changed_entities: Vec<EntityId>,
    /// The entities removed entirely.
    #[cfg_attr(feature = "serde", serde(serialize_with = "serialize_entity_ids"))]
    removed_entities: Vec<EntityId>,
}

/// Serialize a slice of [`EntityId`] as a sequence of their `Display` strings
/// (e.g. `"Node(7)"`), since [`EntityId`] does not implement `Serialize`.
#[cfg(feature = "serde")]
fn serialize_entity_ids<S>(ids: &[EntityId], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeSeq;
    let mut seq = serializer.serialize_seq(Some(ids.len()))?;
    for id in ids {
        seq.serialize_element(&id.to_string())?;
    }
    seq.end()
}

impl DivergenceReport {
    /// Count of recorded writes excluded by the predicate.
    #[must_use]
    pub fn excluded_writes(&self) -> usize {
        self.excluded_writes
    }

    /// Count of unattributed writes (no provenance) encountered during replay.
    #[must_use]
    pub fn unattributed_writes_encountered(&self) -> usize {
        self.unattributed_writes_encountered
    }

    /// Count of later writes dropped as unappliable orphaned updates (AC2).
    #[must_use]
    pub fn orphaned_updates(&self) -> usize {
        self.orphaned_updates
    }

    /// Count of entities whose current state differs between real and view.
    #[must_use]
    pub fn entities_changed(&self) -> usize {
        self.entities_changed
    }

    /// Count of entities removed entirely from the view.
    #[must_use]
    pub fn entities_removed(&self) -> usize {
        self.entities_removed
    }

    /// The entities whose current state changed.
    #[must_use]
    pub fn changed_entities(&self) -> &[EntityId] {
        &self.changed_entities
    }

    /// The entities removed entirely.
    #[must_use]
    pub fn removed_entities(&self) -> &[EntityId] {
        &self.removed_entities
    }
}

/// A handle naming a materialized counterfactual view (Issue #3357, AC1).
///
/// The name surfaces in every response so a caller can never mistake a
/// counterfactual answer for real state (AC8).
#[derive(Debug, Clone)]
pub struct CounterfactualHandle {
    name: String,
}

impl CounterfactualHandle {
    /// The caller-supplied name of the view.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// A materialized, read-only counterfactual view of the database (Issue #3357).
///
/// Owns a physically separate shadow storage; dropping the view reclaims it,
/// leaving the real database byte-identical (AC4). Reads delegate to the existing
/// historical read implementations bound to the shadow storage, so `AS OF` and
/// history reads behave as if the excluded writes never happened, including
/// bi-temporal coordinates (AC3).
///
/// Every response is labeled counterfactual via [`CounterfactualView::is_counterfactual`].
pub struct CounterfactualView {
    handle: CounterfactualHandle,
    report: DivergenceReport,
    /// Physically separate shadow historical storage holding only the surviving
    /// versions and the valid-time slices they leave. Owned by the view, so
    /// dropping the view reclaims it and the real database is never touched
    /// (AC4). Backs the `AS OF` and history read surfaces.
    shadow: HistoricalStorage,
    /// Physically separate shadow current-state storage holding the surviving
    /// **head** of every entity present in the view (each entity whose latest
    /// surviving version is not a retraction/delete). Backs the current-state
    /// reads and adjacency, matching the real DB's current-state index semantics
    /// exactly (present iff the head interval is open, **independent of
    /// valid-time-at-now**) so a no-op view equals the real DB even for
    /// #3221 future-dated valid times.
    current: CurrentStorage,
}

impl CounterfactualView {
    /// The divergence report produced at materialization (AC5).
    #[must_use]
    pub fn report(&self) -> &DivergenceReport {
        &self.report
    }

    /// The handle naming this view (AC1).
    #[must_use]
    pub fn handle(&self) -> &CounterfactualHandle {
        &self.handle
    }

    /// Always `true`: every counterfactual view response is labeled as such so no
    /// caller mistakes counterfactual answers for real ones (AC8).
    #[must_use]
    pub fn is_counterfactual(&self) -> bool {
        true
    }

    /// Read a node's current state in the counterfactual view.
    ///
    /// Reads through the shadow **current-state** store, matching the real DB's
    /// current-state index semantics: a node is present iff its latest surviving
    /// version is not a retraction/delete, *independent of whether its valid
    /// interval contains now* (so a #3221 future-dated `valid_from` node is
    /// present, exactly as in the real DB). Use [`Self::get_node_at_time`] for the
    /// bi-temporal `AS OF` surface instead.
    ///
    /// # Errors
    ///
    /// Returns [`CounterfactualError::NotFound`] for a node absent from the view.
    pub fn get_node(&self, id: NodeId) -> Result<Node, CounterfactualError> {
        self.current
            .get_node(id)
            .map_err(|_| CounterfactualError::NotFound(format!("node {id}")))
    }

    /// Read an edge's current state in the counterfactual view.
    ///
    /// Matches the real DB's current-state index semantics (see [`Self::get_node`]).
    ///
    /// # Errors
    ///
    /// Returns [`CounterfactualError::NotFound`] for an edge absent from the view.
    pub fn get_edge(&self, id: EdgeId) -> Result<Edge, CounterfactualError> {
        self.current
            .get_edge(id)
            .map_err(|_| CounterfactualError::NotFound(format!("edge {id}")))
    }

    /// Read a node as of a bi-temporal coordinate in the counterfactual view
    /// (AC3).
    ///
    /// The excluded writes never happened on the shadow timeline, so an `AS OF`
    /// read cannot resurrect an entirely-excluded node and reflects the surviving
    /// state at `(valid_time, transaction_time)`.
    ///
    /// # Errors
    ///
    /// Returns [`CounterfactualError::NotFound`] when no surviving version is
    /// visible at the requested coordinate.
    pub fn get_node_at_time(
        &self,
        id: NodeId,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Result<Node, CounterfactualError> {
        self.shadow
            .get_node_at_time(id, valid_time, transaction_time)
            .map_err(|_| CounterfactualError::NotFound(format!("node {id}")))
    }

    /// Read an edge as of a bi-temporal coordinate in the counterfactual view
    /// (AC3).
    ///
    /// # Errors
    ///
    /// Returns [`CounterfactualError::NotFound`] when no surviving version is
    /// visible at the requested coordinate.
    pub fn get_edge_at_time(
        &self,
        id: EdgeId,
        valid_time: Timestamp,
        transaction_time: Timestamp,
    ) -> Result<Edge, CounterfactualError> {
        self.shadow
            .get_edge_at_time(id, valid_time, transaction_time)
            .map_err(|_| CounterfactualError::NotFound(format!("edge {id}")))
    }

    /// Read a node's full version history in the counterfactual view (AC3).
    ///
    /// The returned history contains only surviving versions — none attributed to
    /// an excluded source — with their original transaction times and valid
    /// starts. A valid interval ends where the next surviving value begins.
    ///
    /// # Errors
    ///
    /// Returns [`CounterfactualError::NotFound`] for a node with no surviving
    /// versions in the view.
    pub fn get_node_history(&self, id: NodeId) -> Result<EntityHistory, CounterfactualError> {
        self.shadow
            .get_node_history(id)
            .map_err(|_| CounterfactualError::NotFound(format!("node {id}")))
    }

    /// Read an edge's full version history in the counterfactual view (AC3).
    ///
    /// # Errors
    ///
    /// Returns [`CounterfactualError::NotFound`] for an edge with no surviving
    /// versions in the view.
    pub fn get_edge_history(&self, id: EdgeId) -> Result<EntityHistory, CounterfactualError> {
        self.shadow
            .get_edge_history(id)
            .map_err(|_| CounterfactualError::NotFound(format!("edge {id}")))
    }

    /// The outgoing edges of a node in the counterfactual view (current state).
    ///
    /// Provided so callers can traverse the counterfactual graph; edges whose
    /// creating write was excluded (or whose surviving head is retracted) are
    /// absent. An edge whose endpoint node was removed entirely is still returned
    /// (dangling), mirroring the engine's documented orphaned-edge behavior.
    /// Edges are returned sorted by id for determinism. Reads through the shadow
    /// current-state adjacency index (O(degree)), matching real-DB semantics.
    #[must_use]
    pub fn get_outgoing_edges(&self, id: NodeId) -> Vec<Edge> {
        self.adjacent_edges(self.current.get_outgoing_edges(id))
    }

    /// The incoming edges of a node in the counterfactual view (current state).
    /// Edges are returned sorted by id. See [`Self::get_outgoing_edges`].
    #[must_use]
    pub fn get_incoming_edges(&self, id: NodeId) -> Vec<Edge> {
        self.adjacent_edges(self.current.get_incoming_edges(id))
    }

    /// Resolve a list of adjacent edge ids to their current-state [`Edge`]s in the
    /// view, sorted by id for determinism.
    fn adjacent_edges(&self, mut edge_ids: Vec<EdgeId>) -> Vec<Edge> {
        edge_ids.sort_unstable();
        edge_ids
            .into_iter()
            .filter_map(|edge_id| self.current.get_edge(edge_id).ok())
            .collect()
    }
}

/// Errors from counterfactual replay (Issue #3357).
///
/// Maps to the #3234 MCP structured error codes when the MCP surface lands (a
/// deferred follow-up): `HistoryTooLarge` → `FAILED_PRECONDITION`, `NotFound` →
/// `NOT_FOUND`, `Internal` → `INTERNAL` — all non-retriable.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CounterfactualError {
    /// The recorded history exceeds the configured replay cap (AC8).
    #[error(
        "recorded history too large for counterfactual replay: {versions} versions exceeds cap of {cap}"
    )]
    HistoryTooLarge {
        /// The number of recorded versions that would be materialized.
        versions: usize,
        /// The configured [`CounterfactualConfig::max_replay_versions`] cap.
        cap: usize,
    },
    /// The requested entity does not exist in the counterfactual view.
    #[error("entity not found in counterfactual view: {0}")]
    NotFound(String),
    /// An internal error occurred while materializing or reading the view.
    #[error("internal counterfactual replay error: {0}")]
    Internal(String),
}

impl AletheiaDB {
    /// Materialize a read-only counterfactual view excluding writes matching
    /// `predicate` from recorded history (Issue #3357).
    ///
    /// Returns a [`CounterfactualView`] handle naming the view, its divergence
    /// report, and shadow-bound read methods. The real database is never mutated
    /// (AC4).
    ///
    /// # Errors
    ///
    /// Returns [`CounterfactualError::HistoryTooLarge`] when the recorded version
    /// count exceeds `config.max_replay_versions` (AC8), or
    /// [`CounterfactualError::Internal`] on an unexpected storage error while
    /// enumerating or restoring history.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # #[cfg(feature = "semantic-temporal")]
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use aletheiadb::AletheiaDB;
    /// use aletheiadb::experimental::temporal::counterfactual::{
    ///     CounterfactualConfig, ExclusionPredicate,
    /// };
    ///
    /// let db = AletheiaDB::new()?;
    /// let predicate = ExclusionPredicate::sources(["scraper-a".into(), "scraper-b".into()]);
    /// let _ = db.counterfactual_replay("no-scrapers", predicate, CounterfactualConfig::default());
    /// # Ok(())
    /// # }
    /// # #[cfg(not(feature = "semantic-temporal"))]
    /// # fn main() {}
    /// ```
    pub fn counterfactual_replay(
        &self,
        name: impl Into<String>,
        predicate: ExclusionPredicate,
        config: CounterfactualConfig,
    ) -> Result<CounterfactualView, CounterfactualError> {
        let name = name.into();

        // --- Snapshot raw version records under a brief read guard. ---------
        // Only *shallow* clones of the version records happen under the lock
        // (PropertyMap/PropertyDelta are Arc-backed, so this is O(versions)
        // allocation, not reconstruction); the guard is released before any
        // history reconstruction or folding, so writers are not stalled for the
        // whole replay. Enumeration only ever sees hot-tier history (cold-migrated
        // versions are omitted from the view, report, and cap — see the type docs).
        let mut source = HistoricalStorage::new();
        let (raw_nodes, raw_edges) = {
            let hist = self.historical.read();

            // AC8 guardrail: fail fast, before allocating any shadow storage. The
            // cap counts *versions*, not bytes (a byte/vector-aware guard is a
            // follow-up).
            let total_versions = hist.get_node_versions().len() + hist.get_edge_versions().len();
            if total_versions > config.max_replay_versions {
                return Err(CounterfactualError::HistoryTooLarge {
                    versions: total_versions,
                    cap: config.max_replay_versions,
                });
            }

            // A hot version can be stored as a delta from a version that is cold.
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(tiered) = hist.tiered_storage_arc() {
                source.set_tiered_storage(tiered);
            }

            let raw_nodes: Vec<NodeVersion> = hist.get_node_versions().values().cloned().collect();
            let raw_edges: Vec<EdgeVersion> = hist.get_edge_versions().values().cloned().collect();
            (raw_nodes, raw_edges)
        };

        // --- Reconstruct full histories OFF-LOCK in a throwaway source store.
        // `rebuild_version_chains` re-derives heads (insert_restored sets the head
        // to the last-inserted version in HashMap order, which is not the tx-latest)
        // and fills any missing chain links, so `get_*_history` walks correctly.
        let mut structural_ids = StructuralIds::after(
            raw_nodes
                .iter()
                .map(|v| v.id)
                .chain(raw_edges.iter().map(|v| v.id)),
        );
        // Edge endpoints are fixed at creation; record them once per edge.
        let mut node_ids: BTreeSet<NodeId> = BTreeSet::new();
        let mut edge_endpoints: BTreeMap<EdgeId, (NodeId, NodeId)> = BTreeMap::new();
        for version in raw_nodes {
            node_ids.insert(version.node_id);
            source
                .insert_restored_node_version(version)
                .map_err(internal)?;
        }
        for version in raw_edges {
            edge_endpoints
                .entry(version.edge_id)
                .or_insert((version.source, version.target));
            source
                .insert_restored_edge_version(version)
                .map_err(internal)?;
        }
        source.rebuild_version_chains();

        // --- Fold each entity's history minus the excluded writes. ---------
        // The survivors were admitted under the real database's version cap, so
        // the shadow store sets none.
        let mut shadow = HistoricalStorage::with_config_and_retention(
            AnchorConfig::default(),
            RetentionPolicy::unbounded(),
        );
        let current = CurrentStorage::new();
        let mut report = DivergenceReport::default();
        let mut changed: Vec<EntityId> = Vec::new();
        let mut removed: Vec<EntityId> = Vec::new();

        // Nodes, in sorted id order for determinism (AC6).
        for id in node_ids {
            let outcome = replay_entity(&node_writes(&source, id)?, &predicate);
            outcome.accumulate(&mut report);
            outcome.classify_divergence(EntityId::Node(id), &mut changed, &mut removed);
            for write in outcome.writes {
                apply_node_write(&mut shadow, id, write, &mut structural_ids).map_err(internal)?;
            }
            if let Some(properties) = outcome.shadow_current
                && let Some(head) = shadow
                    .get_current_node_version(id)
                    .and_then(|head| shadow.get_node_version(head))
            {
                let node = Node::new(id, head.label, properties, head.id);
                current
                    .insert_node_direct(node, head.commit_timestamp)
                    .map_err(internal)?;
            }
        }

        // Edges, in sorted id order for determinism (AC6).
        for (id, endpoints) in edge_endpoints {
            let outcome = replay_entity(&edge_writes(&source, id)?, &predicate);
            outcome.accumulate(&mut report);
            outcome.classify_divergence(EntityId::Edge(id), &mut changed, &mut removed);
            for write in outcome.writes {
                apply_edge_write(&mut shadow, id, endpoints, write, &mut structural_ids)
                    .map_err(internal)?;
            }
            if let Some(properties) = outcome.shadow_current
                && let Some(head) = shadow
                    .get_current_edge_version(id)
                    .and_then(|head| shadow.get_edge_version(head))
            {
                let (src, tgt) = endpoints;
                let edge = Edge::new(id, head.label, src, tgt, properties, head.id);
                current.insert_edge_direct(edge).map_err(internal)?;
            }
        }
        // No temporal index is wired: point-in-time reads fall back to the
        // version-chain scan, which is exact over these small shadow stores.

        // Deterministic blast-radius ordering (AC6).
        changed.sort_unstable();
        removed.sort_unstable();
        report.entities_changed = changed.len();
        report.entities_removed = removed.len();
        report.changed_entities = changed;
        report.removed_entities = removed;

        Ok(CounterfactualView {
            handle: CounterfactualHandle { name },
            report,
            shadow,
            current,
        })
    }
}

/// Map a storage or interner failure to a structured internal error.
fn internal(error: impl std::fmt::Display) -> CounterfactualError {
    CounterfactualError::Internal(error.to_string())
}

/// Mints the ids of the structural versions the shadow store adds (ADR-0061).
struct StructuralIds {
    next: u64,
}

impl StructuralIds {
    /// Start after every id in `used`, so a minted id names no recorded version.
    fn after(used: impl Iterator<Item = VersionId>) -> Self {
        let last = used.map(|id| strip_structural_tag(id.as_u64())).max();
        Self {
            next: last.map_or(0, |id| id.saturating_add(1)),
        }
    }

    fn mint(&mut self) -> crate::core::error::Result<VersionId> {
        let id = VersionId::structural(self.next)?;
        self.next = self.next.saturating_add(1);
        Ok(id)
    }

    /// The carry-forward and re-assertion ids `plan` needs.
    fn for_plan(
        &mut self,
        plan: &UpdatePlan,
    ) -> crate::core::error::Result<(Option<VersionId>, Option<VersionId>)> {
        let carry = plan.carry_from.map(|_| self.mint()).transpose()?;
        let reassert = plan.reassert.map(|_| self.mint()).transpose()?;
        Ok((carry, reassert))
    }
}

/// How the last write of an entity ended it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// Withdrawn at every valid time.
    Delete,
    /// The last value stops at an end; earlier values stay.
    Retraction,
}

impl Ending {
    /// How the entity with this chain head ended, `None` if it is live.
    ///
    /// Only the head can tell: a backfill is stored closed too, but the store
    /// puts a copy of the open head after it. A retraction at the head's own
    /// valid start leaves an empty interval, like a delete. A delete closes
    /// every slice, so a slice that is left tells them apart.
    fn of(head: Option<BiTemporalInterval>, slices_left: bool) -> Option<Self> {
        let valid = head?.valid_time();
        if !valid.is_closed() {
            None
        } else if slices_left || valid.start() < valid.end() {
            Some(Self::Retraction)
        } else {
            Some(Self::Delete)
        }
    }
}

/// The recorded writes of one entity, oldest first.
struct EntityWrites {
    versions: Vec<VersionInfo>,
    /// What the last of `versions` did, if it ended the entity.
    ending: Option<Ending>,
}

/// Collect the writes of a node from the source store.
fn node_writes(
    source: &HistoricalStorage,
    id: NodeId,
) -> Result<EntityWrites, CounterfactualError> {
    let history = source.get_node_history(id).map_err(internal)?;
    let slices = source.get_node_valid_time_slices(id).map_err(internal)?;
    let head = source
        .get_current_node_version(id)
        .and_then(|head| source.get_node_version(head));
    Ok(EntityWrites {
        ending: Ending::of(
            head.map(|v| v.temporal),
            !source.node_open_slices(id).is_empty(),
        ),
        versions: with_stand_ins(history, slices, |v| source.node_fact_version(v)),
    })
}

/// Collect the writes of an edge from the source store.
fn edge_writes(
    source: &HistoricalStorage,
    id: EdgeId,
) -> Result<EntityWrites, CounterfactualError> {
    let history = source.get_edge_history(id).map_err(internal)?;
    let slices = source.get_edge_valid_time_slices(id).map_err(internal)?;
    let head = source
        .get_current_edge_version(id)
        .and_then(|head| source.get_edge_version(head));
    Ok(EntityWrites {
        ending: Ending::of(
            head.map(|v| v.temporal),
            !source.edge_open_slices(id).is_empty(),
        ),
        versions: with_stand_ins(history, slices, |v| source.edge_fact_version(v)),
    })
}

/// The writes in `history`, plus each structural slice whose own write is not
/// there because it moved to cold storage. Such a slice is the only hot record
/// of a value the entity still has.
fn with_stand_ins(
    history: EntityHistory,
    slices: Vec<VersionInfo>,
    fact_version: impl Fn(VersionId) -> Option<VersionId>,
) -> Vec<VersionInfo> {
    // Within one transaction a carry-forward precedes the write that cut it
    // off, and a re-asserted head follows the backfill: valid-start order.
    let position = |v: &VersionInfo| {
        (
            v.temporal.transaction_time().start(),
            v.temporal.valid_time().start(),
        )
    };
    let mut writes = history.versions;
    for slice in slices {
        if fact_version(slice.version_id).is_none() {
            let index = writes
                .iter()
                .position(|write| position(write) > position(&slice))
                .unwrap_or(writes.len());
            writes.insert(index, slice);
        }
    }
    writes
}

/// What a surviving write does to its entity in the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayOp {
    /// Set the value from `valid_from` until the next value.
    Write { valid_from: Timestamp },
    /// Withdraw the entity at every valid time.
    Delete { valid_from: Timestamp },
    /// End the last value, which began at `valid_from`.
    Retract {
        valid_from: Timestamp,
        valid_to: Timestamp,
    },
}

/// A surviving write to apply to the shadow store, with the recomputed full
/// property map (the excluded source's carried-forward fields dropped).
struct ReplayedWrite {
    version_id: VersionId,
    commit: Timestamp,
    op: ReplayOp,
    label: String,
    provenance: Option<Provenance>,
    properties: PropertyMap,
}

/// Apply one surviving write of a node to the shadow store, like the live write
/// path does (`api::transaction::write::apply`).
fn apply_node_write(
    shadow: &mut HistoricalStorage,
    id: NodeId,
    write: ReplayedWrite,
    structural_ids: &mut StructuralIds,
) -> crate::core::error::Result<()> {
    let label = intern_label(&write.label)?;
    let provenance = write.provenance.map(Arc::new);
    match write.op {
        ReplayOp::Write { valid_from } => {
            let plan = shadow.plan_node_update(id, valid_from);
            let (carry_id, reassert_id) = structural_ids.for_plan(&plan)?;
            shadow.apply_node_update(
                id,
                &plan,
                valid_from,
                write.commit,
                write.version_id,
                label,
                write.properties,
                provenance,
                carry_id,
                reassert_id,
            )?;
            Ok(())
        }
        ReplayOp::Delete { valid_from } => {
            shadow.close_all_node_slices(id, write.commit)?;
            shadow.add_node_version_with_provenance(
                id,
                write.version_id,
                valid_from,
                write.commit,
                label,
                write.properties,
                true,
                provenance,
            )
        }
        ReplayOp::Retract {
            valid_from,
            valid_to,
        } => {
            if let Some(head) = shadow.get_current_node_version(id) {
                shadow.close_node_version_transaction_time(head, write.commit)?;
            }
            shadow.add_retracted_node_version_with_provenance(
                id,
                write.version_id,
                valid_from,
                valid_to,
                write.commit,
                label,
                write.properties,
                provenance,
            )
        }
    }
}

/// Edge counterpart of [`apply_node_write`].
fn apply_edge_write(
    shadow: &mut HistoricalStorage,
    id: EdgeId,
    (source, target): (NodeId, NodeId),
    write: ReplayedWrite,
    structural_ids: &mut StructuralIds,
) -> crate::core::error::Result<()> {
    let label = intern_label(&write.label)?;
    let provenance = write.provenance.map(Arc::new);
    match write.op {
        ReplayOp::Write { valid_from } => {
            let plan = shadow.plan_edge_update(id, valid_from);
            let (carry_id, reassert_id) = structural_ids.for_plan(&plan)?;
            shadow.apply_edge_update(
                id,
                &plan,
                valid_from,
                write.commit,
                write.version_id,
                label,
                source,
                target,
                write.properties,
                provenance,
                carry_id,
                reassert_id,
            )?;
            Ok(())
        }
        ReplayOp::Delete { valid_from } => {
            shadow.close_all_edge_slices(id, write.commit)?;
            shadow.add_edge_version_with_provenance(
                id,
                write.version_id,
                valid_from,
                write.commit,
                label,
                source,
                target,
                write.properties,
                true,
                provenance,
            )
        }
        ReplayOp::Retract {
            valid_from,
            valid_to,
        } => {
            if let Some(head) = shadow.get_current_edge_version(id) {
                shadow.close_edge_version_transaction_time(head, write.commit)?;
            }
            shadow.add_retracted_edge_version_with_provenance(
                id,
                write.version_id,
                valid_from,
                valid_to,
                write.commit,
                label,
                source,
                target,
                write.properties,
                provenance,
            )
        }
    }
}

/// Intern a label string for a shadow version.
fn intern_label(label: &str) -> crate::core::error::Result<InternedString> {
    GLOBAL_INTERNER.intern(label)
}

/// The per-entity result of an exclusion replay.
struct EntityReplay {
    /// Surviving writes to apply, oldest-first.
    writes: Vec<ReplayedWrite>,
    /// The entity's current full property map in the *real* database (`None`
    /// when a delete or retraction ended it).
    real_current: Option<PropertyMap>,
    /// The entity's current full property map in the view (`None` when the
    /// entity was removed entirely or a surviving delete or retraction ended it).
    shadow_current: Option<PropertyMap>,
    excluded_writes: usize,
    unattributed_writes: usize,
    orphaned_updates: usize,
}

impl EntityReplay {
    /// Fold this entity's counters into the running divergence report.
    fn accumulate(&self, report: &mut DivergenceReport) {
        report.excluded_writes += self.excluded_writes;
        report.unattributed_writes_encountered += self.unattributed_writes;
        report.orphaned_updates += self.orphaned_updates;
    }

    /// Classify the entity into the divergence report's changed / removed lists
    /// by comparing its real and shadow current state.
    fn classify_divergence(
        &self,
        entity: EntityId,
        changed: &mut Vec<EntityId>,
        removed: &mut Vec<EntityId>,
    ) {
        match (&self.real_current, &self.shadow_current) {
            // Present in reality, gone from the view => removed entirely.
            (Some(_), None) => removed.push(entity),
            // Present in both but the current state differs => changed.
            (Some(real), Some(shadow)) if real != shadow => changed.push(entity),
            // Absent in reality but present in the view (e.g. an excluded delete)
            // => its current state changed relative to the real world.
            (None, Some(_)) => changed.push(entity),
            // Identical current state, or absent in both => no divergence.
            _ => {}
        }
    }
}

/// The value an entity has in the view after the writes replayed so far.
struct ShadowState {
    /// The latest surviving valid start. A write from here on sets the state; an
    /// earlier one is a backfill.
    valid_from: Timestamp,
    properties: PropertyMap,
}

/// The write replayed last, which a later write of its transaction merges onto.
struct LastWrite<'a> {
    commit: Timestamp,
    /// Its full map in the real database.
    real: &'a PropertyMap,
    /// The same map in the view, without what was excluded.
    shadow: Option<PropertyMap>,
}

/// Replay one entity's recorded history with the matching writes excluded.
///
/// Pure over `(entity, predicate)` — no I/O, no map-iteration-order leakage —
/// so the same inputs always yield the same result (AC6). Each surviving version
/// is re-evaluated against the *surviving* timeline: its delta relative to the
/// **real** state it was merged onto is applied onto the same state in the view,
/// so an excluded source's untouched carried-forward fields never leak back (AC2,
/// the no-leak-back contract). Equal-valued keys diff as untouched — the
/// documented, deterministic reconstruction.
///
/// An update merges onto the entity's current state, which a backfill leaves
/// alone, or onto the previous write of its own transaction.
fn replay_entity(entity: &EntityWrites, predicate: &ExclusionPredicate) -> EntityReplay {
    let empty = PropertyMap::default();
    let mut writes: Vec<ReplayedWrite> = Vec::with_capacity(entity.versions.len());
    // `None` == entity not present in the view.
    let mut shadow_current: Option<ShadowState> = None;
    let mut real_current: Option<&PropertyMap> = None;
    let mut last_write: Option<LastWrite<'_>> = None;
    let mut excluded_writes = 0usize;
    let mut unattributed_writes = 0usize;
    let mut orphaned_updates = 0usize;

    for (index, write) in classify_writes(&entity.versions).enumerate() {
        let version = write.version;
        let commit = version.temporal.transaction_time().start();
        let valid = version.temporal.valid_time();
        // Nothing is written to an entity after its end.
        let ending = entity.ending.filter(|_| index + 1 == entity.versions.len());

        if version.provenance.is_none() {
            unattributed_writes += 1;
        }
        if !write.backfill {
            real_current = ending.is_none().then_some(&version.properties);
        }

        // A delete or retraction copies the current state, whatever its
        // transaction wrote before it.
        let same_tx = last_write
            .take()
            .filter(|last| last.commit == commit && ending.is_none());
        let (real_base, shadow_base) = match same_tx {
            Some(last) => (Some(last.real), last.shadow),
            None => (
                write.predecessor.map(|v| &v.properties),
                shadow_current.as_ref().map(|s| s.properties.clone()),
            ),
        };

        // The first write is the create. Any other write needs an entity that
        // still has a surviving prior version.
        let is_create = write.predecessor.is_none();
        let excluded = predicate.excludes(version.provenance.as_ref(), commit);
        if excluded || !(is_create || shadow_current.is_some()) {
            if excluded {
                excluded_writes += 1;
            } else {
                // Unappliable, dropped and counted (AC2).
                orphaned_updates += 1;
            }
            last_write = Some(LastWrite {
                commit,
                real: &version.properties,
                shadow: shadow_base,
            });
            continue;
        }

        let properties = PropertyDelta::from_diff(real_base.unwrap_or(&empty), &version.properties)
            .apply(shadow_base.as_ref().unwrap_or(&empty));
        last_write = Some(LastWrite {
            commit,
            real: &version.properties,
            shadow: Some(properties.clone()),
        });

        let op = match ending {
            None => {
                let valid_from = valid.start();
                if shadow_current
                    .as_ref()
                    .is_none_or(|state| valid_from >= state.valid_from)
                {
                    shadow_current = Some(ShadowState {
                        valid_from,
                        properties: properties.clone(),
                    });
                }
                ReplayOp::Write { valid_from }
            }
            Some(Ending::Delete) => {
                shadow_current = None;
                ReplayOp::Delete {
                    valid_from: valid.start(),
                }
            }
            Some(Ending::Retraction) => ReplayOp::Retract {
                // Without an excluded last value, the one before it ends here.
                valid_from: shadow_current
                    .take()
                    .map_or(valid.start(), |state| state.valid_from),
                valid_to: valid.end(),
            },
        };
        writes.push(ReplayedWrite {
            version_id: version.version_id,
            commit,
            op,
            label: version.label.clone(),
            provenance: version.provenance.clone(),
            properties,
        });
    }

    EntityReplay {
        writes,
        real_current: real_current.cloned(),
        shadow_current: shadow_current.map(|state| state.properties),
        excluded_writes,
        unattributed_writes,
        orphaned_updates,
    }
}

#[cfg(test)]
mod tests;
