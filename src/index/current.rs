//! Current-state indexes using concurrent data structures.
//!
//! This module provides indexes for the current state of the graph using
//! DashMap for lock-free concurrent access. These are the "hot path" indexes
//! that must be extremely fast.

use crate::core::graph::{Edge, Node, NodeHeader};
use crate::core::hasher::IdHashBuilder;
use crate::core::id::{EdgeId, NodeId};
use crate::core::interning::InternedString;
use crate::core::namespace::{Namespace, NamespaceId, intern_namespace, resolve_namespace_id};
use crate::core::property::{PropertyMap, PropertyValue};
use crate::index::adjacency::AdjacencyEntry;
use crate::index::adjacency_maintenance::{self, AdjacencyMaintenanceConfig};
use crate::index::incremental_adjacency::{
    AdjacencyLayerStats, CompactionScheduler, IncrementalAdjacencyIndex,
};
use crate::index::ordered_property_index::{OrderedIndexRegistry, OrderedPropertyIndex};
use crate::index::property_index::{ValueKey, same_value_key, value_key};
use arc_swap::ArcSwap;
use dashmap::{DashMap, DashSet};
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasherDefault;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;

/// One direction's exported CSR arrays: `(node_ids, offsets, edge_ids)`.
///
/// Matches [`IncrementalAdjacencyIndex::export_frozen_csr`](crate::index::IncrementalAdjacencyIndex::export_frozen_csr).
pub type ExportedCsr = (Vec<u64>, Vec<u64>, Vec<u64>);

/// Both directions' exported CSR arrays: `(outgoing, incoming)`.
pub type ExportedCsrPair = (ExportedCsr, ExportedCsr);

/// Layer occupancy of a database's two adjacency indexes (Issue #3810).
///
/// Returned by [`CurrentIndexes::adjacency_stats`],
/// [`CurrentStorage::adjacency_stats`](crate::storage::current::CurrentStorage::adjacency_stats)
/// and [`AletheiaDB::adjacency_stats`](crate::AletheiaDB::adjacency_stats).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AdjacencyIndexStats {
    /// Outgoing (source -> targets) adjacency index.
    pub outgoing: AdjacencyLayerStats,
    /// Incoming (target -> sources) adjacency index.
    pub incoming: AdjacencyLayerStats,
}

impl AdjacencyIndexStats {
    /// Whether **both** directions are compacted, i.e. every adjacency read
    /// currently takes the frozen-CSR fast path.
    #[inline]
    pub fn is_fully_compacted(&self) -> bool {
        self.outgoing.is_compacted() && self.incoming.is_compacted()
    }
}

/// The enabled property-index pairs, grouped by label (Issue #3830).
///
/// The registry is copy-on-write in an [`ArcSwap`]. A reader does one atomic
/// load, with no lock and no allocation, and then reads only the keys for its
/// label. A writer (enable or disable) publishes a new copy.
///
/// Invariants: a pair is in the registry only if it is enabled (R1). The keys
/// for a label are sorted and unique, and no label has an empty key list (R2).
#[derive(Debug, Default, Clone)]
struct PropIndexRegistry {
    by_label: HashMap<InternedString, Box<[InternedString]>, IdHashBuilder>,
}

impl PropIndexRegistry {
    /// The enabled keys for `label`. Empty if the label has none.
    #[inline]
    fn keys(&self, label: InternedString) -> &[InternedString] {
        self.by_label.get(&label).map_or(&[], |keys| keys)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.by_label.is_empty()
    }

    fn contains(&self, label: InternedString, key: InternedString) -> bool {
        self.keys(label).binary_search(&key).is_ok()
    }

    /// A copy with `(label, key)` added, or `None` if it is already there.
    fn with(&self, label: InternedString, key: InternedString) -> Option<Self> {
        let keys = self.keys(label);
        let at = keys.binary_search(&key).err()?;
        let mut new_keys = Vec::with_capacity(keys.len() + 1);
        new_keys.extend_from_slice(&keys[..at]);
        new_keys.push(key);
        new_keys.extend_from_slice(&keys[at..]);
        let mut next = self.clone();
        next.by_label.insert(label, new_keys.into_boxed_slice());
        Some(next)
    }

    /// A copy with `(label, key)` removed, or `None` if it is not there.
    fn without(&self, label: InternedString, key: InternedString) -> Option<Self> {
        let keys = self.keys(label);
        let at = keys.binary_search(&key).ok()?;
        let mut next = self.clone();
        if keys.len() == 1 {
            next.by_label.remove(&label);
        } else {
            let mut new_keys = keys.to_vec();
            new_keys.remove(at);
            next.by_label.insert(label, new_keys.into_boxed_slice());
        }
        Some(next)
    }

    /// All pairs, sorted by `(label, key)` interned id.
    fn pairs(&self) -> Vec<(InternedString, InternedString)> {
        let mut pairs: Vec<_> = self
            .by_label
            .iter()
            .flat_map(|(&label, keys)| keys.iter().map(move |&key| (label, key)))
            .collect();
        pairs.sort_unstable();
        pairs
    }
}

// Note: AdjacencyGuard was removed in favor of MergedAdjacencyGuard from incremental_adjacency.
// The new guard supports merging frozen CSR + delta buffer on-the-fly.

/// Concurrent indexes for current-state graph queries.
///
/// These indexes provide O(1) lookups for nodes and edges, plus efficient
/// graph traversal through incremental CSR adjacency indexes.
///
/// # Incremental Adjacency (Issue #259)
///
/// Uses LSM-tree inspired incremental adjacency indexes:
/// - **O(1) edge inserts**: No rebuild cliff, edges go to delta buffer
/// - **O(1) edge deletes**: Tombstone marking, no rebuild needed
/// - **Lock-free reads**: Merge frozen + delta on-the-fly
/// - **Background compaction**: Automatic delta → frozen merging
///
/// # Concurrency Model
///
/// - **Node/Edge maps**: DashMap for lock-free concurrent access
/// - **Adjacency indexes**: IncrementalAdjacencyIndex with lock-free reads
/// - **No rebuild lock needed**: Incremental inserts/deletes are thread-safe
///
/// # Performance
///
/// - **Insert edge**: ~100ns (was ~10ms+ due to rebuild)
/// - **Read adjacency**: ~20-30ns (merge overhead vs pure CSR)
/// - **Compaction**: Automatic in background, doesn't block operations
pub struct CurrentIndexes {
    /// Node ID → Node (O(1) lookup, cold path with full PropertyMap)
    ///
    /// Keyed by `NodeId`, an already-unique internal u64, so identity-hashed
    /// via [`IdHashBuilder`] to avoid SipHash overhead on the point-lookup
    /// hot path (`get_node`, `get_node_with`, ...).
    nodes: DashMap<NodeId, Node, IdHashBuilder>,
    /// Node ID → NodeHeader (16 bytes per entry).
    ///
    /// Every `insert_node` writes a header. Every `remove_node` removes it.
    /// Id-paging scans read this map, not the full `nodes` map. It uses an
    /// identity hash, like `nodes`.
    node_headers: DashMap<NodeId, NodeHeader, IdHashBuilder>,
    /// Label to ids of nodes with that label (Issue #3924).
    ///
    /// Label scans cost O(matches). Code writes this map only when it writes
    /// `node_headers`. Lock order: `nodes`, then `node_headers`, then this map.
    /// Empty sets stay, because removing one can race an insert. The map holds
    /// one set for each label ever used. It assumes one writer for each node
    /// id at a time (commit serialization).
    label_nodes: DashMap<InternedString, DashSet<NodeId, IdHashBuilder>, IdHashBuilder>,
    /// Edge ID → Edge (O(1) lookup)
    ///
    /// Identity-hashed for the same reason as `nodes` — `EdgeId` is already a
    /// unique internal u64.
    edges: DashMap<EdgeId, Edge, IdHashBuilder>,
    /// Outgoing edges: source node → adjacency list (incremental with O(1) inserts)
    outgoing: Arc<IncrementalAdjacencyIndex>,
    /// Incoming edges: target node → adjacency list (incremental with O(1) inserts)
    incoming: Arc<IncrementalAdjacencyIndex>,
    /// Optional background compaction scheduler for outgoing index
    outgoing_compaction: Option<(CompactionScheduler, JoinHandle<()>)>,
    /// Optional background compaction scheduler for incoming index
    incoming_compaction: Option<(CompactionScheduler, JoinHandle<()>)>,
    /// Monotonic high-water-mark: `max(node id ever inserted) + 1`, i.e. an
    /// exclusive upper bound on the node id space.
    ///
    /// Maintained by [`insert_node`](Self::insert_node) via a relaxed
    /// `fetch_max` and never decremented on delete, so it bounds the full range
    /// of ids that could hold a live node. The query executor's full-scan
    /// iterator uses it to sweep `[0, bound)` lazily without materializing the
    /// id set. Reading the index directly (rather than an id generator) is
    /// essential: in the transactional write path node ids are allocated by a
    /// database-level generator and inserted here via `insert_node_direct`, so
    /// the storage's own id generator is never advanced and cannot bound a
    /// scan.
    max_node_id: AtomicU64,
    /// Secondary namespace → member-node membership index (Issue #3349, PR2).
    ///
    /// A derived, **non-persisted** acceleration structure mapping each
    /// namespace to the set of node ids that currently live in it, so a
    /// namespace-scoped read can enumerate members without a full property
    /// scan. The durable ground truth is the reserved ride-along property on
    /// each node ([`crate::core::namespace::NAMESPACE_KEY`]); this index is
    /// rebuilt for free at load / WAL-replay because every node insertion
    /// funnels through [`insert_node`](Self::insert_node).
    ///
    /// # Lock discipline
    ///
    /// This is a **leaf** in the lock-acquisition order: a lock-free `DashMap`
    /// of lock-free `DashSet`s, mutated only inside
    /// `insert_node`/`remove_node`, and it never calls back into `historical`,
    /// `wal`, or `current_timestamp`.
    ///
    /// Keyed by the interned [`NamespaceId`] (Issue #3349, PR2 performance) so
    /// each per-edge scoped-read probe is an integer (identity) hash rather than
    /// a heap-string hash. The inner member set is likewise identity-hashed (its
    /// keys are `NodeId`s — already unique u64s), so the per-edge `contains`
    /// probe is a plain integer hash, not SipHash.
    ns_nodes: DashMap<NamespaceId, DashSet<NodeId, IdHashBuilder>, IdHashBuilder>,
    /// Secondary namespace → member-edge membership index (Issue #3349, PR2).
    /// The edge counterpart of [`ns_nodes`](Self::ns_nodes); see its docs.
    ns_edges: DashMap<NamespaceId, DashSet<EdgeId, IdHashBuilder>, IdHashBuilder>,
    /// The `(label_id, prop_key_id)` pairs with an enabled equality index.
    /// Empty by default. `insert_node` and `remove_node` read it with one
    /// atomic load and no allocation (Issue #3830). See [`PropIndexRegistry`].
    prop_index_enabled: ArcSwap<PropIndexRegistry>,
    /// Secondary equality index: `(label_id, prop_key_id, ValueKey)` → the set of
    /// node ids currently holding that value.
    ///
    /// A **derived, non-persisted** acceleration structure — the durable ground
    /// truth is each node's `PropertyMap`. Rebuilt for free at load / WAL-replay
    /// because every node insertion funnels through
    /// [`insert_node`](Self::insert_node) (the database saves which
    /// pairs are enabled, and enables them again at open). See
    /// [`crate::index::property_index`] for the full design, the `Float`
    /// key rules, and the namespace fail-closed contract.
    ///
    /// # Lock discipline
    ///
    /// A **leaf** in the lock-acquisition order (like `ns_nodes`), mutated only
    /// inside `insert_node`/`remove_node`, never calling back into `historical`,
    /// `wal`, or `current_timestamp`.
    ///
    /// Each bucket is a plain `HashSet`: the outer shard lock guards it, so it
    /// needs no lock of its own. A read iterates it without allocation, which
    /// a `DashSet` cannot do (Issue #3821). A remove takes the outer shard
    /// write lock, so removes from buckets in one shard occur one at a time.
    /// The set is identity-hashed.
    prop_index: DashMap<(InternedString, InternedString, ValueKey), HashSet<NodeId, IdHashBuilder>>,
    /// The enabled ordered indexes: range predicates and `ORDER BY ... LIMIT`.
    /// Maintained where `prop_index` is. See
    /// [`crate::index::ordered_property_index`].
    ordered_indexes: ArcSwap<OrderedIndexRegistry>,
    /// Lets a read of several `prop_index` buckets see that no node moved from
    /// one bucket to another during the read. See [`BucketMoves`].
    prop_index_moves: BucketMoves,
}

