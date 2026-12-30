//! Runs the row-by-row part of a plan on several cores.
//!
//! A scan, and the filters, hops and projections directly over it, turn each
//! start node into rows without looking at any other start node. So the start
//! nodes split into chunks, and each chunk runs its own copy of those
//! operators. The rows come out chunk by chunk, in the order one core gives
//! them, so an operator above (a sort, a count, a `LIMIT`) sees the same input.
//!
//! A row costs time to pass from one core to another. So an operator that turns
//! many rows into few runs in each chunk first, and once more over the results:
//! `DISTINCT`, the top rows of an `ORDER BY ... LIMIT`, the nearest vectors, a
//! count and the aggregates.
//!
//! The first chunk runs on the calling thread and streams its rows. A small
//! query, or one with a small `LIMIT`, never reaches the pool. The next chunk
//! is timed, and a query whose rows cost less to compute than to pass on stays
//! on the calling thread.
//!
//! The pool is not rayon's global one. A query task waits for the historical
//! read lock. Other code holds that lock while it waits for work on the global
//! pool, so query tasks there could block each other forever.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rayon::prelude::*;
use rayon::{ThreadPool, ThreadPoolBuilder};

use super::iterators::{
    Aggregation, DeadlinePoll, DeadlinePollIterator, NodeScanIterator, ResultIterator, count_row,
    count_rows, is_resource_exhausted,
};
use super::{QueryExecutor, QueryRow, RowNeeds};
use crate::core::error::{Error, Result};
use crate::core::id::NodeId;
use crate::query::planner::physical::{OptionalPhysicalStep, PhysicalOp};

/// Start-node ids in one chunk.
pub(super) const CHUNK_IDS: usize = 1024;

/// The most rows one chunk buffers before the caller reads them. A hop can
/// give many rows for each start node.
const CHUNK_ROWS: usize = 2048;

/// A chunk that takes less time is not worth a trip to the pool.
const MIN_CHUNK_TIME: Duration = Duration::from_micros(200);

/// The time to compute one row above which it is worth passing rows between
/// cores. Passing one costs about half of this.
const MIN_ROW_TIME: Duration = Duration::from_micros(1);

/// The start nodes a scan reads, in the order it reads them.
#[derive(Debug, Clone)]
pub(super) enum StartIds {
    /// Every node with an id in the range.
    Range(Range<u64>),
    /// These nodes.
    List(Vec<NodeId>),
}

impl StartIds {
    /// Split into chunks of [`CHUNK_IDS`] ids. There is always a first one.
    fn into_chunks(self) -> VecDeque<Self> {
        let mut chunks: VecDeque<Self> = match self {
            Self::Range(ids) => ids
                .clone()
                .step_by(CHUNK_IDS)
                .map(|start| {
                    let end = start.saturating_add(CHUNK_IDS as u64).min(ids.end);
                    Self::Range(start..end)
                })
                .collect(),
            Self::List(ids) => ids
                .chunks(CHUNK_IDS)
                .map(|ids| Self::List(ids.to_vec()))
                .collect(),
        };
        if chunks.is_empty() {
            chunks.push_back(Self::List(Vec::new()));
        }
        chunks
    }
}

/// The threads that run query chunks, shared by all databases of the process.
/// `None` on a machine with one core, or when the threads cannot start.
fn query_pool() -> Option<&'static ThreadPool> {
    static POOL: OnceLock<Option<ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism().map_or(1, usize::from);
        if threads < 2 {
            return None;
        }
        ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|n| format!("aletheia-query-{n}"))
            .build()
            .ok()
    })
    .as_ref()
}

/// The scan that `op` reads row by row, and whether a step over the scan does
/// more than list its rows. `None` when the rows of `op` do not each come from
/// one start node of a scan.
fn row_local_scan(op: &PhysicalOp) -> Option<(&PhysicalOp, bool)> {
    match op {
        PhysicalOp::NodeScan { .. }
        | PhysicalOp::PropertyScan { .. }
        | PhysicalOp::PropertyRangeScan { .. }
        | PhysicalOp::PropertyValuesScan { .. }
        | PhysicalOp::PatternEndScan { .. }
        | PhysicalOp::NodeLookup { .. } => Some((op, false)),
        PhysicalOp::TemporalNodeScan { .. } | PhysicalOp::TemporalNodeRangeScan { .. } => {
            Some((op, true))
        }
        PhysicalOp::Project { input, .. } | PhysicalOp::Variables { input, .. } => {
            row_local_scan(input)
        }
        // It gives one null row when no node of the whole scan matches.
        PhysicalOp::OptionalApply { steps, .. }
            if matches!(steps.first(), Some(OptionalPhysicalStep::Scan)) =>
        {
            None
        }
        PhysicalOp::Filter { input, .. }
        | PhysicalOp::IndexedTraversal { input, .. }
        | PhysicalOp::ProjectProvenance { input, .. }
        | PhysicalOp::VectorScore { input, .. }
        | PhysicalOp::OptionalApply { input, .. } => {
            row_local_scan(input).map(|(scan, _)| (scan, true))
        }
        _ => None,
    }
}

