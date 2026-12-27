//! One page of a cursor scan over a query.
//!
//! A query can be paged when its rows come out in the order of its node scan,
//! and each row depends on one scanned node only. A page then resumes at a
//! node: the scan starts there, and earlier nodes are not read again. The
//! position also counts the rows of that node that earlier pages returned,
//! because one node can give many rows (one per edge of a hop).
//!
//! The scan must read a fixed point in time. Otherwise a write between two
//! pages changes how many rows a node gives.

use std::ops::Range;
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};

use super::iterators::{ResultIterator, TemporalNodeScanIterator, is_missing_at_time};
use super::{QueryExecutor, QueryRow};
use crate::core::error::{Error, QueryError, Result};
use crate::query::planner::physical::{OptionalPhysicalStep, PhysicalOp, PhysicalPlan};
use crate::storage::historical::{HistoricalStorage, NO_END, NodeCandidates};

/// How many candidate ids a paged scan looks up at a time.
const CANDIDATE_CHUNK: usize = 256;

/// Where a page of a query starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PagePosition {
    /// The id the node scan starts at.
    pub(crate) from: u64,
    /// The id the node scan ends before.
    pub(crate) until: u64,
    /// Rows to drop first: those of node `from` that earlier pages returned.
    /// A query that starts at given nodes has no scan, so this counts all its
    /// earlier rows.
    pub(crate) skip: usize,
    /// Rows the `SKIP` of the query still drops.
    pub(crate) offset: usize,
    /// Rows the `LIMIT` of the query still allows. `usize::MAX` means no
    /// limit.
    pub(crate) remaining: usize,
}

/// The rows of one page.
#[derive(Debug)]
pub(crate) struct QueryPage {
    pub(crate) rows: Vec<QueryRow>,
    /// For each row, the position of a page that starts with it.
    pub(crate) starts: Vec<PagePosition>,
    /// Where the next page starts. `None` when this page is the last one.
    pub(crate) next: Option<PagePosition>,
}

/// What the node scan of a page reports while the page pulls rows from it.
#[derive(Debug, Default)]
struct ScanProgress {
    /// The node of the last row the scan gave.
    node: u64,
    /// Set at the end of the scan when more candidates follow: the id to
    /// resume at.
    resume_from: Option<u64>,
}

/// The start of a paged node scan, and its progress.
pub(super) struct PageScan {
    ids: Range<u64>,
    progress: Arc<Mutex<ScanProgress>>,
}

/// A point-in-time node scan over a range of ids.
pub(super) struct PageScanIterator {
    /// Reads and filters one candidate. It has no candidates of its own.
    scan: TemporalNodeScanIterator,
    candidates: NodeCandidates,
    historical: Arc<RwLock<HistoricalStorage>>,
    progress: Arc<Mutex<ScanProgress>>,
}

impl PageScanIterator {
    pub(super) fn new(
        scan: TemporalNodeScanIterator,
        historical: Arc<RwLock<HistoricalStorage>>,
        page: &PageScan,
    ) -> Self {
        let candidates = NodeCandidates::within(page.ids.clone(), &historical.read());
        Self {
            scan,
            candidates,
            historical,
            progress: Arc::clone(&page.progress),
        }
    }
}

impl ResultIterator for PageScanIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        let historical = self.historical.read();
        while let Some(id) = self.candidates.next(&historical, CANDIDATE_CHUNK) {
            match self.scan.filter_node(id, &historical) {
                None => {}
                Some(Err(e)) if is_missing_at_time(&e) => {}
                Some(row) => {
                    self.progress.lock().node = id.as_u64();
                    return Some(row);
                }
            }
        }
        self.progress.lock().resume_from = self.candidates.resume_from(&historical);
        None
    }
}

impl QueryExecutor {
    /// Run `plan` from `start` (the beginning when `None`) and return up to
    /// `limit` rows.
    ///
    /// A page can have fewer than `limit` rows, or none, and still have a next
    /// page: one page reads at most `max_schema_as_of_entities` candidates.
    ///
    /// # Errors
    ///
    /// `UnsupportedFeature` when the plan cannot resume at a node. See
    /// [`split_limit`].
    pub(crate) fn execute_page(
        mut self,
        plan: PhysicalPlan,
        start: Option<PagePosition>,
        limit: usize,
    ) -> Result<QueryPage> {
        let (root, window) = split_limit(plan.root)?;
        let mut at = start.unwrap_or(PagePosition {
            from: 0,
            until: NO_END,
            skip: 0,
            offset: window.offset,
            remaining: window.count,
        });
        let progress = Arc::new(Mutex::new(ScanProgress {
            node: at.from,
            resume_from: None,
        }));
        self.page = Some(PageScan {
            ids: at.from..at.until,
            progress: Arc::clone(&progress),
        });
        let mut results = self.execute(PhysicalPlan { root, ..plan })?;

        let mut rows = Vec::new();
        let mut starts = Vec::new();
        let mut returned_before = at.skip;
        at.skip = 0;
        while at.remaining > 0 {
            let Some(row) = results.next() else {
                let resume_from = progress.lock().resume_from;
                let next = resume_from.map(|from| PagePosition {
                    from,
                    skip: 0,
                    ..at
                });
                return Ok(QueryPage { rows, starts, next });
            };
            let row = row?;
            if rows.len() >= limit {
                // This row proves that the page is not the last one.
                return Ok(QueryPage {
                    rows,
                    starts,
                    next: Some(at),
                });
            }
            let node = progress.lock().node;
            if node != at.from {
                at.from = node;
                at.skip = 0;
            }
            let start = at;
            at.skip += 1;
            if returned_before > 0 {
                returned_before -= 1;
            } else if at.offset > 0 {
                at.offset -= 1;
            } else {
                if at.remaining != usize::MAX {
                    at.remaining -= 1;
                }
                rows.push(row);
                starts.push(start);
            }
        }
        Ok(QueryPage {
            rows,
            starts,
            next: None,
        })
    }
}