/// Counts the moves of nodes between property-index buckets.
///
/// A move removes the id from one bucket and adds it to another. A reader that
/// probes several buckets one after the other can miss such a node, although
/// the node matched the whole time. A reader avoids this if it takes
/// [`settled`](Self::settled) before the probes and finds
/// [`unchanged_since`](Self::unchanged_since) after them.
///
/// Why this is enough: `finished` is read before `started`, and `started` is
/// never below `finished`, so equal values mean that no move was open at the
/// first read. A move that changes a bucket which the reader then sees has
/// raised `started` before it took the lock of that bucket, so the reader's
/// last read of `started` sees it.
#[derive(Debug, Default)]
struct BucketMoves {
    started: AtomicU64,
    finished: AtomicU64,
}

/// An open move. The drop ends it, also on a panic: a move that never ends
/// would turn every later read of several buckets into a label scan.
struct BucketMove<'a>(&'a BucketMoves);

impl BucketMoves {
    fn begin(&self) -> BucketMove<'_> {
        self.started.fetch_add(1, Ordering::SeqCst);
        BucketMove(self)
    }

    /// How many moves there were, or `None` while one is open.
    fn settled(&self) -> Option<u64> {
        let finished = self.finished.load(Ordering::SeqCst);
        (self.started.load(Ordering::SeqCst) == finished).then_some(finished)
    }

    fn unchanged_since(&self, settled: u64) -> bool {
        self.started.load(Ordering::SeqCst) == settled
    }
}

impl Drop for BucketMove<'_> {
    fn drop(&mut self) {
        self.0.finished.fetch_add(1, Ordering::SeqCst);
    }
}

/// How often a read of several buckets starts again when a node moves during
/// it. After that the caller reads the label.
const BUCKET_READ_TRIES: usize = 8;

impl CurrentIndexes {
    /// Create new empty indexes with incremental adjacency.
    ///
    /// The adjacency indexes are registered with the shared background
    /// maintenance worker (Issue #3810), which compacts them once writes go
    /// quiet so reads reach the frozen-CSR fast path. Registration is a `Weak`
    /// reference: dropping these indexes deregisters them, with no shutdown
    /// call and no `Drop` impl required.
    ///
    /// Use [`with_maintenance_config`](Self::with_maintenance_config) with
    /// [`AdjacencyMaintenanceConfig::disabled`] for the pre-#3810 behavior
    /// (compaction only when `compact_adjacency()` is called explicitly).
    pub fn new() -> Self {
        Self::with_maintenance_config(AdjacencyMaintenanceConfig::default())
    }

    /// Create new empty indexes with an explicit background-maintenance policy.
    pub fn with_maintenance_config(maintenance: AdjacencyMaintenanceConfig) -> Self {
        let outgoing = Arc::new(IncrementalAdjacencyIndex::new());
        let incoming = Arc::new(IncrementalAdjacencyIndex::new());
        adjacency_maintenance::register(&outgoing, maintenance.clone());
        adjacency_maintenance::register(&incoming, maintenance);

        CurrentIndexes {
            nodes: DashMap::with_hasher(BuildHasherDefault::default()),
            node_headers: DashMap::with_hasher(BuildHasherDefault::default()),
            label_nodes: DashMap::with_hasher(BuildHasherDefault::default()),
            edges: DashMap::with_hasher(BuildHasherDefault::default()),
            outgoing,
            incoming,
            outgoing_compaction: None,
            incoming_compaction: None,
            max_node_id: AtomicU64::new(0),
            ns_nodes: DashMap::with_hasher(BuildHasherDefault::default()),
            ns_edges: DashMap::with_hasher(BuildHasherDefault::default()),
            prop_index_enabled: ArcSwap::from_pointee(PropIndexRegistry::default()),
            prop_index: DashMap::new(),
            ordered_indexes: ArcSwap::from_pointee(OrderedIndexRegistry::default()),
            prop_index_moves: BucketMoves::default(),
        }
    }

    /// Create new indexes with a **dedicated** per-index compaction thread.
    ///
    /// Two threads (outgoing + incoming) are spawned for these indexes alone and
    /// must be stopped with [`shutdown_background_compaction`](Self::shutdown_background_compaction)
    /// before dropping.
    ///
    /// Prefer plain [`new`](Self::new): since Issue #3810 it enrolls the indexes
    /// in the shared, process-wide maintenance worker instead -- one thread for
    /// the whole process, no shutdown obligation. These indexes deliberately do
    /// **not** also enroll there, so exactly one compactor owns them.
    pub fn new_with_background_compaction() -> Self {
        let outgoing = Arc::new(IncrementalAdjacencyIndex::new());
        let incoming = Arc::new(IncrementalAdjacencyIndex::new());

        // Start background compaction for both outgoing and incoming indexes
        let outgoing_scheduler = CompactionScheduler::new(Arc::clone(&outgoing));
        let outgoing_handle = outgoing_scheduler.start();

        let incoming_scheduler = CompactionScheduler::new(Arc::clone(&incoming));
        let incoming_handle = incoming_scheduler.start();

        CurrentIndexes {
            nodes: DashMap::with_hasher(BuildHasherDefault::default()),
            node_headers: DashMap::with_hasher(BuildHasherDefault::default()),
            label_nodes: DashMap::with_hasher(BuildHasherDefault::default()),
            edges: DashMap::with_hasher(BuildHasherDefault::default()),
            outgoing,
            incoming,
            outgoing_compaction: Some((outgoing_scheduler, outgoing_handle)),
            incoming_compaction: Some((incoming_scheduler, incoming_handle)),
            max_node_id: AtomicU64::new(0),
            ns_nodes: DashMap::with_hasher(BuildHasherDefault::default()),
            ns_edges: DashMap::with_hasher(BuildHasherDefault::default()),
            prop_index_enabled: ArcSwap::from_pointee(PropIndexRegistry::default()),
            prop_index: DashMap::new(),
            ordered_indexes: ArcSwap::from_pointee(OrderedIndexRegistry::default()),
            prop_index_moves: BucketMoves::default(),
        }
    }

    /// Shutdown background compaction if enabled.
    ///
    /// Waits for background thread to finish. Safe to call even if
    /// background compaction is not enabled (no-op).
    ///
    /// # Returns
    ///
    /// - `Ok(())` if shutdown was successful or no scheduler was running
    /// - `Err(String)` if the background thread panicked during shutdown
    pub fn shutdown_background_compaction(&mut self) -> Result<(), String> {
        // Shutdown outgoing compaction
        if let Some((scheduler, handle)) = self.outgoing_compaction.take() {
            scheduler.shutdown();
            handle
                .join()
                .map_err(|e| format!("Outgoing compaction thread panicked: {e:?}"))?;
        }
        // Shutdown incoming compaction
        if let Some((scheduler, handle)) = self.incoming_compaction.take() {
            scheduler.shutdown();
            handle
                .join()
                .map_err(|e| format!("Incoming compaction thread panicked: {e:?}"))?;
        }
        Ok(())
    }

    /// Snapshot of both adjacency indexes' layer occupancy (Issue #3810).
    ///
    /// `delta_edges == 0 && tombstones == 0` is exactly the condition under
    /// which reads take the frozen-CSR fast path, so this is the direct
    /// observable for whether background maintenance has caught up.
    pub fn adjacency_stats(&self) -> AdjacencyIndexStats {
        AdjacencyIndexStats {
            outgoing: self.outgoing.layer_stats(),
            incoming: self.incoming.layer_stats(),
        }
    }