impl QueryExecutor {
    /// Build `op` to run on several cores, or return `None` when it cannot
    /// or when there is too little to split.
    pub(super) fn build_parallel(
        &self,
        op: &PhysicalOp,
        needs: RowNeeds,
    ) -> Result<Option<Box<dyn ResultIterator>>> {
        if !(self.config.parallel || needs.parallel)
            || self.page.is_some()
            || self.start_ids.is_some()
        {
            return Ok(None);
        }
        Ok(Some(match op {
            PhysicalOp::Count { input } => {
                let Some(chunks) = self.chunks(input, needs)? else {
                    return Ok(None);
                };
                Box::new(ParallelFold::new(chunks, Fold::Count))
            }
            PhysicalOp::Aggregate {
                input,
                group_keys,
                aggregates,
            } => {
                let Some(chunks) = self.chunks(input, needs)? else {
                    return Ok(None);
                };
                let fold = Aggregation::new(group_keys.clone(), aggregates.clone());
                Box::new(ParallelFold::new(chunks, Fold::Aggregate(fold)))
            }
            PhysicalOp::Sort { input, .. } => {
                let Some(chunks) = self.chunks(input, needs)? else {
                    return Ok(None);
                };
                Box::new(ParallelSort {
                    executor: self.share(),
                    sort: op.clone(),
                    needs,
                    keep: None,
                    chunks: Some(chunks),
                    sorted: None,
                })
            }
            PhysicalOp::Distinct { input }
            | PhysicalOp::VectorRerank { input, .. }
            | PhysicalOp::ExactVectorSearch { input, .. } => {
                let Some(mut chunks) = self.chunks(input, needs)? else {
                    return Ok(None);
                };
                chunks.pipeline.op = op.clone();
                if let PhysicalOp::VectorRerank { score_alias, .. } = &mut chunks.pipeline.op {
                    // The outer operator adds the column.
                    *score_alias = None;
                }
                let rows = self.poll_deadline_between(op, Box::new(ParallelScan::new(chunks)?));
                self.build_pipe(op, rows, needs)?
            }
            _ => match row_local_scan(op) {
                Some((_, true)) => match self.chunks(op, needs)? {
                    Some(chunks) => Box::new(ParallelScan::new(chunks)?),
                    None => return Ok(None),
                },
                _ => return Ok(None),
            },
        }))
    }

    /// Split the rows of `op` into chunks. `None` when they do not split, or
    /// when there is nothing to split or no pool.
    fn chunks(&self, op: &PhysicalOp, needs: RowNeeds) -> Result<Option<Chunks>> {
        let Some((scan, _)) = row_local_scan(op) else {
            return Ok(None);
        };
        let Some(pool) = query_pool() else {
            return Ok(None);
        };
        let Some(ids) = self.start_ids_of(scan)? else {
            return Ok(None);
        };
        let mut executor = self.share();
        // A missed deadline stops every chunk but counts once, in
        // `Chunks::stop`.
        executor.config.counters = None;
        Ok(Some(Chunks {
            pipeline: Pipeline {
                executor,
                op: op.clone(),
                needs,
            },
            waiting: ids.into_chunks(),
            pool,
            always: needs.parallel,
            deadline: self.deadline_poll(),
        }))
    }

