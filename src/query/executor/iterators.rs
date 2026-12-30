//! Result Iterators
//!
//! Pull-based iterators for query execution. Each physical operator
//! has a corresponding iterator that lazily produces results.

use parking_lot::RwLock;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

#[cfg(feature = "observability")]
use tracing;

use crate::core::error::{Result, existing_node};
use crate::core::graph::Node;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::namespace::{NAMESPACE_KEY, NamespaceScope, ResolvedScope};
use crate::core::property::numeric::cmp_int_float;
use crate::core::property::{PropertyKey, PropertyMap, PropertyValue};
use crate::core::provenance::Provenance;
use crate::core::vector::DistanceMetric as VectorMetric;
use crate::core::{EdgeId, NodeId, Timestamp};
use crate::index::vector::temporal::search::index_score;
use crate::query::ir::{
    AggregateArg, AggregateFunc, AggregateGroupKey, AggregateSpec, Direction, Predicate,
    PredicateValue, ProvenanceField, ProvenancePredicate, ProvenanceProjection, ScoreThreshold,
    SortKey, TemporalWindowSpec, WindowAggArg, WindowAggFunc, WindowAggregateSpec,
};
use crate::query::ir::{AlignNodeSource, TemporalAlignSpec};
use crate::query::metric::to_index_metric;
use crate::query::planner::physical::ReadTime;
use crate::storage::current::CurrentStorage;
use crate::storage::historical::HistoricalStorage;
use std::cell::RefCell;

pub(crate) use property_order::{IndexedNodesIterator, PropertyOrderScanIterator};
pub(crate) use range_traversal::{RangeHops, RangeTraversalIterator};
pub(crate) use temporal_edge_scan::TemporalEdgeScanIterator;

use super::results::{CrossedEdge, EntityId, EntityResult, QueryRow};

/// Trait for result iteration (pull-based).
///
/// Query execution uses a pull-based iterator model, where each physical
/// operator is implemented as an iterator. Calling `next()` pulls results
/// sequentially through the pipeline.
pub trait ResultIterator: Send {
    /// Get the next result row
    fn next(&mut self) -> Option<Result<QueryRow>>;

    /// Estimate the remaining results
    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, None)
    }

    /// Tell this iterator that its consumer will pull at most `max_rows`
    /// more rows from it.
    ///
    /// [`LimitIterator`] sends it to its input when it is built, so an
    /// `ORDER BY ... LIMIT k` sort keeps the `k` first rows instead of
    /// sorting every row ([`SortIterator`]). An iterator may use the hint to
    /// do less work, but the rows it returns, their order and its errors
    /// must be the same as without the hint, for the first `max_rows` rows.
    /// A one-row-in, one-row-out wrapper forwards the hint to its input;
    /// anything else ignores it, which is always correct (the default).
    fn limit_hint(&mut self, _max_rows: usize) {}

    /// Whether the rows come in the order of the plan's `ORDER BY`, because
    /// their source is a [`PropertyOrderScanIterator`].
    ///
    /// A sort with a limit then stops pulling after the rows it keeps. An
    /// iterator that keeps the order of its input forwards the call. The
    /// default makes the sort read all rows, which is always correct.
    fn in_sort_order(&self) -> bool {
        false
    }
}

/// Empty iterator that produces no results.
///
/// Used for query plans that evaluate to empty at planning time.
pub struct EmptyIterator;

impl ResultIterator for EmptyIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, Some(0))
    }
}

/// Direct node lookup iterator.
///
/// Yields nodes corresponding to a specific list of IDs. O(1) per node.
///
/// # Examples
///
/// ```ignore
/// use aletheiadb::query::executor::NodeLookupIterator;
/// use aletheiadb::storage::current::CurrentStorage;
/// use aletheiadb::core::id::NodeId;
/// use std::sync::Arc;
///
/// // Assuming `current` is a valid Arc<CurrentStorage>
/// let node_ids = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];
/// let iter = NodeLookupIterator::new(node_ids, current);
/// ```
pub struct NodeLookupIterator {
    node_ids: std::vec::IntoIter<NodeId>,
    current: Arc<CurrentStorage>,
}

impl NodeLookupIterator {
    /// Initialize the iterator with a predefined list of node identifiers.
    ///
    /// # Why?
    /// This is used for `NodeLookup` physical operations where the query
    /// planner has already resolved exact node IDs (e.g., from an index or literal).
    pub fn new(node_ids: Vec<NodeId>, current: Arc<CurrentStorage>) -> Self {
        NodeLookupIterator {
            node_ids: node_ids.into_iter(),
            current,
        }
    }
}

impl ResultIterator for NodeLookupIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.node_ids.next().map(|id| {
            self.current
                .get_node(id)
                .map(|node| QueryRow::from_entity(EntityResult::Node(node)))
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.node_ids.size_hint()
    }
}

/// Label filter state for a [`NodeScanIterator`], resolved once at construction.
///
/// Resolving the requested label to its interned id up front lets the scan use
/// the fast 16-byte `node_headers` path (see [`CurrentStorage::node_has_label`])
/// instead of loading and cloning a full `Node` just to inspect its label.
enum ScanFilter {
    /// No label filter: every existing node is yielded.
    All,
    /// Yield only nodes whose interned label equals this id.
    Label(crate::core::interning::InternedString),
    /// A label was requested but has never been interned, so no node can match.
    /// The scan yields nothing (as opposed to [`ScanFilter::All`]).
    None,
}

/// Sequential node scan iterator, optionally applying a label filter.
///
/// # Memory Behavior
///
/// This iterator streams node ids lazily over the half-open range
/// `[0, max_id)`, where `max_id` is current storage's insert-maintained node-id
/// high-water-mark (see [`CurrentStorage::get_max_node_id`]), captured once at
/// construction. It never materializes the full id set, so each `next()` call
/// allocates O(1) regardless of graph size. This makes a full scan immune to
/// the out-of-memory failure that eager `Vec<NodeId>` materialization caused on
/// very large graphs.
///
/// Ids with no live node (gaps from deletion, or ids reserved but never used)
/// are skipped cheaply: both label and unfiltered scans reject them via the
/// compact 16-byte header fast path before loading any full node.
///
/// # Performance
///
/// The iterator picks one of two strategies at construction (Issue #3422),
/// based on O(1) reads of the live node count and the id high-water mark:
///
/// - **Sweep** (dense / huge-live / tiny id spaces): streams ids over
///   `[0, max_id)` exactly as PR #3418 did. Resident memory is O(1), time is
///   O(max_id). Ids with no live node are skipped cheaply via the 16-byte
///   header fast path. This is optimal when the id space is densely populated,
///   since `max_id` is close to the live count.
/// - **Paged** (sparse id spaces): pages the live keys of `node_headers` in
///   ascending-id chunks of `page_size` (K), yielding each page's ids before
///   fetching the next. Dead ids (deletion tombstones, reserved-but-unused
///   ids, post-compaction gaps) are **never visited**, so time is O(live)
///   rather than O(max_id), while resident memory stays O(K) -- it never
///   materializes the whole id set (the OOM vector PR #3418 removed).
///
/// The sparse/paged path is chosen only when it does **comfortably** less work
/// than the sweep -- at least 2x less (`2 * live * ceil(live/K) < max_id`) --
/// and the live count is bounded, so dense *and near-dense* graphs never regress
/// (a graph with only a few deletion gaps stays on the sweep rather than paying
/// a heap-sort to dodge them), while a once-huge-now-tiny graph (e.g. 1B ids
/// ever allocated, 1K now live) recovers O(live) full-scan time instead of
/// sweeping ~1B dead ids. A fully bulk-deleted graph (0 live, huge `max_id`) is
/// special-cased to an O(1) exhausted scan rather than an O(max_id) sweep of all
/// dead ids. Node ids are monotonic and never reused, so `max_id` is the
/// high-water mark of ids ever allocated, not the live count -- which is
/// exactly why the naive sweep degraded.
///
/// # Concurrency
///
/// Neither strategy holds a DashMap shard lock across a yield. The sweep
/// acquires a shard lock only for the duration of a single `node_has_label` /
/// `contains_node` / `get_node` call. The paged path collects each page under
/// brief per-shard locks that are all released before any row is yielded (see
/// [`CurrentStorage::collect_node_id_page`]); between yields no lock is held.
/// So the iterator cannot deadlock against concurrent writers and does not
/// violate the crate's lock acquisition order. Both the `max_id` sweep bound
/// and the paged key snapshot are relaxed (non-isolated): nodes created or
/// deleted after a page is captured may or may not be observed, which is the
/// expected semantics for an unsynchronized full scan.
///
/// # Examples
///
/// ```ignore
/// use aletheiadb::query::executor::NodeScanIterator;
/// use aletheiadb::storage::current::CurrentStorage;
/// use std::sync::Arc;
///
/// // Assuming `current` is a valid Arc<CurrentStorage>
/// let iter = NodeScanIterator::new(Some("Person".to_string()), current);
/// ```
pub struct NodeScanIterator {
    filter: ScanFilter,
    current: Arc<CurrentStorage>,
    /// Which scanning strategy is in flight, plus its live cursor state.
    mode: ScanMode,
    /// Page size (K) for the paged strategy; ignored by the sweep.
    page_size: usize,
    /// Instrumentation: number of candidate ids examined so far. In the sweep
    /// path this counts every id in `[0, max_id)` visited (including dead ids
    /// skipped by the header fast paths). In the paged path it counts every live
    /// candidate the per-page enumeration inspected across all pages -- i.e. the
    /// real `live * pages` re-scan cost, **not** just the live ids materialized
    /// (a single page examines `live` candidates to retain up to `K`, so
    /// counting only retained ids would understate a multi-page scan by a factor
    /// of `pages`). It is the test/bench proxy for scan work, exposed via
    /// [`Self::work_units`], and lets a test assert that a full scan's cost
    /// tracks the live node count rather than `max_id`.
    work_units: u64,
}

/// Default page size (K) for the chunked `node_headers` scan (Issue #3422).
///
/// Bounds resident memory of the paged strategy to O(K) node ids while keeping
/// per-page overhead amortized. Tunable in tests/benches via
/// [`NodeScanIterator::with_strategy`].
const DEFAULT_NODE_SCAN_PAGE_SIZE: usize = 4096;

/// Above this live-node count the paged strategy's per-page re-scan cost stops
/// paying for itself, so the scan stays on the memory-flat sweep even for a
/// sparse id space. See [`NodeScanIterator::prefer_paged`].
const MAX_PAGED_LIVE_NODES: u64 = 2_000_000;

/// Full-scan strategy selector (Issue #3422). `Auto` picks sweep vs paged from
/// the live count and id high-water mark; the `Force*` variants are test/bench
/// hooks to exercise a specific path deterministically.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanStrategy {
    /// Choose sweep or paged automatically from live count vs `max_id`.
    Auto,
    /// Always use the dense `[0, max_id)` sweep (PR #3418 behavior).
    ForceSweep,
    /// Always use the chunked `node_headers` keyset paging (Issue #3422).
    ForcePaged,
}

/// Internal scan strategy state.
enum ScanMode {
    /// Dense streaming sweep of `[0, max_id)` (PR #3418).
    Sweep { current_id: u64, max_id: u64 },
    /// Chunked keyset paging over live `node_headers` keys (Issue #3422).
    ///
    /// `buffer` drains the current ascending-id page; `cursor` is the last id
    /// yielded (the keyset boundary for the next page); `exhausted` is set once
    /// a short/empty page proves the live key space after the cursor is drained.
    Paged {
        buffer: std::vec::IntoIter<NodeId>,
        cursor: Option<u64>,
        exhausted: bool,
    },
}

impl NodeScanIterator {
    /// Create a new NodeScanIterator, auto-selecting the scan strategy.
    ///
    /// See the type-level `# Performance` docs for how the sweep vs paged
    /// strategy is chosen; behavior and results are identical to the prior
    /// sweep-only iterator, only the traversal cost differs.
    pub fn new(label: Option<String>, current: Arc<CurrentStorage>) -> Self {
        Self::with_strategy(
            label,
            current,
            ScanStrategy::Auto,
            DEFAULT_NODE_SCAN_PAGE_SIZE,
        )
    }

    /// Construct with an explicit [`ScanStrategy`] and page size.
    ///
    /// Public but hidden: `new` (auto strategy, default page size) is the
    /// supported entry point. This exists so tests/benches can pin a specific
    /// strategy and page size to measure before/after scan cost deterministically.
    #[doc(hidden)]
    pub fn with_strategy(
        label: Option<String>,
        current: Arc<CurrentStorage>,
        strategy: ScanStrategy,
        page_size: usize,
    ) -> Self {
        // Resolve the label to an interned id exactly once. A requested-but-
        // unknown label short-circuits to `None` so the scan yields nothing,
        // rather than degrading to an unfiltered scan.
        let filter = match label {
            Option::None => ScanFilter::All,
            Some(ref l) => match GLOBAL_INTERNER.get_id(l) {
                Some(id) => ScanFilter::Label(id),
                Option::None => ScanFilter::None,
            },
        };

        let page_size = page_size.max(1);

        let mode = if matches!(filter, ScanFilter::None) {
            // No node can ever match; an empty sweep drains immediately without
            // touching storage.
            ScanMode::Sweep {
                current_id: 0,
                max_id: 0,
            }
        } else {
            // Snapshot the id upper bound once. `get_max_node_id` returns the
            // index's insert-maintained high-water-mark (`max id ever inserted
            // + 1`) rather than any id generator, so a sweep of `[0, max_id)`
            // covers every node present regardless of which generator allocated
            // its id.
            let max_id = current.get_max_node_id();
            match strategy {
                ScanStrategy::ForceSweep => ScanMode::Sweep {
                    current_id: 0,
                    max_id,
                },
                ScanStrategy::ForcePaged => Self::new_paged_mode(),
                ScanStrategy::Auto => {
                    Self::choose_mode(current.node_count() as u64, max_id, page_size)
                }
            }
        };

        NodeScanIterator {
            filter,
            current,
            mode,
            page_size,
            work_units: 0,
        }
    }