    /// Get frozen edge count for outgoing adjacency (for testing).
    #[doc(hidden)]
    pub fn frozen_edge_count(&self) -> usize {
        self.outgoing.frozen_edge_count()
    }

    /// Get the number of edges in the delta buffer.
    ///
    /// This represents edges that have been inserted but not yet compacted into frozen.
    pub fn delta_edge_count(&self) -> usize {
        self.outgoing.delta_edge_count()
    }

    /// Insert a node into the indexes.
    ///
    /// Also inserts a [`NodeHeader`] into the hot-path header map so label
    /// filtering via [`filter_nodes_by_label`](Self::filter_nodes_by_label)
    /// can scan 16-byte headers instead of full nodes.
    pub fn insert_node(&self, node: Node) {
        let header = NodeHeader::from(&node);
        // Advance the exclusive high-water-mark before moving the node. Relaxed
        // ordering suffices: the scan bound is an approximate upper bound, and
        // node visibility itself is governed by the DashMap insert below.
        self.max_node_id
            .fetch_max(node.id.as_u64().wrapping_add(1), Ordering::Relaxed);
        // Maintain the namespace membership index (Issue #3349). Read the
        // namespace off the node before moving it into the map. The insert is
        // idempotent, so re-inserting on an in-place update is a no-op (the
        // namespace is immutable for the life of the entity).
        let node_id = node.id;
        // Derive the interned namespace id from the node's durable ride-along
        // string (Issue #3349, PR2). This is the single derivation site for the
        // node membership index, so every hydration path (write, WAL replay,
        // index-persistence load, cold rehydration) that funnels through
        // `insert_node` produces the identical id for the same namespace.
        let ns_id = intern_namespace(&node.namespace());
        // Maintain the secondary property (equality) index. Only pay the cost
        // when at least one (label, property) is enabled; otherwise this is one
        // atomic load and one `is_empty` check (Issue #3830). On an in-place
        // update the prior node is still present in `self.nodes`, so we capture
        // its LABEL and properties before overwriting: a create sees no prior
        // node (pure add), a same-label update diffs old vs new to de-index the
        // stale value, and a LABEL-CHANGING replace (`replace_node`, Issue
        // #3549 — full overwrite reaches `insert_node` with a new label)
        // de-indexes under the old label and re-indexes under the new one. This
        // is the single choke point every hydration path funnels through
        // (create, update, replace, WAL replay, index-persistence load), so the
        // index rebuilds for free at load.
        //
        // ORDERING: the node must be published in `self.nodes` BEFORE it is
        // published in the property index, never the other way round. The index
        // is a pointer *to* the node, so indexing first opens a window in which
        // `find_nodes_by_property` returns an id that `get_node` cannot resolve
        // -- a lookup racing an insert gets `NodeNotFound` for a node the index
        // just told it about. The window is a couple of instructions wide, and
        // it went unnoticed because group commit could only apply ~93 writes a
        // second; once commits actually batch it reproduces in seconds.
        let registry = self.prop_index_enabled.load();
        let ordered = self.ordered_indexes.load();
        let reindex = if registry.is_empty() && ordered.is_empty() {
            None
        } else {
            let old = self.nodes.get(&node_id).map(|e| {
                let prior = e.value();
                (prior.label, prior.properties.clone())
            });
            // Cloning the new label and property map is cheap -- `PropertyMap`
            // is `Arc`-backed, so this is a refcount bump, not a deep copy --
            // and it is what lets the node move into the map first.
            Some((old, node.label, node.properties.clone()))
        };

        // Add the id to the new label set BEFORE the node map changes. A
        // relabel then never hides the node from both labels. Readers check
        // the label on the node, so an early entry is harmless.
        self.add_to_label_set(header.label, node_id);
        self.nodes.insert(node.id, node);

        if let Some((old, new_label, new_props)) = reindex {
            let (old_label, old_props) = match &old {
                Some((label, props)) => (Some(*label), Some(props)),
                None => (None, None),
            };
            self.reindex_node_property(
                &registry, node_id, old_label, old_props, new_label, &new_props,
            );
            let old = old.as_ref().map(|(label, props)| (*label, props));
            ordered.write_node(node_id, old, new_label, &new_props);
        }
        drop(registry);
        drop(ordered);

        self.finish_header(header);
        self.ns_nodes.entry(ns_id).or_default().insert(node_id);
    }

    /// Reconcile a node's property-index membership across a create, update, or
    /// label-changing replace. Called from [`insert_node`](Self::insert_node); a
    /// pure create passes `old_label = None` / `old_props = None`.
    ///
    /// Old and new labels are handled **independently** so a label change
    /// (`old_label != new_label`, e.g. `replace_node`) both de-indexes the
    /// node's old value under the *old* label and indexes its new value under
    /// the *new* label — otherwise a lone new-label filter would leave a stale
    /// entry under the old label (false positive) and, because the old and new
    /// values compare equal, skip adding under the new label (false negative).
    /// A same-label update moves a value bucket only if the value changed.
    /// The check does not allocate. `registry` is the snapshot that the caller
    /// loaded. The function reads only the keys for the old and new labels
    /// (Issue #3830).
    fn reindex_node_property(
        &self,
        registry: &PropIndexRegistry,
        id: NodeId,
        old_label: Option<InternedString>,
        old_props: Option<&PropertyMap>,
        new_label: InternedString,
        new_props: &PropertyMap,
    ) {
        if old_label == Some(new_label) {
            // Same-label create or update.
            for key in registry.keys(new_label) {
                let old_v = old_props.and_then(|p| p.get_by_interned_key(key));
                let new_v = new_props.get_by_interned_key(key);
                if same_value_key(old_v, new_v) {
                    continue;
                }
                let (old_key, new_key) = (old_v.and_then(value_key), new_v.and_then(value_key));
                // Only a node that leaves one bucket for another is a move.
                let _move = old_key
                    .as_ref()
                    .zip(new_key.as_ref())
                    .map(|_| self.prop_index_moves.begin());
                if let Some(ov) = old_key {
                    self.prop_index_remove((new_label, *key, ov), id);
                }
                if let Some(nv) = new_key {
                    self.prop_index_add((new_label, *key, nv), id);
                }
            }
            return;
        }
        // Label changed away from `old`: drop the node's old values.
        if let (Some(old), Some(props)) = (old_label, old_props) {
            for key in registry.keys(old) {
                if let Some(ov) = props.get_by_interned_key(key).and_then(value_key) {
                    self.prop_index_remove((old, *key, ov), id);
                }
            }
        }
        // Label changed to `new_label`, or a fresh create: add the new values.
        for key in registry.keys(new_label) {
            if let Some(nv) = new_props.get_by_interned_key(key).and_then(value_key) {
                self.prop_index_add((new_label, *key, nv), id);
            }
        }
    }

    /// Add `id` to a property-index value bucket.
    #[inline]
    fn prop_index_add(&self, key: (InternedString, InternedString, ValueKey), id: NodeId) {
        self.prop_index.entry(key).or_default().insert(id);
    }

    /// Remove `id` from a property-index value bucket. Removes the bucket if it
    /// becomes empty. One shard write guard covers both steps, so a concurrent
    /// insert cannot lose its id when the empty bucket is removed.
    fn prop_index_remove(&self, key: (InternedString, InternedString, ValueKey), id: NodeId) {
        // Do not use `entry()` here: it reserves a slot, which can rehash a
        // full shard on a delete (Issue #3821).
        self.prop_index.remove_if_mut(&key, |_, set| {
            set.remove(&id);
            set.is_empty()
        });
    }

    /// Exclusive upper bound on the node id space: `max(id ever inserted) + 1`.
    ///
    /// Returns `0` for an empty index. This is a relaxed, monotonically
    /// non-decreasing read intended for bounding a lazy full scan over
    /// `[0, bound)`; it is not a live node count and does not shrink when nodes
    /// are deleted.
    #[inline]
    pub fn max_node_id_exclusive(&self) -> u64 {
        self.max_node_id.load(Ordering::Relaxed)
    }

    /// Insert an edge into the indexes.
    ///
    /// Updates both the edge map and adjacency indexes incrementally.
    /// - **O(1) amortized**: Edge goes to delta buffer, no rebuild
    /// - **Thread-safe**: Lock-free concurrent inserts
    /// - **Atomic visibility**: Edge immediately visible in adjacency queries
    pub fn insert_edge(&self, edge: Edge) {
        // Insert into edge map
        let edge_id = edge.id;
        let source = edge.source;
        let target = edge.target;
        let label = edge.label;

        // Use entry API to atomically check+insert, avoiding TOCTOU race condition
        // For updates, the adjacency doesn't change (source/target stay the same)
        // so we skip adjacency insertion to avoid duplicates
        use dashmap::mapref::entry::Entry;

        match self.edges.entry(edge_id) {
            Entry::Occupied(mut e) => {
                // Update: just replace edge data, don't modify adjacency
                e.insert(edge);
            }
            Entry::Vacant(e) => {
                // New edge: insert into both edge map and adjacency
                // Single derivation site for the edge membership index id
                // (Issue #3349, PR2); see `insert_node`.
                let ns_id = intern_namespace(&edge.namespace());
                e.insert(edge);
                self.outgoing
                    .insert(source, AdjacencyEntry::new(target, edge_id, label));
                self.incoming
                    .insert(target, AdjacencyEntry::new(source, edge_id, label));
                // Maintain the namespace membership index (Issue #3349).
                self.ns_edges.entry(ns_id).or_default().insert(edge_id);
            }
        }
    }

    /// Get a node by ID.
    pub fn get_node(&self, id: NodeId) -> Option<Node> {
        self.nodes.get(&id).map(|entry| entry.value().clone())
    }