    /// The start nodes of `scan`. `None` when there are too few to split.
    fn start_ids_of(&self, scan: &PhysicalOp) -> Result<Option<StartIds>> {
        Ok(match scan {
            PhysicalOp::NodeScan { label, .. } => self
                .scan_range(label.as_ref())
                .filter(|ids| ids.end - ids.start > CHUNK_IDS as u64)
                .map(StartIds::Range),
            PhysicalOp::PatternEndScan {
                label,
                hops,
                end,
                max_edges,
                ..
            } => match self.pattern_start_ids(hops, end, *max_edges)? {
                Some(ids) => Some(StartIds::List(ids)),
                // Also when there are few: `None` here would repeat the walk.
                None => self.scan_range(label.as_ref()).map(StartIds::Range),
            },
            PhysicalOp::NodeLookup { node_ids } if node_ids.len() <= CHUNK_IDS => None,
            PhysicalOp::NodeLookup { .. }
            | PhysicalOp::PropertyScan { .. }
            | PhysicalOp::PropertyRangeScan { .. }
            | PhysicalOp::PropertyValuesScan { .. } => self.indexed_ids(scan).map(StartIds::List),
            _ => Some(StartIds::List(self.temporal_scan_candidates())),
        })
    }

    /// The ids that a scan of `label` reads. `None` when the id space is sparse:
    /// such a scan reads pages, not a range.
    fn scan_range(&self, label: Option<&String>) -> Option<Range<u64>> {
        NodeScanIterator::new(label.cloned(), Arc::clone(&self.current)).id_range()
    }

    /// Another executor over the same storage and with the same settings.
    fn share(&self) -> Self {
        Self {
            current: Arc::clone(&self.current),
            historical: Arc::clone(&self.historical),
            config: self.config.clone(),
            scope: self.scope.clone(),
            resolved_scope: self.resolved_scope.clone(),
            page: None,
            start_ids: None,
        }
    }
}

/// The operators that every chunk runs.
struct Pipeline {
    executor: QueryExecutor,
    op: PhysicalOp,
    needs: RowNeeds,
}

impl Pipeline {
    fn start(&self, ids: StartIds) -> Result<Box<dyn ResultIterator>> {
        let mut executor = self.executor.share();
        executor.start_ids = Some(ids);
        executor.build_op(&self.op, &mut None, 0, self.needs)
    }

    /// [`Self::start`] for a caller that drains the rows, which polls the
    /// deadline on each one.
    fn start_drained(&self, ids: StartIds) -> Result<Box<dyn ResultIterator>> {
        let rows = self.start(ids)?;
        Ok(match self.executor.deadline_poll() {
            Some(poll) => Box::new(DeadlinePollIterator::new(rows, poll)),
            None => rows,
        })
    }

    /// Buffer up to `max_rows` rows of `chunk`, if it has none.
    fn fill(&self, chunk: &mut Chunk, max_rows: usize) {
        if !chunk.rows.is_empty() {
            return;
        }
        let mut rows = match std::mem::replace(&mut chunk.state, ChunkState::Done) {
            ChunkState::Waiting(ids) => match self.start(ids) {
                Ok(rows) => rows,
                Err(e) => return chunk.rows.push_back(Err(e)),
            },
            ChunkState::Running(rows) => rows,
            ChunkState::Done => return,
        };
        while chunk.rows.len() < max_rows {
            let Some(row) = rows.next() else { return };
            let failed = row.is_err();
            chunk.rows.push_back(row);
            if failed {
                break;
            }
        }
        chunk.state = ChunkState::Running(rows);
    }
}

/// A plan split into chunks of start nodes, and the pool that runs them.
struct Chunks {
    pipeline: Pipeline,
    /// Chunks that did not start yet.
    waiting: VecDeque<StartIds>,
    pool: &'static ThreadPool,
    /// Use the pool also for cheap rows: the query asks for it.
    always: bool,
    /// Reports a missed deadline for the whole query.
    deadline: Option<DeadlinePoll>,
}

impl Chunks {
    /// Whether chunks like one that took `time` to give `rows` rows run faster
    /// on the pool.
    fn worth_pool(&self, time: Duration, rows: usize) -> bool {
        let passing = MIN_ROW_TIME.saturating_mul(u32::try_from(rows).unwrap_or(u32::MAX));
        self.always || time >= MIN_CHUNK_TIME.max(passing)
    }

    /// Chunks that run at a time.
    fn max_active(&self) -> usize {
        self.pool.current_num_threads() * 2
    }