    /// Scan only the ids in `ids`, with a sweep.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn over_ids(
        label: Option<String>,
        current: Arc<CurrentStorage>,
        ids: std::ops::Range<u64>,
    ) -> Self {
        let mut scan = Self::with_strategy(
            label,
            current,
            ScanStrategy::ForceSweep,
            DEFAULT_NODE_SCAN_PAGE_SIZE,
        );
        if !matches!(scan.filter, ScanFilter::None) {
            scan.mode = ScanMode::Sweep {
                current_id: ids.start,
                max_id: ids.end,
            };
        }
        scan
    }

    /// The ids this scan still sweeps. `None` for the paged strategy, which
    /// does not know them.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn id_range(&self) -> Option<std::ops::Range<u64>> {
        match self.mode {
            ScanMode::Sweep { current_id, max_id } => Some(current_id..max_id),
            ScanMode::Paged { .. } => None,
        }
    }

    /// Fresh, empty paged-mode state (cursor at the start, nothing buffered).
    fn new_paged_mode() -> ScanMode {
        ScanMode::Paged {
            buffer: Vec::new().into_iter(),
            cursor: None,
            exhausted: false,
        }
    }

    /// Pick sweep vs paged from O(1) counters (Issue #3422).
    fn choose_mode(live: u64, max_id: u64, page_size: usize) -> ScanMode {
        // Zero live nodes with a non-trivial id high-water mark is the exact
        // pathology this PR targets: e.g. a fully bulk-deleted graph where
        // `node_count() == 0` but `max_id` is still the (possibly huge)
        // high-water mark of ids ever allocated. A `[0, max_id)` sweep would
        // examine every dead id just to yield nothing -- O(max_id). Start in an
        // already-exhausted paged mode so the scan does O(1) work instead.
        if live == 0 {
            return ScanMode::Paged {
                buffer: Vec::new().into_iter(),
                cursor: None,
                exhausted: true,
            };
        }
        if Self::prefer_paged(live, max_id, page_size) {
            Self::new_paged_mode()
        } else {
            ScanMode::Sweep {
                current_id: 0,
                max_id,
            }
        }
    }

    /// Whether the chunked paged strategy is expected to beat the dense sweep.
    ///
    /// The sweep probes `max_id` ids. The paged strategy re-scans the live
    /// header set once per page, so it costs about `live * ceil(live / K)`
    /// header reads across `ceil(live / K)` pages. Prefer paging only when that
    /// paged cost is comfortably cheaper than the sweep -- specifically at least
    /// **2x** cheaper (`2 * paged_cost < max_id`) and the live count is bounded.
    ///
    /// The 2x margin is deliberate: without it, a *near-dense* graph (say
    /// `live == max_id - few`, a handful of deletion gaps) would page purely to
    /// dodge a few cheap gap-skips, paying a heap-sort and per-page re-scan for
    /// no real win -- contradicting the "strictly less work" intent. Requiring a
    /// clear margin keeps dense and near-dense graphs on the memory-flat sweep
    /// and reserves paging for genuinely sparse id spaces (a once-huge-now-tiny
    /// graph), where it recovers O(live) time. The live bound additionally keeps
    /// a huge-live graph -- where the sweep is already ~O(live) and memory-flat
    /// -- off the quadratic re-scan. (`live == 0` is handled earlier in
    /// [`Self::choose_mode`] as an O(1) exhausted scan, so it never reaches
    /// here.)
    fn prefer_paged(live: u64, max_id: u64, page_size: usize) -> bool {
        if live == 0 || live > MAX_PAGED_LIVE_NODES {
            return false;
        }
        let k = page_size.max(1) as u128;
        let pages = (live as u128).div_ceil(k);
        let paged_cost = (live as u128).saturating_mul(pages);
        // Require paged to be at least 2x cheaper than the sweep (see above).
        paged_cost.saturating_mul(2) < max_id as u128
    }

    /// Total candidate ids examined so far (see the [`work_units`] field docs).
    ///
    /// Test/bench instrumentation, not part of the query contract.
    ///
    /// [`work_units`]: Self::work_units
    #[doc(hidden)]
    pub fn work_units(&self) -> u64 {
        self.work_units
    }

    /// Collect one page of live node ids honoring the active label filter.
    ///
    /// Returns the page plus the number of live candidates the enumeration
    /// **examined** to build it (the per-page re-scan cost, `~live`), which the
    /// caller folds into `work_units` so the paged work proxy reflects the true
    /// `live * pages` cost rather than only the materialized ids.
    ///
    /// Static (no `self`) so the caller can borrow `current`/`filter`
    /// immutably alongside a mutable borrow of `self.mode` (disjoint fields).
    fn collect_page(
        current: &CurrentStorage,
        filter: &ScanFilter,
        after: Option<u64>,
        k: usize,
    ) -> (Vec<NodeId>, u64) {
        match filter {
            ScanFilter::All => current.collect_node_id_page_counted(after, k, None),
            ScanFilter::Label(label_id) => {
                current.collect_node_id_page_counted(after, k, Some(*label_id))
            }
            ScanFilter::None => (Vec::new(), 0),
        }
    }

    /// Refill the paged buffer with the next chunk of live node ids.
    ///
    /// Returns `false` when the scan is exhausted (no more live ids after the
    /// cursor); otherwise the buffer holds at least one id.
    fn refill_page(&mut self) -> bool {
        let (after, already_exhausted) = match &self.mode {
            ScanMode::Paged {
                cursor, exhausted, ..
            } => (*cursor, *exhausted),
            ScanMode::Sweep { .. } => return false,
        };
        if already_exhausted {
            return false;
        }

        let k = self.page_size;
        // Disjoint borrows: `current`/`filter` immutable, `mode` untouched here.
        let (page, examined) = Self::collect_page(&self.current, &self.filter, after, k);
        // The per-page enumeration examined `examined` live candidates; that is
        // the real cost this page paid, so fold it into the work proxy here (at
        // page granularity) rather than per yielded id.
        self.work_units += examined;

        match &mut self.mode {
            ScanMode::Paged {
                buffer,
                cursor,
                exhausted,
            } => {
                if page.is_empty() {
                    *exhausted = true;
                    return false;
                }
                // A short page means the live key space after the cursor is
                // drained; mark exhausted so the next drain stops without a
                // fruitless re-scan.
                if page.len() < k {
                    *exhausted = true;
                }
                *cursor = page.last().map(|id| id.as_u64());
                *buffer = page.into_iter();
                true
            }
            ScanMode::Sweep { .. } => false,
        }
    }

    /// Advance the dense `[0, max_id)` sweep (PR #3418 behavior).
    fn next_sweep(&mut self) -> Option<Result<QueryRow>> {
        loop {
            let id_val = match &mut self.mode {
                ScanMode::Sweep { current_id, max_id } => {
                    if *current_id >= *max_id {
                        return None;
                    }
                    let v = *current_id;
                    *current_id += 1;
                    v
                }
                ScanMode::Paged { .. } => return None,
            };
            self.work_units += 1;

            // Fast path: reject non-matching labels via the compact node header
            // before ever loading the full node.
            if let ScanFilter::Label(label_id) = self.filter
                && !self.current.node_has_label(id_val, label_id)
            {
                continue;
            }

            // Fast path: for an unfiltered scan, skip gaps in the sparse id
            // space with a cheap O(1) header existence check.
            if matches!(self.filter, ScanFilter::All) && !self.current.contains_node(id_val) {
                continue;
            }

            let id = match NodeId::new(id_val) {
                Ok(id) => id,
                Err(_) => continue,
            };

            match self.current.get_node(id) {
                Ok(node) => return Some(Ok(QueryRow::from_entity(EntityResult::Node(node)))),
                // Sparse id space: skip ids with no live node.
                Err(crate::core::error::Error::Storage(
                    crate::core::error::StorageError::NodeNotFound(_),
                )) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }

    /// Advance the chunked `node_headers` keyset paging (Issue #3422).
    fn next_paged(&mut self) -> Option<Result<QueryRow>> {
        loop {
            // Pull the next id from the current page, refilling as it drains.
            let id_val = loop {
                let next = match &mut self.mode {
                    ScanMode::Paged { buffer, .. } => buffer.next(),
                    ScanMode::Sweep { .. } => return None,
                };
                match next {
                    Some(id) => break id.as_u64(),
                    None => {
                        if !self.refill_page() {
                            return None;
                        }
                    }
                }
            };

            // Note: work is accounted per-page in `refill_page` (the enumeration
            // cost), not per yielded id, so the paged work proxy reflects the
            // true `live * pages` re-scan cost. Do not increment here.

            let id = match NodeId::new(id_val) {
                Ok(id) => id,
                Err(_) => continue,
            };

            match self.current.get_node(id) {
                Ok(node) => return Some(Ok(QueryRow::from_entity(EntityResult::Node(node)))),
                // The id was live when the page was captured but was deleted
                // before this load; skip it (relaxed snapshot semantics).
                Err(crate::core::error::Error::Storage(
                    crate::core::error::StorageError::NodeNotFound(_),
                )) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

impl ResultIterator for NodeScanIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        // A label that was never interned can match no node.
        if matches!(self.filter, ScanFilter::None) {
            return None;
        }

        match self.mode {
            ScanMode::Sweep { .. } => self.next_sweep(),
            ScanMode::Paged { .. } => self.next_paged(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if matches!(self.filter, ScanFilter::None) {
            return (0, Some(0));
        }
        match &self.mode {
            // Upper bound only: the range may contain gaps that are skipped.
            ScanMode::Sweep { current_id, max_id } => {
                (0, Some(max_id.saturating_sub(*current_id) as usize))
            }
            // Paged: the remaining live count is not cheaply known here.
            ScanMode::Paged { .. } => (0, None),
        }
    }
}

/// Edge-type filter state for an [`EdgeScanIterator`], resolved once at
/// construction.
///
/// Mirrors [`ScanFilter`] for the node scan: a requested edge type is resolved
/// to its interned id up front so each candidate edge is accepted/rejected by a
/// cheap `InternedString` comparison rather than a string compare.
enum EdgeScanFilter {
    /// No edge-type filter: every existing edge is yielded.
    All,
    /// Yield only edges whose interned label equals this id.
    Type(crate::core::interning::InternedString),
    /// An edge type was requested but has never been interned, so no edge can
    /// match. The scan yields nothing (as opposed to [`EdgeScanFilter::All`]).
    None,
}

/// Sequential edge scan iterator, optionally applying an edge-type filter.
///
/// This is the edge counterpart to [`NodeScanIterator`] and backs the SQL
/// `SELECT * FROM edges` path (`PhysicalOp::EdgeScan`). Edges have no id
/// high-water mark analogous to [`CurrentStorage::get_max_node_id`], so the
/// dense `[0, max_id)` sweep the node scan uses does not apply. Instead the
/// iterator snapshots the live edge id set once at construction
/// (via [`CurrentStorage::get_all_edge_ids`] -- an id-only snapshot, which does
/// not clone the edges) and then materializes each [`Edge`] lazily with
/// [`CurrentStorage::get_edge`] as `next()` is pulled. Only 8-byte ids are held
/// resident; edge payloads are never all materialized at once.
///
/// # Filtering
///
/// An edge type is resolved to its interned id once. A requested-but-never-
/// interned type short-circuits to an empty scan (mirroring the node scan's
/// unknown-label semantics: unknown type yields nothing, **not** an unfiltered
/// scan). SQL always emits `edge_type: None` (a bare `FROM edges`), so the
/// `Type` path is exercised at the iterator/IR level; a `WHERE` predicate over
/// edge properties is applied by the `FilterIterator` layered above this scan.
///
/// # Concurrency
///
/// No storage lock is held across a `next()` yield: the id snapshot is taken
/// once, and each per-edge `get_edge` acquires and releases its shard lock
/// internally. An edge deleted after the snapshot but before its `get_edge`
/// surfaces as `EdgeNotFound` and is skipped (relaxed, non-isolated snapshot
/// semantics, exactly like the node scan tolerating deleted ids).
pub struct EdgeScanIterator {
    filter: EdgeScanFilter,
    edge_ids: std::vec::IntoIter<EdgeId>,
    current: Arc<CurrentStorage>,
}

impl EdgeScanIterator {
    /// Create a new edge scan, optionally filtered to a single edge type.
    ///
    /// Passing `None` scans every edge; passing `Some(type)` yields only edges
    /// of that type (or nothing, if the type was never interned).
    pub fn new(edge_type: Option<String>, current: Arc<CurrentStorage>) -> Self {
        // Resolve the requested type to an interned id exactly once. An unknown
        // type short-circuits to `None` so the scan yields nothing rather than
        // degrading to an unfiltered scan.
        let filter = match edge_type {
            Option::None => EdgeScanFilter::All,
            Some(ref t) => match GLOBAL_INTERNER.get_id(t) {
                Some(id) => EdgeScanFilter::Type(id),
                Option::None => EdgeScanFilter::None,
            },
        };

        // Snapshot the live edge id set once. For an unknown type the snapshot
        // is skipped entirely (no edge can match), so the scan drains
        // immediately without touching storage.
        let edge_ids = if matches!(filter, EdgeScanFilter::None) {
            Vec::new()
        } else {
            current.get_all_edge_ids()
        };

        EdgeScanIterator {
            filter,
            edge_ids: edge_ids.into_iter(),
            current,
        }
    }
}

impl ResultIterator for EdgeScanIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        // An edge type that was never interned can match no edge.
        if matches!(self.filter, EdgeScanFilter::None) {
            return None;
        }

        loop {
            let id = self.edge_ids.next()?;

            match self.current.get_edge(id) {
                Ok(edge) => {
                    // Apply the edge-type filter on the fully-loaded edge.
                    if let EdgeScanFilter::Type(type_id) = self.filter
                        && edge.label != type_id
                    {
                        continue;
                    }
                    return Some(Ok(QueryRow::from_entity(EntityResult::Edge(edge))));
                }
                // The id was live when the snapshot was taken but was deleted
                // before this load; skip it (relaxed snapshot semantics).
                Err(crate::core::error::Error::Storage(
                    crate::core::error::StorageError::EdgeNotFound(_),
                )) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if matches!(self.filter, EdgeScanFilter::None) {
            return (0, Some(0));
        }
        // Upper bound only: a type filter or a concurrent deletion may drop ids.
        (0, Some(self.edge_ids.len()))
    }
}

/// Iterator for vector search results.
///
/// # Context
/// Transforms raw `(NodeId, score)` pairs from a vector search operation
/// (like `HnswSearch`) into fully populated `QueryRow` results containing
/// the actual `Node` entities.
///
/// # Details
/// Performs lazy, row-by-row lookups against `CurrentStorage`. This ensures that
/// node properties are only materialized in memory when `next()` is explicitly called.
///
/// # Panics
/// Does not panic. If a node ID from the search results is no longer found in storage
/// (e.g., due to a concurrent deletion), it returns an `Err` which is yielded to the caller.
///
/// # Examples
///
/// ```rust
/// # use std::sync::Arc;
/// # use aletheiadb::storage::current::CurrentStorage;
/// # use aletheiadb::core::id::NodeId;
/// # use aletheiadb::query::executor::VectorResultIterator;
/// # use aletheiadb::query::executor::ResultIterator;
/// #
/// # let current = Arc::new(CurrentStorage::new());
/// # let node_id = current.create_node("Doc", aletheiadb::core::PropertyMapBuilder::new().build()).unwrap();
/// // Raw results from an HNSW index search
/// let raw_results = vec![(node_id, 0.95), (node_id, 0.85)];
///
/// let mut iter = VectorResultIterator::new(raw_results, current);
///
/// while let Some(result) = iter.next() {
///     let row = result.expect("Node should exist");
///     println!("Found node {:?} with similarity score: {}", row.entity, row.score.unwrap());
/// }
/// ```
pub struct VectorResultIterator {
    results: std::vec::IntoIter<(NodeId, f32)>,
    current: Arc<CurrentStorage>,
}

impl VectorResultIterator {
    /// Create a new VectorResultIterator.
    pub fn new(results: Vec<(NodeId, f32)>, current: Arc<CurrentStorage>) -> Self {
        VectorResultIterator {
            results: results.into_iter(),
            current,
        }
    }
}

impl ResultIterator for VectorResultIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.results.next().map(|(node_id, score)| {
            self.current
                .get_node(node_id)
                .map(|node| QueryRow::with_score(EntityResult::Node(node), score))
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.results.size_hint()
    }
}

/// Reconstruct a node as it existed at `(valid_time, transaction_time)` from an
/// already-locked historical storage (Issue #356).
///
/// This is the single, flat implementation of the temporal reconstruction path
/// shared by [`TemporalNodeIterator`], [`BatchTemporalNodeIterator`], and
/// [`TemporalNodeScanIterator`], replacing the previously duplicated (and
/// originally deeply nested) per-iterator logic:
///
/// 1. Find the version valid at the requested bi-temporal point.
/// 2. Retrieve the version metadata (validates that
///    `find_node_version_at_time` only returns existing version IDs).
/// 3. Reconstruct properties from the anchor+delta compression.
/// 4. Build a `Node` with the historical label and properties.
///
/// The caller decides the locking strategy (per-node vs batch) and passes the
/// already-locked storage, so this helper never affects lock semantics.
///
/// # Errors
///
/// - [`TemporalError::NodeNotFoundAtTime`](crate::core::error::TemporalError::NodeNotFoundAtTime)
///   if no version exists at the requested time point
/// - [`TemporalError::VersionNotFound`](crate::core::error::TemporalError::VersionNotFound)
///   if version metadata is missing (data inconsistency)
/// - Any error from property reconstruction
fn reconstruct_node_at(
    historical: &HistoricalStorage,
    node_id: NodeId,
    valid_time: Timestamp,
    transaction_time: Timestamp,
) -> Result<Node> {
    // Step 1: Find the version valid at the requested time
    let version_id = historical
        .find_node_version_at_time(node_id, valid_time, transaction_time)
        .ok_or(crate::core::error::TemporalError::NodeNotFoundAtTime {
            node_id,
            valid_time,
            transaction_time,
        })?;

    // Step 2: Get the version metadata (also validates the invariant that
    // find_node_version_at_time only returns existing version IDs)
    let version = historical.node_version_any_tier(version_id).ok_or(
        crate::core::error::TemporalError::VersionNotFound(version_id),
    )?;

    // Step 3: Reconstruct the properties from the version
    let properties = historical.reconstruct_node_properties(version_id)?;

    // Step 4: Build and return the node with the historical data
    Ok(Node::new(node_id, version.label, properties, version_id))
}

/// Iterator for temporal node lookups.
///
/// # Context
/// Reconstructs nodes at a specific point in bi-temporal time by querying
/// historical storage. It transforms a sequence of `NodeId`s into fully
/// populated `Node`s representing their exact state at `(valid_time, transaction_time)`.
///
/// # Details
/// The reconstruction process:
/// 1. Finds the version valid at the requested bi-temporal point.
/// 2. Reconstructs properties from the version using the anchor+delta compression strategy.
/// 3. Returns a `Node` with the historical label and properties.
///
/// This iterator acquires a brief, per-node read lock on `HistoricalStorage`.
/// For bulk queries where lock overhead is a concern, use [`BatchTemporalNodeIterator`] instead.
///
/// # Panics
/// Does not panic. If a node or version is not found, or if property reconstruction fails,
/// it returns an `Err(TemporalError)`.
///
/// # Examples
///
/// ```rust
/// # use std::sync::Arc;
/// # use parking_lot::RwLock;
/// # use aletheiadb::storage::historical::HistoricalStorage;
/// # use aletheiadb::core::id::NodeId;
/// # use aletheiadb::core::temporal::time;
/// # use aletheiadb::query::executor::TemporalNodeIterator;
/// # use aletheiadb::query::executor::ResultIterator;
/// #
/// # let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
/// # let node_id = NodeId::new(1).unwrap();
/// let now = time::now();
/// let node_ids = vec![node_id];
///
/// let mut iter = TemporalNodeIterator::new(
///     node_ids,
///     now, // valid_time
///     now, // transaction_time
///     historical
/// );
///
/// // Iterate over the historical states
/// while let Some(result) = iter.next() {
///     // Handle potential TemporalError if node didn't exist at `now`
///     if let Ok(row) = result {
///         println!("Historical node state: {:?}", row.entity);
///     }
/// }
/// ```
pub struct TemporalNodeIterator {
    node_ids: std::vec::IntoIter<NodeId>,
    valid_time: Timestamp,
    transaction_time: Timestamp,
    historical: Arc<RwLock<HistoricalStorage>>,
}

impl TemporalNodeIterator {
    /// Create a new TemporalNodeIterator.
    pub fn new(
        node_ids: Vec<NodeId>,
        valid_time: Timestamp,
        transaction_time: Timestamp,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Self {
        TemporalNodeIterator {
            node_ids: node_ids.into_iter(),
            valid_time,
            transaction_time,
            historical,
        }
    }
}

impl ResultIterator for TemporalNodeIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.node_ids.next().map(|id| {
            // Acquire read lock on historical storage (per-node)
            // For bulk queries, use BatchTemporalNodeIterator instead
            let historical = self.historical.read();

            // Reconstruct the node at the requested bi-temporal point (Issue #356)
            let node =
                reconstruct_node_at(&historical, id, self.valid_time, self.transaction_time)?;

            Ok(QueryRow::from_entity(EntityResult::Node(node)).at_time(self.valid_time))
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.node_ids.size_hint()
    }
}

/// Batch temporal node iterator for bulk queries.
///
/// # Context
/// An optimized alternative to [`TemporalNodeIterator`] for reconstructing
/// many historical nodes simultaneously. It minimizes lock contention by acquiring
/// a single read lock on `HistoricalStorage`, processing all nodes, and releasing it immediately.
///
/// # Details
/// **Performance**: Use this for bulk queries (>100 nodes) where lock acquisition
/// overhead is significant.
///
/// **Trade-off**: Collects all results eagerly into memory during construction.
/// This requires more upfront memory allocation (O(n)) but avoids per-node lock
/// overhead and allows writer threads to proceed without waiting for the entire
/// iteration to complete.
///
/// # Panics
/// Does not panic. Returns an error during construction if the `HistoricalStorage` lock is poisoned.
///
/// # Examples
///
/// ```rust
/// # use std::sync::Arc;
/// # use parking_lot::RwLock;
/// # use aletheiadb::storage::historical::HistoricalStorage;
/// # use aletheiadb::core::id::NodeId;
/// # use aletheiadb::core::temporal::time;
/// # use aletheiadb::query::executor::BatchTemporalNodeIterator;
/// # use aletheiadb::query::executor::ResultIterator;
/// #
/// # let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
/// # let node_ids = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];
/// let point_in_time = time::now();
///
/// // Lock is acquired, nodes are processed, and lock is released during `new()`
/// let mut batch_iter = BatchTemporalNodeIterator::new(
///     node_ids,
///     point_in_time,
///     point_in_time,
///     historical
/// ).expect("Lock should not be poisoned");
///
/// // Iteration is lock-free and pulls from memory
/// while let Some(Ok(row)) = batch_iter.next() {
///     println!("Bulk historical data: {:?}", row.entity);
/// }
/// ```
pub struct BatchTemporalNodeIterator {
    results: std::vec::IntoIter<Result<QueryRow>>,
}

impl BatchTemporalNodeIterator {
    /// Create a new batch temporal node iterator.
    ///
    /// Initialize an iterator that resolves multiple historical nodes simultaneously.
    ///
    /// # Why?
    /// Unlike the standard `TemporalNodeIterator`, this optimizes lock acquisition
    /// by grabbing the read lock once for the entire batch. This prevents lock contention
    /// on highly active graphs during deep historical traversals.
    ///
    /// Acquires the historical storage lock once, reconstructs all nodes,
    /// then releases the lock and returns the iterator over results.
    ///
    /// # Errors
    /// Returns an error if the historical storage lock is poisoned.
    pub fn new(
        node_ids: Vec<NodeId>,
        valid_time: Timestamp,
        transaction_time: Timestamp,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Result<Self> {
        // Acquire lock once for all nodes
        let guard = historical.read();

        // Reconstruct all nodes while holding the lock
        let results: Vec<Result<QueryRow>> = node_ids
            .into_iter()
            .map(|id| {
                // Reconstruct the node at the requested bi-temporal point (Issue #356)
                let node = reconstruct_node_at(&guard, id, valid_time, transaction_time)?;

                Ok(QueryRow::from_entity(EntityResult::Node(node)).at_time(valid_time))
            })
            .collect();

        // Lock is automatically released here when `guard` goes out of scope

        Ok(BatchTemporalNodeIterator {
            results: results.into_iter(),
        })
    }
}

impl ResultIterator for BatchTemporalNodeIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.results.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.results.size_hint()
    }
}

/// Iterator for temporal node lookups with optional label filtering.
///
/// This iterator addresses the deep nesting issue (#356) by extracting the
/// filtering logic into well-defined helper methods:
///
/// - `get_temporal_version()` - Retrieves a node at a specific point in bi-temporal time
/// - `apply_label_filter()` - Checks if a node matches the optional label filter
/// - `filter_node()` - Orchestrates the filtering logic with maximum 2-3 levels of nesting
///
/// ## Design Rationale
///
/// Instead of deeply nested conditionals (8+ levels), this design:
/// 1. Separates concerns into small, focused methods
/// 2. Keeps each method at 2-3 levels of nesting maximum
/// 3. Makes each component independently testable
/// 4. Improves readability and maintainability
///
/// ## Lock Duration Trade-off
///
/// The `next()` method holds the historical read lock for the entire iteration
/// loop until a matching node is found. This is intentional:
/// - **Advantage**: Avoids lock thrashing (acquiring/releasing on every node)
/// - **Trade-off**: For large result sets with many filtered-out nodes, the lock
///   may be held longer, potentially increasing writer latency
///
/// For bulk queries where this is a concern, consider using `BatchTemporalNodeIterator`
/// which processes all nodes upfront and releases the lock immediately.
///
/// ## Example
///
/// ```ignore
/// let iter = TemporalNodeScanIterator::new(
///     node_ids,
///     valid_time,
///     transaction_time,
///     historical,
///     Some("Person".to_string()), // Optional label filter
/// );
///
/// for result in iter {
///     // Only Person nodes at the specified time point
/// }
/// ```
pub struct TemporalNodeScanIterator {
    node_ids: std::vec::IntoIter<NodeId>,
    valid_time: Timestamp,
    transaction_time: Timestamp,
    historical: Arc<RwLock<HistoricalStorage>>,
    /// Optional label filter - if Some, only nodes with matching label are returned
    label_filter: Option<String>,
    /// Pre-computed interned ID of the label filter for efficient comparison.
    /// Avoids repeated hashmap lookups in apply_label_filter().
    interned_label_filter: Option<crate::core::interning::InternedString>,
    /// When `true`, a candidate that has no version at the requested
    /// bi-temporal point (or whose version metadata is missing) is silently
    /// skipped instead of surfacing an error. This is the correct semantics
    /// for a point-in-time label *scan* (Issues #550/#551): the candidate set
    /// is "every node ever versioned", most of which need not exist at the
    /// queried instant. The per-node lookup path (default `false`) keeps
    /// propagating the error, since there the caller explicitly named the id.
    skip_missing: bool,
}

impl TemporalNodeScanIterator {
    /// Initialize a scanning iterator that searches historical storage.
    ///
    /// # Why?
    /// This provides a fallback mechanism to find nodes in the past when temporal
    /// indexes are either unavailable or explicitly bypassed.
    ///
    /// # Arguments
    ///
    /// * `node_ids` - The node IDs to iterate over
    /// * `valid_time` - The valid time for temporal reconstruction
    /// * `transaction_time` - The transaction time for temporal reconstruction
    /// * `historical` - Reference to historical storage
    /// * `label_filter` - Optional label to filter nodes by
    pub fn new(
        node_ids: Vec<NodeId>,
        valid_time: Timestamp,
        transaction_time: Timestamp,
        historical: Arc<RwLock<HistoricalStorage>>,
        label_filter: Option<String>,
    ) -> Self {
        // Pre-compute the interned label ID once during construction
        // to avoid repeated hashmap lookups during iteration
        let interned_label_filter = label_filter
            .as_ref()
            .and_then(|label| GLOBAL_INTERNER.get_id(label));

        TemporalNodeScanIterator {
            node_ids: node_ids.into_iter(),
            valid_time,
            transaction_time,
            historical,
            label_filter,
            interned_label_filter,
            skip_missing: false,
        }
    }

    /// Enable point-in-time *scan* semantics: candidates absent at the queried
    /// bi-temporal point are skipped rather than raising
    /// [`TemporalError::NodeNotFoundAtTime`](crate::core::error::TemporalError::NodeNotFoundAtTime).
    ///
    /// Used by the Cypher/AQL label-scan `AS OF` path (Issues #550/#551), where
    /// the candidate set is every ever-versioned node and most of them simply
    /// did not exist at the instant being asked about.
    #[must_use]
    pub fn skipping_missing(mut self) -> Self {
        self.skip_missing = true;
        self
    }

    /// Retrieve the temporal version of a node at the configured time point.
    ///
    /// Thin wrapper over the shared [`reconstruct_node_at`] helper (Issue #356),
    /// binding this iterator's configured `(valid_time, transaction_time)`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - No version exists at the specified time point
    /// - Version metadata is missing (data inconsistency)
    /// - Property reconstruction fails
    pub(crate) fn get_temporal_version(
        &self,
        node_id: NodeId,
        guard: &parking_lot::RwLockReadGuard<'_, HistoricalStorage>,
    ) -> Result<Node> {
        reconstruct_node_at(guard, node_id, self.valid_time, self.transaction_time)
    }

    /// Check if a node passes the label filter.
    ///
    /// Returns `true` if:
    /// - No label filter is configured (all nodes pass)
    /// - The node's label matches the filter
    ///
    /// Returns `false` if:
    /// - The node's label doesn't match the filter
    /// - The filter label doesn't exist in the interner (no nodes can match)
    ///
    /// Uses the pre-computed interned label ID for O(1) comparison.
    #[inline]
    pub(crate) fn apply_label_filter(&self, node: &Node) -> bool {
        match (&self.label_filter, self.interned_label_filter) {
            (None, _) => true,        // No filter, all nodes pass
            (Some(_), None) => false, // Filter label doesn't exist, no nodes match
            (Some(_), Some(filter_id)) => filter_id == node.label,
        }
    }

    /// Orchestrate the filtering logic for a single node.
    ///
    /// This method combines temporal reconstruction with label filtering
    /// while maintaining flat control flow (2-3 levels of nesting max).
    ///
    /// # Returns
    ///
    /// - `Some(Ok(QueryRow))` - Node exists at time point and passes label filter
    /// - `Some(Err(...))` - Node lookup failed (error should be propagated)
    /// - `None` - Node exists but doesn't pass label filter (skip to next)
    pub(crate) fn filter_node(
        &self,
        node_id: NodeId,
        guard: &parking_lot::RwLockReadGuard<'_, HistoricalStorage>,
    ) -> Option<Result<QueryRow>> {
        // Step 1: Get the temporal version
        let node = match self.get_temporal_version(node_id, guard) {
            Ok(n) => n,
            Err(e) => return Some(Err(e)),
        };

        // Step 2: Apply label filter
        if !self.apply_label_filter(&node) {
            return None; // Skip this node
        }

        // Step 3: Build and return the query row
        Some(Ok(
            QueryRow::from_entity(EntityResult::Node(node)).at_time(self.valid_time)
        ))
    }
}

impl ResultIterator for TemporalNodeScanIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        // Acquire read lock once for the duration of finding the next valid node
        let guard = self.historical.read();

        loop {
            let node_id = self.node_ids.next()?;

            match self.filter_node(node_id, &guard) {
                // In scan mode, a candidate absent at the queried instant is not
                // an error -- it simply isn't in the result set. Skip it and
                // keep scanning instead of aborting the whole query.
                Some(Err(e)) if self.skip_missing && is_missing_at_time(&e) => continue,
                Some(result) => return Some(result), // Found valid node or error
                None => continue,                    // Label filter didn't match, try next
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let (_lower, upper) = self.node_ids.size_hint();
        // When a label filter is active, this iterator may skip node IDs,
        // so we cannot safely use the underlying lower bound.
        // Upper bound remains valid as we can't return more than remaining IDs.
        if self.label_filter.is_some() {
            (0, upper)
        } else {
            // No label filtering: all remaining node_ids will be yielded
            // (assuming they exist in storage at the requested time point).
            self.node_ids.size_hint()
        }
    }
}

/// Returns `true` for the "this entity has no version at the queried
/// bi-temporal point" family of errors, which a point-in-time *scan*
/// (Issues #550/#551) treats as "not in the result set" rather than a hard
/// failure. A per-node lookup, where the caller explicitly named the id, keeps
/// propagating these as errors.
pub(crate) fn is_missing_at_time(err: &crate::core::error::Error) -> bool {
    use crate::core::error::{Error, TemporalError};
    matches!(
        err,
        Error::Temporal(
            TemporalError::NodeNotFoundAtTime { .. } | TemporalError::VersionNotFound(_)
        )
    )
}

/// Whether an error from `get_node_at_time` means "this node is not visible at
/// the coordinate" (so a temporal traversal should skip it, Issue #3622 F3)
/// rather than a systemic failure. Covers the storage `NodeNotFound` /
/// `VersionNotFound` that `get_node_at_time` raises plus the temporal variants.
fn node_missing_at_time(err: &crate::core::error::Error) -> bool {
    use crate::core::error::{Error, StorageError};
    is_missing_at_time(err)
        || matches!(
            err,
            Error::Storage(StorageError::NodeNotFound(_) | StorageError::VersionNotFound(_))
        )
}

/// Iterator for valid-time range label scans (`BETWEEN ... AND ...`, Issue #552).
///
/// # Semantics
///
/// Given a candidate set of node ids and a valid-time range `[valid_from,
/// valid_to)`, this yields every version of each candidate that is **believed
/// at** the observed `transaction_time` (its transaction interval contains TT
/// -- the same predicate a point-in-time `AS OF` uses) **and** whose valid-time
/// interval *overlaps* the range, optionally filtered by `label`.
///
/// Semantically this is an **as-of-TT snapshot across a valid-time range**: it
/// equals the union, over every valid instant `v` in `[valid_from, valid_to)`,
/// of `AS OF (v, TT)`, deduplicated by version. Earlier valid segments that are
/// no longer believed at TT (superseded by a later transaction-time write, or
/// closed by a retraction) are **excluded**, consistent with `AS OF`, so no
/// stale beliefs and no duplicate rows appear.
///
/// In the current storage model each forward write closes the prior version's
/// transaction interval (transaction-time supersession), so at a fixed TT at
/// most one version per node is believed; a node therefore contributes at most
/// one row -- its believed-at-TT state -- and only when that state's valid
/// interval overlaps the range. (Were the store to retain multiple co-current
/// valid segments, this would naturally emit one row per in-range version.)
/// Because a single node can have several versions overlapping the range, this
/// iterator may emit **multiple rows per node** -- one per overlapping version
/// -- which is the openCypher-ish reading of a `BETWEEN` range query.
///
/// # Eager reconstruction
///
/// Like [`BatchTemporalNodeIterator`], all rows are reconstructed eagerly under
/// a single historical read lock during construction. A range scan is inherently
/// heavier than a point lookup, and eager collection keeps the lock held for a
/// bounded, predictable window instead of across the entire (lazy) drain.
///
/// # Ordering
///
/// At a fixed `transaction_time` at most one version per node is believed (see
/// the type-level note above), so a node contributes at most one row; multiple
/// rows arise only across DISTINCT nodes. Nodes are emitted in the order of the
/// supplied candidate list. The per-node selection is still sorted
/// oldest-`valid_from`-first (ties broken by version id) so that, were the store
/// ever to retain multiple co-current versions, the output would remain
/// deterministic.
///
/// # Fused `WHERE`
///
/// [`with_row_filter`](Self::with_row_filter) evaluates a `WHERE` on each
/// version before its row is stored, so a selective filter does not
/// materialize, store and move every overlapping version only for a
/// downstream [`FilterIterator`] to drop it. The rows kept, and their order,
/// are the ones `FilterIterator` over this scan yields.
pub struct TemporalNodeRangeScanIterator {
    results: std::vec::IntoIter<Result<QueryRow>>,
}

impl TemporalNodeRangeScanIterator {
    /// Build a range-scan iterator, reconstructing all overlapping versions up
    /// front under a single read lock.
    ///
    /// # Arguments
    ///
    /// * `node_ids` - Candidate node ids (typically every ever-versioned node)
    /// * `valid_from` - Inclusive start of the valid-time range
    /// * `valid_to` - Exclusive end of the valid-time range
    /// * `transaction_time` - Transaction time the range is observed at
    /// * `historical` - Historical storage
    /// * `label_filter` - Optional label the versions must match
    pub fn new(
        node_ids: Vec<NodeId>,
        valid_from: Timestamp,
        valid_to: Timestamp,
        transaction_time: Timestamp,
        historical: Arc<RwLock<HistoricalStorage>>,
        label_filter: Option<String>,
    ) -> Self {
        Self::with_row_filter(
            node_ids,
            valid_from,
            valid_to,
            transaction_time,
            historical,
            label_filter,
            None,
        )
    }

    /// [`new`](Self::new), keeping only the rows `filter` keeps.
    ///
    /// Each version's row is tested with
    /// [`FilterIterator::keeps_node_row`] before it is stored, so a rejected
    /// version costs no result-vector slot and no move through a separate
    /// filter stage. The caller must pass a filter whose predicate has no
    /// provenance leaf ([`FilterIterator::reads_history`] is `false`): a
    /// provenance leaf reads historical storage, and this scan already holds
    /// its read lock.
    pub(crate) fn with_row_filter(
        node_ids: Vec<NodeId>,
        valid_from: Timestamp,
        valid_to: Timestamp,
        transaction_time: Timestamp,
        historical: Arc<RwLock<HistoricalStorage>>,
        label_filter: Option<String>,
        filter: Option<&FilterIterator>,
    ) -> Self {
        debug_assert!(filter.is_none_or(|f| !f.reads_history()));
        // An invalid range (end < start) yields nothing rather than erroring:
        // the converter already validated it, but defend anyway.
        let Ok(range) = crate::core::temporal::TimeRange::new(valid_from, valid_to) else {
            return TemporalNodeRangeScanIterator {
                results: Vec::new().into_iter(),
            };
        };

        // Resolve the label filter to its interned id once. If the label was
        // never interned, nothing can match -- yield an empty result.
        let interned_label = label_filter
            .as_ref()
            .and_then(|label| GLOBAL_INTERNER.get_id(label));
        if label_filter.is_some() && interned_label.is_none() {
            return TemporalNodeRangeScanIterator {
                results: Vec::new().into_iter(),
            };
        }

        let guard = historical.read();
        let mut results: Vec<Result<QueryRow>> = Vec::new();

        for node_id in node_ids {
            // The versions believed at `transaction_time` that overlap the
            // range; the label can change from one version to the next.
            let mut selected: Vec<_> = guard
                .node_versions_during(node_id, range, transaction_time)
                .filter(|version| interned_label.is_none_or(|label| version.label == label))
                .map(|version| {
                    (
                        version.temporal.valid_time().start(),
                        version.node_id,
                        version.label,
                        version.id,
                    )
                })
                .collect();

            // Deterministic per-node ordering: oldest valid_from first.
            selected.sort_by(|a, b| a.0.cmp(&b.0).then(a.3.cmp(&b.3)));

            for (valid_from_ts, matched_node_id, matched_label, vid) in selected {
                match guard.reconstruct_node_properties(vid) {
                    Ok(properties) => {
                        let node = Node::new(matched_node_id, matched_label, properties, vid);
                        if filter.is_some_and(|f| !f.keeps_node_row(&node)) {
                            continue;
                        }
                        results
                            .push(Ok(QueryRow::from_entity(EntityResult::Node(node))
                                .at_time(valid_from_ts)));
                    }
                    Err(e) => results.push(Err(e)),
                }
            }
        }

        drop(guard);

        TemporalNodeRangeScanIterator {
            results: results.into_iter(),
        }
    }
}

impl ResultIterator for TemporalNodeRangeScanIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.results.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.results.size_hint()
    }
}

/// Iterator for graph traversal using BFS.
///
/// # One row per edge for a single hop
///
/// A single fixed-length hop (`min == max == 1`) gives one row per matching
/// edge, as in openCypher. Parallel edges to one target give one row each, and
/// a self-loop gives one row, also for [`Direction::Both`]. What the query
/// reads (an edge property, a count, only the target) does not change the row
/// count (Issue #4100).
///
/// The hops of one pattern do not cross the same edge twice: a hop skips the
/// edges that the earlier single hops of its row crossed. The edges inside a
/// variable-length hop are not recorded, because that hop keeps only one of
/// the paths to each node.
///
/// # Variable-length depth-range semantics (`*min..max`)
///
/// For any other depth range this iterator binds each **distinct** reachable
/// target node **once**, at its **shortest** hop-distance from the anchor, and
/// emits it iff `min <= shortestDepth <= max`. Because the per-input `visited`
/// set is populated when a node is first enqueued (its shortest BFS depth), a
/// node whose shortest path is shorter than `min` is marked visited early and is
/// **not** re-emitted at a longer, in-range depth; likewise an anchor reachable
/// again only via an in-range cycle is not re-bound.
///
/// This is **node-distinct / shortest-path reachability**, a deliberate v1
/// simplification of openCypher's trail (path-enumeration) semantics. Under full
/// trail semantics `MATCH (a)-[*2..2]->(b)` over `a->x, a->y, x->y` would also
/// bind `y` via `a->x->y`; here `y`'s shortest depth is 1, so it is excluded.
/// Full trail semantics is a tracked follow-up (it requires per-path state and
/// carries cross-lane perf/regression risk in this shared engine).
///
/// # Deduplication Semantics
///
/// The `visited` set is cleared for each new input node. This means:
/// - Each input node gets independent traversal results
/// - If multiple input nodes can reach the same target, it appears multiple times
/// - This is intentional for path-based semantics (e.g., "all friends of each person")
///
/// For global deduplication across all inputs, wrap the output in a `DistinctIterator`.
///
/// # Example
///
/// ```text
/// Input: [A, B]
/// Graph: A → C, B → C
///
/// Output: [C (from A), C (from B)]  // C appears twice
/// ```
///
/// One step of a traversal path stored in [`TraversalIterator`]'s path arena
/// (Issue #3794).
///
/// A frontier entry's path is the chain from its head step back through
/// `parent` links to the start node. This replaces the previous
/// per-enqueue `Vec<EntityId>` clone of the whole accumulated path (an
/// O(depth) copy per traversed edge) with two amortized-O(1) pushes; the
/// full path is reconstructed only for rows that are actually emitted.
#[derive(Clone)]
struct PathLink {
    parent: Option<usize>,
    entity: EntityId,
}

/// The path steps of one traversal, linked from each step to its parent.
#[derive(Default)]
struct PathArena(Vec<PathLink>);

impl PathArena {
    /// Push one step, returning its index (Issue #3794).
    ///
    /// Amortized O(1): the arena grows geometrically, so enqueueing an edge
    /// costs two pushes instead of cloning the whole accumulated path.
    fn push(&mut self, parent: Option<usize>, entity: EntityId) -> usize {
        let idx = self.0.len();
        self.0.push(PathLink { parent, entity });
        idx
    }

    /// Reconstruct the full path of an emitted row by walking the chain from
    /// `head` back to the start node (Issue #3794). `capacity` pre-sizes it.
    ///
    /// Only rows that are actually yielded pay this O(depth) walk; frontier
    /// entries that exist purely for further expansion never materialize.
    fn materialize(&self, head: usize, capacity: usize) -> Vec<EntityId> {
        let mut path = Vec::with_capacity(capacity);
        let mut next = Some(head);
        while let Some(idx) = next {
            let step = &self.0[idx];
            path.push(step.entity.clone());
            next = step.parent;
        }
        path.reverse();
        path
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

/// A BFS frontier entry: the node to visit, the head of its path chain in
/// the arena, and its depth.
struct FrontierEntry {
    node: NodeId,
    path_head: usize,
    depth: usize,
}
pub struct TraversalIterator {
    input: Box<dyn ResultIterator>,
    direction: Direction,
    /// Edge labels to follow: an edge with any of them matches. Empty means
    /// every edge. No label is listed twice (see [`Self::new`]).
    labels: Vec<String>,
    /// Minimum depth (inclusive) at which a reached node is emitted. A node is
    /// bound iff `min_depth <= shortestDepth <= depth` (node-distinct /
    /// shortest-path reachability; see the struct-level docs).
    min_depth: usize,
    /// Maximum depth (inclusive); BFS expansion stops beyond this depth.
    depth: usize,
    current: Arc<CurrentStorage>,
    historical: Arc<RwLock<HistoricalStorage>>,
    /// Optional temporal context (valid_time, transaction_time) for edge filtering.
    /// When present, only edges that existed at the specified point in time are traversed.
    temporal_context: Option<(Timestamp, Timestamp)>,
    /// When `true`, each emitted row carries the immediately-traversed edge
    /// (reconstructed at `temporal_context`, or current-state) on its
    /// [`QueryRow::edge`] side channel, for edge-property `WHERE` / `ORDER BY`
    /// (Issue #3622). Set by the executor only when the physical plan references
    /// an edge variable (a `Predicate::EdgeScoped` / `SortKey::EdgeProperty`),
    /// so the overwhelming common case pays zero extra edge fetches. It does not
    /// change which rows the traversal emits.
    bind_edge: bool,
    /// Whether emitted rows record the edge they crossed, for the later hops
    /// of the pattern ([`QueryRow::crossed`]). The executor sets it only when
    /// the plan has more than one hop.
    record_crossed: bool,
    /// The edges that the earlier hops crossed to reach the current input row.
    crossed: Option<Arc<CrossedEdge>>,
    /// Whether emitted rows carry their path (`QueryRow::path`). Defaults
    /// on. The executor turns it off when no reader in the plan sees the
    /// path, so a row does not allocate a path that is then dropped.
    emit_paths: bool,
    /// Optional namespace scope (Issue #3349, PR2). When set, the traversal never
    /// crosses an edge whose namespace ∉ scope, nor enqueues a target node whose
    /// namespace ∉ scope — so an out-of-scope node is never reached, emitted, or
    /// used as a bridge. `None` ⇒ prior namespace-agnostic behavior.
    scope: Option<Arc<NamespaceScope>>,
    /// The attached scope resolved to interned ids **once** at execute start and
    /// threaded in (Issue #3349, PR2), so the current-state boundary check is a
    /// per-edge integer-hash membership probe (a single integer compare for a
    /// single-namespace scope) rather than a per-edge string hash.
    /// [`ResolvedScope::All`] (or no attached scope) is a no-op boundary.
    resolved_scope: ResolvedScope,
    // BFS state - reset for each input node (see doc comment above)
    frontier: VecDeque<FrontierEntry>,
    /// Path arena (Issue #3794): BFS paths are built here as parent-linked
    /// steps instead of one eagerly-materialized `Vec<EntityId>` per
    /// frontier entry. Enqueueing an edge pushes two steps (amortized O(1),
    /// no per-edge allocation); the full path is reconstructed only for
    /// rows that are actually emitted. Cleared per input node alongside
    /// `visited`.
    path_arena: PathArena,
    // `NodeId` is an internal sequential id, not untrusted input -- see
    // `IdHashBuilder`'s docs. This set is rebuilt/cleared once per traversed
    // start node and probed once per candidate neighbor, so it is on the hot
    // path of every `MATCH ... -[...]-> ...` traversal.
    visited: HashSet<NodeId, crate::core::hasher::IdHashBuilder>,
    /// Scratch buffer for one hop's `(neighbor, edge)` pairs, reused across
    /// every expanded node of every input row. A fresh `Vec` per expansion
    /// grew 0 -> 4 -> 8 through the allocator on each call; this one keeps
    /// its capacity, so an expansion allocates only when a node has more
    /// neighbors than any node expanded before it.
    neighbor_buf: Vec<(NodeId, EdgeId)>,
    /// The saved `MATCH` variables of the current input row. Each row reached
    /// from it carries them (Issue #4001). `None` when the plan saves none.
    saved_variables: Option<Vec<(String, EntityResult)>>,
    input_exhausted: bool,
}

impl TraversalIterator {
    /// Initialize a Breadth-First Search (BFS) graph traversal iterator.
    ///
    /// # Why?
    /// This is the core engine for `MATCH (a)-[*]->(b)` operations. It manages
    /// a frontier of visited nodes to prevent infinite loops in cyclic graphs,
    /// and conditionally queries the historical storage if a temporal context is present.
    ///
    /// An edge is followed if it has any label in `labels`, or if `labels` is
    /// empty. A repeated label counts once.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        input: Box<dyn ResultIterator>,
        direction: Direction,
        mut labels: Vec<String>,
        min_depth: usize,
        depth: usize,
        current: Arc<CurrentStorage>,
        historical: Arc<RwLock<HistoricalStorage>>,
        temporal_context: Option<(Timestamp, Timestamp)>,
    ) -> Self {
        labels.sort_unstable();
        labels.dedup();
        TraversalIterator {
            input,
            direction,
            labels,
            min_depth,
            depth,
            current,
            historical,
            temporal_context,
            bind_edge: false,
            record_crossed: false,
            crossed: None,
            emit_paths: true,
            scope: None,
            resolved_scope: ResolvedScope::All,
            frontier: VecDeque::new(),
            path_arena: PathArena::default(),
            visited: HashSet::default(),
            neighbor_buf: Vec::new(),
            saved_variables: None,
            input_exhausted: false,
        }
    }

    /// Attach a namespace scope (Issue #3349, PR2) so the traversal honors the
    /// scope boundary: an edge whose namespace ∉ scope is never crossed, and a
    /// target node whose namespace ∉ scope is never enqueued (so it is neither
    /// emitted nor used to bridge deeper). [`NamespaceScope::All`] is a no-op.
    #[must_use]
    pub fn with_namespace_scope(
        mut self,
        scope: Arc<NamespaceScope>,
        resolved: ResolvedScope,
    ) -> Self {
        // The scope was already resolved to interned ids once at execute start
        // (Issue #3349, PR2 hoist); we only store the pre-resolved handle here so
        // the current-state boundary check avoids per-edge string hashing (and,
        // for a single-namespace scope, is a single integer compare).
        self.resolved_scope = resolved;
        self.scope = Some(scope);
        self
    }

    /// Whether crossing to `target` over `edge_id` is permitted by the namespace
    /// scope boundary (Issue #3349, PR2). Returns `true` when no restricting
    /// scope is attached (fetching nothing). When a scope is attached, the edge
    /// and target are reconstructed at the query coordinate and both their
    /// (immutable) namespaces must be in scope.
    fn boundary_allows(&self, edge_id: EdgeId, target: NodeId) -> bool {
        let Some(scope) = &self.scope else {
            return true;
        };
        if matches!(scope.as_ref(), NamespaceScope::All) {
            return true;
        }
        // Fast path (current-state traversal): namespace is immutable, so the
        // O(1) membership index is authoritative — no full edge/node
        // reconstruction. Two interned-id hash probes per edge (the scope was
        // resolved to ids once in `with_namespace_scope`).
        if self.temporal_context.is_none() {
            return scope_contains_current_edge(&self.current, edge_id, &self.resolved_scope)
                && scope_contains_current_node(&self.current, target, &self.resolved_scope);
        }
        // Temporal traversal: reconstruct the edge and target AS-OF the
        // coordinate so a since-deleted-but-then-valid edge is judged by its
        // historical state (the membership index only reflects current state).
        match self.reconstruct_bound_edge(edge_id) {
            Ok(edge) if scope.contains(&edge.namespace()) => {}
            _ => return false,
        }
        matches!(self.fetch_target_node(target), Ok(Some(node)) if scope.contains(&node.namespace()))
    }

    /// Enable attaching the immediately-traversed edge (reconstructed at the
    /// query's bi-temporal coordinate) to each emitted row's
    /// [`QueryRow::edge`] channel, for edge-property `WHERE` / `ORDER BY`
    /// (Issue #3622). Defaults off, so ordinary traversals do no extra edge
    /// work. Set by the executor only when the plan references an edge variable.
    #[must_use]
    pub fn bind_edges(mut self, enabled: bool) -> Self {
        self.bind_edge = enabled;
        self
    }

    /// Set whether emitted rows record the edge they crossed, so that a later
    /// hop of the pattern does not cross it again (Issue #4100). Defaults off:
    /// a pattern with one hop has no later hop.
    #[must_use]
    pub(crate) fn record_crossed(mut self, enabled: bool) -> Self {
        self.record_crossed = enabled;
        self
    }

    /// Whether this is a single fixed-length hop, which emits one row per edge
    /// (see the struct-level docs).
    fn is_single_hop(&self) -> bool {
        self.min_depth == 1 && self.depth == 1
    }

    /// Set whether emitted rows carry their path in [`QueryRow::path`].
    /// Defaults on. With it off, a row's path is `None`, unless the
    /// traversal binds edges ([`Self::bind_edges`]), which reads the path.
    #[must_use]
    pub fn emit_paths(mut self, enabled: bool) -> Self {
        self.emit_paths = enabled;
        self
    }

    /// Reconstruct the full edge `edge_id` as it exists at the traversal's
    /// bi-temporal coordinate (or current state when none), for the
    /// [`QueryRow::edge`] side channel (Issue #3622).
    fn reconstruct_bound_edge(
        &self,
        edge_id: crate::core::EdgeId,
    ) -> Result<crate::core::graph::Edge> {
        match self.temporal_context {
            Some((valid_time, tx_time)) => self
                .historical
                .read()
                .get_edge_at_time(edge_id, valid_time, tx_time),
            None => self.current.get_edge(edge_id),
        }
    }

    /// Fetch the traversal target node, reconstructed at the query's bi-temporal
    /// coordinate under a temporal context (Issue #3622 F3), or current state
    /// otherwise. `Ok(None)` means the node is not valid/visible at the
    /// coordinate, or is deleted and left an orphaned edge (Issue #4263), and
    /// the row must be skipped (openCypher #3225); other errors propagate.
    fn fetch_target_node(&self, node_id: NodeId) -> Result<Option<Node>> {
        match self.temporal_context {
            Some((valid_time, tx_time)) => {
                match self
                    .historical
                    .read()
                    .get_node_at_time(node_id, valid_time, tx_time)
                {
                    Ok(node) => Ok(Some(node)),
                    Err(e) if node_missing_at_time(&e) => Ok(None),
                    Err(e) => Err(e),
                }
            }
            None => existing_node(self.current.get_node(node_id)),
        }
    }

    /// Whether `node_id` exists at the traversal's coordinate, without a read
    /// of its properties. The edges of a node that does not exist lead nowhere.
    fn node_exists(&self, node_id: NodeId) -> bool {
        match self.temporal_context {
            Some((valid_time, tx_time)) => self
                .historical
                .read()
                .find_node_version_at_time(node_id, valid_time, tx_time)
                .is_some(),
            None => self.current.contains_node(node_id.as_u64()),
        }
    }

    /// The edges a row at arena step `head` crossed: the earlier hops' edges,
    /// and this hop's edge when it is a single hop. `None` when no later hop
    /// reads them.
    fn crossed_by(&self, head: usize) -> Option<Arc<CrossedEdge>> {
        if !self.record_crossed {
            return None;
        }
        let last_edge = self.path_arena.0[head]
            .parent
            .map(|step| &self.path_arena.0[step].entity);
        match last_edge {
            Some(EntityId::Edge(edge)) if self.is_single_hop() => Some(Arc::new(CrossedEdge {
                edge: *edge,
                earlier: self.crossed.clone(),
            })),
            _ => self.crossed.clone(),
        }
    }

    /// Append the `(neighbor, edge)` pairs of one hop from `node_id` to `out`.
    ///
    /// A current-state traversal uses the current adjacency. A temporal
    /// traversal uses [`Self::temporal_neighbors`] (Issue #3964). The caller
    /// passes a reused buffer, so a hop allocates nothing once that buffer
    /// has grown to the largest degree seen.
    fn get_neighbors(&self, node_id: NodeId, out: &mut Vec<(NodeId, EdgeId)>) {
        match self.temporal_context {
            None => self.current_neighbors(node_id, out),
            Some((valid_time, tx_time)) => {
                self.temporal_neighbors(node_id, valid_time, tx_time, out);
            }
        }
    }

    /// Append one hop from `node_id` at `(valid_time, tx_time)` to `out`
    /// (Issue #3964).
    ///
    /// The candidates are the edges in the temporal adjacency index and the
    /// edges in the current adjacency. The index finds an edge that was deleted
    /// after the coordinate. The current adjacency finds an edge that has no
    /// index entry (no index, or a full node). Both sources filter on the labels.
    /// The edge version that is visible at the coordinate gives the endpoints.
    /// In each direction, edges come in ascending id order.
    fn temporal_neighbors(
        &self,
        node_id: NodeId,
        valid_time: Timestamp,
        tx_time: Timestamp,
        out: &mut Vec<(NodeId, EdgeId)>,
    ) {
        // A label that is not interned matches no edge.
        let labels = || {
            self.labels
                .iter()
                .filter_map(|label| Some((label.as_str(), GLOBAL_INTERNER.get_id(label)?)))
        };
        // One read lock for all edges of this hop.
        let historical = self.historical.read();
        // `outgoing` tells which endpoint of the edge is `node_id`.
        let hop = |edge_id: EdgeId, outgoing: bool| -> Option<(NodeId, EdgeId)> {
            let version_id = historical.find_edge_version_at_time(edge_id, valid_time, tx_time)?;
            let version = historical.edge_version_any_tier(version_id)?;
            let far = if outgoing {
                version.target
            } else {
                version.source
            };
            Some((far, edge_id))
        };
        if matches!(self.direction, Direction::Outgoing | Direction::Both) {
            let mut ids = Vec::new();
            if self.labels.is_empty() {
                ids = historical.get_outgoing_edges_at_time(node_id, valid_time, tx_time);
                ids.extend(self.current.get_outgoing_edges_iter(node_id));
            }
            for (name, id) in labels() {
                ids.extend(
                    historical
                        .get_outgoing_edges_with_label_at_time(node_id, id, valid_time, tx_time),
                );
                ids.extend(
                    self.current
                        .get_outgoing_edges_with_label_iter(node_id, name),
                );
            }
            ids.sort_unstable();
            ids.dedup();
            out.extend(ids.into_iter().filter_map(|id| hop(id, true)));
        }
        if matches!(self.direction, Direction::Incoming | Direction::Both) {
            let mut ids = Vec::new();
            if self.labels.is_empty() {
                ids = historical.get_incoming_edges_at_time(node_id, valid_time, tx_time);
                ids.extend(self.current.get_incoming_edges_iter(node_id));
            }
            for (name, id) in labels() {
                ids.extend(
                    historical
                        .get_incoming_edges_with_label_at_time(node_id, id, valid_time, tx_time),
                );
                ids.extend(
                    self.current
                        .get_incoming_edges_with_label_iter(node_id, name),
                );
            }
            ids.sort_unstable();
            ids.dedup();
            out.extend(
                ids.into_iter()
                    .filter_map(|id| hop(id, false))
                    .filter(|&(far, _)| !self.is_second_view_of_loop(node_id, far)),
            );
        }
    }

    /// Whether an incoming edge from `source` is a self-loop on `node_id` that
    /// the outgoing half of a [`Direction::Both`] hop already gave.
    fn is_second_view_of_loop(&self, node_id: NodeId, source: NodeId) -> bool {
        self.direction == Direction::Both && source == node_id
    }

    /// Append one hop from `node_id` from the current adjacency (fast path)
    /// to `out`. Outgoing edges come before incoming ones for
    /// [`Direction::Both`].
    fn current_neighbors(&self, node_id: NodeId, out: &mut Vec<(NodeId, EdgeId)>) {
        let current = &self.current;
        // Zero-copy: only the far endpoint's NodeId is read, not the full Edge
        // (Issue #190). Iterators avoid an intermediate Vec (Issue #187).
        let outgoing = |edge_id| current.get_edge_target(edge_id).ok().map(|t| (t, edge_id));
        let incoming = |edge_id| {
            let source = current.get_edge_source(edge_id).ok()?;
            (!self.is_second_view_of_loop(node_id, source)).then_some((source, edge_id))
        };
        if matches!(self.direction, Direction::Outgoing | Direction::Both) {
            if self.labels.is_empty() {
                out.extend(
                    current
                        .get_outgoing_edges_iter(node_id)
                        .filter_map(outgoing),
                );
            }
            for label in &self.labels {
                out.extend(
                    current
                        .get_outgoing_edges_with_label_iter(node_id, label)
                        .filter_map(outgoing),
                );
            }
        }
        if matches!(self.direction, Direction::Incoming | Direction::Both) {
            if self.labels.is_empty() {
                out.extend(
                    current
                        .get_incoming_edges_iter(node_id)
                        .filter_map(incoming),
                );
            }
            for label in &self.labels {
                out.extend(
                    current
                        .get_incoming_edges_with_label_iter(node_id, label)
                        .filter_map(incoming),
                );
            }
        }
    }
}

impl ResultIterator for TraversalIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        loop {
            // Process current frontier
            if let Some(entry) = self.frontier.pop_front() {
                let FrontierEntry {
                    node: node_id,
                    path_head,
                    depth: current_depth,
                } = entry;
                // Expansion and yielding are INDEPENDENT so a range like `*1..3`
                // both emits intermediate-depth nodes AND keeps exploring to the
                // maximum depth. First expand (if we have not reached the max
                // depth), enqueuing unvisited neighbors one hop deeper.
                if current_depth < self.depth {
                    // Borrow the scratch buffer out of `self` for the loop
                    // (the loop body needs `&mut self`), then hand it back
                    // with its capacity for the next expansion.
                    let mut neighbors = std::mem::take(&mut self.neighbor_buf);
                    neighbors.clear();
                    // No hop goes through a node that does not exist (Issue
                    // #4263). The input row proves that the start node does.
                    if current_depth == 0 || self.node_exists(node_id) {
                        self.get_neighbors(node_id, &mut neighbors);
                    }
                    let single_hop = self.is_single_hop();
                    for &(target, edge_id) in &neighbors {
                        // Namespace scope boundary (Issue #3349, PR2): skip this
                        // edge entirely when the edge's or the target's namespace
                        // is out of scope, so an out-of-scope node is never
                        // enqueued (never emitted, never a bridge). Skipping
                        // *before* `visited.insert` means the same target can
                        // still be reached over a different, in-scope edge.
                        if !self.boundary_allows(edge_id, target) {
                            continue;
                        }
                        // Relationship uniqueness (Issue #4100): an earlier
                        // hop of this pattern crossed this edge.
                        if CrossedEdge::contains(self.crossed.as_ref(), edge_id) {
                            continue;
                        }
                        // Node-distinct / shortest-path reachability: a node is
                        // enqueued (and thus later emitted) once, at its shortest
                        // BFS depth. This also makes cyclic graphs terminate. It
                        // is a v1 simplification of openCypher trail semantics --
                        // a target whose shortest path is below `min_depth` is
                        // marked visited here and never re-emitted deeper (see the
                        // struct-level docs).
                        //
                        // A single hop is relationship-distinct instead: one
                        // row per edge (Issue #4100). It never re-expands, so
                        // it needs no `visited` set to terminate.
                        let enqueue = single_hop || self.visited.insert(target);
                        if enqueue {
                            // Issue #3794: push two arena steps instead of
                            // cloning the whole path into a fresh Vec per
                            // enqueued edge (O(depth) copy per edge).
                            let edge_step = self
                                .path_arena
                                .push(Some(path_head), EntityId::Edge(edge_id));
                            let node_step = self
                                .path_arena
                                .push(Some(edge_step), EntityId::Node(target));
                            self.frontier.push_back(FrontierEntry {
                                node: target,
                                path_head: node_step,
                                depth: current_depth + 1,
                            });
                        }
                    }
                    self.neighbor_buf = neighbors;
                }

                // Then, if this node's depth falls within [min_depth, depth],
                // yield it. The start node is at depth 0, so only a minimum of
                // 0 (`*0..n`) yields it.
                if current_depth >= self.min_depth && current_depth <= self.depth {
                    // Reconstruct the target node at the query's bi-temporal
                    // coordinate (Issue #3622 F3): under a temporal context the
                    // node is read AS-OF the coordinate, symmetric with the
                    // reconstructed edge -- so an edge predicate and a node
                    // predicate in one WHERE see mutually consistent state. A
                    // node not valid at the coordinate is excluded (openCypher
                    // #3225: a node no longer valid there does not continue the
                    // traversal). A deleted node that kept its edges is
                    // excluded in the same way (Issue #4263).
                    let node = match self.fetch_target_node(node_id) {
                        Ok(Some(node)) => node,
                        Ok(None) => continue,
                        Err(e) => return Some(Err(e)),
                    };
                    // Issue #3794: the path is reconstructed from the arena
                    // only for rows that are actually emitted, and only when
                    // a reader sees it (the bound-edge lookup below reads it).
                    let mut row = if self.emit_paths || self.bind_edge {
                        let path = self
                            .path_arena
                            // A path is [Node(start), (Edge, Node) * depth].
                            .materialize(path_head, 2 * self.depth + 1);
                        QueryRow::with_path(EntityResult::Node(node), path)
                    } else {
                        QueryRow::from_entity(EntityResult::Node(node))
                    };
                    // Edge-property WHERE / ORDER BY (Issue #3622): attach the
                    // immediately-traversed edge (the last edge in the path),
                    // reconstructed at the query coordinate. Only when the plan
                    // referenced an edge variable.
                    if self.bind_edge
                        && let Some(edge_id) = last_edge_in_path(&row.path)
                    {
                        match self.reconstruct_bound_edge(edge_id) {
                            Ok(edge) => row = row.with_edge_binding(edge),
                            Err(e) => return Some(Err(e)),
                        }
                    }
                    row.bindings.clone_from(&self.saved_variables);
                    row.crossed = self.crossed_by(path_head);
                    return Some(Ok(row));
                }
                continue;
            }

            // Frontier exhausted, get next from input
            if self.input_exhausted {
                return None;
            }

            match self.input.next() {
                Some(Ok(row)) => {
                    if let Some(node_id) = row.entity.node_id() {
                        self.visited.clear();
                        self.path_arena.clear();
                        self.saved_variables = row.bindings;
                        self.crossed = row.crossed;
                        self.visited.insert(node_id);
                        let head = self.path_arena.push(None, EntityId::Node(node_id));
                        self.frontier.push_back(FrontierEntry {
                            node: node_id,
                            path_head: head,
                            depth: 0,
                        });
                    }
                }
                Some(Err(e)) => return Some(Err(e)),
                None => {
                    self.input_exhausted = true;
                    // Process any remaining frontier
                    if self.frontier.is_empty() {
                        return None;
                    }
                }
            }
        }
    }
}

/// Whether the current edge `edge_id` is inside the **pre-resolved** scope
/// `resolved` (Issue #3349, PR2), via O(1) interned-id membership probes.
/// [`ResolvedScope::All`] matches everything. The scope is resolved to ids once
/// at execute start (per query) and threaded down, so this per-edge check does
/// no string hashing — and, for a single-namespace scope, is a single integer
/// compare with no set scan.
fn scope_contains_current_edge(
    current: &CurrentStorage,
    edge_id: EdgeId,
    resolved: &ResolvedScope,
) -> bool {
    resolved.contains_by(|id| current.edge_in_namespace_id(edge_id, id))
}

/// Whether the current node `node_id` is inside the pre-resolved scope
/// `resolved` (Issue #3349, PR2). See [`scope_contains_current_edge`].
fn scope_contains_current_node(
    current: &CurrentStorage,
    node_id: NodeId,
    resolved: &ResolvedScope,
) -> bool {
    resolved.contains_by(|id| current.node_in_namespace_id(node_id, id))
}

/// Namespace-scope entity filter (Issue #3349, PR2).
///
/// Drops rows whose primary entity's (immutable) namespace ∉ scope, so a scoped
/// [`QueryBuilder`](crate::query::QueryBuilder) query returns only in-scope
/// entities. It wraps the **source leaves** that produce entities (scans, id
/// lookups, property/vector sources), so every downstream operator — LIMIT/SKIP,
/// ORDER BY, DISTINCT, aggregation, COUNT — already sees only in-scope rows. The
/// traversal *boundary* (never bridging through an out-of-scope node) is enforced
/// separately in [`TraversalIterator`], so this filter only has to reject
/// out-of-scope terminal entities.
///
/// Rows that carry no single scoped entity — a null binding, or an aggregation /
/// multi-variable computed row — pass through unchanged (namespace scoping of
/// aggregates is out of PR2 scope). An id-only entity is resolved against
/// current storage to read its namespace; if it can no longer be loaded it is
/// dropped (indistinguishable, to a scoped caller, from out-of-scope).
pub struct ScopeFilterIterator {
    input: Box<dyn ResultIterator>,
    scope: Arc<NamespaceScope>,
    current: Arc<CurrentStorage>,
    /// The scope resolved to interned ids **once** at execute start and threaded
    /// in (Issue #3349, PR2 hoist), so the id-only branches probe by integer id
    /// without per-row string hashing — a single integer compare for a
    /// single-namespace scope. [`ResolvedScope::All`] is a no-op filter.
    resolved: ResolvedScope,
}

impl ScopeFilterIterator {
    /// Wrap `input`, keeping only rows whose entity is in `scope`. `resolved` is
    /// the scope pre-resolved to interned ids once at execute start (Issue #3349,
    /// PR2 hoist) and shared into every source-leaf filter.
    #[must_use]
    pub fn new(
        input: Box<dyn ResultIterator>,
        scope: Arc<NamespaceScope>,
        resolved: ResolvedScope,
        current: Arc<CurrentStorage>,
    ) -> Self {
        ScopeFilterIterator {
            input,
            scope,
            current,
            resolved,
        }
    }

    /// Whether `row`'s entity is visible under the scope.
    ///
    /// Full `Node`/`Edge` rows carry their own (immutable) namespace, read
    /// directly — this is temporally correct because every mainline source
    /// (current *and* point-in-time: `TemporalNode*`/`VectorResult` iterators)
    /// emits a fully reconstructed entity, and a reconstructed entity carries
    /// exactly the namespace it held at that coordinate.
    ///
    /// The id-only (`NodeId`/`EdgeId`) branches resolve membership via the O(1)
    /// current-state membership index (no whole-entity clone; Issue #3349 B2).
    /// This is a **current-state** probe: it would wrongly drop a since-deleted
    /// id-only row under an `AS OF` read. That is safe because no mainline source
    /// emits an id-only row in a temporal context — every temporal source emits a
    /// full reconstructed `Node`/`Edge`, which is handled by the branches above
    /// (Issue #3349 A5). If a future id-only temporal source is added, resolve it
    /// via the historical path here instead.
    fn row_in_scope(&self, row: &QueryRow) -> bool {
        match &row.entity {
            EntityResult::Node(node) => self.scope.contains(&node.namespace()),
            EntityResult::Edge(edge) => self.scope.contains(&edge.namespace()),
            EntityResult::NodeId(id) => {
                scope_contains_current_node(&self.current, *id, &self.resolved)
            }
            EntityResult::EdgeId(id) => {
                scope_contains_current_edge(&self.current, *id, &self.resolved)
            }
            // A null binding or a computed (aggregate / multi-variable) row has
            // no single scoped entity — pass it through unchanged.
            EntityResult::Null => true,
        }
    }
}

impl ResultIterator for ScopeFilterIterator {
    fn in_sort_order(&self) -> bool {
        self.input.in_sort_order()
    }

    fn next(&mut self) -> Option<Result<QueryRow>> {
        loop {
            match self.input.next()? {
                Ok(row) => {
                    if self.row_in_scope(&row) {
                        return Some(Ok(row));
                    }
                    // otherwise skip and pull the next row
                }
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

/// Iterator for filtering results.
///
/// # Example
///
/// ```rust
/// use aletheiadb::query::executor::{FilterIterator, NodeScanIterator};
/// use aletheiadb::query::ir::Predicate;
/// use std::sync::Arc;
///
/// let current = Arc::new(aletheiadb::storage::CurrentStorage::new());
/// let input = Box::new(NodeScanIterator::new(Some("Person".to_string()), current));
/// let predicate = Predicate::eq("name", "Alice");
/// let filter_iter = FilterIterator::new(input, predicate);
///
/// // Iterate results
/// // for row in filter_iter { ... }
/// ```
///
/// Iterator that applies a predicate filter.
///
/// Pulls rows from the input and yields only those matching the predicate.
pub struct FilterIterator {
    input: Box<dyn ResultIterator>,
    predicate: Predicate,
    /// Historical storage, needed only to resolve a row entity's write-time
    /// provenance for [`Predicate::Provenance`] leaves (Issue #3354a). `None`
    /// when the predicate carries no provenance leaf (the overwhelming common
    /// case), so a plain property filter never touches historical storage.
    historical: Option<Arc<RwLock<HistoricalStorage>>>,
    /// Cached: does the predicate tree contain any provenance leaf? Computed
    /// once so `next()` avoids resolving provenance for property-only filters.
    needs_provenance: bool,
    /// When `true`, property leaves are evaluated against an EDGE row's own
    /// properties (real edge-property `WHERE`, Issue #3622) instead of the
    /// single-entity pass-through. Set only by the executor when the filter's
    /// input subtree is rooted at an `EdgeScan` (the SQL `FROM edges` lane),
    /// where every bare property leaf unambiguously refers to the edge. Defaults
    /// to `false`, preserving the AQL/Cypher pass-through semantics pinned by
    /// `edge_non_provenance_leaf_is_pass_through`.
    edge_mode: bool,
    /// The predicate's property keys, resolved against the global interner
    /// once at construction. See [`ResolvedKeys`].
    keys: ResolvedKeys,
    /// The query deadline, polled on each input row: a filter that keeps
    /// nothing never returns to the result guard. `None` = no deadline.
    deadline: Option<DeadlinePoll>,
}

/// Property keys of a [`Predicate`] tree, resolved to interned ids once per
/// [`FilterIterator`] instead of once per row. The Cypher multi-pattern
/// evaluator (`crate::cypher::multi_pattern`) uses it the same way for the
/// keys its `WHERE`, `RETURN` and `ORDER BY` read.
///
/// [`PropertyMap::get`] turns its `&str` key into an interned id through the
/// global interner's `DashMap<Arc<str>, _>`: a SipHash of the key, a shard
/// read lock, and a probe, on every row a filter evaluates. A predicate has a
/// handful of keys, so a short linear scan with a string compare replaces
/// that lookup.
///
/// An interned id never changes for its string, so a resolved entry stays
/// valid for the life of the filter. A key that was not interned at
/// construction is left out, and [`get`](Self::get) falls back to
/// [`PropertyMap::get`]: if a concurrent write interns it later, rows that
/// carry it still match, exactly as before.
#[derive(Debug, Default)]
pub(crate) struct ResolvedKeys(Vec<(Box<str>, PropertyKey)>);

impl ResolvedKeys {
    /// Upper bound on cached keys. Past it, the linear scan would cost more
    /// than the interner lookup it replaces; the remaining keys fall back.
    const MAX_KEYS: usize = 8;

    fn new(predicate: &Predicate) -> Self {
        let mut keys = ResolvedKeys(Vec::new());
        keys.collect(predicate);
        keys
    }

    fn collect(&mut self, predicate: &Predicate) {
        match predicate {
            Predicate::Eq { key, .. }
            | Predicate::Ne { key, .. }
            | Predicate::Gt { key, .. }
            | Predicate::Lt { key, .. }
            | Predicate::Gte { key, .. }
            | Predicate::Lte { key, .. }
            | Predicate::Contains { key, .. }
            | Predicate::StartsWith { key, .. }
            | Predicate::EndsWith { key, .. }
            | Predicate::In { key, .. }
            | Predicate::Exists(key)
            | Predicate::NotExists(key) => self.insert(key),
            Predicate::And(preds) | Predicate::Or(preds) => {
                for p in preds {
                    self.collect(p);
                }
            }
            Predicate::Not(inner) | Predicate::EdgeScoped(inner) => self.collect(inner),
            Predicate::True
            | Predicate::False
            | Predicate::HasLabel(_)
            | Predicate::HasNodeId(_)
            | Predicate::Provenance(_) => {}
        }
    }

    pub(crate) fn insert(&mut self, key: &str) {
        if self.0.len() >= Self::MAX_KEYS || self.0.iter().any(|(k, _)| &**k == key) {
            return;
        }
        if let Some(id) = GLOBAL_INTERNER.get_id(key) {
            self.0.push((key.into(), id));
        }
    }

    /// Whether `key` was resolved (test-only inspection, used by the Cypher
    /// multi-pattern tests).
    #[cfg(all(test, feature = "cypher"))]
    pub(crate) fn is_resolved(&self, key: &str) -> bool {
        self.0.iter().any(|(k, _)| &**k == key)
    }

    /// `props.get(key)`, without the interner lookup when `key` is resolved.
    #[inline]
    pub(crate) fn get<'p>(&self, props: &'p PropertyMap, key: &str) -> Option<&'p PropertyValue> {
        for (k, id) in &self.0 {
            if &**k == key {
                return props.get_by_interned_key(id);
            }
        }
        props.get(key)
    }
}

impl FilterIterator {
    /// Create a new FilterIterator that filters results based on the predicate.
    ///
    /// This constructor carries no historical-storage handle, so a
    /// [`Predicate::Provenance`] leaf would have no bundle to resolve and be
    /// evaluated as absent (excluded). Use
    /// [`with_historical`](Self::with_historical) when the predicate may
    /// reference provenance.
    pub fn new(input: Box<dyn ResultIterator>, predicate: Predicate) -> Self {
        let needs_provenance = Self::predicate_needs_provenance(&predicate);
        let keys = ResolvedKeys::new(&predicate);
        FilterIterator {
            input,
            predicate,
            historical: None,
            needs_provenance,
            edge_mode: false,
            keys,
            deadline: None,
        }
    }

    /// Create a FilterIterator with access to historical storage so
    /// [`Predicate::Provenance`] leaves (Issue #3354a) can resolve each row
    /// entity's write-time provenance bundle at the version the row represents.
    pub fn with_historical(
        input: Box<dyn ResultIterator>,
        predicate: Predicate,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Self {
        let needs_provenance = Self::predicate_needs_provenance(&predicate);
        let keys = ResolvedKeys::new(&predicate);
        FilterIterator {
            input,
            predicate,
            historical: Some(historical),
            needs_provenance,
            edge_mode: false,
            keys,
            deadline: None,
        }
    }

    /// Whether this filter reads historical storage: its predicate has a
    /// provenance leaf.
    pub(crate) fn reads_history(&self) -> bool {
        self.needs_provenance
    }

    /// Whether a node row with no traversed edge passes this filter: the
    /// decision [`next`](ResultIterator::next) makes for such a row.
    pub(crate) fn keeps_node_row(&self, node: &Node) -> bool {
        let prov_cache: RefCell<Option<Option<Provenance>>> = RefCell::new(None);
        self.evaluate_predicate(&self.predicate, node, None, &prov_cache)
    }

    /// Enable real edge-property evaluation (Issue #3622): when the row is an
    /// edge, property leaves are matched against the edge's own properties
    /// instead of the AQL/Cypher single-entity pass-through.
    ///
    /// The executor sets this only for a filter whose input stream is rooted at
    /// an `EdgeScan` (the SQL `FROM edges` lane), where the stream is pure edges
    /// and every bare property leaf unambiguously refers to the edge. Node and
    /// null row handling are unchanged.
    #[must_use]
    pub fn evaluate_edge_properties(mut self, enabled: bool) -> Self {
        self.edge_mode = enabled;
        self
    }

    /// Poll `deadline` on each input row (see [`DeadlinePoll`]). The filter
    /// polls in its own loop, rather than through a [`DeadlinePollIterator`],
    /// so a kept row is not moved through one more layer.
    pub(crate) fn with_deadline_poll(mut self, deadline: Option<DeadlinePoll>) -> Self {
        self.deadline = deadline;
        self
    }

    /// Returns `true` if the predicate tree contains any provenance leaf.
    fn predicate_needs_provenance(predicate: &Predicate) -> bool {
        match predicate {
            Predicate::Provenance(_) => true,
            Predicate::And(preds) | Predicate::Or(preds) => {
                preds.iter().any(Self::predicate_needs_provenance)
            }
            Predicate::Not(pred) => Self::predicate_needs_provenance(pred),
            // An edge-scoped wrapper (Issue #3622) carries only edge
            // property/structural leaves (never provenance) in this lane, so it
            // contributes no node-provenance requirement. Explicit rather than
            // folded into the wildcard so a future edge-provenance leaf is a
            // deliberate decision here.
            Predicate::EdgeScoped(_) => false,
            _ => false,
        }
    }

    /// Resolve the write-time provenance bundle recorded on the version a node
    /// row represents (Issue #3354a).
    ///
    /// Uses the node's `current_version` — which, for a point-in-time (`AS OF`)
    /// reconstructed node, is the historical version at that coordinate — so
    /// provenance is evaluated as recorded at the query's bi-temporal
    /// coordinate (AC3). A missing handle or a lookup error resolves to `None`
    /// (treated as unattributed, i.e. excluded by any provenance comparison).
    fn resolve_node_provenance(&self, node: &Node) -> Option<Provenance> {
        let historical = self.historical.as_ref()?;
        historical
            .read()
            .get_node_version_provenance(node.current_version)
            .ok()
            .flatten()
    }

    /// Resolve the write-time provenance bundle recorded on the version an edge
    /// row represents (Issue #3354a). See [`resolve_node_provenance`](Self::resolve_node_provenance).
    fn resolve_edge_provenance(&self, edge: &crate::core::graph::Edge) -> Option<Provenance> {
        let historical = self.historical.as_ref()?;
        historical
            .read()
            .get_edge_version_provenance(edge.current_version)
            .ok()
            .flatten()
    }

    /// Evaluate a provenance leaf lazily: resolve the row entity's provenance
    /// bundle **on demand** the first time a [`Predicate::Provenance`] leaf is
    /// reached, memoizing it in `cache` for the rest of this row's evaluation
    /// (Issue #3354a, DoS perf follow-up). Because resolution happens at the
    /// leaf rather than eagerly per scanned row, an AND whose cheaper conjunct
    /// already rejected the row never pays the `historical.read()` lock +
    /// version lookup (short-circuit skips this call entirely). At most one
    /// resolution per row is performed; the result is identical to the prior
    /// eager scheme.
    fn eval_provenance_leaf(
        p: &ProvenancePredicate,
        cache: &RefCell<Option<Option<Provenance>>>,
        resolve: impl FnOnce() -> Option<Provenance>,
    ) -> bool {
        if cache.borrow().is_none() {
            let resolved = resolve();
            *cache.borrow_mut() = Some(resolved);
        }
        let guard = cache.borrow();
        // Outer `Option` = "resolved yet?"; inner `Option<Provenance>` = the
        // bundle (or `None` for an unattributed version).
        p.evaluate(guard.as_ref().and_then(|inner| inner.as_ref()))
    }

    /// Evaluate the full predicate tree against a node with a caller-supplied
    /// provenance bundle. The bundle is seeded into the memo cache so
    /// provenance leaves evaluate against it directly without a historical
    /// lookup; the streaming [`next`](ResultIterator::next) path resolves
    /// provenance lazily instead. Test-facing convenience: the production path
    /// resolves lazily in [`evaluate_predicate`](Self::evaluate_predicate).
    #[cfg(test)]
    fn evaluate(&self, node: &Node, prov: Option<&Provenance>) -> bool {
        let prov_cache: RefCell<Option<Option<Provenance>>> = RefCell::new(Some(prov.cloned()));
        self.evaluate_predicate(&self.predicate, node, None, &prov_cache)
    }

    /// Whether `predicate` keeps the node row: only a TRUE result does. A
    /// FALSE or null (unknown) result drops it, as openCypher `WHERE` does.
    fn evaluate_predicate(
        &self,
        predicate: &Predicate,
        node: &Node,
        edge: Option<&crate::core::graph::Edge>,
        prov_cache: &RefCell<Option<Option<Provenance>>>,
    ) -> bool {
        self.predicate_truth(predicate, node, edge, prov_cache) == Some(true)
    }

    /// Three-valued (Kleene) evaluation of `predicate` against a node row.
    /// `None` is null: a comparison on a missing or null property, or between
    /// values that cannot be compared. `NOT null` is null, so `NOT n.k = 1`
    /// does not match a node without `k`.
    fn predicate_truth(
        &self,
        predicate: &Predicate,
        node: &Node,
        edge: Option<&crate::core::graph::Edge>,
        prov_cache: &RefCell<Option<Option<Provenance>>>,
    ) -> Truth {
        if let Some(truth) = self.property_leaf_truth(predicate, &node.properties) {
            return truth;
        }
        match predicate {
            // Edge-scoped leaf (Issue #3622): evaluate the wrapped sub-tree
            // against the row's traversed edge with the shared openCypher edge
            // semantics. A row whose edge is not valid at the query coordinate
            // (no edge channel) fails the leaf.
            Predicate::EdgeScoped(inner) => match edge {
                Some(e) => self.edge_truth(inner, e, &RefCell::new(None)),
                None => Some(false),
            },
            // Resolve provenance lazily so a cheaper conjunct that already
            // rejected the row short-circuits before any historical read.
            Predicate::Provenance(p) => Some(Self::eval_provenance_leaf(p, prov_cache, || {
                self.resolve_node_provenance(node)
            })),
            Predicate::HasLabel(label) => Some(node.has_label_str(label)),
            Predicate::HasNodeId(id) => Some(node.id == *id),
            Predicate::And(preds) => kleene_and(
                preds
                    .iter()
                    .map(|p| self.predicate_truth(p, node, edge, prov_cache)),
            ),
            Predicate::Or(preds) => kleene_or(
                preds
                    .iter()
                    .map(|p| self.predicate_truth(p, node, edge, prov_cache)),
            ),
            Predicate::Not(pred) => self
                .predicate_truth(pred, node, edge, prov_cache)
                .map(|b| !b),
            _ => unreachable!("property leaves are resolved by property_leaf_truth"),
        }
    }

    /// Evaluate a predicate against an edge row for the provenance leaves only.
    ///
    /// The AQL single-entity pipeline historically passes edge rows through the
    /// filter untouched; this preserves that for non-provenance leaves (which
    /// evaluate to `true`, i.e. pass-through) while honoring
    /// [`Predicate::Provenance`] leaves against the edge's own provenance
    /// bundle (Issue #3354a). Only invoked when the predicate contains a
    /// provenance leaf. Provenance is resolved lazily (memoized in `prov_cache`)
    /// so an AND short-circuit skips the historical read for a row already
    /// rejected by a cheaper leaf.
    fn evaluate_edge_predicate(
        &self,
        predicate: &Predicate,
        edge: Option<&crate::core::graph::Edge>,
        prov_cache: &RefCell<Option<Option<Provenance>>>,
    ) -> bool {
        match predicate {
            Predicate::Provenance(p) => Self::eval_provenance_leaf(p, prov_cache, || {
                edge.and_then(|e| self.resolve_edge_provenance(e))
            }),
            Predicate::And(preds) => preds
                .iter()
                .all(|p| self.evaluate_edge_predicate(p, edge, prov_cache)),
            Predicate::Or(preds) => preds
                .iter()
                .any(|p| self.evaluate_edge_predicate(p, edge, prov_cache)),
            Predicate::Not(pred) => !self.evaluate_edge_predicate(pred, edge, prov_cache),
            Predicate::False => false,
            // An edge-scoped wrapper (Issue #3622) does not occur on this
            // edge-ROW pass-through path (the AQL converter only emits it over
            // node rows carrying an edge side channel). Handle it correctly for
            // robustness: evaluate the inner tree against the edge row itself,
            // matching the deliberately-exhaustive style of `evaluate_edge_full`.
            Predicate::EdgeScoped(inner) => match edge {
                Some(e) => self.evaluate_edge_full(inner, e, prov_cache),
                None => true,
            },
            // Non-provenance leaves retain the pre-existing edge pass-through.
            _ => true,
        }
    }

    /// Evaluate the property/structural leaves of a predicate against a bare
    /// [`PropertyMap`], shared by the node and edge (Issue #3622) paths. Returns
    /// `Some(truth)` for a property leaf, `None` for a leaf that needs entity
    /// context (a label, an id, provenance) or a logical combinator, which the caller handles
    /// with the appropriate entity-aware resolver.
    ///
    /// A missing property is null, so every comparison on it is null.
    /// `Eq`/`Ne` against a `Null` literal are the lowered `IS NULL` /
    /// `IS NOT NULL` checks on a stored null and stay two-valued.
    fn property_leaf_truth(&self, predicate: &Predicate, props: &PropertyMap) -> Option<Truth> {
        Some(match predicate {
            Predicate::True => Some(true),
            Predicate::False => Some(false),
            Predicate::Eq {
                key,
                value: PredicateValue::Null,
            } => Some(matches!(
                self.keys.get(props, key),
                Some(PropertyValue::Null)
            )),
            Predicate::Ne {
                key,
                value: PredicateValue::Null,
            } => Some(!matches!(
                self.keys.get(props, key),
                Some(PropertyValue::Null)
            )),
            Predicate::Exists(key) => Some(self.keys.get(props, key).is_some()),
            Predicate::NotExists(key) => Some(self.keys.get(props, key).is_none()),
            Predicate::Eq { key, .. }
            | Predicate::Ne { key, .. }
            | Predicate::Gt { key, .. }
            | Predicate::Lt { key, .. }
            | Predicate::Gte { key, .. }
            | Predicate::Lte { key, .. }
            | Predicate::Contains { key, .. }
            | Predicate::StartsWith { key, .. }
            | Predicate::EndsWith { key, .. }
            | Predicate::In { key, .. } => match self.keys.get(props, key) {
                Some(prop) => self.value_leaf_truth(predicate, prop),
                None => None,
            },
            // Labels, ids, provenance, logical combinators and edge-scoped
            // wrappers need entity context (resolved by the caller).
            Predicate::HasLabel(_)
            | Predicate::HasNodeId(_)
            | Predicate::Provenance(_)
            | Predicate::And(_)
            | Predicate::Or(_)
            | Predicate::Not(_)
            | Predicate::EdgeScoped(_) => return None,
        })
    }

    /// Truth of a keyed leaf against a present value. A stored null, or a
    /// pair of values with no defined order, gives null.
    fn value_leaf_truth(&self, predicate: &Predicate, prop: &PropertyValue) -> Truth {
        use std::cmp::Ordering::{Greater, Less};
        if matches!(prop, PropertyValue::Null) {
            return None;
        }
        let string_op = |op: &dyn Fn(&str) -> bool| match prop {
            PropertyValue::String(s) => Some(op(s.as_ref())),
            _ => None,
        };
        match predicate {
            Predicate::Eq { value, .. } => Some(self.compare_eq(prop, value)),
            Predicate::Ne { value, .. } => Some(!self.compare_eq(prop, value)),
            Predicate::Gt { value, .. } => ordering(prop, value).map(|o| o == Greater),
            Predicate::Lt { value, .. } => ordering(prop, value).map(|o| o == Less),
            Predicate::Gte { value, .. } => ordering(prop, value).map(|o| o != Less),
            Predicate::Lte { value, .. } => ordering(prop, value).map(|o| o != Greater),
            Predicate::Contains { substring, .. } => string_op(&|s| s.contains(substring.as_str())),
            Predicate::StartsWith { prefix, .. } => string_op(&|s| s.starts_with(prefix.as_str())),
            Predicate::EndsWith { suffix, .. } => string_op(&|s| s.ends_with(suffix.as_str())),
            // `x IN [..]` is true on a match, null when the list holds a null
            // and nothing matched, false otherwise.
            Predicate::In { values, .. } => {
                if values.iter().any(|v| self.compare_eq(prop, v)) {
                    Some(true)
                } else if values.iter().any(|v| matches!(v, PredicateValue::Null)) {
                    None
                } else {
                    Some(false)
                }
            }
            _ => unreachable!("value_leaf_truth is called only for keyed comparison leaves"),
        }
    }

    /// Evaluate the full predicate tree against an EDGE row, matching reserved
    /// structural fields against the edge struct (Issue #3622 review fix),
    /// property leaves against the edge's own properties (Issue #3622), and
    /// provenance leaves against the edge's provenance bundle. Used only in
    /// `edge_mode` (the SQL `FROM edges` lane); the AQL/Cypher pass-through path
    /// stays in [`evaluate_edge_predicate`](Self::evaluate_edge_predicate).
    ///
    /// Edge WHERE follows the same openCypher three-valued rules as node rows
    /// ([`predicate_truth`](Self::predicate_truth)): only a TRUE result keeps
    /// the row.
    fn evaluate_edge_full(
        &self,
        predicate: &Predicate,
        edge: &crate::core::graph::Edge,
        prov_cache: &RefCell<Option<Option<Provenance>>>,
    ) -> bool {
        self.edge_truth(predicate, edge, prov_cache) == Some(true)
    }

    /// Three-valued evaluation of `predicate` against an edge row.
    fn edge_truth(
        &self,
        predicate: &Predicate,
        edge: &crate::core::graph::Edge,
        prov_cache: &RefCell<Option<Option<Provenance>>>,
    ) -> Truth {
        // Reserved structural fields (`type`/`label`/`source`/`target`/`id`) live
        // on the edge STRUCT, not in `properties`, so resolve them there first
        // (Issue #3622 review fix); otherwise `WHERE type = 'KNOWS'` etc. would
        // silently match nothing.
        if let Some(truth) = self.edge_structural_leaf_truth(predicate, edge) {
            return truth;
        }
        if let Some(truth) = self.property_leaf_truth(predicate, &edge.properties) {
            return truth;
        }
        match predicate {
            Predicate::Provenance(p) => Some(Self::eval_provenance_leaf(p, prov_cache, || {
                self.resolve_edge_provenance(edge)
            })),
            Predicate::HasLabel(label) => Some(edge.has_label_str(label)),
            Predicate::HasNodeId(_) => Some(false),
            Predicate::And(preds) => {
                kleene_and(preds.iter().map(|p| self.edge_truth(p, edge, prov_cache)))
            }
            Predicate::Or(preds) => {
                kleene_or(preds.iter().map(|p| self.edge_truth(p, edge, prov_cache)))
            }
            Predicate::Not(pred) => self.edge_truth(pred, edge, prov_cache).map(|b| !b),
            // A nested edge-scoped wrapper (should not normally occur -- the AQL
            // converter wraps leaves, not sub-trees) simply re-scopes to the
            // same edge; unwrap and evaluate the inner tree.
            Predicate::EdgeScoped(inner) => self.edge_truth(inner, edge, prov_cache),
            // Every property/structural leaf is resolved above; only provenance
            // leaves and logical combinators reach this match, and all are
            // handled explicitly. A future `Predicate` variant that is neither
            // must be routed deliberately rather than silently passing through.
            Predicate::True
            | Predicate::False
            | Predicate::Eq { .. }
            | Predicate::Ne { .. }
            | Predicate::Gt { .. }
            | Predicate::Lt { .. }
            | Predicate::Gte { .. }
            | Predicate::Lte { .. }
            | Predicate::Exists(_)
            | Predicate::NotExists(_)
            | Predicate::Contains { .. }
            | Predicate::StartsWith { .. }
            | Predicate::EndsWith { .. }
            | Predicate::In { .. } => {
                unreachable!("property/structural leaves are resolved before this match")
            }
        }
    }

    /// Evaluate a single predicate leaf that references a reserved *structural*
    /// edge field (Issue #3622 review fix). Returns `Some(truth)` when
    /// `predicate` is a keyed leaf whose key is a reserved structural field
    /// (resolving it against the edge's struct via [`edge_structural_value`]),
    /// and `None` otherwise (not a keyed leaf, or a genuine user-property key --
    /// both of which the caller resolves against `edge.properties`).
    ///
    /// Structural fields always exist, so `Exists` is true and `NotExists`
    /// false; every other operator follows the property path.
    fn edge_structural_leaf_truth(
        &self,
        predicate: &Predicate,
        edge: &crate::core::graph::Edge,
    ) -> Option<Truth> {
        let key = match predicate {
            Predicate::Eq { key, .. }
            | Predicate::Ne { key, .. }
            | Predicate::Gt { key, .. }
            | Predicate::Lt { key, .. }
            | Predicate::Gte { key, .. }
            | Predicate::Lte { key, .. }
            | Predicate::Exists(key)
            | Predicate::NotExists(key)
            | Predicate::Contains { key, .. }
            | Predicate::StartsWith { key, .. }
            | Predicate::EndsWith { key, .. }
            | Predicate::In { key, .. } => key.as_str(),
            _ => return None,
        };
        let value = edge_structural_value(edge, key)?;
        Some(match predicate {
            Predicate::Exists(_)
            | Predicate::Ne {
                value: PredicateValue::Null,
                ..
            } => Some(true),
            Predicate::NotExists(_)
            | Predicate::Eq {
                value: PredicateValue::Null,
                ..
            } => Some(false),
            _ => self.value_leaf_truth(predicate, &value),
        })
    }

    /// `=` on a stored value and a literal. It agrees with
    /// [`query_eq`](crate::core::property::numeric::query_eq), which the fused
    /// `PropertyScan` and the multi-pattern Cypher evaluator use: an integer
    /// and a float compare by exact value (`30 = 30.0`, Issue #4068), and
    /// floats use IEEE 754 equality, so `NaN` equals nothing and `-0.0 = 0.0`. An absolute tolerance such as `f64::EPSILON`
    /// is wrong at both ends of the range: above 2.0 it is below one ULP, so
    /// it is exact anyway, and near zero it is wider than the values
    /// themselves, so `1e-300 = 2e-300` held.
    fn compare_eq(&self, prop: &PropertyValue, value: &PredicateValue) -> bool {
        match (prop, value) {
            (PropertyValue::Bool(a), PredicateValue::Bool(b)) => a == b,
            (PropertyValue::Int(a), PredicateValue::Int(b)) => a == b,
            (PropertyValue::Float(a), PredicateValue::Float(b)) => a == b,
            (PropertyValue::Int(i), PredicateValue::Float(f))
            | (PropertyValue::Float(f), PredicateValue::Int(i)) => {
                cmp_int_float(*i, *f) == Some(std::cmp::Ordering::Equal)
            }
            (PropertyValue::String(a), PredicateValue::String(b)) => a.as_ref() == b.as_str(),
            (PropertyValue::Null, PredicateValue::Null) => true,
            _ => false,
        }
    }
}

/// openCypher three-valued truth: `None` is null (unknown).
type Truth = Option<bool>;

/// Kleene AND: false wins, then null, then true.
fn kleene_and(truths: impl Iterator<Item = Truth>) -> Truth {
    let mut result = Some(true);
    for truth in truths {
        match truth {
            Some(false) => return Some(false),
            None => result = None,
            Some(true) => {}
        }
    }
    result
}

/// Kleene OR: true wins, then null, then false.
fn kleene_or(truths: impl Iterator<Item = Truth>) -> Truth {
    let mut result = Some(false);
    for truth in truths {
        match truth {
            Some(true) => return Some(true),
            None => result = None,
            Some(false) => {}
        }
    }
    result
}

/// Order a stored value against a predicate literal for `<`, `<=`, `>`,
/// `>=`. Integers and floats compare by exact value with each other (as the
/// multi-pattern Cypher evaluator does), strings compare lexicographically,
/// and `false < true`.
/// Any other pair, and NaN, is unordered, so every range comparison on it is
/// null.
fn ordering(prop: &PropertyValue, value: &PredicateValue) -> Option<std::cmp::Ordering> {
    match (prop, value) {
        (PropertyValue::Int(a), PredicateValue::Int(b)) => Some(a.cmp(b)),
        (PropertyValue::Float(a), PredicateValue::Float(b)) => a.partial_cmp(b),
        (PropertyValue::Bool(a), PredicateValue::Bool(b)) => Some(a.cmp(b)),
        (PropertyValue::Int(a), PredicateValue::Float(b)) => cmp_int_float(*a, *b),
        (PropertyValue::Float(a), PredicateValue::Int(b)) => {
            cmp_int_float(*b, *a).map(std::cmp::Ordering::reverse)
        }
        (PropertyValue::String(a), PredicateValue::String(b)) => Some(a.as_ref().cmp(b.as_str())),
        _ => None,
    }
}

impl FilterIterator {
    /// Evaluate a predicate against a null binding (an unmatched
    /// `OPTIONAL MATCH` row).
    ///
    /// Approximates openCypher three-valued logic at the "not true" level:
    /// any comparison, string predicate, or membership test involving the
    /// null binding is not-true (row filtered). A node/edge-level `x IS NULL`
    /// (bare variable) is lowered by the Cypher converter to
    /// `Eq { value: Null }` (true here) and `x IS NOT NULL` to
    /// `Ne { value: Null }` (false here). A property-level `x.p IS NULL` is
    /// instead lowered to `Or(NotExists, Eq { value: Null })` (true for a null
    /// binding via its `NotExists` arm) and `x.p IS NOT NULL` to
    /// `And(Exists, Ne { value: Null })` (false via its `Exists` arm); the bare
    /// `Eq`/`Ne { value: Null }` arms below also serve that composed form.
    ///
    /// Known deviation: `NOT` uses two-valued negation (`NOT (null.p = 1)`
    /// keeps the row where openCypher's `NOT null` would drop it). This
    /// mirrors the engine's existing missing-property semantics.
    fn evaluate_null(&self, predicate: &Predicate) -> bool {
        match predicate {
            Predicate::True => true,
            Predicate::False => false,
            // `x IS NULL` is converted to Eq { value: Null }: true for a null row.
            Predicate::Eq {
                value: PredicateValue::Null,
                ..
            } => true,
            // `x IS NOT NULL` is converted to Ne { value: Null }: false for a null row.
            Predicate::Ne {
                value: PredicateValue::Null,
                ..
            } => false,
            // A null binding has no properties.
            Predicate::NotExists(_) => true,
            Predicate::Exists(_) => false,
            // Any comparison/membership/string predicate against null is not-true.
            Predicate::Eq { .. }
            | Predicate::Ne { .. }
            | Predicate::Gt { .. }
            | Predicate::Gte { .. }
            | Predicate::Lt { .. }
            | Predicate::Lte { .. }
            | Predicate::In { .. }
            | Predicate::Contains { .. }
            | Predicate::StartsWith { .. }
            | Predicate::EndsWith { .. } => false,
            // A null binding has no label and no id.
            Predicate::HasLabel(_) | Predicate::HasNodeId(_) => false,
            // A null OPTIONAL MATCH binding carries no traversed edge either, so
            // an edge-scoped leaf is not-true (Issue #3622).
            Predicate::EdgeScoped(_) => false,
            // A null OPTIONAL MATCH binding carries no entity and therefore no
            // provenance bundle: `provenance(x) IS NULL` is true, every other
            // provenance comparison is not-true (Issue #3354a).
            Predicate::Provenance(p) => p.evaluate(None),
            Predicate::And(preds) => preds.iter().all(|p| self.evaluate_null(p)),
            Predicate::Or(preds) => preds.iter().any(|p| self.evaluate_null(p)),
            Predicate::Not(pred) => !self.evaluate_null(pred),
        }
    }
}

impl ResultIterator for FilterIterator {
    fn in_sort_order(&self) -> bool {
        self.input.in_sort_order()
    }

    fn next(&mut self) -> Option<Result<QueryRow>> {
        loop {
            if let Some(poll) = &mut self.deadline
                && let Some(breach) = poll.breached()
            {
                // Fuse: the breach is reported once.
                self.input = Box::new(EmptyIterator);
                self.deadline = None;
                return Some(Err(breach));
            }
            match self.input.next() {
                Some(Ok(row)) => {
                    if let Some(node) = row.entity.as_node() {
                        // Provenance is resolved lazily at the provenance leaf
                        // and memoized per row, so an AND/OR of a property
                        // filter and a provenance filter shares one lookup and a
                        // cheaper conjunct's rejection skips the historical read
                        // entirely (Issue #3354a). A `Predicate::EdgeScoped` leaf
                        // (Issue #3622) evaluates against the row's traversed
                        // edge side channel.
                        let prov_cache: RefCell<Option<Option<Provenance>>> = RefCell::new(None);
                        if self.evaluate_predicate(
                            &self.predicate,
                            node,
                            row.edge.as_ref(),
                            &prov_cache,
                        ) {
                            return Some(Ok(row));
                        }
                        // Filter didn't pass, continue to next
                    } else if row.entity.is_null() {
                        // Null bindings from unmatched OPTIONAL MATCH rows are
                        // evaluated with null semantics (comparisons are
                        // not-true, IS NULL is true).
                        if self.evaluate_null(&self.predicate) {
                            return Some(Ok(row));
                        }
                        // Filter didn't pass, continue to next
                    } else if self.edge_mode && row.entity.as_edge().is_some() {
                        // Real edge-property evaluation (Issue #3622, SQL `FROM
                        // edges` lane): the stream is pure edges, so every
                        // property leaf refers to the edge's own properties.
                        // Provenance leaves resolve against the edge's bundle.
                        let edge = row
                            .entity
                            .as_edge()
                            .expect("as_edge checked in the branch guard");
                        let prov_cache: RefCell<Option<Option<Provenance>>> = RefCell::new(None);
                        if self.evaluate_edge_full(&self.predicate, edge, &prov_cache) {
                            return Some(Ok(row));
                        }
                        // Filter didn't pass, continue to next
                    } else if self.needs_provenance {
                        // Edge rows historically pass through the filter. When
                        // the predicate carries a provenance leaf, evaluate that
                        // leaf against the edge's own provenance (resolved lazily
                        // and memoized); non-provenance leaves keep the
                        // pass-through behavior. A non-edge entity resolves to no
                        // provenance bundle, preserving the prior semantics
                        // (Issue #3354a).
                        let edge = row.entity.as_edge();
                        let prov_cache: RefCell<Option<Option<Provenance>>> = RefCell::new(None);
                        if self.evaluate_edge_predicate(&self.predicate, edge, &prov_cache) {
                            return Some(Ok(row));
                        }
                        // Filter didn't pass, continue to next
                    } else {
                        // Non-node entities pass through (no provenance leaf).
                        return Some(Ok(row));
                    }
                }
                Some(Err(e)) => return Some(Err(e)),
                None => return None,
            }
        }
    }
}

/// Iterator that yields a single, pre-built row.
///
/// Used by [`OptionalApplyIterator`] to seed the per-row optional
/// sub-pipeline with the current input row.
struct SeedRowIterator {
    row: Option<QueryRow>,
}

impl SeedRowIterator {
    fn new(row: QueryRow) -> Self {
        SeedRowIterator { row: Some(row) }
    }
}

impl ResultIterator for SeedRowIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.row.take().map(Ok)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = usize::from(self.row.is_some());
        (n, Some(n))
    }
}

/// Iterator implementing left-outer (`OPTIONAL MATCH`) semantics.
///
/// For each input row, the configured sub-pipeline (traversal hops and
/// filters) is executed seeded from that row:
///
/// - If it produces at least one row, those rows are yielded (matched case).
/// - If it produces nothing, a single row with [`EntityResult::Null`] is
///   yielded instead, preserving the input row (unmatched case).
///
/// Because the sub-pipeline includes the optional pattern's inline property
/// filters and its `WHERE` clause, filtering happens *before* the
/// matched/unmatched decision, per openCypher semantics.
///
/// When the first step is a `Scan` the iterator is *standalone* (a leading
/// `OPTIONAL MATCH` with no prior rows): `input` is the pattern's node scan,
/// the sub-pipeline runs exactly once over all of its rows, and an empty result
/// yields one null row.
///
/// A null seed row (from a preceding unmatched optional) traverses to nothing,
/// so a chained `OPTIONAL MATCH` over it yields another null row -- null
/// propagates without dropping the row.
pub struct OptionalApplyIterator {
    input: Box<dyn ResultIterator>,
    steps: Vec<crate::query::planner::physical::OptionalPhysicalStep>,
    current: Arc<CurrentStorage>,
    historical: Arc<RwLock<HistoricalStorage>>,
    /// Optional namespace scope (Issue #3349, PR2). Threaded from the executor so
    /// the sub-pipeline built per seed row (every `Traverse` hop; the executor
    /// scopes `input`) honors the same scope boundary as the outer plan — else a
    /// scoped `OPTIONAL MATCH` would leak cross-namespace bindings. `None` ⇒ prior
    /// namespace-agnostic behavior. Unreachable until PR3 wires Cypher/AQL scope
    /// to `OPTIONAL MATCH`, but wired here (defense in depth) so it can never be
    /// silently wrong.
    scope: Option<Arc<NamespaceScope>>,
    /// The attached `scope` resolved to interned ids once (Issue #3349, PR2), so
    /// the sub-pipeline's per-edge/per-row checks avoid re-resolving. `All` when
    /// no restricting scope is attached.
    resolved_scope: ResolvedScope,
    /// True when the first step is a Scan (leading OPTIONAL MATCH form).
    standalone: bool,
    /// The sub-pipeline currently being drained (one per seed row).
    inner: Option<Box<dyn ResultIterator>>,
    /// Whether the current sub-pipeline has produced at least one row.
    inner_matched: bool,
    /// Set when the input (or the single standalone run) is exhausted.
    done: bool,
    /// The seed row currently being processed, kept so an unmatched fallback
    /// preserves its metadata (score, path, timestamp). `None` in the
    /// standalone form, which has no seed row.
    current_seed: Option<QueryRow>,
}

impl OptionalApplyIterator {
    /// Create a new OptionalApplyIterator.
    pub fn new(
        input: Box<dyn ResultIterator>,
        steps: Vec<crate::query::planner::physical::OptionalPhysicalStep>,
        current: Arc<CurrentStorage>,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Self {
        Self::with_namespace_scope(input, steps, current, historical, None, ResolvedScope::All)
    }

    /// Create an OptionalApplyIterator whose sub-pipeline honors a namespace
    /// scope (Issue #3349, PR2). `scope` is the outer plan's scope and `resolved`
    /// its once-resolved interned-id form; both are threaded into the per-seed
    /// sub-pipeline so its traversal hops are scope-bounded. The caller must
    /// pass an `input` that the scope already bounds. A
    /// `None` / [`ResolvedScope::All`] scope reproduces the namespace-agnostic
    /// behavior of [`new`](Self::new).
    #[must_use]
    pub fn with_namespace_scope(
        input: Box<dyn ResultIterator>,
        steps: Vec<crate::query::planner::physical::OptionalPhysicalStep>,
        current: Arc<CurrentStorage>,
        historical: Arc<RwLock<HistoricalStorage>>,
        scope: Option<Arc<NamespaceScope>>,
        resolved: ResolvedScope,
    ) -> Self {
        use crate::query::planner::physical::OptionalPhysicalStep;
        let standalone = matches!(steps.first(), Some(OptionalPhysicalStep::Scan));
        Self {
            input,
            steps,
            current,
            historical,
            scope,
            resolved_scope: resolved,
            standalone,
            inner: None,
            inner_matched: false,
            done: false,
            current_seed: None,
        }
    }

    /// The attached scope only if it actually restricts (present and not `All`).
    fn restricting_scope(&self) -> Option<&Arc<NamespaceScope>> {
        self.scope
            .as_ref()
            .filter(|s| !matches!(s.as_ref(), NamespaceScope::All))
    }

    /// Build the optional sub-pipeline over `source`: one seed row or, for the
    /// standalone form, the rows of the leading scan.
    fn build_pipeline(&self, source: Box<dyn ResultIterator>) -> Box<dyn ResultIterator> {
        use crate::query::planner::physical::OptionalPhysicalStep;

        let record_crossed = self
            .steps
            .iter()
            .filter(|step| matches!(step, OptionalPhysicalStep::Traverse { .. }))
            .count()
            > 1;
        let mut iter = source;
        for step in &self.steps {
            iter = match step {
                // `source` is already the scan.
                OptionalPhysicalStep::Scan => iter,
                OptionalPhysicalStep::Traverse {
                    direction,
                    labels,
                    min_depth,
                    depth,
                    temporal_context,
                } => {
                    let as_of = match *temporal_context {
                        None => None,
                        Some(ReadTime::At {
                            valid_time,
                            transaction_time,
                        }) => Some((valid_time, transaction_time)),
                        Some(ReadTime::During {
                            valid_range,
                            transaction_time,
                        }) => {
                            let hops = RangeHops {
                                direction: *direction,
                                labels: labels.clone(),
                                min_depth: *min_depth,
                                max_depth: *depth,
                                valid_range,
                                transaction_time,
                            };
                            let mut traversal = RangeTraversalIterator::new(
                                iter,
                                hops,
                                Arc::clone(&self.current),
                                Arc::clone(&self.historical),
                            )
                            .record_crossed(record_crossed);
                            if self.restricting_scope().is_some() {
                                traversal =
                                    traversal.with_namespace_scope(self.resolved_scope.clone());
                            }
                            iter = Box::new(traversal);
                            continue;
                        }
                    };
                    let mut traversal = TraversalIterator::new(
                        iter,
                        *direction,
                        labels.clone(),
                        *min_depth,
                        *depth,
                        Arc::clone(&self.current),
                        Arc::clone(&self.historical),
                        as_of,
                    )
                    .record_crossed(record_crossed);
                    // Namespace boundary (Issue #3349, PR2): a scoped optional
                    // traversal never crosses an out-of-scope edge/node.
                    if let Some(scope) = self.restricting_scope() {
                        traversal = traversal
                            .with_namespace_scope(Arc::clone(scope), self.resolved_scope.clone());
                    }
                    Box::new(traversal)
                }
                OptionalPhysicalStep::Filter(predicate) => {
                    Box::new(FilterIterator::with_historical(
                        iter,
                        predicate.clone(),
                        Arc::clone(&self.historical),
                    ))
                }
            };
        }

        iter
    }
}

impl ResultIterator for OptionalApplyIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        loop {
            // Drain the current sub-pipeline, if any.
            if let Some(inner) = self.inner.as_mut() {
                match inner.next() {
                    Some(Ok(row)) => {
                        self.inner_matched = true;
                        return Some(Ok(row));
                    }
                    Some(Err(e)) => {
                        // Abandon the errored seed entirely: a consumer that
                        // iterates past the error must not receive a
                        // fabricated null row for it.
                        self.inner = None;
                        self.inner_matched = false;
                        self.current_seed = None;
                        return Some(Err(e));
                    }
                    None => {
                        let unmatched = !self.inner_matched;
                        self.inner = None;
                        let seed = self.current_seed.take();
                        if unmatched {
                            // Left-outer semantics: preserve the input row --
                            // including its metadata (score, path, timestamp)
                            // -- with a null binding. The standalone form has
                            // no seed row, so it falls back to a bare null row.
                            let mut row =
                                seed.unwrap_or_else(|| QueryRow::from_entity(EntityResult::Null));
                            row.entity = EntityResult::Null;
                            return Some(Ok(row));
                        }
                        continue;
                    }
                }
            }

            if self.done {
                return None;
            }

            if self.standalone {
                // Leading OPTIONAL MATCH: run the pipeline exactly once, over
                // the whole scan.
                let scan = std::mem::replace(&mut self.input, Box::new(EmptyIterator));
                self.inner = Some(self.build_pipeline(scan));
                self.inner_matched = false;
                self.done = true;
                continue;
            }

            // Pull the next seed row from the input.
            match self.input.next() {
                Some(Ok(mut seed)) => {
                    // A new clause may cross the edges of the previous one.
                    seed.crossed = None;
                    self.current_seed = Some(seed.clone());
                    self.inner = Some(self.build_pipeline(Box::new(SeedRowIterator::new(seed))));
                    self.inner_matched = false;
                }
                Some(Err(e)) => return Some(Err(e)),
                None => {
                    self.done = true;
                    return None;
                }
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        // At least one row per remaining input row (matched rows may add
        // more, so no useful upper bound).
        let (lower, _) = self.input.size_hint();
        (lower, None)
    }
}

/// Helper struct for maintaining query rows with similarity scores in a heap.
/// Ordered by score (higher is better) via Ord implementation. Of two equal
/// scores, the row that came first is better.
#[derive(Clone)]
struct ScoredRow {
    row: QueryRow,
    score: f32,
    /// The input position of the row.
    seq: usize,
}

impl PartialEq for ScoredRow {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for ScoredRow {}

impl PartialOrd for ScoredRow {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScoredRow {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Invariant: compute_similarity() filters out non-finite values,
        // so all scores in the heap are finite.
        self.score
            .partial_cmp(&other.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// Iterator for vector reranking.
pub struct VectorRerankIterator {
    sorted: Option<std::vec::IntoIter<Reverse<ScoredRow>>>,
    input: Option<Box<dyn ResultIterator>>,
    embedding: Arc<[f32]>,
    k: usize,
    _current: Arc<CurrentStorage>,
    /// Vector property name, or None if no vector index is configured
    vector_property: Option<String>,
    /// Metric used to score each candidate row.
    metric: VectorMetric,
    /// Score on the scale the vector index uses, and skip a vector the index
    /// would not hold (see [`Self::exact_search`]).
    index_scores: bool,
    /// Optional similarity-score threshold; rows failing it are dropped.
    threshold: Option<ScoreThreshold>,
    /// When set, the computed score is also materialized as an output column
    /// under this alias (in addition to [`QueryRow::score`]).
    score_alias: Option<String>,
}

impl VectorRerankIterator {
    /// Create a new VectorRerankIterator.
    ///
    /// # Arguments
    /// * `input` - The input iterator to rerank
    /// * `embedding` - The target embedding for similarity comparison
    /// * `k` - Maximum number of results to keep
    /// * `current` - Reference to current storage
    /// * `property_key` - Optional property to use for reranking. If None, uses default.
    pub fn new(
        input: Box<dyn ResultIterator>,
        embedding: Arc<[f32]>,
        k: usize,
        current: Arc<CurrentStorage>,
        property_key: Option<String>,
    ) -> Self {
        Self::with_options(
            input,
            embedding,
            k,
            current,
            property_key,
            VectorMetric::Cosine,
            None,
            None,
        )
    }

    /// Create a new VectorRerankIterator with explicit metric / threshold /
    /// score-alias options (Cypher `vector.cosine`/`vector.euclidean`/
    /// `vector.dot_product`, `WHERE vector.similarity(...) > t`, and
    /// `vector.cosine(...) AS score` respectively).
    #[allow(clippy::too_many_arguments)]
    pub fn with_options(
        input: Box<dyn ResultIterator>,
        embedding: Arc<[f32]>,
        k: usize,
        current: Arc<CurrentStorage>,
        property_key: Option<String>,
        metric: VectorMetric,
        threshold: Option<ScoreThreshold>,
        score_alias: Option<String>,
    ) -> Self {
        // Use explicit property if provided, otherwise get default from storage
        let vector_property = property_key.or_else(|| current.get_vector_property_name());

        VectorRerankIterator {
            sorted: None,
            input: Some(input),
            embedding,
            k,
            _current: current,
            vector_property,
            metric,
            index_scores: false,
            threshold,
            score_alias,
        }
    }

    /// Exact k-NN over `input`: the rows and scores that a vector index with
    /// `metric` on `property_key` would give, computed row by row.
    ///
    /// A vector whose dimension differs from `embedding` is skipped, because
    /// an index does not hold it.
    pub(crate) fn exact_search(
        input: Box<dyn ResultIterator>,
        embedding: Arc<[f32]>,
        k: usize,
        current: Arc<CurrentStorage>,
        property_key: String,
        metric: VectorMetric,
    ) -> Self {
        let mut iter = Self::with_options(
            input,
            embedding,
            k,
            current,
            Some(property_key),
            metric,
            None,
            None,
        );
        iter.index_scores = true;
        iter
    }

    /// Compute the similarity score for a query row if it has a vector property.
    ///
    /// Returns:
    /// - `Ok(Some(score))` when a finite score passing the threshold is computed,
    /// - `Ok(None)` when the row has no vector property, an invalid (NaN/Inf)
    ///   score, or a score that fails the threshold (all skip the row),
    /// - `Err(_)` when the metric computation fails -- notably a **dimension
    ///   mismatch** between the query embedding and the stored vector, which is
    ///   surfaced as a clear error rather than silently dropping the row.
    fn compute_similarity(&self, row: &QueryRow, vector_property: &str) -> Result<Option<f32>> {
        let Some(node) = row.entity.as_node() else {
            return Ok(None);
        };
        let Some(PropertyValue::Vector(vec)) = node.properties.get(vector_property) else {
            return Ok(None);
        };
        let similarity = if self.index_scores {
            if vec.len() != self.embedding.len() {
                return Ok(None);
            }
            index_score(to_index_metric(self.metric), &self.embedding, vec)
        } else {
            // A length mismatch is a genuine dimension error (clear message from the
            // underlying vector op); propagate it instead of swallowing it.
            self.metric.compute_similarity(&self.embedding, vec)?
        };
        // Reject NaN/Inf values - these indicate invalid input (e.g., zero-length vectors)
        if !similarity.is_finite() {
            #[cfg(feature = "observability")]
            tracing::debug!(
                "Skipping node {:?} with non-finite similarity score: {}",
                node.id,
                similarity
            );
            return Ok(None);
        }
        // Apply an optional score threshold (Cypher WHERE vector.similarity > t).
        if let Some(threshold) = self.threshold
            && !threshold.passes(similarity)
        {
            return Ok(None);
        }
        Ok(Some(similarity))
    }
}

impl ResultIterator for VectorRerankIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        // Lazy initialization: collect and sort on first call
        if self.sorted.is_none() && self.input.is_some() {
            // Check if vector index is configured
            let vector_property = match &self.vector_property {
                Some(prop) => prop.as_str(),
                None => {
                    return Some(Err(crate::core::error::Error::Vector(
                        crate::core::error::VectorError::IndexError(
                            "VectorRerank requires a vector index to be enabled. \
                             Call db.vector_index(\"...\").hnsw(...).enable() first."
                                .to_string(),
                        ),
                    )));
                }
            };

            let mut input = self.input.take()?;
            // Use a min-heap to keep the top-k results. `k` may be unbounded
            // (usize::MAX) for a pure threshold filter (keep every passing row),
            // so cap the *pre-allocation* while leaving the logical bound intact.
            let mut heap = BinaryHeap::with_capacity(self.k.min(1024));

            let mut seq = 0;
            while let Some(result) = input.next() {
                seq += 1;
                match result {
                    Ok(row) => {
                        // Get vector from node and compute similarity. A
                        // dimension mismatch propagates as a clear error.
                        let similarity = match self.compute_similarity(&row, vector_property) {
                            Ok(Some(s)) => s,
                            Ok(None) => continue,
                            Err(e) => return Some(Err(e)),
                        };
                        debug_assert!(similarity.is_finite(), "Non-finite similarity score");
                        if heap.len() < self.k {
                            heap.push(Reverse(ScoredRow {
                                row,
                                score: similarity,
                                seq,
                            }));
                        } else {
                            #[allow(clippy::collapsible_if)]
                            if let Some(Reverse(min_row)) = heap.peek() {
                                if similarity > min_row.score {
                                    heap.pop();
                                    heap.push(Reverse(ScoredRow {
                                        row,
                                        score: similarity,
                                        seq,
                                    }));
                                }
                            }
                        }
                    }
                    Err(e) => return Some(Err(e)),
                }
            }

            // Convert heap to sorted vector (descending score)
            // BinaryHeap::into_sorted_vec() returns elements in ascending order of T.
            // Since T is Reverse<ScoredRow>, the order is:
            // [Smallest Reverse<ScoredRow>, ..., Largest Reverse<ScoredRow>]
            // Smallest Reverse<ScoredRow> corresponds to Largest ScoredRow (highest score).
            // So the result is [Highest Score, ..., Lowest Score], which is exactly what we want.
            self.sorted = Some(heap.into_sorted_vec().into_iter());
        }

        let score_alias = self.score_alias.clone();
        self.sorted.as_mut()?.next().map(|Reverse(item)| {
            let mut row = item.row;
            row.score = Some(item.score);
            // Materialize the score as a named output column when the query
            // aliased the vector function (Cypher `vector.cosine(...) AS score`),
            // preserving the row's entity (unlike aggregation's Null-entity rows).
            // `VariableOp::ReturnScored` then names the other `RETURN` items.
            if let Some(alias) = score_alias {
                let col = (alias, PropertyValue::Float(f64::from(item.score)));
                match row.columns {
                    Some(ref mut cols) => cols.push(col),
                    None => row.columns = Some(vec![col]),
                }
            }
            Ok(row)
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if let Some(ref sorted) = self.sorted {
            sorted.size_hint()
        } else {
            // `k` may be unbounded (usize::MAX) for a pure threshold filter; the
            // real upper bound is then the input size, which we do not know here.
            let upper = (self.k != usize::MAX).then_some(self.k);
            (0, upper)
        }
    }
}

/// Iterator for limiting results.
///
/// # Example
///
/// ```rust
/// use aletheiadb::query::executor::{LimitIterator, NodeScanIterator};
/// use std::sync::Arc;
///
/// let current = Arc::new(aletheiadb::storage::CurrentStorage::new());
/// let input = Box::new(NodeScanIterator::new(Some("Person".to_string()), current));
///
/// // Skip 5, take 10
/// let limit_iter = LimitIterator::new(input, 5, 10);
/// ```
pub struct LimitIterator {
    input: Box<dyn ResultIterator>,
    offset: usize,
    count: usize,
    skipped: usize,
    returned: usize,
}

impl LimitIterator {
    /// Create a new LimitIterator that applies offset and limit to the input.
    pub fn new(mut input: Box<dyn ResultIterator>, offset: usize, count: usize) -> Self {
        // `next` pulls at most `offset + count` rows from the input.
        input.limit_hint(offset.saturating_add(count));
        LimitIterator {
            input,
            offset,
            count,
            skipped: 0,
            returned: 0,
        }
    }
}

impl ResultIterator for LimitIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        // Skip offset
        while self.skipped < self.offset {
            match self.input.next() {
                Some(Ok(_)) => self.skipped += 1,
                Some(Err(e)) => return Some(Err(e)),
                None => return None,
            }
        }

        // Check count limit
        if self.returned >= self.count {
            return None;
        }

        match self.input.next() {
            Some(result) => {
                self.returned += 1;
                Some(result)
            }
            None => None,
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.count.saturating_sub(self.returned);
        let (lower, upper) = self.input.size_hint();
        (lower.min(remaining), upper.map(|u| u.min(remaining)))
    }

    /// The consumer pulls at most `max_rows` rows, so this iterator returns
    /// at most `min(count, max_rows)` and pulls the `offset` rows before
    /// them. Only called before the first `next`.
    fn limit_hint(&mut self, max_rows: usize) {
        let pulled = self.offset.saturating_add(self.count.min(max_rows));
        self.input.limit_hint(pulled);
    }
}

/// Wrapper iterator that strips provenance metadata when include_provenance is false.
///
/// This iterator conditionally removes timestamp and path information from QueryRow
/// results based on the query hint. When include_provenance is false, these fields
/// are set to None for better performance and reduced memory usage.
pub struct ProvenanceFilterIterator {
    inner: Box<dyn ResultIterator>,
    include_provenance: bool,
}

impl ProvenanceFilterIterator {
    /// Create a new ProvenanceFilterIterator that conditionally strips metadata.
    pub fn new(inner: Box<dyn ResultIterator>, include_provenance: bool) -> Self {
        ProvenanceFilterIterator {
            inner,
            include_provenance,
        }
    }
}

impl ResultIterator for ProvenanceFilterIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.inner.next().map(|result| {
            result.map(|mut row| {
                if !self.include_provenance {
                    // Strip provenance metadata
                    row.path = None;
                    row.timestamp = None;
                }
                row
            })
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

/// Row count below which the wall-clock deadline is polled on *every* row, and
/// at/above which it is polled once per [`DEADLINE_CHECK_STRIDE`] rows.
///
/// This hybrid exists to reconcile two requirements that a single fixed stride
/// cannot:
///
/// - **Correctness for slow, low-row-count queries** (e.g. a handful of deep
///   temporal reconstructions, each taking many milliseconds). A pure stride
///   would only re-poll the clock every `STRIDE` rows, so a query that produces
///   *fewer than* `STRIDE` rows would be checked only at row 0 and then run to
///   completion no matter how long it took — the deadline would never fire.
///   Polling every row for the first `PRECISE_DEADLINE_ROWS` rows guarantees
///   such a query is cut at the first row boundary past its deadline.
/// - **Cheapness for large benign scans** (the AC6 "fast queries are not taxed"
///   concern). `Instant::now()` is a ~15-25ns vDSO call; paying it on every one
///   of a million rows would be a measurable throughput tax. Beyond
///   `PRECISE_DEADLINE_ROWS` the query is, by definition, a *many-row* scan, so
///   the clock read is amortized to `1/STRIDE`.
const PRECISE_DEADLINE_ROWS: usize = 4096;

/// Stride (in rows) at which the wall-clock deadline is polled once a scan has
/// produced more than [`PRECISE_DEADLINE_ROWS`] rows. See that constant for the
/// precision/overhead rationale.
///
/// Row index 0 always polls (so an already-past deadline short-circuits *before*
/// the first pull). The residual precision tradeoff — cancellation is a
/// row-boundary event, so a *many-fast-rows* scan can overshoot its deadline by
/// up to the time to produce `STRIDE` more rows (tens of microseconds; far
/// inside the ≤10% grace bound even for a 100ms timeout) — applies only in the
/// amortized regime. A query whose *individual rows* each exceed the grace
/// budget can overshoot by one such row regardless of stride: the inherent floor
/// of cooperative, row-granular cancellation.
const DEADLINE_CHECK_STRIDE: usize = 64;

/// Cooperative-cancellation wrapper enforcing per-query resource limits
/// (Issue #3368 engine lane; see [`crate::query::limits`]).
///
/// Installed by [`super::QueryExecutor::execute`] only when
/// [`QueryResourceLimits::is_unlimited`] is `false` -- the common, unlimited
/// case never allocates this wrapper and pays no per-row overhead (see the
/// module-level docs on `crate::query::limits`).
///
/// Each dimension is checked in a fixed order on every [`next`](Self::next)
/// call:
///
/// 1. **Wall-clock timeout**, checked *before* pulling from the inner
///    iterator, so a query that already blew its budget performs no further
///    work at all (provably: the test suite wraps a mock inner iterator that
///    panics if `next()` is ever called and confirms a past deadline never
///    reaches it).
/// 2. **Result rows**, checked after a row is pulled.
/// 3. **Memory bytes** (via [`estimate_row_bytes`]), checked after a row is
///    pulled and has passed the row-count check.
///
/// Once any dimension is breached the guard is "fused": every subsequent
/// `next()` call returns `None` without touching the inner iterator again,
/// mirroring the standard library's `Fuse` behavior for an iterator that has
/// just yielded an error it cannot meaningfully recover from mid-stream.
pub struct ResourceGuardIterator {
    inner: Box<dyn ResultIterator>,
    deadline: Option<std::time::Instant>,
    max_rows: Option<usize>,
    max_memory_bytes: Option<usize>,
    counters: Option<Arc<crate::query::limits::LimitCounters>>,
    /// When the guard was constructed. Used to report `consumed` (elapsed
    /// milliseconds) on a wall-clock timeout error.
    started: std::time::Instant,
    /// The wall-clock budget in milliseconds, captured at construction as the
    /// remaining time-to-deadline (an honest proxy for the originally
    /// configured timeout, since the guard is installed immediately after the
    /// deadline is computed). `0` when there is no deadline.
    configured_timeout_ms: u64,
    rows_emitted: usize,
    bytes_accumulated: usize,
    /// Set once any dimension has been breached; short-circuits all further
    /// `next()` calls to `None`.
    terminated: bool,
}

impl ResourceGuardIterator {
    /// Wrap `inner` with the given resolved `limits`, optionally recording
    /// terminations into `counters`.
    pub fn new(
        inner: Box<dyn ResultIterator>,
        limits: crate::query::limits::QueryResourceLimits,
        counters: Option<Arc<crate::query::limits::LimitCounters>>,
    ) -> Self {
        let started = std::time::Instant::now();
        let configured_timeout_ms = limits
            .deadline
            .map(|d| d.saturating_duration_since(started).as_millis() as u64)
            .unwrap_or(0);
        ResourceGuardIterator {
            inner,
            deadline: limits.deadline,
            max_rows: limits.max_rows,
            max_memory_bytes: limits.max_memory_bytes,
            counters,
            started,
            configured_timeout_ms,
            rows_emitted: 0,
            bytes_accumulated: 0,
            terminated: false,
        }
    }

    fn record(&self, dimension: crate::query::limits::LimitDimension) {
        if let Some(counters) = &self.counters {
            counters.record_termination(dimension);
        }
    }
}

impl ResultIterator for ResourceGuardIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        use crate::core::error::{Error, QueryError};
        use crate::query::limits::LimitDimension;

        if self.terminated {
            return None;
        }

        // 1. Wall-clock timeout: checked BEFORE pulling from `inner`, so a
        // query that has already exhausted its budget never does another unit of
        // work. The clock is polled on every row for the first
        // `PRECISE_DEADLINE_ROWS` rows (so a slow, low-row-count query is cut
        // precisely) and once per `DEADLINE_CHECK_STRIDE` rows thereafter (so a
        // large benign scan pays no per-row clock syscall). Row index 0 always
        // polls. See the two constants' docs for the full rationale.
        if let Some(deadline) = self.deadline
            && (self.rows_emitted < PRECISE_DEADLINE_ROWS
                || self.rows_emitted.is_multiple_of(DEADLINE_CHECK_STRIDE))
            && std::time::Instant::now() >= deadline
        {
            self.terminated = true;
            self.record(LimitDimension::WallClockTimeout);
            let consumed = self.started.elapsed().as_millis() as u64;
            return Some(Err(Error::Query(QueryError::ResourceExhausted {
                dimension: LimitDimension::WallClockTimeout.as_str(),
                limit: self.configured_timeout_ms,
                consumed,
                retriable: true,
            })));
        }

        let row = match self.inner.next()? {
            Ok(row) => row,
            Err(e) => {
                // A `DeadlinePollIterator` inside the plan already fired and
                // recorded the breach: fuse, so it is not recorded twice.
                if is_resource_exhausted(&e) {
                    self.terminated = true;
                }
                return Some(Err(e));
            }
        };

        // 2. Result rows.
        self.rows_emitted += 1;
        if let Some(max_rows) = self.max_rows
            && self.rows_emitted > max_rows
        {
            self.terminated = true;
            self.record(LimitDimension::ResultRows);
            return Some(Err(Error::Query(QueryError::ResourceExhausted {
                dimension: LimitDimension::ResultRows.as_str(),
                limit: max_rows as u64,
                consumed: self.rows_emitted as u64,
                retriable: false,
            })));
        }

        // 3. Memory bytes. Only pay the row-byte-estimation cost when the
        // dimension is actually enforced.
        if let Some(budget) = self.max_memory_bytes {
            self.bytes_accumulated += crate::query::limits::estimate_row_bytes(&row);
            if self.bytes_accumulated > budget {
                self.terminated = true;
                self.record(LimitDimension::MemoryBytes);
                return Some(Err(Error::Query(QueryError::ResourceExhausted {
                    dimension: LimitDimension::MemoryBytes.as_str(),
                    limit: budget as u64,
                    consumed: self.bytes_accumulated as u64,
                    retriable: false,
                })));
            }
        }

        Some(Ok(row))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

/// The query deadline, polled by stride from inside the plan.
///
/// [`ResourceGuardIterator`] polls the deadline only when a row leaves the
/// plan. An operator that pulls input without emitting (a `Filter` that keeps
/// nothing, a `Sort`, an `Aggregate`) never returns to it, so a timed-out
/// query would run to its natural end. Such operators poll a `DeadlinePoll`
/// on each input row instead: [`FilterIterator`] in its own loop, the others
/// through a [`DeadlinePollIterator`] around their input.
///
/// The clock is read on the first poll, then on every
/// [`DEADLINE_CHECK_STRIDE`]th. A stride, not the guard's precise window,
/// because a clock read on every pull of every operator measurably slows
/// ordinary queries. A run of slow pulls can overshoot by up to one stride;
/// the MCP surface already sets the engine deadline past the caller's timeout.
#[derive(Debug, Clone)]
pub(crate) struct DeadlinePoll {
    deadline: std::time::Instant,
    counters: Option<Arc<crate::query::limits::LimitCounters>>,
    started: std::time::Instant,
    /// Remaining time to the deadline at construction, reported as `limit`.
    configured_timeout_ms: u64,
    polls: usize,
}

impl DeadlinePoll {
    /// A poll of `deadline` that records a breach in `counters`.
    pub(crate) fn new(
        deadline: std::time::Instant,
        counters: Option<Arc<crate::query::limits::LimitCounters>>,
    ) -> Self {
        let started = std::time::Instant::now();
        Self {
            deadline,
            counters,
            started,
            configured_timeout_ms: deadline.saturating_duration_since(started).as_millis() as u64,
            polls: 0,
        }
    }

    /// Count one pull. Returns the breach error (retriable, dimension
    /// `wall_clock_timeout`) once the deadline has passed, and records it.
    pub(crate) fn breached(&mut self) -> Option<crate::core::error::Error> {
        use crate::core::error::{Error, QueryError};
        use crate::query::limits::LimitDimension;

        let poll = self.polls.is_multiple_of(DEADLINE_CHECK_STRIDE);
        self.polls = self.polls.wrapping_add(1);
        if !poll || std::time::Instant::now() < self.deadline {
            return None;
        }
        if let Some(counters) = &self.counters {
            counters.record_termination(LimitDimension::WallClockTimeout);
        }
        Some(Error::Query(QueryError::ResourceExhausted {
            dimension: LimitDimension::WallClockTimeout.as_str(),
            limit: self.configured_timeout_ms,
            consumed: self.started.elapsed().as_millis() as u64,
            retriable: true,
        }))
    }
}

/// Polls a [`DeadlinePoll`] on each pull from `inner`, for operators that
/// drain or skip their input (`Sort`, `Aggregate`, `Distinct`, `Count`,
/// `Limit`'s skip, ...).
///
/// On a breach it yields the one `ResourceExhausted` error and is fused
/// afterwards. Operators pass an input error up, so the error reaches the
/// caller.
pub(crate) struct DeadlinePollIterator {
    inner: Box<dyn ResultIterator>,
    poll: DeadlinePoll,
    terminated: bool,
}

impl DeadlinePollIterator {
    /// Wrap `inner` so each pull from it counts against `poll`.
    pub(crate) fn new(inner: Box<dyn ResultIterator>, poll: DeadlinePoll) -> Self {
        Self {
            inner,
            poll,
            terminated: false,
        }
    }
}

impl ResultIterator for DeadlinePollIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        if self.terminated {
            return None;
        }
        if let Some(breach) = self.poll.breached() {
            self.terminated = true;
            return Some(Err(breach));
        }
        match self.inner.next() {
            Some(Err(e)) => {
                // An inner poll already fired and recorded: stop here too.
                if is_resource_exhausted(&e) {
                    self.terminated = true;
                }
                Some(Err(e))
            }
            other => other,
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }

    /// One row out per row in: the inner iterator sees the same demand.
    fn limit_hint(&mut self, max_rows: usize) {
        self.inner.limit_hint(max_rows);
    }

    fn in_sort_order(&self) -> bool {
        self.inner.in_sort_order()
    }
}

/// Whether `e` is a resource-limit breach that a [`DeadlinePollIterator`] or
/// [`ResourceGuardIterator`] already recorded.
pub(super) fn is_resource_exhausted(e: &crate::core::error::Error) -> bool {
    matches!(
        e,
        crate::core::error::Error::Query(crate::core::error::QueryError::ResourceExhausted { .. })
    )
}

/// Iterator for projecting specific properties from query results.
pub struct ProjectIterator {
    input: Box<dyn ResultIterator>,
    /// The projected keys, sorted and deduplicated, each with its interned
    /// id once the global interner has one. See [`ProjectedKey`].
    keys: Vec<ProjectedKey>,
}

/// One key of a [`ProjectIterator`], resolved to its interned id at most
/// once per iterator instead of twice per row.
///
/// By name, each row would pay two lookups in the global interner's
/// `DashMap<Arc<str>, _>` per key (SipHash, shard lock, probe): one in
/// [`PropertyMap::get`] and one more when the builder interns the key for
/// the projected map. An interned id never changes for its string, so it
/// stays valid for the life of the iterator. A key with no id yet cannot be
/// in any node's map; it is looked up again on later rows, so a key that a
/// concurrent write interns mid-query is still projected, as before.
struct ProjectedKey {
    name: String,
    id: Option<PropertyKey>,
}

impl ProjectedKey {
    /// The key's interned id, resolving it now if it was not interned
    /// before. `None` while no string with this name has been interned.
    #[inline]
    fn id(&mut self) -> Option<PropertyKey> {
        if self.id.is_none() {
            self.id = GLOBAL_INTERNER.get_id(&self.name);
        }
        self.id
    }
}

impl ProjectIterator {
    /// Create a new ProjectIterator that projects specific properties from the results.
    ///
    /// The namespace of a node is stored among its properties, so it is kept
    /// too: without it, the projected node would say it is in `default`.
    pub fn new(input: Box<dyn ResultIterator>, mut properties: Vec<String>) -> Self {
        properties.push(NAMESPACE_KEY.to_string());
        // Deduplicate properties to prevent errors when projecting same property multiple times
        properties.sort();
        properties.dedup();
        let keys = properties
            .into_iter()
            .map(|name| {
                let id = GLOBAL_INTERNER.get_id(&name);
                ProjectedKey { name, id }
            })
            .collect();
        ProjectIterator { input, keys }
    }
}

impl ResultIterator for ProjectIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        match self.input.next() {
            Some(Ok(mut row)) => {
                if let Some(node) = row.entity.as_node() {
                    let mut new_props = crate::core::PropertyMapBuilder::new();
                    for key in &mut self.keys {
                        let Some(id) = key.id() else { continue };
                        if let Some(val) = node.properties.get_by_interned_key(&id) {
                            new_props =
                                match new_props.try_insert_known_key(id, &key.name, val.clone()) {
                                    Ok(p) => p,
                                    Err(e) => return Some(Err(e)),
                                };
                        }
                    }
                    let new_node = crate::core::graph::Node::new(
                        node.id,
                        node.label,
                        new_props.build(),
                        node.current_version,
                    );
                    row.entity = EntityResult::Node(new_node);
                }
                Some(Ok(row))
            }
            other => other,
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.input.size_hint()
    }
}

/// Convert a `PredicateValue` to a `PropertyValue` for storage-level lookups.
pub(crate) fn predicate_to_property_value(pv: &PredicateValue) -> PropertyValue {
    match pv {
        PredicateValue::Null => PropertyValue::Null,
        PredicateValue::Bool(b) => PropertyValue::Bool(*b),
        PredicateValue::Int(i) => PropertyValue::Int(*i),
        PredicateValue::Float(f) => PropertyValue::Float(*f),
        PredicateValue::String(s) => PropertyValue::String(Arc::from(s.as_str())),
    }
}

/// Iterator for property-based node scans.
///
/// Calls `CurrentStorage::find_nodes_by_query_eq` to get matching node IDs,
/// then resolves each to a full `Node` for the query result.
pub struct PropertyScanIterator {
    current: Arc<CurrentStorage>,
    initialized: bool,
    node_ids: Option<std::vec::IntoIter<NodeId>>,
    label: String,
    property_value: PropertyValue,
    property_key: String,
}

impl PropertyScanIterator {
    /// Initialize a full-scan iterator that evaluates a property predicate against all nodes.
    ///
    /// # Why?
    /// Use this as a fallback when no index is available for the requested `label` and `key`.
    /// It eagerly loads all matching nodes into memory, so it is best used on small datasets.
    pub fn new(
        label: String,
        key: String,
        value: &PredicateValue,
        current: Arc<CurrentStorage>,
    ) -> Self {
        PropertyScanIterator {
            current,
            initialized: false,
            node_ids: None,
            label,
            property_value: predicate_to_property_value(value),
            property_key: key,
        }
    }

    /// The nodes of the scan, in the order it reads them: ascending id.
    ///
    /// The lookup returns hash order. A `LIMIT` keeps the first rows, and a
    /// sort keeps input order among ties, so every scan that the planner can
    /// choose must start in the same order.
    pub(super) fn matching_ids(&self) -> Vec<NodeId> {
        let mut ids = self.current.find_nodes_by_query_eq(
            &self.label,
            &self.property_key,
            &self.property_value,
        );
        ids.sort_unstable();
        ids
    }

    fn initialize(&mut self) {
        if self.initialized {
            return;
        }
        self.initialized = true;
        self.node_ids = Some(self.matching_ids().into_iter());
    }
}

impl ResultIterator for PropertyScanIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.initialize();

        match self.node_ids.as_mut()?.next() {
            Some(id) => match self.current.get_node(id) {
                Ok(node) => Some(Ok(QueryRow::from_entity(EntityResult::Node(node)))),
                Err(e) => Some(Err(e)),
            },
            None => None,
        }
    }
}

// ============================================================================
// Aggregation, DISTINCT, and ORDER BY iterators
// ============================================================================

/// Read a node property value from a row, for grouping / aggregation / sorting.
///
/// Returns `None` when the row has no backing node (e.g. a null binding or a
/// computed aggregate row) or the property is absent.
fn row_property<'a>(row: &'a QueryRow, key: &str) -> Option<&'a PropertyValue> {
    row.entity.as_node().and_then(|n| n.properties.get(key))
}

/// Numeric view of a scalar property (`Int`/`Float`), used for sum/avg and
/// numeric ordering. `None` for non-numeric values.
fn property_as_f64(value: &PropertyValue) -> Option<f64> {
    match value {
        PropertyValue::Int(i) => Some(*i as f64),
        PropertyValue::Float(f) => Some(*f),
        _ => None,
    }
}

/// The resolved per-row input to one aggregate, computed once per row in
/// [`AggregateIterator::drain`].
enum AggInput<'a> {
    /// `count(*)` -- count the row unconditionally.
    Star,
    /// `count(n)` -- count the row iff its bound entity is non-null.
    Entity { present: bool },
    /// `func(n.prop)` -- the row's value for the property (`None`/`Null` =
    /// absent, skipped by every value aggregate).
    Value(Option<&'a PropertyValue>),
}

/// Per-group, per-aggregate accumulator.
struct AggAccumulator {
    func: AggregateFunc,
    distinct: bool,
    /// Values already counted, for the `DISTINCT` quantifier.
    seen: HashSet<ValueKey>,
    count: i64,
    /// Integer running sum (i128 headroom against overflow) for all-integer sums.
    sum_i: i128,
    /// Floating running sum, always maintained (used for avg and float sums).
    sum_f: f64,
    saw_float: bool,
    numeric_count: i64,
    min: Option<PropertyValue>,
    max: Option<PropertyValue>,
    collected: Vec<PropertyValue>,
    /// Set in a partial result: the values to fold later, in input order, for
    /// a function whose result depends on that order (a float sum rounds
    /// after each addition) or that must see the values of all parts
    /// (`DISTINCT`).
    deferred: Option<Vec<PropertyValue>>,
}

impl AggAccumulator {
    fn new(spec: &AggregateSpec) -> Self {
        AggAccumulator {
            func: spec.func,
            distinct: spec.distinct,
            seen: HashSet::new(),
            count: 0,
            sum_i: 0,
            sum_f: 0.0,
            saw_float: false,
            numeric_count: 0,
            min: None,
            max: None,
            collected: Vec::new(),
            deferred: None,
        }
    }

    /// An accumulator for a part of the input, to be [merged](Self::merge).
    fn partial(spec: &AggregateSpec) -> Self {
        let defers = spec.distinct
            || matches!(
                spec.func,
                AggregateFunc::Sum | AggregateFunc::Avg | AggregateFunc::Collect
            );
        AggAccumulator {
            deferred: defers.then(Vec::new),
            ..Self::new(spec)
        }
    }

    /// Fold the partial result of the rows that follow the ones folded so far.
    fn merge(&mut self, part: Self) {
        self.count += part.count;
        for value in part.min.iter().chain(&part.max) {
            self.update(AggInput::Value(Some(value)));
        }
        for value in part.deferred.iter().flatten() {
            self.update(AggInput::Value(Some(value)));
        }
    }

    /// Fold one input row into the accumulator.
    ///
    /// `count(*)` ([`AggInput::Star`]) counts the row unconditionally and
    /// `count(n)` ([`AggInput::Entity`]) counts non-null bindings, both
    /// ignoring `DISTINCT`. Otherwise the value ([`AggInput::Value`]) feeds the
    /// function; `None`/`Null` values are skipped (openCypher semantics).
    fn update(&mut self, input: AggInput<'_>) {
        let v = match input {
            AggInput::Star => {
                // Only Count uses Star (enforced by the converter).
                self.count += 1;
                return;
            }
            AggInput::Entity { present } => {
                // Only Count uses Entity; count non-null bindings.
                if present {
                    self.count += 1;
                }
                return;
            }
            AggInput::Value(Some(v)) if !matches!(v, PropertyValue::Null) => v,
            AggInput::Value(_) => return,
        };

        if self.distinct {
            let key = ValueKey::from_property(Some(v));
            if !self.seen.insert(key) {
                return;
            }
        }

        if let Some(deferred) = &mut self.deferred {
            deferred.push(v.clone());
            return;
        }

        match self.func {
            AggregateFunc::Count => self.count += 1,
            AggregateFunc::Sum | AggregateFunc::Avg => {
                if let Some(f) = property_as_f64(v) {
                    self.sum_f += f;
                    self.numeric_count += 1;
                    match v {
                        PropertyValue::Int(i) => self.sum_i += i128::from(*i),
                        PropertyValue::Float(_) => self.saw_float = true,
                        _ => {}
                    }
                }
            }
            AggregateFunc::Min => {
                let replace = match &self.min {
                    None => true,
                    Some(m) => v.total_order(m) == std::cmp::Ordering::Less,
                };
                if replace {
                    self.min = Some(v.clone());
                }
            }
            AggregateFunc::Max => {
                let replace = match &self.max {
                    None => true,
                    Some(m) => v.total_order(m) == std::cmp::Ordering::Greater,
                };
                if replace {
                    self.max = Some(v.clone());
                }
            }
            AggregateFunc::Collect => self.collected.push(v.clone()),
        }
    }

    /// Produce the final aggregate value for this group.
    fn finalize(self) -> PropertyValue {
        match self.func {
            AggregateFunc::Count => PropertyValue::Int(self.count),
            AggregateFunc::Sum => {
                if self.numeric_count == 0 {
                    // openCypher: sum over no values is 0 (integer).
                    PropertyValue::Int(0)
                } else if self.saw_float {
                    PropertyValue::Float(self.sum_f)
                } else {
                    // Checked cast: an all-integer sum that overflows i64 falls
                    // back to Float rather than silently wrapping.
                    match i64::try_from(self.sum_i) {
                        Ok(v) => PropertyValue::Int(v),
                        Err(_) => PropertyValue::Float(self.sum_i as f64),
                    }
                }
            }
            AggregateFunc::Avg => {
                if self.numeric_count == 0 {
                    PropertyValue::Null
                } else {
                    PropertyValue::Float(self.sum_f / self.numeric_count as f64)
                }
            }
            AggregateFunc::Min => self.min.unwrap_or(PropertyValue::Null),
            AggregateFunc::Max => self.max.unwrap_or(PropertyValue::Null),
            AggregateFunc::Collect => PropertyValue::Array(Arc::new(self.collected)),
        }
    }
}

/// A single group's state during aggregation.
struct AggGroup {
    /// The group-key values (in `group_keys` order), captured from the first
    /// row of the group for output.
    key_values: Vec<PropertyValue>,
    accumulators: Vec<AggAccumulator>,
}

/// The group keys and the aggregate functions of a query.
#[derive(Clone)]
pub(super) struct Aggregation {
    group_keys: Vec<AggregateGroupKey>,
    aggregates: Vec<AggregateSpec>,
}

/// The groups of an [`Aggregation`], in discovery order.
pub(super) struct AggGroups {
    groups: Vec<AggGroup>,
    /// The position in `groups` of each key tuple.
    positions: HashMap<Vec<ValueKey>, usize>,
    /// How to make the accumulator of a new group.
    accumulator: fn(&AggregateSpec) -> AggAccumulator,
}

impl Aggregation {
    pub(super) fn new(group_keys: Vec<AggregateGroupKey>, aggregates: Vec<AggregateSpec>) -> Self {
        Self {
            group_keys,
            aggregates,
        }
    }

    /// The groups before the first row.
    pub(super) fn groups(&self) -> AggGroups {
        self.empty(AggAccumulator::new)
    }

    /// Aggregate a part of the input, for [`Self::merge`].
    pub(super) fn part(&self, input: &mut dyn ResultIterator) -> Result<AggGroups> {
        let mut groups = self.empty(AggAccumulator::partial);
        self.fold(&mut groups, input)?;
        Ok(groups)
    }

    fn empty(&self, accumulator: fn(&AggregateSpec) -> AggAccumulator) -> AggGroups {
        let mut groups = AggGroups {
            groups: Vec::new(),
            positions: HashMap::new(),
            accumulator,
        };
        // A global aggregation always yields exactly one row, even over empty
        // input: seed the single (empty-key) group up front.
        if self.group_keys.is_empty() {
            self.add_group(&mut groups, Vec::new(), Vec::new());
        }
        groups
    }

    /// Add a group and return its position.
    fn add_group(
        &self,
        groups: &mut AggGroups,
        key: Vec<ValueKey>,
        key_values: Vec<PropertyValue>,
    ) -> usize {
        let position = groups.groups.len();
        groups.positions.insert(key, position);
        groups.groups.push(AggGroup {
            key_values,
            accumulators: self.aggregates.iter().map(groups.accumulator).collect(),
        });
        position
    }

    /// Fold every row of `input` into `groups`.
    fn fold(&self, groups: &mut AggGroups, input: &mut dyn ResultIterator) -> Result<()> {
        // Every key this query reads, resolved once instead of once per row.
        let mut keys = ResolvedKeys::default();
        for gk in &self.group_keys {
            keys.insert(&gk.property_key);
        }
        for spec in &self.aggregates {
            if let AggregateArg::Property(k) = &spec.arg {
                keys.insert(k);
            }
        }

        // One buffer for the current row's key. Only a new group keeps it.
        let mut key: Vec<ValueKey> = Vec::with_capacity(self.group_keys.len());
        while let Some(row) = input.next() {
            let row = row?;
            let value_of = |name: &str| {
                let node = row.entity.as_node()?;
                keys.get(&node.properties, name)
            };
            key.clear();
            key.extend(
                self.group_keys
                    .iter()
                    .map(|gk| ValueKey::from_property(value_of(&gk.property_key))),
            );

            let position = match groups.positions.get(key.as_slice()) {
                Some(position) => *position,
                None => {
                    let key_values = self
                        .group_keys
                        .iter()
                        .map(|gk| {
                            value_of(&gk.property_key)
                                .cloned()
                                .unwrap_or(PropertyValue::Null)
                        })
                        .collect();
                    let next_key = Vec::with_capacity(self.group_keys.len());
                    self.add_group(groups, std::mem::replace(&mut key, next_key), key_values)
                }
            };

            let group = &mut groups.groups[position];
            for (spec, acc) in self.aggregates.iter().zip(group.accumulators.iter_mut()) {
                let input = match &spec.arg {
                    AggregateArg::Star => AggInput::Star,
                    AggregateArg::Entity => AggInput::Entity {
                        present: !row.entity.is_null(),
                    },
                    AggregateArg::Property(k) => AggInput::Value(value_of(k)),
                };
                acc.update(input);
            }
        }
        Ok(())
    }

    /// Fold `part`, the groups of the rows that follow the ones folded so far.
    pub(super) fn merge(&self, groups: &mut AggGroups, part: AggGroups) {
        let mut keys: Vec<_> = part.positions.into_iter().collect();
        keys.sort_unstable_by_key(|(_, position)| *position);
        for ((key, _), group) in keys.into_iter().zip(part.groups) {
            let position = match groups.positions.get(&key) {
                Some(position) => *position,
                None => self.add_group(groups, key, group.key_values),
            };
            let accumulators = &mut groups.groups[position].accumulators;
            for (acc, part) in accumulators.iter_mut().zip(group.accumulators) {
                acc.merge(part);
            }
        }
    }

    /// One row per group.
    pub(super) fn into_rows(self, groups: AggGroups) -> std::vec::IntoIter<QueryRow> {
        let mut rows = Vec::with_capacity(groups.groups.len());
        for group in groups.groups {
            let mut columns: Vec<(String, PropertyValue)> =
                Vec::with_capacity(self.group_keys.len() + self.aggregates.len());
            for (gk, val) in self.group_keys.iter().zip(group.key_values) {
                columns.push((gk.alias.clone(), val));
            }
            for (spec, acc) in self.aggregates.iter().zip(group.accumulators) {
                columns.push((spec.alias.clone(), acc.finalize()));
            }
            rows.push(QueryRow::from_columns(columns));
        }
        rows.into_iter()
    }
}

/// Grouped aggregation iterator (openCypher implicit grouping).
///
/// Eagerly drains its input on the first `next()`, hash-groups rows by the
/// group-key tuple, folds each aggregate per group, and then emits exactly one
/// computed-column [`QueryRow`] per group (via [`QueryRow::from_columns`]) in
/// group-discovery order. A global aggregation (no group keys) always emits one
/// row even over empty input; a grouped aggregation over empty input emits no
/// rows.
pub struct AggregateIterator {
    /// The input and what to compute over it, until the first `next()`.
    pending: Option<(Box<dyn ResultIterator>, Aggregation)>,
    output: std::vec::IntoIter<QueryRow>,
}

impl AggregateIterator {
    /// Create a new aggregation iterator.
    pub fn new(
        input: Box<dyn ResultIterator>,
        group_keys: Vec<AggregateGroupKey>,
        aggregates: Vec<AggregateSpec>,
    ) -> Self {
        AggregateIterator {
            pending: Some((input, Aggregation::new(group_keys, aggregates))),
            output: Vec::new().into_iter(),
        }
    }
}

impl ResultIterator for AggregateIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        if let Some((mut input, aggregation)) = self.pending.take() {
            let mut groups = aggregation.groups();
            if let Err(e) = aggregation.fold(&mut groups, input.as_mut()) {
                return Some(Err(e));
            }
            self.output = aggregation.into_rows(groups);
        }
        self.output.next().map(Ok)
    }
}

/// One change-point in an entity's reconstructed valid-time timeline, as
/// believed at the query's transaction-time coordinate (Issue #3363). The
/// version's value holds from `valid_from` until the next change-point (or
/// forever, for the last one).
struct BelievedVersion {
    /// Valid-time interval start, microseconds since epoch.
    valid_from: i64,
    /// The version's reconstructed properties.
    properties: crate::core::property::PropertyMap,
}

impl BelievedVersion {
    /// The version's value for an interned property, if it has both.
    fn value(&self, key: Option<&PropertyKey>) -> Option<&PropertyValue> {
        self.properties.get_by_interned_key(key?)
    }
}

/// Per-window, per-aggregate accumulator for temporal window aggregation.
struct WindowAcc {
    func: WindowAggFunc,
    /// COUNT: entities/samples present; CHANGES: version-start count.
    count: i64,
    /// Count of numeric samples folded (value aggregates).
    numeric_count: i64,
    sum_i: i128,
    sum_f: f64,
    saw_float: bool,
    min: Option<PropertyValue>,
    max: Option<PropertyValue>,
}

impl WindowAcc {
    fn new(func: WindowAggFunc) -> Self {
        WindowAcc {
            func,
            count: 0,
            numeric_count: 0,
            sum_i: 0,
            sum_f: 0.0,
            saw_float: false,
            min: None,
            max: None,
        }
    }

    /// Fold one numeric value sample (SUM/AVG/MIN/MAX/COUNT-of-property).
    fn fold_value(&mut self, v: &PropertyValue) {
        if let Some(f) = property_as_f64(v) {
            self.numeric_count += 1;
            self.sum_f += f;
            match v {
                PropertyValue::Int(i) => self.sum_i += i128::from(*i),
                PropertyValue::Float(_) => self.saw_float = true,
                _ => {}
            }
            match &self.min {
                Some(m) if v.total_order(m) != std::cmp::Ordering::Less => {}
                _ => self.min = Some(v.clone()),
            }
            match &self.max {
                Some(m) if v.total_order(m) != std::cmp::Ordering::Greater => {}
                _ => self.max = Some(v.clone()),
            }
        }
    }

    /// Produce the final [`PropertyValue`] for this window/aggregate. Value
    /// aggregates over an empty/absent sample set yield `Null` (an explicit
    /// "no data" marker per the #3363 contract); COUNT/CHANGES yield `0`.
    fn finalize(self) -> PropertyValue {
        match self.func {
            WindowAggFunc::Count | WindowAggFunc::Changes => PropertyValue::Int(self.count),
            WindowAggFunc::Sum => {
                if self.numeric_count == 0 {
                    PropertyValue::Null
                } else if self.saw_float {
                    PropertyValue::Float(self.sum_f)
                } else {
                    // All-integer sum; promote to float only if it overflows i64.
                    i64::try_from(self.sum_i)
                        .map(PropertyValue::Int)
                        .unwrap_or(PropertyValue::Float(self.sum_f))
                }
            }
            WindowAggFunc::Avg => {
                if self.numeric_count == 0 {
                    PropertyValue::Null
                } else {
                    PropertyValue::Float(self.sum_f / self.numeric_count as f64)
                }
            }
            WindowAggFunc::Min => self.min.unwrap_or(PropertyValue::Null),
            WindowAggFunc::Max => self.max.unwrap_or(PropertyValue::Null),
        }
    }
}

/// Temporal aggregation window iterator (Issue #3363).
///
/// On the first `next()` it drains the upstream matched-entity stream to a set
/// of node ids, reconstructs each entity's valid-time history as believed at the
/// spec's transaction-time coordinate, buckets that history into the spec's
/// tumbling windows, and emits one computed-column [`QueryRow`] per window
/// carrying `window_start`/`window_end` (RFC 3339) followed by each aggregate.
/// See [`crate::query::temporal_window`] for the boundary contract and the
/// crate guide for the sampling rules.
pub struct TemporalWindowAggregateIterator {
    input: Option<Box<dyn ResultIterator>>,
    spec: TemporalWindowSpec,
    historical: Arc<RwLock<HistoricalStorage>>,
    output: std::vec::IntoIter<QueryRow>,
    drained: bool,
    /// Polled once per matched entity while the `historical` read lock is held,
    /// so a timed-out query stops reconstructing history and releases the lock
    /// rather than running its whole grid under a detached worker.
    deadline: Option<DeadlinePoll>,
}

impl TemporalWindowAggregateIterator {
    /// Create a new temporal window aggregation iterator.
    pub fn new(
        input: Box<dyn ResultIterator>,
        spec: TemporalWindowSpec,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Self {
        TemporalWindowAggregateIterator {
            input: Some(input),
            spec,
            historical,
            output: Vec::new().into_iter(),
            drained: false,
            deadline: None,
        }
    }

    /// Poll `deadline` while the per-entity drain holds the `historical` read
    /// lock (see [`DeadlinePoll`]). Without it the drain runs to completion
    /// under the lock, so a timed-out query's detached worker keeps the lock
    /// and starves writers.
    pub(crate) fn with_deadline_poll(mut self, deadline: Option<DeadlinePoll>) -> Self {
        self.deadline = deadline;
        self
    }

    fn drain(&mut self) -> Result<()> {
        let mut input = match self.input.take() {
            Some(i) => i,
            None => return Ok(()),
        };

        // Collect distinct matched node ids, preserving discovery order. v1
        // windows nodes only (the converter rejects edge/traversal windows).
        let mut node_ids: Vec<NodeId> = Vec::new();
        let mut seen: HashSet<NodeId> = HashSet::new();
        while let Some(row) = input.next() {
            let row = row?;
            if let Some(EntityId::Node(id)) = row.entity.id()
                && seen.insert(id)
            {
                node_ids.push(id);
            }
        }

        // Generate the tumbling windows (validated at convert time; re-run here
        // to obtain the boundaries). A structured error would already have been
        // raised during conversion, so this is effectively infallible.
        let windows = crate::query::temporal_window::generate_windows(
            self.spec.range_start_micros,
            self.spec.range_end_micros,
            self.spec.granularity,
        )
        .map_err(|e| {
            crate::core::error::Error::Query(crate::core::error::QueryError::InvalidParameter {
                parameter: "temporal window".to_string(),
                reason: format!("{e:?}"),
            })
        })?;

        let as_of = self.spec.as_of_system_time;
        let naggs = self.spec.aggregates.len();
        // accs[window_index][aggregate_index]
        let mut accs: Vec<Vec<WindowAcc>> = windows
            .iter()
            .map(|_| {
                self.spec
                    .aggregates
                    .iter()
                    .map(|a| WindowAcc::new(a.func))
                    .collect()
            })
            .collect();

        {
            let hist = self.historical.read();
            // Resolved under the read guard: a key that is not interned here is
            // in no version the guard can show.
            let keys: Vec<Option<PropertyKey>> = self
                .spec
                .aggregates
                .iter()
                .map(|a| match &a.arg {
                    WindowAggArg::Star => None,
                    WindowAggArg::Property(key) => GLOBAL_INTERNER.get_id(key),
                })
                .collect();
            for node_id in &node_ids {
                // Stop and drop the read lock if the query deadline has passed,
                // rather than reconstructing every entity's history first.
                if let Some(deadline) = self.deadline.as_mut()
                    && let Some(breach) = deadline.breached()
                {
                    return Err(breach);
                }
                // Reconstruct the entity's valid-time timeline as believed at
                // the transaction-time coordinate (#3363 AC: later corrections
                // must not rewrite past analytics). Every version *recorded by*
                // `as_of` (`transaction_from <= as_of`) contributes a
                // change-point at its `valid_from`; versions recorded later are
                // invisible. Multiple versions sharing a `valid_from` are a
                // same-instant correction, so we keep the one with the latest
                // belief (greatest `transaction_from <= as_of`). Both value
                // sampling and CHANGES read from this single, consistent source.
                // Entities absent from current state (e.g. deleted) cannot be
                // walked in v1 and are skipped (documented).
                let believed: Vec<BelievedVersion> = match hist.get_node_history(*node_id) {
                    Ok(h) => {
                        let mut by_vf: std::collections::HashMap<
                            i64,
                            (Timestamp, crate::core::property::PropertyMap),
                        > = std::collections::HashMap::new();
                        for ver in h.versions {
                            let tx_from = ver.temporal.transaction_time().start();
                            if tx_from > as_of {
                                continue;
                            }
                            let vf = ver.temporal.valid_time().start().wallclock();
                            match by_vf.get(&vf) {
                                Some((existing_tx, _)) if *existing_tx >= tx_from => {}
                                _ => {
                                    by_vf.insert(vf, (tx_from, ver.properties));
                                }
                            }
                        }
                        let mut v: Vec<BelievedVersion> = by_vf
                            .into_iter()
                            .map(|(valid_from, (_, properties))| BelievedVersion {
                                valid_from,
                                properties,
                            })
                            .collect();
                        v.sort_by_key(|b| b.valid_from);
                        v
                    }
                    Err(_) => continue,
                };

                fold_timeline(&believed, &windows, &self.spec.aggregates, &keys, &mut accs);
            }
        }

        // Emit one row per window: window_start, window_end, then aggregates.
        let mut rows = Vec::with_capacity(windows.len());
        for (w_idx, window) in windows.iter().enumerate() {
            let mut columns: Vec<(String, PropertyValue)> = Vec::with_capacity(2 + naggs);
            columns.push((
                "window_start".to_string(),
                PropertyValue::String(Arc::from(
                    crate::query::temporal_window::format_rfc3339(window.start_micros).as_str(),
                )),
            ));
            columns.push((
                "window_end".to_string(),
                PropertyValue::String(Arc::from(
                    crate::query::temporal_window::format_rfc3339(window.end_micros).as_str(),
                )),
            ));
            let window_accs = std::mem::take(&mut accs[w_idx]);
            for (agg, acc) in self.spec.aggregates.iter().zip(window_accs) {
                columns.push((agg.output_name.clone(), acc.finalize()));
            }
            rows.push(QueryRow::from_columns(columns));
        }
        self.output = rows.into_iter();
        Ok(())
    }
}

/// Fold one entity's believed timeline into the accumulators of every window.
///
/// `believed` and `windows` are both sorted by start, so one pass over the
/// versions finds, for each version, the windows it matters to:
///
/// - It is the **sample** of every window that starts while it holds, that is
///   from its `valid_from` until the next version's. A window that starts
///   before the first version has no sample: the entity did not exist yet.
/// - It is a **change** in the window that contains its `valid_from`.
///   `CHANGES(*)` / `CHANGES(v)` counts every version. `CHANGES(v.prop)` counts
///   a version whose value for `prop` differs from the preceding believed
///   version's (the first version differs from "absent").
///
/// `keys[i]` is the interned property of `aggregates[i]`: `None` for `*`, and
/// for a name that no stored version has.
fn fold_timeline(
    believed: &[BelievedVersion],
    windows: &[crate::query::temporal_window::Window],
    aggregates: &[WindowAggregateSpec],
    keys: &[Option<PropertyKey>],
    accs: &mut [Vec<WindowAcc>],
) {
    // The first window at or after `from` that starts at `micros` or later.
    let first_start = |from: usize, micros: i64| {
        from + windows[from..].partition_point(|w| w.start_micros < micros)
    };
    let mut previous: Option<&BelievedVersion> = None;
    let mut sampled_from = believed
        .first()
        .map_or(0, |first| first_start(0, first.valid_from));
    for (i, version) in believed.iter().enumerate() {
        let sampled_to = believed.get(i + 1).map_or(windows.len(), |next| {
            first_start(sampled_from, next.valid_from)
        });
        // The window that contains `valid_from` starts there, or is the one
        // before. There is none for a version outside the range.
        let vf = version.valid_from;
        let changed_in = [Some(sampled_from), sampled_from.checked_sub(1)]
            .into_iter()
            .flatten()
            .find(|&w| {
                windows
                    .get(w)
                    .is_some_and(|w| w.start_micros <= vf && vf < w.end_micros)
            });

        for (a_idx, (agg, key)) in aggregates.iter().zip(keys).enumerate() {
            if agg.func == WindowAggFunc::Changes {
                let Some(w_idx) = changed_in else { continue };
                let counts = match agg.arg {
                    WindowAggArg::Star => true,
                    WindowAggArg::Property(_) => {
                        let before = previous.and_then(|p| p.value(key.as_ref()));
                        !property_values_equal(version.value(key.as_ref()), before)
                    }
                };
                accs[w_idx][a_idx].count += i64::from(counts);
                continue;
            }
            if sampled_from == sampled_to {
                continue;
            }
            let sampled = accs[sampled_from..sampled_to]
                .iter_mut()
                .map(|window| &mut window[a_idx]);
            match (agg.func, &agg.arg) {
                (WindowAggFunc::Count, WindowAggArg::Star) => sampled.for_each(|a| a.count += 1),
                (WindowAggFunc::Count, WindowAggArg::Property(_)) => {
                    if version
                        .value(key.as_ref())
                        .is_some_and(|v| property_as_f64(v).is_some())
                    {
                        sampled.for_each(|a| a.count += 1);
                    }
                }
                // Value aggregates (SUM/AVG/MIN/MAX) over a property.
                (_, WindowAggArg::Property(_)) => {
                    if let Some(v) = version.value(key.as_ref()) {
                        sampled.for_each(|a| a.fold_value(v));
                    }
                }
                // SUM/AVG/MIN/MAX with a `*` argument is rejected at convert
                // time; nothing to fold if it slips through.
                (_, WindowAggArg::Star) => {}
            }
        }
        previous = Some(version);
        sampled_from = sampled_to;
    }
}

/// Equality of two optional property values for property-change detection.
fn property_values_equal(a: Option<&PropertyValue>, b: Option<&PropertyValue>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

impl ResultIterator for TemporalWindowAggregateIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        if !self.drained {
            self.drained = true;
            if let Err(e) = self.drain() {
                return Some(Err(e));
            }
        }
        self.output.next().map(Ok)
    }
}

/// A participant node's believed timeline, kept between the matched rows that
/// share the node.
///
/// Within one [`TemporalJoinIterator`] drain, a timeline depends on the node
/// id alone: the transaction-time coordinate is fixed by the spec, and one
/// `historical` read guard spans every row. A timeline is dropped after the
/// last row that needs it, so a node matched once is never kept.
struct SharedTimeline {
    /// Participant slots, in rows not aligned yet, that name this node.
    uses_left: usize,
    /// `None` before the first read and while a row holds the timeline.
    timeline: Option<crate::query::temporal_join::Timeline>,
}

/// Temporal join / align iterator (Issue #3379).
///
/// On the first `next()` it drains the upstream matched-participant stream. For
/// each matched row it extracts each participant's node id (and any gating edge
/// id) per the spec, reconstructs each participant's believed valid-time
/// timeline (once per node, not once per row) and gating-edge presence
/// intervals as of the spec's transaction-time coordinate, and runs the
/// storage-free
/// [`crate::query::temporal_join`] alignment for the requested mode. Each
/// resulting alignment coordinate becomes one computed-column [`QueryRow`]
/// carrying the coordinate (RFC 3339) followed by the resolved `RETURN` items.
pub struct TemporalJoinIterator {
    input: Option<Box<dyn ResultIterator>>,
    spec: TemporalAlignSpec,
    historical: Arc<RwLock<HistoricalStorage>>,
    output: std::vec::IntoIter<QueryRow>,
    drained: bool,
    /// Polled once per matched row while the `historical` read lock is held,
    /// mirroring [`TemporalWindowAggregateIterator`]: a timed-out join stops
    /// and releases the lock instead of aligning every row under it.
    deadline: Option<DeadlinePoll>,
}

impl TemporalJoinIterator {
    /// Create a new temporal join iterator.
    pub fn new(
        input: Box<dyn ResultIterator>,
        spec: TemporalAlignSpec,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Self {
        TemporalJoinIterator {
            input: Some(input),
            spec,
            historical,
            output: Vec::new().into_iter(),
            drained: false,
            deadline: None,
        }
    }

    /// Poll `deadline` while the alignment phase holds the `historical` read
    /// lock (see [`DeadlinePoll`]). Without it the join runs to completion
    /// under the lock, so a timed-out query's detached worker keeps the lock
    /// and starves writers.
    pub(crate) fn with_deadline_poll(mut self, deadline: Option<DeadlinePoll>) -> Self {
        self.deadline = deadline;
        self
    }

    /// Extract the node id for a participant from a matched row, per its
    /// configured [`AlignNodeSource`].
    fn participant_node_id(row: &QueryRow, source: AlignNodeSource) -> Option<NodeId> {
        match source {
            AlignNodeSource::Entity => row.entity.node_id(),
            AlignNodeSource::PathIndex(i) => match row.path.as_ref()?.get(i)? {
                EntityId::Node(id) => Some(*id),
                EntityId::Edge(_) => None,
            },
        }
    }

    /// Extract the gating edge id for a participant from a matched row.
    fn gate_edge_id(row: &QueryRow, path_index: usize) -> Option<EdgeId> {
        match row.path.as_ref()?.get(path_index)? {
            EntityId::Edge(id) => Some(*id),
            EntityId::Node(_) => None,
        }
    }

    /// Reconstruct a node's believed valid-time timeline as of `as_of`: every
    /// version recorded by `as_of` (`transaction_from <= as_of`) contributes a
    /// change-point over its half-open valid interval `[valid_from, valid_to)`;
    /// same-`valid_from` corrections keep the latest belief (mirrors the #3363
    /// believed-version reconstruction). A retraction (#3230) / delete closes
    /// the covering version's `valid_to`, so the entity becomes **absent** at/
    /// after it rather than presumed present forever (Issue #3379 correctness,
    /// symmetric with the edge-gate path).
    ///
    /// A genuinely missing node (`NodeNotFound`) yields an **empty** timeline
    /// (a legitimate "absent" — the participant is simply null everywhere); any
    /// **other** storage error is a real failure and is propagated so it can
    /// surface as a structured `QueryError` rather than being silently read as
    /// "not found" (Issue #3379 review finding).
    fn node_timeline(
        hist: &HistoricalStorage,
        node_id: NodeId,
        as_of: Timestamp,
    ) -> Result<crate::query::temporal_join::Timeline> {
        use crate::core::error::{Error, StorageError};
        use crate::query::temporal_join::{ChangePoint, Timeline};
        let h = match hist.get_node_history(node_id) {
            Ok(h) => h,
            Err(Error::Storage(StorageError::NodeNotFound(_))) => {
                return Ok(Timeline::default());
            }
            Err(e) => return Err(e),
        };
        // valid_from -> (latest believed tx_from, properties, valid_to).
        let mut by_vf: std::collections::HashMap<
            i64,
            (Timestamp, crate::core::property::PropertyMap, i64),
        > = std::collections::HashMap::new();
        for ver in h.versions {
            let tx_from = ver.temporal.transaction_time().start();
            if tx_from > as_of {
                continue;
            }
            let vf = ver.temporal.valid_time().start().wallclock();
            let vt = ver.temporal.valid_time().end().wallclock();
            match by_vf.get(&vf) {
                Some((existing_tx, _, _)) if *existing_tx >= tx_from => {}
                _ => {
                    by_vf.insert(vf, (tx_from, ver.properties, vt));
                }
            }
        }
        let changes = by_vf
            .into_iter()
            .map(|(valid_from, (_, properties, valid_to))| ChangePoint {
                valid_from,
                valid_to,
                properties,
            })
            .collect();
        Ok(Timeline::from_changes(changes))
    }

    /// Reconstruct an edge's believed presence intervals as of `as_of`: each
    /// believed version contributes its half-open valid interval
    /// `[valid_from, valid_to)` (an open interval ends at `i64::MAX`).
    ///
    /// As with [`node_timeline`](Self::node_timeline), a missing edge
    /// (`EdgeNotFound`) yields **empty** presence intervals (a gate that is
    /// never open); any other storage error is propagated (Issue #3379 review
    /// finding — do not conflate a genuine error with not-found).
    fn edge_presence(
        hist: &HistoricalStorage,
        edge_id: EdgeId,
        as_of: Timestamp,
    ) -> Result<crate::query::temporal_join::PresenceIntervals> {
        use crate::core::error::{Error, StorageError};
        use crate::query::temporal_join::PresenceIntervals;
        let h = match hist.get_edge_history(edge_id) {
            Ok(h) => h,
            Err(Error::Storage(StorageError::EdgeNotFound(_))) => {
                return Ok(PresenceIntervals::default());
            }
            Err(e) => return Err(e),
        };
        let mut by_vf: std::collections::HashMap<i64, (Timestamp, i64)> =
            std::collections::HashMap::new();
        for ver in h.versions {
            let tx_from = ver.temporal.transaction_time().start();
            if tx_from > as_of {
                continue;
            }
            let vf = ver.temporal.valid_time().start().wallclock();
            let vt = ver.temporal.valid_time().end().wallclock();
            match by_vf.get(&vf) {
                Some((existing_tx, _)) if *existing_tx >= tx_from => {}
                _ => {
                    by_vf.insert(vf, (tx_from, vt));
                }
            }
        }
        let intervals = by_vf.into_iter().map(|(vf, (_, vt))| (vf, vt)).collect();
        Ok(PresenceIntervals { intervals })
    }

    fn drain(&mut self) -> Result<()> {
        use crate::query::temporal_join::{
            self, AlignCoordinate, AlignMode, Participant, PresenceIntervals,
        };

        let input = match self.input.take() {
            Some(i) => i,
            None => return Ok(()),
        };

        let as_of = self.spec.as_of_system_time;
        let from = self.spec.range_start_micros;
        let to = self.spec.range_end_micros;

        // Phase 1: fully drain the upstream matched-participant stream into a
        // Vec of per-row resolved (node id + gating edge id) tuples, THEN drop
        // the input iterator, all BEFORE acquiring the `historical` read guard.
        // Holding a parking_lot read guard across `input.next()` risks a
        // recursive-read deadlock (an upstream iterator may itself take the
        // same lock) and starves writers; mirror the #3363 sibling which drains
        // first (Issue #3379 review finding — BLOCKER). A row whose participant
        // node id cannot be located is skipped whole (defensive against a
        // null/optional binding; the pattern shape normally guarantees it).
        struct ResolvedParticipant {
            node_id: NodeId,
            gate_edge_id: Option<EdgeId>,
        }
        let mut resolved_rows: Vec<Vec<ResolvedParticipant>> = Vec::new();
        {
            let mut input = input;
            while let Some(row) = input.next() {
                let row = row?;
                let mut resolved: Vec<ResolvedParticipant> =
                    Vec::with_capacity(self.spec.participants.len());
                let mut incomplete = false;
                for p in &self.spec.participants {
                    let Some(nid) = Self::participant_node_id(&row, p.node_source) else {
                        incomplete = true;
                        break;
                    };
                    let gate_edge_id = p
                        .edge_gate_path_index
                        .and_then(|idx| Self::gate_edge_id(&row, idx));
                    resolved.push(ResolvedParticipant {
                        node_id: nid,
                        gate_edge_id,
                    });
                }
                if !incomplete {
                    resolved_rows.push(resolved);
                }
            }
        }

        // How many participant slots name each node, so that phase 2 reads the
        // history of a node many rows share (the customer of 300 orders) once.
        let mut shared: HashMap<NodeId, SharedTimeline> = HashMap::new();
        for r in resolved_rows.iter().flatten() {
            shared
                .entry(r.node_id)
                .or_insert(SharedTimeline {
                    uses_left: 0,
                    timeline: None,
                })
                .uses_left += 1;
        }

        // Phase 2: acquire the `historical` read guard in a scoped block and
        // reconstruct each participant's believed timeline / gating-edge
        // presence, run the storage-free alignment, and materialize rows. No
        // `input.next()` runs while this guard is held.
        let mut rows: Vec<QueryRow> = Vec::new();
        let hist = self.historical.read();
        for resolved in &resolved_rows {
            // Stop and drop the read lock if the query deadline has passed.
            if let Some(deadline) = self.deadline.as_mut()
                && let Some(breach) = deadline.breached()
            {
                return Err(breach);
            }
            let mut node_ids: Vec<NodeId> = Vec::with_capacity(resolved.len());
            let mut participants: Vec<Participant> = Vec::with_capacity(resolved.len());
            for (p, r) in self.spec.participants.iter().zip(resolved) {
                node_ids.push(r.node_id);
                // A second slot of this row that names the same node (a
                // self-loop) finds the timeline taken, and reads its own.
                let kept = shared.get_mut(&r.node_id).and_then(|s| {
                    s.uses_left -= 1;
                    s.timeline.take()
                });
                let timeline = match kept {
                    Some(timeline) => timeline,
                    None => Self::node_timeline(&hist, r.node_id, as_of)?,
                };
                let gate: Option<PresenceIntervals> = match (p.edge_gate_path_index, r.gate_edge_id)
                {
                    (Some(_), Some(eid)) => Some(Self::edge_presence(&hist, eid, as_of)?),
                    _ => None,
                };
                participants.push(Participant { timeline, gate });
            }

            // Run the storage-free alignment for the requested mode.
            let aligned = match self.spec.mode {
                AlignMode::Events => {
                    temporal_join::align_events(&participants, self.spec.driver_index, from, to)
                }
                AlignMode::Overlap => temporal_join::align_overlap(&participants, from, to),
            }
            .map_err(temporal_join::align_error_to_query_error)?;

            // Materialize each aligned coordinate into a computed-column row.
            for arow in aligned {
                let mut columns: Vec<(String, PropertyValue)> = Vec::new();
                match arow.coordinate {
                    AlignCoordinate::Instant(t) => columns.push((
                        "align_valid_time".to_string(),
                        PropertyValue::String(Arc::from(
                            crate::query::temporal_window::format_rfc3339(t).as_str(),
                        )),
                    )),
                    AlignCoordinate::Interval { from: s, to: e } => {
                        columns.push((
                            "overlap_from".to_string(),
                            PropertyValue::String(Arc::from(
                                crate::query::temporal_window::format_rfc3339(s).as_str(),
                            )),
                        ));
                        columns.push((
                            "overlap_to".to_string(),
                            PropertyValue::String(Arc::from(
                                crate::query::temporal_window::format_rfc3339(e).as_str(),
                            )),
                        ));
                    }
                }

                for item in &self.spec.output_items {
                    let pidx = item.participant_index;
                    let value = match arow.sample_index.get(pidx).copied().flatten() {
                        None => PropertyValue::Null,
                        Some(sample_idx) => match &item.key {
                            None => {
                                // `RETURN v` (no key) -> the participant's node id.
                                PropertyValue::Int(node_ids[pidx].as_u64() as i64)
                            }
                            Some(key) => participants[pidx].timeline.changes[sample_idx]
                                .properties
                                .get(key.as_str())
                                .cloned()
                                .unwrap_or(PropertyValue::Null),
                        },
                    };
                    columns.push((item.output_name.clone(), value));
                }

                rows.push(QueryRow::from_columns(columns));
            }

            // Hand each timeline to the next row that needs it.
            for (node_id, participant) in node_ids.iter().zip(participants) {
                if let Some(s) = shared.get_mut(node_id)
                    && s.uses_left > 0
                {
                    s.timeline = Some(participant.timeline);
                }
            }
        }
        drop(hist);

        self.output = rows.into_iter();
        Ok(())
    }
}

impl ResultIterator for TemporalJoinIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        if !self.drained {
            self.drained = true;
            if let Err(e) = self.drain() {
                return Some(Err(e));
            }
        }
        self.output.next().map(Ok)
    }
}