/// Whether several scans can share the plan `root`, each over its own range of start
/// nodes. `false` for a plan that starts at given nodes, which has no scan to
/// split.
///
/// # Errors
///
/// `UnsupportedFeature` for a plan that cannot be paged (see [`split_limit`])
/// or that has a `SKIP` or `LIMIT`, which counts rows over the whole result.
pub(crate) fn is_splittable(root: PhysicalOp) -> Result<bool> {
    let (root, window) = split_limit(root)?;
    if window != RowWindow::ALL {
        return Err(Error::Query(QueryError::UnsupportedFeature {
            feature: "parallel cursors over a query with SKIP or LIMIT; the cursors cannot count \
                      rows together. Remove SKIP and LIMIT, or use one cursor"
                .to_string(),
        }));
    }
    check_resumable(&root).map(|start| start == ScanStart::AnyNode)
}

/// Where the rows of a plan start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanStart {
    AnyNode,
    GivenNodes,
}

/// The `SKIP` and `LIMIT` of a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowWindow {
    offset: usize,
    count: usize,
}

impl RowWindow {
    /// No `SKIP` and no `LIMIT`.
    const ALL: Self = Self {
        offset: 0,
        count: usize::MAX,
    };
}

/// Take the `SKIP` / `LIMIT` operators off a plan that can be paged.
///
/// They count rows across pages, so the page applies them itself. The
/// operators above them turn one row into one row, so the order does not
/// matter.
///
/// # Errors
///
/// `UnsupportedFeature` for an operator that reads all its input first or
/// remembers earlier rows (`ORDER BY`, `DISTINCT`, aggregates, vector
/// search), and for a `LIMIT` in the middle of a query.
fn split_limit(root: PhysicalOp) -> Result<(PhysicalOp, RowWindow)> {
    let mut window = RowWindow::ALL;
    let root = take_limits(root, &mut window)?;
    Ok((root, window))
}

fn take_limits(op: PhysicalOp, window: &mut RowWindow) -> Result<PhysicalOp> {
    Ok(match op {
        PhysicalOp::Limit {
            input,
            count,
            offset,
        } => {
            // `window` applies to the output of this operator.
            window.count = window.count.min(count.saturating_sub(window.offset));
            window.offset = window.offset.saturating_add(offset);
            take_limits(*input, window)?
        }
        PhysicalOp::Project { input, properties } => PhysicalOp::Project {
            input: Box::new(take_limits(*input, window)?),
            properties,
        },
        PhysicalOp::ProjectProvenance { input, projection } => PhysicalOp::ProjectProvenance {
            input: Box::new(take_limits(*input, window)?),
            projection,
        },
        PhysicalOp::Variables { input, op } => PhysicalOp::Variables {
            input: Box::new(take_limits(*input, window)?),
            op,
        },
        other => {
            check_resumable(&other)?;
            other
        }
    })
}

/// Check that each row of `op` comes from one start node, in scan order.
fn check_resumable(op: &PhysicalOp) -> Result<ScanStart> {
    let reason = match op {
        PhysicalOp::TemporalNodeScan { .. } => return Ok(ScanStart::AnyNode),
        PhysicalOp::TemporalNodeLookup { .. } => return Ok(ScanStart::GivenNodes),
        PhysicalOp::Filter { input, .. }
        | PhysicalOp::IndexedTraversal { input, .. }
        | PhysicalOp::Project { input, .. }
        | PhysicalOp::ProjectProvenance { input, .. }
        | PhysicalOp::Variables { input, .. } => return check_resumable(input),
        PhysicalOp::OptionalApply { input, steps } => match steps.first() {
            // It gives one null row when no node of the whole scan matches.
            Some(OptionalPhysicalStep::Scan) => "a query that starts with OPTIONAL MATCH",
            _ => return check_resumable(input),
        },
        PhysicalOp::Sort { .. } => "ORDER BY",
        PhysicalOp::Distinct { .. } => "DISTINCT",
        PhysicalOp::Count { .. }
        | PhysicalOp::Aggregate { .. }
        | PhysicalOp::TemporalWindowAggregate { .. } => "an aggregate",
        PhysicalOp::Limit { .. } => "a LIMIT or SKIP before the end of the query",
        PhysicalOp::VectorRerank { .. }
        | PhysicalOp::ExactVectorSearch { .. }
        | PhysicalOp::HnswSearch { .. }
        | PhysicalOp::SimilarToNode { .. }
        | PhysicalOp::TemporalVectorSearch { .. } => "a vector search or ranking",
        _ => "this query",
    };
    Err(Error::Query(QueryError::UnsupportedFeature {
        feature: format!(
            "cursor paging over {reason}; a cursor needs rows in the order of the node scan. Run \
             the query without use_cursor and narrow it with LIMIT"
        ),
    }))
}

#[cfg(test)]
mod tests;