    /// Compute `part` over the rows of each chunk, and give the results to
    /// `merge` in order.
    fn fold<T: Send>(
        &mut self,
        part: impl Fn(&mut dyn ResultIterator) -> Result<T> + Sync,
        mut merge: impl FnMut(T),
    ) -> Result<()> {
        let started = Instant::now();
        // Set after the first chunk.
        let mut on_pool = None;
        while !self.waiting.is_empty() {
            let batch = match on_pool {
                Some(true) => self.max_active(),
                _ => 1,
            };
            let batch: Vec<_> = self
                .waiting
                .drain(..batch.min(self.waiting.len()))
                .collect();
            let pipeline = &self.pipeline;
            let run = |ids| part(pipeline.start_drained(ids)?.as_mut());
            let results: Vec<Result<T>> = if on_pool == Some(true) {
                #[cfg(test)]
                tests::count_pool_run();
                self.pool
                    .install(|| batch.into_par_iter().with_max_len(1).map(run).collect())
            } else {
                batch.into_iter().map(run).collect()
            };
            for result in results {
                merge(result.map_err(|e| self.stop(e))?);
            }
            if on_pool.is_none() {
                on_pool = Some(self.worth_pool(started.elapsed(), 0));
            }
        }
        Ok(())
    }

    /// Handle an error of a chunk. A missed deadline ends the query: the error
    /// of the chunk reports the time since the chunk started, so this makes a
    /// new one, which also counts the breach.
    fn stop(&mut self, error: Error) -> Error {
        if !is_resource_exhausted(&error) {
            return error;
        }
        self.waiting.clear();
        self.deadline
            .as_mut()
            .and_then(DeadlinePoll::breached)
            .unwrap_or(error)
    }
}

/// A chunk whose rows are buffered.
struct Chunk {
    state: ChunkState,
    /// Rows the caller has not read yet.
    rows: VecDeque<Result<QueryRow>>,
}

enum ChunkState {
    Waiting(StartIds),
    Running(Box<dyn ResultIterator>),
    Done,
}

/// Where a [`ParallelScan`] runs the chunks after the first one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunOn {
    /// Not known yet: time the next chunk.
    Undecided,
    Caller,
    Pool,
}

/// The rows of a row-by-row plan, in the order one core gives them.
struct ParallelScan {
    chunks: Chunks,
    /// The chunk that runs on the calling thread and streams its rows.
    streaming: Option<Box<dyn ResultIterator>>,
    /// Buffered chunks in progress. The caller reads the rows of the front one.
    active: VecDeque<Chunk>,
    run_on: RunOn,
    /// How many chunks run at a time. It doubles up to the maximum, so a
    /// caller that stops early wastes little work.
    width: usize,
    /// The caller reads at most this many more rows.
    wanted: usize,
}

impl ParallelScan {
    fn new(mut chunks: Chunks) -> Result<Self> {
        let first = chunks.waiting.pop_front();
        Ok(Self {
            streaming: first.map(|ids| chunks.pipeline.start(ids)).transpose()?,
            run_on: if chunks.always {
                RunOn::Pool
            } else {
                RunOn::Undecided
            },
            chunks,
            active: VecDeque::new(),
            width: 2,
            wanted: usize::MAX,
        })
    }

    fn next_row(&mut self) -> Option<Result<QueryRow>> {
        loop {
            if let Some(rows) = &mut self.streaming {
                if let Some(row) = rows.next() {
                    return Some(row);
                }
                self.streaming = None;
            }
            while let Some(chunk) = self.active.front_mut() {
                if let Some(row) = chunk.rows.pop_front() {
                    return Some(row);
                }
                if !matches!(chunk.state, ChunkState::Done) {
                    break;
                }
                self.active.pop_front();
            }
            if self.active.is_empty() {
                if self.chunks.waiting.is_empty() {
                    return None;
                }
                if self.run_on == RunOn::Caller {
                    let ids = self.chunks.waiting.pop_front()?;
                    match self.chunks.pipeline.start(ids) {
                        Ok(rows) => self.streaming = Some(rows),
                        Err(e) => return Some(Err(e)),
                    }
                    continue;
                }
            }
            self.run_chunks();
        }
    }