/// A whole-row deduplication key for `DISTINCT`.
#[derive(PartialEq, Eq, Hash)]
enum DistinctRowKey {
    /// Keyed by the row's entity identity (node/edge id, or `None` for a null
    /// binding).
    Entity(Option<EntityId>),
    /// A computed row, keyed by its bound entities and its column values. Every
    /// row of one query has the same columns, so their names add nothing.
    Computed(Vec<Option<EntityId>>, Vec<ValueKey>),
}

/// `RETURN DISTINCT` iterator: yields each distinct row once, preserving first
/// occurrence order.
pub struct DistinctIterator {
    input: Box<dyn ResultIterator>,
    seen: HashSet<DistinctRowKey>,
}

impl DistinctIterator {
    /// Create a new DISTINCT iterator over `input`.
    pub fn new(input: Box<dyn ResultIterator>) -> Self {
        DistinctIterator {
            input,
            seen: HashSet::new(),
        }
    }

    fn key(row: &QueryRow) -> DistinctRowKey {
        if row.columns.is_none() && row.bindings.is_none() {
            return DistinctRowKey::Entity(row.entity.id());
        }
        let bound = row
            .bindings
            .iter()
            .flatten()
            .map(|(_, entity)| entity.id())
            .collect();
        let columns = row
            .columns
            .iter()
            .flatten()
            .map(|(_, value)| ValueKey::new(value))
            .collect();
        DistinctRowKey::Computed(bound, columns)
    }
}