    /// Get an edge by ID.
    pub fn get_edge(&self, id: EdgeId) -> Option<Edge> {
        self.edges.get(&id).map(|entry| entry.value().clone())
    }

    // ========================================================================
    // Zero-copy access methods (Issue #190)
    //
    // These methods provide efficient access to node/edge data without cloning
    // the entire structure. Use these for hot paths where you only need to
    // read specific fields.
    // ========================================================================

    /// Access a node without cloning, executing a closure on the node data.
    ///
    /// This method provides zero-copy read access to node data for hot paths
    /// where only specific fields are needed. The closure receives a reference
    /// to the node and can return any computed value.
    ///
    /// # Performance
    ///
    /// - **No allocation**: Does not clone the Node (~56 bytes saved)
    /// - **No Arc increment**: Does not increment PropertyMap reference count
    /// - **Lock duration**: Holds DashMap read lock only during closure execution
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Check if node has a specific label (zero-copy)
    /// let is_person = indexes.with_node(node_id, |n| n.label == person_label)
    ///     .unwrap_or(false);
    ///
    /// // Extract multiple fields in one call
    /// let (id, label) = indexes.with_node(node_id, |n| (n.id, n.label))?;
    /// ```
    #[inline]
    pub fn with_node<F, R>(&self, id: NodeId, f: F) -> Option<R>
    where
        F: FnOnce(&Node) -> R,
    {
        self.nodes.get(&id).map(|entry| f(entry.value()))
    }

    /// Mutably access a node without replacing it, executing a closure on mutable node data.
    ///
    /// After the closure runs, the [`NodeHeader`] is refreshed so that
    /// `get_node_header` and `filter_nodes_by_label` reflect any label change
    /// made inside the closure.
    pub fn with_node_mut<F>(&self, id: NodeId, f: F)
    where
        F: FnOnce(&mut Node),
    {
        if let Some(mut entry) = self.nodes.get_mut(&id) {
            f(entry.value_mut());
            // Refresh the header and label set while this write lock is held.
            // A label change is then visible to `filter_nodes_by_label`.
            let header = NodeHeader::from(entry.value());
            self.publish_header(header);
        }
    }

    /// Add `id` to the set for `label`.
    fn add_to_label_set(&self, label: InternedString, id: NodeId) {
        // Read lock on the common path. `entry()` takes a write lock.
        if let Some(set) = self.label_nodes.get(&label) {
            set.insert(id);
        } else {
            self.label_nodes.entry(label).or_default().insert(id);
        }
    }

    /// Write `header` and move the node to its label set.
    fn publish_header(&self, header: NodeHeader) {
        self.add_to_label_set(header.label, header.id);
        self.finish_header(header);
    }

    /// Write `header`. Then drop the id from the old label set, if the label
    /// changed. The caller must add the id to the new set first.
    fn finish_header(&self, header: NodeHeader) {
        let prior = self.node_headers.insert(header.id, header);
        if let Some(old) = prior.filter(|p| p.label != header.label)
            && let Some(set) = self.label_nodes.get(&old.label)
        {
            set.remove(&header.id);
        }
    }

    /// Mutably access an edge without replacing it.
    pub fn with_edge_mut<F>(&self, id: EdgeId, f: F)
    where
        F: FnOnce(&mut Edge),
    {
        if let Some(mut entry) = self.edges.get_mut(&id) {
            f(entry.value_mut());
        }
    }

    /// Access an edge without cloning, executing a closure on the edge data.
    ///
    /// This method provides zero-copy read access to edge data for hot paths
    /// where only specific fields are needed. The closure receives a reference
    /// to the edge and can return any computed value.
    ///
    /// # Performance
    ///
    /// - **No allocation**: Does not clone the Edge (~72 bytes saved)
    /// - **No Arc increment**: Does not increment PropertyMap reference count
    /// - **Lock duration**: Holds DashMap read lock only during closure execution
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Get edge endpoints (zero-copy)
    /// let (source, target) = indexes.with_edge(edge_id, |e| (e.source, e.target))?;
    ///
    /// // Check if edge connects specific nodes
    /// let connects = indexes.with_edge(edge_id, |e| e.connects(src, tgt))
    ///     .unwrap_or(false);
    /// ```
    #[inline]
    pub fn with_edge<F, R>(&self, id: EdgeId, f: F) -> Option<R>
    where
        F: FnOnce(&Edge) -> R,
    {
        self.edges.get(&id).map(|entry| f(entry.value()))
    }

    /// Get the label of a node without cloning the entire node.
    ///
    /// This is a convenience method for the common case of checking a node's
    /// label. It's equivalent to `with_node(id, |n| n.label)` but more concise.
    ///
    /// # Performance
    ///
    /// - **Zero-copy**: Only reads and returns the label (8 bytes)
    /// - **No allocation**: Does not clone Node or PropertyMap
    ///
    /// # Example
    ///
    /// ```ignore
    /// if indexes.get_node_label(node_id) == Some(person_label) {
    ///     // Node is a Person
    /// }
    /// ```
    #[inline]
    pub fn get_node_label(&self, id: NodeId) -> Option<InternedString> {
        self.nodes.get(&id).map(|entry| entry.value().label)
    }

    /// Check whether a node's label equals the given interned string, without cloning.
    ///
    /// This is the preferred hot-path API for label-filtered vector search (Issue #339).
    /// It avoids the `Option`-wrapping overhead of `get_node_label` when only a boolean
    /// answer is needed, saving a branch and keeping the closure passed to the HNSW
    /// filter as minimal as possible.
    ///
    /// Returns `false` if the node does not exist.
    #[inline]
    pub fn check_node_label(&self, id: NodeId, expected: InternedString) -> bool {
        self.nodes
            .get(&id)
            .is_some_and(|entry| entry.value().label == expected)
    }

    /// Get the endpoints (source, target) of an edge without cloning.
    ///
    /// This is a convenience method for the common case of getting an edge's
    /// source and target nodes. It's equivalent to
    /// `with_edge(id, |e| (e.source, e.target))` but more concise.
    ///
    /// # Performance
    ///
    /// - **Zero-copy**: Only reads and returns two NodeIds (16 bytes)
    /// - **No allocation**: Does not clone Edge or PropertyMap
    ///
    /// # Example
    ///
    /// ```ignore
    /// if let Some((source, target)) = indexes.get_edge_endpoints(edge_id) {
    ///     // Process source and target
    /// }
    /// ```
    #[inline]
    pub fn get_edge_endpoints(&self, id: EdgeId) -> Option<(NodeId, NodeId)> {
        self.edges
            .get(&id)
            .map(|entry| (entry.value().source, entry.value().target))
    }

    /// Get the label of an edge without cloning the entire edge.
    ///
    /// This is a convenience method for the common case of checking an edge's
    /// label. It's equivalent to `with_edge(id, |e| e.label)` but more concise.
    ///
    /// # Performance
    ///
    /// - **Zero-copy**: Only reads and returns the label (8 bytes)
    /// - **No allocation**: Does not clone Edge or PropertyMap
    ///
    /// # Example
    ///
    /// ```ignore
    /// if indexes.get_edge_label(edge_id) == Some(knows_label) {
    ///     // Edge is a KNOWS relationship
    /// }
    /// ```
    #[inline]
    pub fn get_edge_label(&self, id: EdgeId) -> Option<InternedString> {
        self.edges.get(&id).map(|entry| entry.value().label)
    }

    /// Get the source node of an edge without cloning the entire edge.
    ///
    /// This is a convenience method for getting just the source node ID.
    ///
    /// # Performance
    ///
    /// - **Zero-copy**: Only reads and returns the source NodeId (8 bytes)
    /// - **No allocation**: Does not clone Edge or PropertyMap
    #[inline]
    pub fn get_edge_source(&self, id: EdgeId) -> Option<NodeId> {
        self.edges.get(&id).map(|entry| entry.value().source)
    }

    /// Get the target node of an edge without cloning the entire edge.
    ///
    /// This is a convenience method for getting just the target node ID.
    ///
    /// # Performance
    ///
    /// - **Zero-copy**: Only reads and returns the target NodeId (8 bytes)
    /// - **No allocation**: Does not clone Edge or PropertyMap
    #[inline]
    pub fn get_edge_target(&self, id: EdgeId) -> Option<NodeId> {
        self.edges.get(&id).map(|entry| entry.value().target)
    }

    /// Get a property value from a node without cloning the entire node.
    ///
    /// This is useful when you only need to read a single property from a node.
    /// The property value is cloned (Arc types are cheap to clone), but the
    /// rest of the node structure is not.
    ///
    /// # Performance
    ///
    /// - **Partial clone**: Only clones the PropertyValue (cheap for Arc types)
    /// - **No Node clone**: Does not clone the entire Node structure
    /// - **Interning cost**: The key is interned on each call; for hot paths
    ///   with repeated lookups, use [`get_node_property_by_key`](Self::get_node_property_by_key)
    ///
    /// # Example
    ///
    /// ```ignore
    /// if let Some(name) = indexes.get_node_property(node_id, "name") {
    ///     println!("Node name: {:?}", name);
    /// }
    /// ```
    #[inline]
    pub fn get_node_property(
        &self,
        id: NodeId,
        key: &str,
    ) -> Option<crate::core::property::PropertyValue> {
        self.nodes
            .get(&id)
            .and_then(|entry| entry.value().properties.get(key).cloned())
    }

    /// Get a property value from an edge without cloning the entire edge.
    ///
    /// This is useful when you only need to read a single property from an edge.
    /// The property value is cloned (Arc types are cheap to clone), but the
    /// rest of the edge structure is not.
    ///
    /// # Performance
    ///
    /// - **Partial clone**: Only clones the PropertyValue (cheap for Arc types)
    /// - **No Edge clone**: Does not clone the entire Edge structure
    /// - **Interning cost**: The key is interned on each call; for hot paths
    ///   with repeated lookups, use [`get_edge_property_by_key`](Self::get_edge_property_by_key)
    ///
    /// # Example
    ///
    /// ```ignore
    /// if let Some(weight) = indexes.get_edge_property(edge_id, "weight") {
    ///     println!("Edge weight: {:?}", weight);
    /// }
    /// ```
    #[inline]
    pub fn get_edge_property(
        &self,
        id: EdgeId,
        key: &str,
    ) -> Option<crate::core::property::PropertyValue> {
        self.edges
            .get(&id)
            .and_then(|entry| entry.value().properties.get(key).cloned())
    }

