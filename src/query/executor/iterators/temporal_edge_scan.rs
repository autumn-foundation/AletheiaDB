//! The edge scan of a query over a past time (`AS OF`, `BETWEEN`).

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::RwLock;

use super::ResultIterator;
use crate::core::error::Result;
use crate::core::graph::Edge;
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::version::EdgeVersion;
use crate::core::{EdgeId, Timestamp};
use crate::query::executor::results::{EntityResult, QueryRow};
use crate::query::planner::physical::ReadTime;
use crate::storage::historical::HistoricalStorage;

/// Edge scan over history, optionally of one edge type. It backs
/// `PhysicalOp::TemporalEdgeScan`.
///
/// The candidates are all edges that ever had a version, in id order, so an
/// edge that is deleted now is found at a time when it existed. At
/// [`ReadTime::At`], an edge gives the version visible at that point. At
/// [`ReadTime::During`], it gives each version recorded at the transaction time
/// whose valid time overlaps the range, oldest first. An edge with no such
/// version gives no row.
///
/// Only the ids are held in memory: an edge is rebuilt when its row is pulled.
/// The historical read lock is taken for one candidate at a time, so a scan
/// that skips many edges does not hold off writers.
pub struct TemporalEdgeScanIterator {
    edge_ids: std::vec::IntoIter<EdgeId>,
    /// Rows of the last candidate that are not pulled yet.
    pending: VecDeque<Result<QueryRow>>,
    read_time: ReadTime,
    edge_type: Option<InternedString>,
    historical: Arc<RwLock<HistoricalStorage>>,
}

impl TemporalEdgeScanIterator {
    /// A scan of the edges at `read_time`: all of them, or those of
    /// `edge_type`.
    #[must_use]
    pub fn new(
        edge_type: Option<&str>,
        read_time: ReadTime,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Self {
        let interned = edge_type.and_then(|t| GLOBAL_INTERNER.get_id(t));
        // No edge has a type that was never interned.
        let edge_ids = if edge_type.is_some() && interned.is_none() {
            Vec::new()
        } else {
            let mut ids = historical.read().versioned_edge_ids();
            ids.sort_unstable();
            ids
        };
        Self {
            edge_ids: edge_ids.into_iter(),
            pending: VecDeque::new(),
            read_time,
            edge_type: interned,
            historical,
        }
    }

    /// The rows of one candidate edge.
    fn rows_of(&self, edge_id: EdgeId) -> Result<VecDeque<Result<QueryRow>>> {
        let historical = self.historical.read();
        let row = |version: &EdgeVersion, time: Timestamp| {
            self.edge_type
                .is_none_or(|edge_type| edge_type == version.label)
                .then(|| edge_row(&historical, version, time))
        };
        match self.read_time {
            ReadTime::At {
                valid_time,
                transaction_time,
            } => {
                let Some(id) =
                    historical.find_edge_version_at_time(edge_id, valid_time, transaction_time)
                else {
                    return Ok(VecDeque::new());
                };
                let version = historical.get_edge_version_any_tier(id)?;
                Ok(row(&version, valid_time).into_iter().collect())
            }
            ReadTime::During {
                valid_range,
                transaction_time,
            } => {
                let mut versions: Vec<_> = historical
                    .edge_versions_during(edge_id, valid_range, transaction_time)
                    .collect();
                versions.sort_by_key(|v| (v.temporal.valid_time().start(), v.id));
                Ok(versions
                    .iter()
                    .filter_map(|v| row(v, v.temporal.valid_time().start()))
                    .collect())
            }
        }
    }
}

/// The row of `version`, stamped with `time`.
fn edge_row(
    historical: &HistoricalStorage,
    version: &EdgeVersion,
    time: Timestamp,
) -> Result<QueryRow> {
    let edge = Edge::new(
        version.edge_id,
        version.label,
        version.source,
        version.target,
        historical.reconstruct_edge_properties(version.id)?,
        version.id,
    );
    Ok(QueryRow::from_entity(EntityResult::Edge(edge)).at_time(time))
}

impl ResultIterator for TemporalEdgeScanIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        loop {
            if let Some(row) = self.pending.pop_front() {
                return Some(row);
            }
            let edge_id = self.edge_ids.next()?;
            match self.rows_of(edge_id) {
                Ok(rows) => self.pending = rows,
                Err(e) => return Some(Err(e)),
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        // A range can give several rows for one edge, so only a point has an
        // upper bound.
        let upper = match self.read_time {
            ReadTime::At { .. } => Some(self.pending.len() + self.edge_ids.len()),
            ReadTime::During { .. } => None,
        };
        (self.pending.len(), upper)
    }
}

#[cfg(test)]
mod tests;