impl ResultIterator for DistinctIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        loop {
            match self.input.next()? {
                Ok(row) => {
                    if self.seen.insert(Self::key(&row)) {
                        return Some(Ok(row));
                    }
                }
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

/// Resolve the write-time provenance bundle recorded on the version a row's
/// entity represents (node or edge), at the query's bi-temporal coordinate
/// (Issue #3354).
///
/// The entity's `current_version` already reflects an `AS OF` reconstruction
/// (mirroring [`FilterIterator::resolve_node_provenance`]), so provenance is
/// read as recorded at that coordinate. Returns `None` for an unattributed
/// version, a non-entity row, or a lookup error.
fn resolve_entity_provenance(
    entity: &EntityResult,
    historical: &Arc<RwLock<HistoricalStorage>>,
) -> Option<Provenance> {
    match entity {
        EntityResult::Node(n) => historical
            .read()
            .get_node_version_provenance(n.current_version)
            .ok()
            .flatten(),
        EntityResult::Edge(e) => historical
            .read()
            .get_edge_version_provenance(e.current_version)
            .ok()
            .flatten(),
        _ => None,
    }
}

/// Map a provenance field to its projected [`PropertyValue`] (Issue #3354).
///
/// An absent bundle, or a bundle missing the requested field, projects
/// [`PropertyValue::Null`] -- distinguishing "no value" from any real value,
/// exactly as the `WHERE` accessor semantics treat a missing field.
fn provenance_field_value(prov: Option<&Provenance>, field: ProvenanceField) -> PropertyValue {
    match field {
        ProvenanceField::Source => prov
            .and_then(Provenance::source)
            .map_or(PropertyValue::Null, |s| PropertyValue::String(s.into())),
        ProvenanceField::Confidence => prov
            .and_then(Provenance::confidence)
            .map_or(PropertyValue::Null, PropertyValue::Float),
        ProvenanceField::Reason => prov
            .and_then(Provenance::note)
            .map_or(PropertyValue::Null, |s| PropertyValue::String(s.into())),
    }
}

/// Provenance field value as an `Option`, collapsing [`PropertyValue::Null`]
/// (absent bundle or missing field) to `None` so a sort treats it as a null
/// (Issue #3354).
fn provenance_field_value_opt(
    prov: Option<&Provenance>,
    field: ProvenanceField,
) -> Option<PropertyValue> {
    match provenance_field_value(prov, field) {
        PropertyValue::Null => None,
        v => Some(v),
    }
}

/// Look up a value for ordering by column/property name: first a node property
/// (entity rows), then a computed aggregate column (`row.columns`) so ORDER BY
/// can sort grouped/aggregate rows by a group key or aggregate alias.
fn row_value<'a>(row: &'a QueryRow, key: &str) -> Option<&'a PropertyValue> {
    if let Some(v) = row_property(row, key) {
        return Some(v);
    }
    row.columns
        .as_ref()
        .and_then(|cols| cols.iter().find(|(k, _)| k == key).map(|(_, v)| v))
}