    /// Get a property value from a node using a pre-interned key.
    ///
    /// This is the high-performance version of [`get_node_property`](Self::get_node_property)
    /// for hot paths where the same property key is accessed repeatedly.
    ///
    /// # Performance
    ///
    /// - **No interning**: Avoids HashMap lookup in the global interner
    /// - **Partial clone**: Only clones the PropertyValue (cheap for Arc types)
    /// - **Ideal for loops**: Pre-intern key once, use this method in the loop
    ///
    /// # Example
    ///
    /// ```ignore
    /// use aletheiadb::core::interning::GLOBAL_INTERNER;
    ///
    /// // Pre-intern the key once outside the loop
    /// let name_key = GLOBAL_INTERNER.intern("name").unwrap();
    ///
    /// // Use the interned key in the hot loop
    /// for node_id in node_ids {
    ///     if let Some(name) = indexes.get_node_property_by_key(node_id, &name_key) {
    ///         // Process name
    ///     }
    /// }
    /// ```
    #[inline]
    pub fn get_node_property_by_key(
        &self,
        id: NodeId,
        key: &crate::core::property::PropertyKey,
    ) -> Option<crate::core::property::PropertyValue> {
        self.nodes
            .get(&id)
            .and_then(|entry| entry.value().properties.get_by_interned_key(key).cloned())
    }

    /// Get a property value from an edge using a pre-interned key.
    ///
    /// This is the high-performance version of [`get_edge_property`](Self::get_edge_property)
    /// for hot paths where the same property key is accessed repeatedly.
    ///
    /// # Performance
    ///
    /// - **No interning**: Avoids HashMap lookup in the global interner
    /// - **Partial clone**: Only clones the PropertyValue (cheap for Arc types)
    /// - **Ideal for loops**: Pre-intern key once, use this method in the loop
    ///
    /// # Example
    ///
    /// ```ignore
    /// use aletheiadb::core::interning::GLOBAL_INTERNER;
    ///
    /// // Pre-intern the key once outside the loop
    /// let weight_key = GLOBAL_INTERNER.intern("weight").unwrap();
    ///
    /// // Use the interned key in the hot loop
    /// for edge_id in edge_ids {
    ///     if let Some(weight) = indexes.get_edge_property_by_key(edge_id, &weight_key) {
    ///         // Process weight
    ///     }
    /// }
    /// ```
    #[inline]
    pub fn get_edge_property_by_key(
        &self,
        id: EdgeId,
        key: &crate::core::property::PropertyKey,
    ) -> Option<crate::core::property::PropertyValue> {
        self.edges
            .get(&id)
            .and_then(|entry| entry.value().properties.get_by_interned_key(key).cloned())
    }

    /// Remove a node from the indexes.
    ///
    /// Removes from the primary node map first, then removes the header only
    /// if the node was actually present. This avoids a brief window where the
    /// header is absent but the node still exists, which could cause a
    /// label-filter miss under concurrent reads.
    pub fn remove_node(&self, id: NodeId) -> Option<Node> {
        self.nodes.remove(&id).map(|(_, node)| {
            if let Some((_, header)) = self.node_headers.remove(&id)
                && let Some(set) = self.label_nodes.get(&header.label)
            {
                set.remove(&id);
            }
            // Drop the node from its namespace membership set (Issue #3349).
            let ns_id = intern_namespace(&node.namespace());
            let now_empty = match self.ns_nodes.get(&ns_id) {
                Some(members) => {
                    members.remove(&id);
                    members.is_empty()
                }
                None => false,
            };
            // Reclaim a fully-drained namespace set so the outer DashMap does not
            // retain empty entries (Issue #3349 A6). The read guard above is
            // dropped before `remove_if`, which re-checks emptiness under the
            // shard write lock — so a concurrent insert racing the reclaim never
            // removes a set that has just become non-empty.
            if now_empty {
                self.ns_nodes.remove_if(&ns_id, |_, set| set.is_empty());
            }
            // Drop the node from every enabled property-index value bucket. This
            // single choke point covers plain delete, cascade delete, and
            // retraction (they all land on `remove_node`).
            // Read only the keys for the node label (Issue #3830).
            let registry = self.prop_index_enabled.load();
            for key in registry.keys(node.label) {
                if let Some(vk) = node.properties.get_by_interned_key(key).and_then(value_key) {
                    self.prop_index_remove((node.label, *key, vk), id);
                }
            }
            self.ordered_indexes
                .load()
                .remove_node(id, node.label, &node.properties);
            node
        })
    }

    /// Get the hot-path header for a node by ID.
    ///
    /// Returns the 16-byte [`NodeHeader`] (id + label) without touching the
    /// full node struct or its `PropertyMap`. Useful when the caller only
    /// needs the label, e.g. for quick existence or type checks.
    ///
    /// Returns `None` if the node does not exist.
    #[inline]
    pub fn get_node_header(&self, id: NodeId) -> Option<NodeHeader> {
        self.node_headers.get(&id).map(|entry| *entry.value())
    }