    /// Buffer rows of every active chunk that has none, after starting chunks
    /// until enough are active.
    fn run_chunks(&mut self) {
        let width = match self.run_on {
            RunOn::Pool => self.width,
            RunOn::Undecided | RunOn::Caller => 1,
        };
        while self.active.len() < width {
            let Some(ids) = self.chunks.waiting.pop_front() else {
                break;
            };
            self.active.push_back(Chunk {
                state: ChunkState::Waiting(ids),
                rows: VecDeque::new(),
            });
        }

        let max_rows = self.wanted.min(CHUNK_ROWS);
        let pipeline = &self.chunks.pipeline;
        if let [chunk] = self.active.make_contiguous() {
            let started = Instant::now();
            pipeline.fill(chunk, max_rows);
            if self.run_on == RunOn::Undecided {
                let time = started.elapsed();
                let rows = chunk.rows.len();
                self.run_on = if self.chunks.worth_pool(time, rows) {
                    RunOn::Pool
                } else {
                    RunOn::Caller
                };
            }
            return;
        }
        self.width = (self.width * 2).min(self.chunks.max_active());
        let active = &mut self.active;
        #[cfg(test)]
        tests::count_pool_run();
        self.chunks.pool.install(|| {
            active
                .par_iter_mut()
                .with_max_len(1)
                .for_each(|chunk| pipeline.fill(chunk, max_rows));
        });
    }
}

impl ResultIterator for ParallelScan {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        match self.next_row()? {
            Ok(row) => {
                self.wanted = self.wanted.saturating_sub(1).max(1);
                Some(Ok(row))
            }
            Err(e) => {
                if is_resource_exhausted(&e) {
                    self.streaming = None;
                    self.active.clear();
                }
                Some(Err(self.chunks.stop(e)))
            }
        }
    }

    fn limit_hint(&mut self, max_rows: usize) {
        self.wanted = max_rows.max(1);
    }
}

/// An `ORDER BY`. With a limit, each chunk keeps only its own first rows.
struct ParallelSort {
    executor: QueryExecutor,
    sort: PhysicalOp,
    needs: RowNeeds,
    /// The most rows the caller reads.
    keep: Option<usize>,
    /// The rows to sort, until the first call of `next`.
    chunks: Option<Chunks>,
    sorted: Option<Box<dyn ResultIterator>>,
}

impl ParallelSort {
    fn build(&self, mut chunks: Chunks) -> Result<Box<dyn ResultIterator>> {
        if let Some(count) = self.keep {
            chunks.pipeline.op = PhysicalOp::Limit {
                input: Box::new(self.sort.clone()),
                count,
                offset: 0,
            };
        }
        let rows = self
            .executor
            .poll_deadline_between(&self.sort, Box::new(ParallelScan::new(chunks)?));
        let mut sorted = self.executor.build_pipe(&self.sort, rows, self.needs)?;
        if let Some(count) = self.keep {
            sorted.limit_hint(count);
        }
        Ok(sorted)
    }
}

impl ResultIterator for ParallelSort {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        if let Some(chunks) = self.chunks.take() {
            match self.build(chunks) {
                Ok(sorted) => self.sorted = Some(sorted),
                Err(e) => return Some(Err(e)),
            }
        }
        self.sorted.as_mut()?.next()
    }

    fn limit_hint(&mut self, max_rows: usize) {
        self.keep = Some(max_rows);
    }
}

/// An operator that reads all its input before it gives a row.
enum Fold {
    Count,
    Aggregate(Aggregation),
}

/// A [`Fold`] over chunks: each chunk folds its own rows.
struct ParallelFold {
    /// What to compute, until the first call of `next`.
    pending: Option<(Chunks, Fold)>,
    output: std::vec::IntoIter<QueryRow>,
}

impl ParallelFold {
    fn new(chunks: Chunks, fold: Fold) -> Self {
        Self {
            pending: Some((chunks, fold)),
            output: Vec::new().into_iter(),
        }
    }

    fn run(mut chunks: Chunks, fold: Fold) -> Result<std::vec::IntoIter<QueryRow>> {
        match fold {
            Fold::Count => {
                let mut count = 0;
                chunks.fold(count_rows, |part| count += part)?;
                Ok(vec![count_row(count)].into_iter())
            }
            Fold::Aggregate(aggregation) => {
                let mut groups = aggregation.groups();
                chunks.fold(
                    |rows| aggregation.part(rows),
                    |part| aggregation.merge(&mut groups, part),
                )?;
                Ok(aggregation.into_rows(groups))
            }
        }
    }
}

impl ResultIterator for ParallelFold {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        if let Some((chunks, fold)) = self.pending.take() {
            match Self::run(chunks, fold) {
                Ok(rows) => self.output = rows,
                Err(e) => return Some(Err(e)),
            }
        }
        self.output.next().map(Ok)
    }
}

#[cfg(test)]
mod tests;