/// Resolve a reserved *structural* edge field to a synthetic [`PropertyValue`]
/// for edge-property WHERE / ORDER BY evaluation (Issue #3622).
///
/// Returns `None` for any key that is not a reserved structural field, so a
/// genuine user property falls through to the edge's `properties` map. Resolving
/// these reserved names against `properties` (where they never live) would
/// silently yield null and mis-evaluate every predicate/sort key on them -- the
/// exact silent-wrong-result the pre-#3622 rejection guarded against.
///
/// - `type` / `label` -> the edge's interned type string (compared / sorted as a
///   `String`).
/// - `source` / `target` -> the endpoint `NodeId` as its integer id.
/// - `id` -> the edge's own `EdgeId` as its integer id.
pub(crate) fn edge_structural_value(
    edge: &crate::core::graph::Edge,
    key: &str,
) -> Option<PropertyValue> {
    match key {
        "type" | "label" => GLOBAL_INTERNER.resolve_with(edge.label, |s| PropertyValue::from(s)),
        "source" => Some(PropertyValue::Int(edge.source.as_u64() as i64)),
        "target" => Some(PropertyValue::Int(edge.target.as_u64() as i64)),
        "id" => Some(PropertyValue::Int(edge.id.as_u64() as i64)),
        _ => None,
    }
}