    /// Return an iterator over the IDs of all nodes whose label matches `label`.
    ///
    /// Reads the label index. Cost is O(matches). The function copies the ids
    /// first, so no shard guard is held while the caller iterates.
    ///
    /// An id can be stale for a moment after a concurrent remove. Callers
    /// that need the node must handle a missing node.
    pub fn filter_nodes_by_label(
        &self,
        label: InternedString,
    ) -> impl Iterator<Item = NodeId> + '_ {
        let ids: Vec<NodeId> = self
            .label_nodes
            .get(&label)
            .map(|set| set.iter().map(|id| *id).collect())
            .unwrap_or_default();
        ids.into_iter()
    }

    /// How many node ids the label index holds for `label`, without collecting them.
    pub(crate) fn label_node_count(&self, label: InternedString) -> usize {
        self.label_nodes.get(&label).map_or(0, |set| set.len())
    }

    /// Clone every node with `label`, using the label index.
    ///
    /// Cost is O(matches). The node map is the source of truth. The function
    /// skips an id if its node is gone. It also skips an id if the label
    /// changed. The result is not a point-in-time snapshot (Issue #3924).
    pub fn nodes_by_label(&self, label: InternedString) -> Vec<Node> {
        self.filter_nodes_by_label(label)
            .filter_map(|id| {
                self.nodes
                    .get(&id)
                    .filter(|entry| entry.value().label == label)
                    .map(|entry| entry.value().clone())
            })
            .collect()
    }

    /// Return the ids of all nodes with `label`, using the label index.
    ///
    /// Cost is O(matches). Race behavior is the same as
    /// [`nodes_by_label`](Self::nodes_by_label) (Issue #4112).
    pub fn node_ids_by_label(&self, label: InternedString) -> Vec<NodeId> {
        self.filter_nodes_by_label(label)
            .filter(|id| self.with_node(*id, |n| n.label == label).unwrap_or(false))
            .collect()
    }

    /// Return ids of nodes with `label` whose `key` property equals `value`.
    ///
    /// Cost is O(matches). Race behavior is the same as
    /// [`nodes_by_label`](Self::nodes_by_label) (Issue #3924).
    pub fn node_ids_by_label_property_scan(
        &self,
        label: InternedString,
        key: InternedString,
        value: &PropertyValue,
    ) -> Vec<NodeId> {
        self.node_ids_by_label_property_where(label, key, |v| v == value)
    }

    /// Return ids of nodes with `label` whose `key` property satisfies
    /// `matches`. Cost and race behavior are those of
    /// [`node_ids_by_label_property_scan`](Self::node_ids_by_label_property_scan).
    pub(crate) fn node_ids_by_label_property_where(
        &self,
        label: InternedString,
        key: InternedString,
        matches: impl Fn(&PropertyValue) -> bool,
    ) -> Vec<NodeId> {
        self.filter_nodes_by_label(label)
            .filter(|id| {
                self.with_node(*id, |n| {
                    n.label == label && n.properties.get_by_interned_key(&key).is_some_and(&matches)
                })
                .unwrap_or(false)
            })
            .collect()
    }

    /// Remove an edge from the indexes.
    ///
    /// Uses tombstone marking for O(1) deletion.
    /// - **O(1)**: Marks edge as deleted in both adjacency indexes
    /// - **Thread-safe**: Lock-free concurrent deletes
    /// - **Immediate**: Edge filtered from adjacency queries immediately
    /// - **Temporal metadata**: Tombstone includes deletion timestamps
    pub fn remove_edge(&self, id: EdgeId) -> Option<Edge> {
        self.edges.remove(&id).map(|(_, edge)| {
            // Mark as deleted in both adjacency indexes (O(1))
            self.outgoing.delete(id);
            self.incoming.delete(id);
            // Drop the edge from its namespace membership set (Issue #3349).
            let ns_id = intern_namespace(&edge.namespace());
            let now_empty = match self.ns_edges.get(&ns_id) {
                Some(members) => {
                    members.remove(&id);
                    members.is_empty()
                }
                None => false,
            };
            // Reclaim a fully-drained namespace set (Issue #3349 A6); the read
            // guard is dropped before `remove_if`, which re-checks under the shard
            // write lock so a concurrent insert never loses its set.
            if now_empty {
                self.ns_edges.remove_if(&ns_id, |_, set| set.is_empty());
            }
            edge
        })
    }

    /// Get the number of nodes.
    #[inline]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    // ========================================================================
    // Secondary property (equality) index
    // See `crate::index::property_index` for the design and scope boundaries.
    // ========================================================================

    /// Enable the equality index for `(label, prop_key)` and backfill it from
    /// current state. Returns `false` if it was already enabled (no-op).
    ///
    /// # Serialization requirement
    ///
    /// The caller **must** hold the storage `snapshot_lock.write()` for the
    /// duration of this call (see
    /// [`CurrentStorage::enable_property_index`](crate::storage::current::CurrentStorage::enable_property_index)).
    /// Every write path (`create_node`, `insert_node_direct`,
    /// `update_node_direct`, `delete_node_direct`) holds `snapshot_lock.read()`,
    /// so the write lock makes enable **mutually exclusive** with all concurrent
    /// mutators. Without it, two interleavings corrupt the index: (a) a create
    /// whose `insert_node` observed `prop_index_enabled` still empty (so it
    /// skipped maintenance) but installs its node *after* the backfill scan
    /// passed it — leaving the node in no bucket; and (b) a mid-update node read
    /// by the backfill under its old value while the update installs the new
    /// value — leaving it in two buckets.
    ///
    /// The enabled flag is published **last** (after the backfill completes), so
    /// a lock-free reader — which takes no lock — never observes the index as
    /// "enabled" while it is only half-populated: it keeps scanning until the
    /// flag flips. The `rcu` call publishes the new registry after all bucket
    /// writes.
    pub fn enable_property_index(&self, label: InternedString, prop_key: InternedString) -> bool {
        if self.prop_index_enabled.load().contains(label, prop_key) {
            return false;
        }
        // A reader that found the old index must not take the buckets of a
        // half-built one for its answer.
        let _move = self.prop_index_moves.begin();
        // Defensively clear any stale buckets a prior disable may have left for
        // this pair if it raced a concurrent writer (belt-and-suspenders for the
        // #S3 race; the caller's snapshot_lock.write() already excludes writers).
        self.prop_index
            .retain(|k, _| !(k.0 == label && k.1 == prop_key));
        // Backfill BEFORE publishing the flag: index every current node of this
        // label whose property value is indexable.
        for entry in self.nodes.iter() {
            let node = entry.value();
            if node.label != label {
                continue;
            }
            if let Some(vk) = node
                .properties
                .get_by_interned_key(&prop_key)
                .and_then(value_key)
            {
                self.prop_index_add((label, prop_key, vk), node.id);
            }
        }
        // Publish the registry last (see the release-ordering note above).
        // `rcu` tries again on a conflict, so a second writer cannot lose this
        // update.
        let prev = self.prop_index_enabled.rcu(|cur| {
            cur.with(label, prop_key)
                .map_or_else(|| Arc::clone(cur), Arc::new)
        });
        !prev.contains(label, prop_key)
    }

    /// Disable the equality index for `(label, prop_key)` and purge its buckets.
    /// Returns `false` if no index was enabled for the pair.
    pub fn disable_property_index(&self, label: InternedString, prop_key: InternedString) -> bool {
        let _move = self.prop_index_moves.begin();
        let prev = self.prop_index_enabled.rcu(|cur| {
            cur.without(label, prop_key)
                .map_or_else(|| Arc::clone(cur), Arc::new)
        });
        if !prev.contains(label, prop_key) {
            return false;
        }
        self.prop_index
            .retain(|k, _| !(k.0 == label && k.1 == prop_key));
        true
    }

    /// Whether an equality index is enabled for `(label, prop_key)`.
    #[inline]
    pub fn has_property_index(&self, label: InternedString, prop_key: InternedString) -> bool {
        self.prop_index_enabled.load().contains(label, prop_key)
    }

    /// The `(label_id, prop_key_id)` pairs with an enabled equality index,
    /// sorted by interned id.
    pub fn property_index_pairs(&self) -> Vec<(InternedString, InternedString)> {
        self.prop_index_enabled.load().pairs()
    }

    /// Probe the equality index for the node ids currently holding `value` under
    /// `(label, prop_key)`. Order is unspecified (`DashSet` iteration); callers
    /// that need determinism sort. Caller must have checked
    /// [`has_property_index`](Self::has_property_index).
    pub fn find_nodes_by_property_indexed(
        &self,
        label: InternedString,
        prop_key: InternedString,
        value: &ValueKey,
    ) -> Vec<NodeId> {
        self.prop_index
            .get(&(label, prop_key, value.clone()))
            // A `HashSet` gives an exact size hint, so `collect` allocates the
            // result once. A `DashSet` walk allocates once for each shard
            // (Issue #3821).
            .map(|set| set.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The nodes that hold any of `values` under `(label, prop_key)`, by
    /// ascending id and each once.
    ///
    /// The probes act as one read: a node that holds one of `values` the whole
    /// time is in the result, also if a write changes which one. `None` if there
    /// is no index, or if writes keep moving nodes between buckets. The caller
    /// then reads the label.
    pub(crate) fn find_nodes_by_property_values(
        &self,
        label: InternedString,
        prop_key: InternedString,
        values: &[ValueKey],
    ) -> Option<Vec<NodeId>> {
        for _ in 0..BUCKET_READ_TRIES {
            let Some(settled) = self.prop_index_moves.settled() else {
                std::thread::yield_now();
                continue;
            };
            if !self.has_property_index(label, prop_key) {
                return None;
            }
            let mut ids = Vec::new();
            for value in values {
                if let Some(bucket) = self.prop_index.get(&(label, prop_key, value.clone())) {
                    ids.extend(bucket.iter().copied());
                }
            }
            if self.prop_index_moves.unchanged_since(settled) {
                ids.sort_unstable();
                // A list can repeat a value.
                ids.dedup();
                return Some(ids);
            }
        }
        None
    }

    /// How many node ids the equality index holds for `value` under
    /// `(label, prop_key)`: the row count of
    /// [`find_nodes_by_property_indexed`](Self::find_nodes_by_property_indexed)
    /// without collecting it. Caller must have checked
    /// [`has_property_index`](Self::has_property_index).
    pub fn property_index_bucket_len(
        &self,
        label: InternedString,
        prop_key: InternedString,
        value: &ValueKey,
    ) -> usize {
        self.prop_index
            .get(&(label, prop_key, value.clone()))
            .map_or(0, |set| set.len())
    }

    /// Build the ordered index of `(label, prop_key)` from current nodes and
    /// enable it. Returns `false` if it was enabled already.
    ///
    /// The caller **must** hold the storage `snapshot_lock.write()`, as for
    /// [`enable_property_index`](Self::enable_property_index). The registry is
    /// published after the build, so a reader never sees a partial index.
    pub(crate) fn enable_ordered_index(
        &self,
        label: InternedString,
        prop_key: InternedString,
    ) -> bool {
        if self.ordered_index(label, prop_key).is_some() {
            return false;
        }
        let index = Arc::new(OrderedPropertyIndex::build(
            self.nodes
                .iter()
                .filter(|node| node.label == label)
                .map(|node| {
                    let value = node.properties.get_by_interned_key(&prop_key).cloned();
                    (node.id, value)
                }),
        ));
        self.ordered_indexes
            .rcu(|cur| cur.with(label, prop_key, &index));
        true
    }

    /// Drop the ordered index of `(label, prop_key)`, if there is one. The
    /// caller must hold the storage `snapshot_lock.write()`.
    pub(crate) fn disable_ordered_index(&self, label: InternedString, prop_key: InternedString) {
        self.ordered_indexes.rcu(|cur| cur.without(label, prop_key));
    }

    /// Whether any ordered index is enabled.
    pub(crate) fn has_ordered_indexes(&self) -> bool {
        !self.ordered_indexes.load().is_empty()
    }

    /// The ordered index of `(label, prop_key)`, if it is enabled.
    pub(crate) fn ordered_index(
        &self,
        label: InternedString,
        prop_key: InternedString,
    ) -> Option<Arc<OrderedPropertyIndex>> {
        self.ordered_indexes.load().get(label, prop_key).cloned()
    }

    // ========================================================================
    // Namespace membership index (Issue #3349, PR2)
    // ========================================================================

    /// Node ids currently in `namespace`, from the secondary membership index.
    ///
    /// O(members) with no property scan. Returns an empty vec for a namespace
    /// with no members. Order is unspecified (DashSet iteration); callers that
    /// need determinism should sort.
    pub fn namespace_node_ids(&self, namespace: &Namespace) -> Vec<NodeId> {
        self.ns_nodes
            .get(&intern_namespace(namespace))
            .map(|members| members.iter().map(|e| *e.key()).collect())
            .unwrap_or_default()
    }

    /// Node ids currently in any of `namespaces`, which must not repeat one.
    /// A node lives in exactly one namespace, so no id occurs twice. Order is
    /// unspecified.
    pub(crate) fn member_node_ids(&self, namespaces: &[Namespace]) -> Vec<NodeId> {
        let mut ids = Vec::new();
        for ns in namespaces {
            ids.extend(self.namespace_node_ids(ns));
        }
        ids
    }

    /// Ids that include every node with `label` in `namespaces`, read from the
    /// label index or from the membership index, whichever costs less.
    ///
    /// Cost is O(min(nodes with the label, members)). Every id is a member of
    /// `namespaces`, but it can have another label, so the caller must test the
    /// label. `namespaces` must not repeat a namespace. Order is unspecified.
    pub(crate) fn label_candidates_in(
        &self,
        label: InternedString,
        namespaces: &[Namespace],
    ) -> Vec<NodeId> {
        let members: usize = namespaces
            .iter()
            .map(|ns| self.namespace_node_count(ns))
            .sum();
        // A labelled id needs a membership probe on top of the caller's label
        // test, so it costs about as much as two members.
        if members < self.label_node_count(label).saturating_mul(2) {
            return self.member_node_ids(namespaces);
        }
        let ns_ids: Vec<NamespaceId> = namespaces.iter().map(intern_namespace).collect();
        self.filter_nodes_by_label(label)
            .filter(|id| {
                ns_ids
                    .iter()
                    .any(|ns_id| self.node_in_namespace_id(*id, *ns_id))
            })
            .collect()
    }

    /// Edge ids currently in `namespace`, from the secondary membership index.
    pub fn namespace_edge_ids(&self, namespace: &Namespace) -> Vec<EdgeId> {
        self.ns_edges
            .get(&intern_namespace(namespace))
            .map(|members| members.iter().map(|e| *e.key()).collect())
            .unwrap_or_default()
    }

    /// Whether `node_id` currently lives in `namespace` (Issue #3349, PR2).
    ///
    /// Convenience wrapper that interns `namespace` and delegates to
    /// [`node_in_namespace_id`](Self::node_in_namespace_id). Hot loops that probe
    /// the same scope repeatedly should intern once (via
    /// [`NamespaceScope::resolved_ids`](crate::core::namespace::NamespaceScope::resolved_ids))
    /// and call the `_id` form to avoid re-interning per candidate.
    #[inline]
    pub fn node_in_namespace(&self, node_id: NodeId, namespace: &Namespace) -> bool {
        self.node_in_namespace_id(node_id, intern_namespace(namespace))
    }

    /// Whether `node_id` currently lives in the interned namespace `ns_id`
    /// (Issue #3349, PR2). O(1): an identity-hashed outer probe plus a set
    /// membership test — no property load, no `Namespace` allocation, no string
    /// hashing — so a scoped traversal's per-edge boundary check is two integer
    /// hash probes.
    #[inline]
    pub fn node_in_namespace_id(&self, node_id: NodeId, ns_id: NamespaceId) -> bool {
        self.ns_nodes
            .get(&ns_id)
            .is_some_and(|members| members.contains(&node_id))
    }

    /// Whether `edge_id` currently lives in `namespace` (Issue #3349, PR2). The
    /// edge counterpart of [`node_in_namespace`](Self::node_in_namespace).
    #[inline]
    pub fn edge_in_namespace(&self, edge_id: EdgeId, namespace: &Namespace) -> bool {
        self.edge_in_namespace_id(edge_id, intern_namespace(namespace))
    }

    /// Whether `edge_id` currently lives in the interned namespace `ns_id`
    /// (Issue #3349, PR2). The edge counterpart of
    /// [`node_in_namespace_id`](Self::node_in_namespace_id).
    #[inline]
    pub fn edge_in_namespace_id(&self, edge_id: EdgeId, ns_id: NamespaceId) -> bool {
        self.ns_edges
            .get(&ns_id)
            .is_some_and(|members| members.contains(&edge_id))
    }

    /// Number of nodes currently in `namespace` (O(1) set-length read).
    #[inline]
    pub fn namespace_node_count(&self, namespace: &Namespace) -> usize {
        self.ns_nodes
            .get(&intern_namespace(namespace))
            .map_or(0, |members| members.len())
    }

    /// Number of edges currently in `namespace` (O(1) set-length read).
    #[inline]
    pub fn namespace_edge_count(&self, namespace: &Namespace) -> usize {
        self.ns_edges
            .get(&intern_namespace(namespace))
            .map_or(0, |members| members.len())
    }

    /// Every namespace that currently holds at least one node or edge, from
    /// the membership index. Used to enumerate populated namespaces for
    /// per-namespace stats/schema without a full entity scan.
    pub fn populated_namespaces(&self) -> std::collections::BTreeSet<Namespace> {
        let mut out = std::collections::BTreeSet::new();
        for entry in self.ns_nodes.iter() {
            if !entry.value().is_empty()
                && let Some(ns) = resolve_namespace_id(*entry.key())
            {
                out.insert(ns);
            }
        }
        for entry in self.ns_edges.iter() {
            if !entry.value().is_empty()
                && let Some(ns) = resolve_namespace_id(*entry.key())
            {
                out.insert(ns);
            }
        }
        out
    }

    /// Get the number of edges.
    #[inline]
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Check if a node exists.
    #[inline]
    pub fn contains_node(&self, id: NodeId) -> bool {
        self.nodes.contains_key(&id)
    }

    /// Check if an edge exists.
    #[inline]
    pub fn contains_edge(&self, id: EdgeId) -> bool {
        self.edges.contains_key(&id)
    }

    /// Get outgoing edges for a node.
    ///
    /// Returns a guard that provides zero-copy iterator access to adjacency.
    /// Merges frozen CSR + delta buffer + tombstone filtering on-the-fly.
    ///
    /// **Lock-free**: No locks, just atomic loads
    /// **O(1) access**: Returns immediately, no rebuild needed
    /// **Incremental**: Sees edges in both frozen and delta layers
    ///
    /// # Performance
    ///
    /// - Fast path (no delta/tombstones): Direct slice access
    /// - Merge path (with delta): Iterator over frozen + delta (~20-30ns overhead)
    #[inline]
    pub fn get_outgoing(
        &self,
        source: NodeId,
    ) -> crate::index::incremental_adjacency::MergedAdjacencyGuard<'_> {
        self.outgoing.get_adjacency(source)
    }

    /// Get incoming edges for a node.
    ///
    /// Returns a guard that provides zero-copy iterator access to adjacency.
    /// Merges frozen CSR + delta buffer + tombstone filtering on-the-fly.
    ///
    /// **Lock-free**: No locks, just atomic loads
    /// **O(1) access**: Returns immediately, no rebuild needed
    /// **Incremental**: Sees edges in both frozen and delta layers
    #[inline]
    pub fn get_incoming(
        &self,
        target: NodeId,
    ) -> crate::index::incremental_adjacency::MergedAdjacencyGuard<'_> {
        self.incoming.get_adjacency(target)
    }

    /// Get outgoing edges with a specific label.
    ///
    /// **Lock-free**: No locks, just atomic loads
    /// **Incremental**: Filters merged frozen + delta results by label
    pub fn get_outgoing_with_label(
        &self,
        source: NodeId,
        label: InternedString,
    ) -> Vec<AdjacencyEntry> {
        let guard = self.outgoing.get_adjacency(source);
        let mut result = Vec::with_capacity(guard.capacity_hint());
        result.extend(guard.iter().filter(|entry| entry.label == label).copied());
        result
    }

    /// Get incoming edges with a specific label.
    ///
    /// **Lock-free**: No locks, just atomic loads
    /// **Incremental**: Filters merged frozen + delta results by label
    pub fn get_incoming_with_label(
        &self,
        target: NodeId,
        label: InternedString,
    ) -> Vec<AdjacencyEntry> {
        let guard = self.incoming.get_adjacency(target);
        let mut result = Vec::with_capacity(guard.capacity_hint());
        result.extend(guard.iter().filter(|entry| entry.label == label).copied());
        result
    }

    /// Get a frozen view for outgoing adjacency (read transaction hot path).
    ///
    /// Returns `Some(FrozenAdjacencyView)` if the index is in a clean state
    /// (no delta edges or tombstones), allowing direct slice access at ~8-14ns.
    /// Returns `None` if there are pending delta operations, in which case
    /// callers should fall back to `get_outgoing()` for merged access.
    ///
    /// # Performance
    ///
    /// - FrozenView access: ~8-14ns (direct slice)
    /// - MergedGuard access: ~16-17ns (iterator with fast path)
    ///
    /// # Use Case
    ///
    /// Read transactions that don't modify the graph can use this for
    /// maximum performance. The view remains valid for the lifetime of
    /// the borrow, and provides `&[AdjacencyEntry]` directly.
    #[inline]
    pub fn frozen_outgoing_view(
        &self,
    ) -> Option<crate::index::incremental_adjacency::FrozenAdjacencyView> {
        self.outgoing.frozen_view()
    }

    /// Get a frozen view for incoming adjacency (read transaction hot path).
    ///
    /// Same as `frozen_outgoing_view()` but for incoming edges.
    /// Returns `None` if there are pending delta operations.
    #[inline]
    pub fn frozen_incoming_view(
        &self,
    ) -> Option<crate::index::incremental_adjacency::FrozenAdjacencyView> {
        self.incoming.frozen_view()
    }

    /// Get the out-degree of a node (number of outgoing edges).
    ///
    /// **Lock-free**: Uses incremental adjacency with merge-on-read.
    #[inline]
    pub fn out_degree(&self, node: NodeId) -> usize {
        self.get_outgoing(node).len()
    }

    /// Get the in-degree of a node (number of incoming edges).
    ///
    /// **Lock-free**: Uses incremental adjacency with merge-on-read.
    #[inline]
    pub fn in_degree(&self, node: NodeId) -> usize {
        self.get_incoming(node).len()
    }

    /// Compact adjacency indexes to merge delta → frozen.
    ///
    /// With incremental adjacency, this is optional - indexes are always correct.
    /// Compaction improves read performance by moving delta edges to frozen CSR.
    ///
    /// # When to Call
    ///
    /// - After bulk inserts (to move many edges from delta to frozen)
    /// - To reduce delta size before persistence
    /// - Rarely needed since Issue #3810: background maintenance compacts on
    ///   its own once writes go quiet (unless it is disabled by config)
    ///
    /// # Performance
    ///
    /// - Complexity: O(E log E) where E is total edges
    /// - **Lock-free**: Doesn't block concurrent inserts/reads
    /// - **Atomic**: New frozen CSR is swapped in atomically
    /// - Typically <10ms for 10K edges
    pub fn compact_adjacency(&self) {
        self.outgoing.compact();
        self.incoming.compact();
    }

    /// Stop background compaction of both adjacency indexes until the returned
    /// holds drop (Issue #3850). Explicit compaction is not affected.
    pub(crate) fn hold_adjacency_maintenance(&self) -> [adjacency_maintenance::MaintenanceHold; 2] {
        [
            adjacency_maintenance::MaintenanceHold::new(&self.outgoing),
            adjacency_maintenance::MaintenanceHold::new(&self.incoming),
        ]
    }

    /// Compact each adjacency index once if the background worker would
    /// compact it now (Issue #3850). Recovery calls this at its end.
    pub(crate) fn settle_adjacency(&self, config: &AdjacencyMaintenanceConfig) {
        #[cfg(test)]
        adjacency_maintenance::test_hooks::record_settle_held(
            self.outgoing.is_maintenance_held() && self.incoming.is_maintenance_held(),
        );
        adjacency_maintenance::settle(&self.outgoing, config);
        adjacency_maintenance::settle(&self.incoming, config);
    }

    /// Background compactions per index as `(outgoing, incoming)` (Issue #3850).
    #[cfg(test)]
    pub(crate) fn background_compaction_counts(&self) -> (u64, u64) {
        (
            self.outgoing.background_compaction_count(),
            self.incoming.background_compaction_count(),
        )
    }

    /// Iterate over all nodes.
    ///
    /// Returns an iterator over DashMap guard references to avoid cloning.
    /// If you need owned `Node` values, call `.map(|n| n.clone())` on the iterator.
    ///
    /// # Performance
    ///
    /// - **Zero allocation**: Returns guards/references to nodes without cloning (~56 bytes + Arc overhead)
    /// - **Efficient**: Avoids implicit cloning in hot loops
    pub fn iter_nodes(
        &self,
    ) -> impl Iterator<Item = impl std::ops::Deref<Target = Node> + '_> + '_ {
        self.nodes.iter()
    }

    /// Iterate over all node IDs.
    ///
    /// This is more efficient than `iter_nodes().map(|n| n.id)` when only
    /// IDs are needed, as it avoids cloning the full Node objects.
    pub fn iter_node_ids(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.nodes.iter().map(|entry| *entry.key())
    }

    /// Iterate over all edges.
    ///
    /// Returns an iterator over DashMap guard references to avoid cloning.
    /// If you need owned `Edge` values, call `.map(|e| e.clone())` on the iterator.
    ///
    /// # Performance
    ///
    /// - **Zero allocation**: Returns guards/references to edges without cloning (~72 bytes + Arc overhead)
    /// - **Efficient**: Avoids implicit cloning in hot loops (benchmark: ~370µs -> ~200µs for 10k edges)
    pub fn iter_edges(
        &self,
    ) -> impl Iterator<Item = impl std::ops::Deref<Target = Edge> + '_> + '_ {
        self.edges.iter()
    }

    /// Iterate over all edge IDs.
    ///
    /// This is more efficient than `iter_edges().map(|e| e.id)` when only
    /// IDs are needed, as it avoids cloning the full Edge objects.
    pub fn iter_edge_ids(&self) -> impl Iterator<Item = EdgeId> + '_ {
        self.edges.iter().map(|entry| *entry.key())
    }

    /// Export outgoing CSR data for persistence.
    ///
    /// Note: This exports only the frozen CSR, not the delta buffer.
    /// Call `compact_adjacency()` first to include recent changes.
    pub fn export_outgoing_csr(&self) -> (Vec<u64>, Vec<u64>, Vec<u64>) {
        self.outgoing.export_frozen_csr()
    }

    /// Export incoming CSR data for persistence.
    ///
    /// Note: This exports only the frozen CSR, not the delta buffer.
    /// Call `compact_adjacency()` first to include recent changes.
    pub fn export_incoming_csr(&self) -> (Vec<u64>, Vec<u64>, Vec<u64>) {
        self.incoming.export_frozen_csr()
    }

    /// Export both directions' frozen CSRs as one compaction-consistent pair.
    ///
    /// The two indexes are compacted independently by the background
    /// maintenance worker (Issue #3810), so exporting them with two separate
    /// calls can capture an edge in one direction's CSR and not the other's --
    /// a skew the restore path then has to guess about. Holding both compaction
    /// locks across the two exports rules that out: no edge can move from a
    /// delta buffer into a frozen CSR in between.
    ///
    /// Locks are taken outgoing-then-incoming, matching the adjacency lock
    /// order in AGENTS.md.
    pub fn export_csr_pair(&self) -> ExportedCsrPair {
        let _outgoing = self.outgoing.lock_compaction();
        let _incoming = self.incoming.lock_compaction();
        (
            self.outgoing.export_frozen_csr(),
            self.incoming.export_frozen_csr(),
        )
    }

    /// Import CSR data for both outgoing and incoming adjacency.
    ///
    /// This is used when loading persisted indexes to avoid rebuilding CSR from scratch.
    ///
    /// **Phase 7: Delta Reconstruction**
    ///
    /// After importing the frozen CSR, this method reconstructs the delta buffer by
    /// comparing edges in the DashMap against edges in the frozen CSR. Any edges not
    /// in frozen are inserted into delta, preserving the incremental state without
    /// requiring explicit delta persistence.
    ///
    /// This implements the "implicit delta reconstruction" strategy from ADR-0026.
    ///
    /// # Panics
    ///
    /// Panics if there are uncommitted tombstones (pending edge deletions).
    /// Tombstones cannot be reconstructed from the CSR import, so importing
    /// would cause deleted edges to reappear. This is a correctness invariant.
    ///
    /// In normal startup flow, tombstones should be empty. If you hit this panic,
    /// either compact first to apply tombstones, or ensure import is only called
    /// on a fresh index during startup.
    pub fn import_csr(
        &self,
        outgoing_node_ids: Vec<u64>,
        outgoing_offsets: Vec<u64>,
        outgoing_edge_ids: Vec<u64>,
        incoming_node_ids: Vec<u64>,
        incoming_offsets: Vec<u64>,
        incoming_edge_ids: Vec<u64>,
    ) {
        use crate::core::hasher::IdentityHasher;
        use std::collections::{HashMap, HashSet};
        use std::hash::BuildHasherDefault;

        // Safety check: tombstones cannot be reconstructed from CSR import.
        // If we have tombstones, importing would cause deleted edges to reappear.
        let outgoing_tombstones = self.outgoing.tombstone_count();
        let incoming_tombstones = self.incoming.tombstone_count();
        assert!(
            outgoing_tombstones == 0 && incoming_tombstones == 0,
            "Cannot import CSR with uncommitted tombstones: {outgoing_tombstones} outgoing, {incoming_tombstones} incoming. \
             Deleted edges would reappear! Call compact() first or ensure import is \
             only called on a fresh index during startup."
        );

        // Build edges map for CSR reconstruction
        let mut edges_map = HashMap::with_hasher(BuildHasherDefault::<IdentityHasher>::default());
        for entry in self.edges.iter() {
            let edge = entry.value();
            edges_map.insert(edge.id, (edge.target, edge.label));
        }

        // Import outgoing adjacency frozen CSR
        let outgoing_csr = crate::index::adjacency::AdjacencyIndex::import_csr(
            outgoing_node_ids,
            outgoing_offsets,
            outgoing_edge_ids.clone(),
            &edges_map,
        );
        self.outgoing.import_frozen_csr(Arc::new(outgoing_csr));

        // Rebuild edges map for incoming (maps edge_id to source, not target)
        edges_map.clear();
        for entry in self.edges.iter() {
            let edge = entry.value();
            edges_map.insert(edge.id, (edge.source, edge.label));
        }

        // Import incoming adjacency frozen CSR
        let incoming_csr = crate::index::adjacency::AdjacencyIndex::import_csr(
            incoming_node_ids,
            incoming_offsets,
            incoming_edge_ids.clone(),
            &edges_map,
        );
        self.incoming.import_frozen_csr(Arc::new(incoming_csr));

        // ===== Phase 7: Reconstruct Delta Buffer =====
        // Build the set of edge IDs each direction's frozen CSR carries.
        //
        // The two sets are derived SEPARATELY (Issue #3810). They used to be
        // assumed identical, which held only while nothing ever compacted: the
        // two indexes are now compacted independently by the background
        // maintenance worker, so a persisted snapshot can legitimately carry an
        // edge in one direction's CSR and not the other's. Deciding both deltas
        // from the outgoing set alone would then either duplicate that edge in
        // the incoming adjacency (frozen + delta) or drop it from the incoming
        // adjacency entirely.
        let frozen_outgoing_ids: HashSet<EdgeId> = outgoing_edge_ids
            .iter()
            .filter_map(|&id| EdgeId::new(id).ok())
            .collect();
        let frozen_incoming_ids: HashSet<EdgeId> = incoming_edge_ids
            .iter()
            .filter_map(|&id| EdgeId::new(id).ok())
            .collect();

        // Iterate through all edges in DashMap
        // For edges NOT in frozen, insert into delta -- per direction.
        for entry in self.edges.iter() {
            let edge = entry.value();

            if !frozen_outgoing_ids.contains(&edge.id) {
                self.outgoing.insert(
                    edge.source,
                    crate::index::adjacency::AdjacencyEntry::new(edge.target, edge.id, edge.label),
                );
            }

            if !frozen_incoming_ids.contains(&edge.id) {
                self.incoming.insert(
                    edge.target,
                    crate::index::adjacency::AdjacencyEntry::new(edge.source, edge.id, edge.label),
                );
            }
        }
    }
}