/// The id of the last edge in a traversal path (the edge that reached the
/// path's final node), for attaching the single-hop traversed edge to a row
/// (Issue #3622). `None` when the path is absent or contains no edge.
fn last_edge_in_path(path: &Option<Vec<EntityId>>) -> Option<crate::core::EdgeId> {
    path.as_ref()?.iter().rev().find_map(|e| match e {
        EntityId::Edge(id) => Some(*id),
        EntityId::Node(_) => None,
    })
}

/// Resolve a [`SortKey::EdgeProperty`] key from a row's traversed edge side
/// channel (Issue #3622): reserved structural fields (via
/// [`edge_structural_value`], shadowing user props) first, then the edge's own
/// properties. `None` when the row has no edge channel or the key is absent, so
/// the row sorts as a null value. Returns a [`Cow`] so a user property is
/// borrowed, not cloned; only a synthesized structural value is
/// owned.
fn edge_sort_value<'a>(
    row: &'a QueryRow,
    key: &str,
) -> Option<std::borrow::Cow<'a, PropertyValue>> {
    use std::borrow::Cow;
    let edge = row.edge.as_ref()?;
    if let Some(v) = edge_structural_value(edge, key) {
        return Some(Cow::Owned(v));
    }
    edge.properties.get(key).map(Cow::Borrowed)
}

/// `ORDER BY` iterator: buffers the entire input and stably sorts it by one or
/// more keys in precedence order (first key primary), then streams the result.
///
/// Each key carries its own ascending/descending flag. Null placement follows
/// openCypher: a missing/null sort value orders **last** for an ascending key
/// and **first** for a descending key. Property keys fall back to computed
/// aggregate columns via [`row_value`], so grouped results can be ordered by a
/// group key or aggregate alias.
///
/// A sort key is read once per row, before the comparisons: reading one
/// looks the key's name up in the global interner, and a sort makes
/// `O(n log n)` comparisons.
pub struct SortIterator {
    input: Option<Box<dyn ResultIterator>>,
    keys: Vec<(SortKey, bool)>,
    /// The held rows. A returned row leaves `None` behind.
    rows: Vec<Option<QueryRow>>,
    /// Positions in `rows`, in output order.
    order: std::vec::IntoIter<usize>,
    drained: bool,
    /// Historical storage, needed only to resolve a [`SortKey::Provenance`] key
    /// (Issue #3354) from each row entity's write-time provenance. `None` when
    /// no provenance sort key is present (the common case), so an ordinary
    /// property/score sort never touches historical storage.
    historical: Option<Arc<RwLock<HistoricalStorage>>>,
    /// When `true`, a [`SortKey::Property`] on an EDGE row reads the edge's own
    /// properties (real edge-property `ORDER BY`, Issue #3622) instead of
    /// resolving to null. Set only by the executor when the sort's input subtree
    /// is rooted at an `EdgeScan` (the SQL `FROM edges` lane). Defaults to
    /// `false`, preserving the node-only sort-key extraction for AQL/Cypher.
    edge_mode: bool,
    /// The most rows the consumer will pull, from [`ResultIterator::limit_hint`]
    /// (an `ORDER BY ... LIMIT` puts `offset + count` here). `None` sorts
    /// every row.
    keep: Option<usize>,
    /// The most input rows held at once while draining. Tests read it to
    /// check that a top-N sort holds `keep` rows, not the whole input.
    #[cfg(test)]
    pub(crate) peak_held: usize,
    /// Sort-key reads so far, one per row and key. Tests read it to check
    /// that comparisons do not read keys.
    #[cfg(test)]
    pub(crate) key_reads: std::cell::Cell<usize>,
}