impl Default for CurrentIndexes {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CurrentIndexes {
    fn drop(&mut self) {
        // Ensure background compaction threads are shut down gracefully
        // to prevent thread leaks when CurrentIndexes is dropped.
        if let Some((scheduler, handle)) = self.outgoing_compaction.take() {
            scheduler.shutdown();
            // Give thread a moment to finish, but don't block indefinitely
            // on drop since that could cause deadlocks.
            let _ = handle.join();
        }
        if let Some((scheduler, handle)) = self.incoming_compaction.take() {
            scheduler.shutdown();
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests;

// Concurrency tests for rebuild race condition fix
#[cfg(test)]
mod concurrency_tests;

/// Tests for zero-copy node/edge access methods (Issue #190).
///
/// These tests verify the performance-optimized access patterns that avoid
/// cloning entire Node/Edge structures when only partial data is needed.
#[cfg(test)]
mod zero_copy_access_tests;

/// Tests for hot/cold path split via NodeHeader (Issue #340).
///
/// NodeHeader stores only id+label (16 bytes) so label-filtering scans
/// touch far less memory than iterating full Node structs.
#[cfg(test)]
mod node_header_index_tests;

#[cfg(test)]
mod property_index_publish_order_tests;

/// Issue #3830: the property-index registry and the index stay correct under
/// random enable, disable, create, update, relabel, and remove operations.
#[cfg(test)]
mod property_index_registry_tests;