/// What one sort key reads on one row.
enum SortValue<'a> {
    /// A property, edge field or provenance field; `None` sorts as null.
    Property(Option<std::borrow::Cow<'a, PropertyValue>>),
    Score(Option<f32>),
    /// The wall-clock part of the row's timestamp.
    Timestamp(Option<i64>),
}

impl SortValue<'_> {
    fn into_owned(self) -> SortValue<'static> {
        match self {
            SortValue::Property(v) => {
                SortValue::Property(v.map(|v| std::borrow::Cow::Owned(v.into_owned())))
            }
            SortValue::Score(v) => SortValue::Score(v),
            SortValue::Timestamp(v) => SortValue::Timestamp(v),
        }
    }

    /// Order two values of the same key. Properties take openCypher order and
    /// null placement (see [`PropertyValue::sort_key_order`]). A NaN score
    /// orders as no score.
    fn compare(&self, other: &SortValue<'_>, descending: bool) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let ord = match (self, other) {
            (SortValue::Property(a), SortValue::Property(b)) => {
                return PropertyValue::sort_key_order(a.as_deref(), b.as_deref(), descending);
            }
            (SortValue::Score(a), SortValue::Score(b)) => {
                let (a, b) = (a.filter(|s| !s.is_nan()), b.filter(|s| !s.is_nan()));
                a.partial_cmp(&b).unwrap_or(Ordering::Equal)
            }
            (SortValue::Timestamp(a), SortValue::Timestamp(b)) => a.cmp(b),
            // One key reads one kind of value on every row.
            _ => Ordering::Equal,
        };
        if descending { ord.reverse() } else { ord }
    }
}

/// A row held by a top-N [`SortIterator`] drain.
struct TopRow {
    /// The row's sort values, in key order.
    values: Vec<SortValue<'static>>,
    /// The row's input position. It breaks key ties, so the top `keep` rows
    /// are the ones a stable sort puts first.
    seq: usize,
    row: QueryRow,
}

impl SortIterator {
    /// Create a new ORDER BY iterator sorting by `keys` (first = primary).
    ///
    /// Carries no historical handle, so a [`SortKey::Provenance`] key would
    /// resolve to null for every row. Use [`with_historical`](Self::with_historical)
    /// when an `ORDER BY` may reference a provenance accessor.
    pub fn new(input: Box<dyn ResultIterator>, keys: Vec<(SortKey, bool)>) -> Self {
        SortIterator {
            input: Some(input),
            keys,
            rows: Vec::new(),
            order: Vec::new().into_iter(),
            drained: false,
            historical: None,
            edge_mode: false,
            keep: None,
            #[cfg(test)]
            peak_held: 0,
            #[cfg(test)]
            key_reads: std::cell::Cell::new(0),
        }
    }

    /// Enable real edge-property ordering (Issue #3622): a [`SortKey::Property`]
    /// on an edge row reads the edge's own properties instead of resolving to
    /// null. The executor sets this only for a sort whose input stream is rooted
    /// at an `EdgeScan` (the SQL `FROM edges` lane). Node-row and aggregate
    /// column ordering are unchanged.
    #[must_use]
    pub fn order_by_edge_properties(mut self, enabled: bool) -> Self {
        self.edge_mode = enabled;
        self
    }

    /// Resolve the ordering value for a property key on a single row, honoring
    /// edge-property mode (Issue #3622): a node row (or aggregate column) uses
    /// the shared [`row_value`] lookup; an edge row in `edge_mode` reads its own
    /// properties, with the reserved structural fields
    /// (`type`/`label`/`source`/`target`/`id`) resolved against the edge struct
    /// (review fix) -- otherwise `ORDER BY type` would sort by a null key on
    /// every row. Structural values are synthesized owned, hence the [`Cow`].
    fn property_sort_value<'a>(
        &self,
        row: &'a QueryRow,
        prop: &str,
    ) -> Option<std::borrow::Cow<'a, PropertyValue>> {
        use std::borrow::Cow;
        if let Some(v) = row_value(row, prop) {
            return Some(Cow::Borrowed(v));
        }
        if self.edge_mode
            && let Some(edge) = row.entity.as_edge()
        {
            if let Some(v) = edge_structural_value(edge, prop) {
                return Some(Cow::Owned(v));
            }
            return edge.properties.get(prop).map(Cow::Borrowed);
        }
        None
    }

    /// Create a sort iterator with access to historical storage so a
    /// [`SortKey::Provenance`] key (Issue #3354) resolves each row entity's
    /// write-time provenance at the version the row represents.
    pub fn with_historical(
        input: Box<dyn ResultIterator>,
        keys: Vec<(SortKey, bool)>,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Self {
        SortIterator {
            input: Some(input),
            keys,
            rows: Vec::new(),
            order: Vec::new().into_iter(),
            drained: false,
            historical: Some(historical),
            edge_mode: false,
            keep: None,
            #[cfg(test)]
            peak_held: 0,
            #[cfg(test)]
            key_reads: std::cell::Cell::new(0),
        }
    }

    fn drain(&mut self) -> Result<()> {
        let mut input = match self.input.take() {
            Some(i) => i,
            None => return Ok(()),
        };
        let has_provenance_key = self
            .keys
            .iter()
            .any(|(k, _)| matches!(k, SortKey::Provenance(_)));
        // Rows that come in order: the first `keep` rows are the result. They
        // are still sorted below, in case a write changed one meanwhile.
        let enough = match self.keep {
            Some(keep) if input.in_sort_order() => keep,
            Some(keep) if !has_provenance_key => return self.drain_top(input.as_mut(), keep),
            _ => usize::MAX,
        };
        let mut rows = Vec::new();
        while rows.len() < enough
            && let Some(row) = input.next()
        {
            rows.push(Some(row?));
        }
        #[cfg(test)]
        {
            self.peak_held = rows.len();
        }
        self.output_sorted(rows, has_provenance_key);
        Ok(())
    }

    /// Stable-sort `rows` and make them the output.
    ///
    /// The sort moves row positions, not rows: every row's values are read
    /// first, in one pass, and stay borrowed from the rows while the
    /// positions are sorted.
    fn output_sorted(&mut self, rows: Vec<Option<QueryRow>>, has_provenance_key: bool) {
        let width = self.keys.len();
        let mut order: Vec<usize> = (0..rows.len()).collect();
        // A row on its own has nothing to be compared with.
        if order.len() > 1 {
            let mut values = Vec::with_capacity(rows.len() * width);
            for row in rows.iter().flatten() {
                // A provenance read takes the `historical` lock (Issue #3354),
                // so a row resolves its bundle once for all its keys.
                let provenance = match &self.historical {
                    Some(historical) if has_provenance_key => {
                        resolve_entity_provenance(&row.entity, historical)
                    }
                    _ => None,
                };
                values.extend(
                    self.keys
                        .iter()
                        .map(|(key, _)| self.sort_value(row, key, provenance.as_ref())),
                );
            }
            let values_of = |i: usize| &values[i * width..(i + 1) * width];
            order.sort_by(|&a, &b| self.cmp_values(values_of(a), values_of(b)));
        }
        self.rows = rows;
        self.order = order.into_iter();
    }

    /// Drain the input keeping only the `keep` rows a stable sort would put
    /// first, in that order (`ORDER BY ... LIMIT`).
    ///
    /// Rows are held as they come until there are more than `keep`. If the
    /// input ends first, they are stable-sorted ([`Self::output_sorted`]).
    /// Otherwise they become a max-heap on (sort keys, input position), and
    /// each later row is compared with the heap's largest row: it replaces
    /// that row if it orders before it, else it is dropped.
    /// A later row that ties with a kept row orders after it, as in a stable
    /// sort, so the kept rows and their order are the stable sort's first
    /// `keep` rows. The sort holds at most `keep + 1` rows and compares most
    /// rows once, not `log n` times.
    ///
    /// Every input row is still pulled, so an input error is returned as
    /// before, and `keep == 0` still drains the input.
    fn drain_top(&mut self, input: &mut dyn ResultIterator, keep: usize) -> Result<()> {
        let mut rows = Vec::new();
        let mut heap: Vec<TopRow> = Vec::new();
        let mut seq = 0_usize;
        while let Some(row) = input.next() {
            let row = row?;
            if heap.is_empty() {
                if rows.len() < keep {
                    rows.push(Some(row));
                    seq += 1;
                    continue;
                }
                if keep == 0 {
                    continue;
                }
                // One row past `keep`: from here on, only the top rows matter.
                heap = std::mem::take(&mut rows)
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .map(|(seq, row)| TopRow {
                        values: self.owned_values(&row).collect(),
                        seq,
                        row,
                    })
                    .collect();
                for i in (0..heap.len() / 2).rev() {
                    self.sift_down(&mut heap, i);
                }
            }
            // A tie drops the new row: its input position is the larger one.
            let largest = &mut heap[0];
            if self.cmp_row(&row, &largest.values).is_lt() {
                largest.values.clear();
                largest.values.extend(self.owned_values(&row));
                largest.seq = seq;
                largest.row = row;
                self.sift_down(&mut heap, 0);
            }
            seq += 1;
        }
        #[cfg(test)]
        {
            self.peak_held = rows.len().max(heap.len() + usize::from(!heap.is_empty()));
        }
        if heap.is_empty() {
            // The input fit in `keep` rows: the same stable sort as `drain`.
            self.output_sorted(rows, false);
            return Ok(());
        }
        // Heap sort: move the largest row to the end until the heap is empty.
        for end in (1..heap.len()).rev() {
            heap.swap(0, end);
            self.sift_down(&mut heap[..end], 0);
        }
        self.order = (0..heap.len()).collect::<Vec<_>>().into_iter();
        self.rows = heap.into_iter().map(|top| Some(top.row)).collect();
        Ok(())
    }

    /// Order two held rows by the sort keys, then by input position.
    fn cmp_top(&self, a: &TopRow, b: &TopRow) -> std::cmp::Ordering {
        self.cmp_values(&a.values, &b.values)
            .then(a.seq.cmp(&b.seq))
    }

    /// Restore the max-heap order ([`Self::cmp_top`]) below `i`.
    fn sift_down(&self, heap: &mut [TopRow], mut i: usize) {
        loop {
            let left = 2 * i + 1;
            if left >= heap.len() {
                return;
            }
            let right = left + 1;
            let child = if right < heap.len() && self.cmp_top(&heap[right], &heap[left]).is_gt() {
                right
            } else {
                left
            };
            if self.cmp_top(&heap[child], &heap[i]).is_gt() {
                heap.swap(i, child);
                i = child;
            } else {
                return;
            }
        }
    }

    /// Order two rows by their values, first key first.
    fn cmp_values(&self, a: &[SortValue<'_>], b: &[SortValue<'_>]) -> std::cmp::Ordering {
        self.keys
            .iter()
            .zip(a.iter().zip(b))
            .map(|((_, descending), (a, b))| a.compare(b, *descending))
            .find(|ord| ord.is_ne())
            .unwrap_or(std::cmp::Ordering::Equal)
    }

    /// Order `row` against the values of a held row. Reads a key of `row`
    /// only when every key before it ties.
    fn cmp_row(&self, row: &QueryRow, held: &[SortValue<'_>]) -> std::cmp::Ordering {
        self.keys
            .iter()
            .zip(held)
            .map(|((key, descending), held)| {
                self.sort_value(row, key, None).compare(held, *descending)
            })
            .find(|ord| ord.is_ne())
            .unwrap_or(std::cmp::Ordering::Equal)
    }

    /// The values of `row` for every key, not borrowed from it. A top-N sort
    /// has no provenance key.
    fn owned_values<'s>(
        &'s self,
        row: &'s QueryRow,
    ) -> impl Iterator<Item = SortValue<'static>> + 's {
        self.keys
            .iter()
            .map(|(key, _)| self.sort_value(row, key, None).into_owned())
    }

    /// Read `key` on `row`. `provenance` is the row entity's write-time
    /// bundle, resolved by the caller when a [`SortKey::Provenance`] key is
    /// present (Issue #3354).
    fn sort_value<'a>(
        &self,
        row: &'a QueryRow,
        key: &SortKey,
        provenance: Option<&Provenance>,
    ) -> SortValue<'a> {
        #[cfg(test)]
        self.key_reads.set(self.key_reads.get() + 1);
        match key {
            SortKey::Property(prop) => SortValue::Property(self.property_sort_value(row, prop)),
            SortKey::EdgeProperty(prop) => SortValue::Property(edge_sort_value(row, prop)),
            SortKey::Provenance(field) => SortValue::Property(
                provenance_field_value_opt(provenance, *field).map(std::borrow::Cow::Owned),
            ),
            SortKey::Score => SortValue::Score(row.score),
            SortKey::Timestamp => SortValue::Timestamp(row.timestamp.map(|t| t.wallclock())),
        }
    }
}

impl ResultIterator for SortIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        if !self.drained {
            self.drained = true;
            if let Err(e) = self.drain() {
                return Some(Err(e));
            }
        }
        let next = self.order.next()?;
        self.rows.get_mut(next)?.take().map(Ok)
    }

    /// Keep only the first `max_rows` sorted rows (see [`Self::drain_top`]).
    /// The smallest hint wins; a hint after the first `next` is ignored.
    fn limit_hint(&mut self, max_rows: usize) {
        if !self.drained {
            self.keep = Some(self.keep.map_or(max_rows, |k| k.min(max_rows)));
        }
    }
}

/// Provenance-projection iterator (Issue #3354): for each input row, resolves
/// the row entity's write-time provenance and attaches one output column per
/// projected accessor (`RETURN source(n)`, `RETURN n, confidence(n) AS conf`).
///
/// When the projection names a bare entity variable (`entity_binding`), the row
/// is emitted through the **bindings + columns** shape so the entity stays
/// observable alongside the projected columns (mirroring the multi-variable /
/// aggregation row shape, and keeping the entity from being dropped by a
/// columns-only consumer); otherwise a pure columns row is produced. The score,
/// path, and timestamp of the input row are preserved.
///
/// Runs last in the pipeline (after Sort/Skip/Limit), so it is 1:1 and never
/// perturbs ordering or pagination.
pub struct ProvenanceProjectIterator {
    input: Box<dyn ResultIterator>,
    projection: ProvenanceProjection,
    historical: Arc<RwLock<HistoricalStorage>>,
}

impl ProvenanceProjectIterator {
    /// Create a provenance-projection iterator resolving against `historical`.
    pub fn new(
        input: Box<dyn ResultIterator>,
        projection: ProvenanceProjection,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Self {
        ProvenanceProjectIterator {
            input,
            projection,
            historical,
        }
    }

    /// Build the projected columns for one row's entity, consuming the input
    /// row (it is 1:1 replaced by the projected row).
    fn project_row(&self, row: QueryRow) -> QueryRow {
        let prov = resolve_entity_provenance(&row.entity, &self.historical);
        let projected: Vec<(String, PropertyValue)> = self
            .projection
            .items
            .iter()
            .map(|item| {
                (
                    item.output_name.clone(),
                    provenance_field_value(prov.as_ref(), item.field),
                )
            })
            .collect();

        // Preserve any bare entity via the bindings channel so it survives
        // columns-only consumers (e.g. the MCP serializer); otherwise emit a
        // pure columns row like aggregation output.
        let bindings = self
            .projection
            .entity_binding
            .as_ref()
            .map(|var| vec![(var.clone(), row.entity.clone())]);

        // Defense-in-depth (Issue #3354 findings #5/#7): MERGE onto any
        // pre-existing columns rather than overwriting them. No upstream op
        // currently populates `columns` before this iterator, but merging keeps
        // the projection strictly additive if one ever does.
        let mut columns = row.columns.unwrap_or_default();
        columns.extend(projected);

        QueryRow {
            entity: EntityResult::Null,
            score: row.score,
            path: row.path,
            timestamp: row.timestamp,
            columns: Some(columns),
            bindings,
            edge: row.edge,
            valid_instants: row.valid_instants,
            crossed: row.crossed,
            entity_names: Vec::new(),
        }
    }
}

impl ResultIterator for ProvenanceProjectIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        match self.input.next()? {
            Ok(row) => Some(Ok(self.project_row(row))),
            Err(e) => Some(Err(e)),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.input.size_hint()
    }
}

/// Drain `input` and count its rows.
pub(super) fn count_rows(input: &mut dyn ResultIterator) -> Result<i64> {
    let mut count = 0;
    while let Some(row) = input.next() {
        row?;
        count += 1;
    }
    Ok(count)
}

/// The result row of a [`CountIterator`].
pub(super) fn count_row(count: i64) -> QueryRow {
    QueryRow::from_columns(vec![("count".to_string(), PropertyValue::Int(count))])
}

/// `Count` aggregate iterator: drains the input and yields a single computed
/// row with the total row count under the column name `count`.
pub struct CountIterator {
    input: Option<Box<dyn ResultIterator>>,
    done: bool,
}

impl CountIterator {
    /// Create a new count iterator over `input`.
    pub fn new(input: Box<dyn ResultIterator>) -> Self {
        CountIterator {
            input: Some(input),
            done: false,
        }
    }
}

impl ResultIterator for CountIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        if self.done {
            return None;
        }
        self.done = true;
        let mut input = self.input.take()?;
        Some(count_rows(input.as_mut()).map(count_row))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (usize::from(!self.done), Some(usize::from(!self.done)))
    }
}

mod property_order;
mod range_traversal;
mod temporal_edge_scan;
mod value_key;
mod variables;
mod vector_score;
pub(crate) use value_key::ValueKey;
pub use variables::VariableIterator;
pub use vector_score::VectorScoreIterator;

#[cfg(test)]
mod aggregate_tests;
#[cfg(test)]
mod count_tests;
#[cfg(test)]
mod project_tests;
#[cfg(test)]
mod sort_limit_tests;
#[cfg(test)]
mod sort_model_tests;
#[cfg(test)]
mod temporal_join_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod window_tests;
