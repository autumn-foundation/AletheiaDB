//! The first nodes of a pattern, found from the index of a later node
//! (`PhysicalOp::PatternEndScan`).

use std::collections::HashSet;

use super::QueryExecutor;
use super::iterators::{DeadlinePoll, IndexedNodesIterator, PropertyScanIterator, ResultIterator};
#[cfg(not(target_arch = "wasm32"))]
use super::parallel::StartIds;
use crate::core::error::Result;
use crate::core::hasher::IdHashBuilder;
use crate::core::id::NodeId;
use crate::query::ir::Direction;
use crate::query::planner::physical::{PatternHop, PhysicalOp};
use crate::storage::current::CurrentStorage;
use std::sync::Arc;

/// How many edges of any label a node can have for each edge the walk can still
/// follow. A node with more is not read: only few of its edges can have the label
/// of the hop, but the walk would look at all of them.
const MAX_SKIPPED_EDGES: usize = 16;

impl QueryExecutor {
    /// The scan of the first nodes: those that the walk from `end` finds, or all
    /// nodes with `label` when the walk gives up.
    ///
    /// # Errors
    ///
    /// `ResourceExhausted` when the deadline of the query passes.
    pub(super) fn pattern_end_scan(
        &self,
        label: Option<&str>,
        hops: &[PatternHop],
        end: &PhysicalOp,
        max_edges: usize,
    ) -> Result<Box<dyn ResultIterator>> {
        #[cfg(not(target_arch = "wasm32"))]
        let ids = match &self.start_ids {
            Some(StartIds::List(ids)) => Some(ids.clone()),
            Some(StartIds::Range(_)) => None,
            None => self.pattern_start_ids(hops, end, max_edges)?,
        };
        #[cfg(target_arch = "wasm32")]
        let ids = self.pattern_start_ids(hops, end, max_edges)?;
        let current = &self.current;
        Ok(match (ids, label) {
            (Some(ids), Some(label)) => {
                Box::new(IndexedNodesIterator::over_ids(label, ids, current))
            }
            (Some(ids), None) => Box::new(IndexedNodesIterator::over_any_label(ids, current)),
            (None, _) => Box::new(self.node_scan(label.map(str::to_owned))),
        })
    }

    /// The nodes that a scan of an index or of given ids returns, by ascending
    /// id. `None` if the index cannot answer now, and for any other operator.
    pub(super) fn indexed_ids(&self, scan: &PhysicalOp) -> Option<Vec<NodeId>> {
        match scan {
            PhysicalOp::NodeLookup { node_ids } => Some(node_ids.clone()),
            PhysicalOp::PropertyScan {
                label, key, value, ..
            } => Some(
                PropertyScanIterator::new(
                    label.clone(),
                    key.clone(),
                    value,
                    Arc::clone(&self.current),
                )
                .matching_ids(),
            ),
            PhysicalOp::PropertyRangeScan {
                label, key, range, ..
            } => Some(IndexedNodesIterator::in_range(label, key, range, &self.current)?.into_ids()),
            PhysicalOp::PropertyValuesScan {
                label, key, values, ..
            } => Some(
                IndexedNodesIterator::with_values(label, key, values, &self.current)?.into_ids(),
            ),
            _ => None,
        }
    }

    /// Every node that can reach a node of `end` over `hops`, by ascending id.
    /// Nodes that cannot reach one can be in the list too.
    ///
    /// `None` if this takes more than `max_edges` edges and end nodes, or if the
    /// index cannot answer now. A scan of all first nodes is then the better
    /// choice, and gives the same rows.
    ///
    /// # Errors
    ///
    /// `ResourceExhausted` when the deadline of the query passes.
    pub(super) fn pattern_start_ids(
        &self,
        hops: &[PatternHop],
        end: &PhysicalOp,
        max_edges: usize,
    ) -> Result<Option<Vec<NodeId>>> {
        let Some(ends) = self.indexed_ids(end) else {
            return Ok(None);
        };
        nodes_that_reach(&self.current, self.deadline_poll(), hops, ends, max_edges)
    }
}

/// Every node that can reach a node of `ends` over `hops`, by ascending id.
/// Nodes that cannot reach one can be in the list too.
///
/// `None` if this takes more than `max_edges` edges and end nodes.
///
/// # Errors
///
/// `ResourceExhausted` when `deadline` passes, and no other error.
pub(crate) fn nodes_that_reach(
    current: &CurrentStorage,
    deadline: Option<DeadlinePoll>,
    hops: &[PatternHop],
    ends: Vec<NodeId>,
    max_edges: usize,
) -> Result<Option<Vec<NodeId>>> {
    let Some(edges_left) = max_edges.checked_sub(ends.len()) else {
        return Ok(None);
    };
    let mut walk = BackwardWalk {
        current,
        deadline,
        edges_left,
    };
    let mut nodes = ends;
    for hop in hops.iter().rev() {
        match walk.cross(hop, nodes)? {
            Some(reached) => nodes = reached,
            None => return Ok(None),
        }
    }
    Ok(Some(nodes))
}

/// A walk over the current edges, against the direction of the pattern.
struct BackwardWalk<'a> {
    current: &'a CurrentStorage,
    deadline: Option<DeadlinePoll>,
    edges_left: usize,
}

impl BackwardWalk<'_> {
    /// The nodes from which `hop` can lead to one of `ends`, by ascending id, or
    /// `None` when there are too many edges.
    fn cross(&mut self, hop: &PatternHop, ends: Vec<NodeId>) -> Result<Option<Vec<NodeId>>> {
        if hop.min_depth == 1 && hop.depth == 1 {
            return self.step(hop, &ends);
        }
        // A hop with a depth range reaches a node at its shortest distance, so
        // each distance up to the maximum counts.
        let mut seen: HashSet<NodeId, IdHashBuilder> = ends.iter().copied().collect();
        let mut nodes = ends.clone();
        let mut frontier = ends;
        for _ in 0..hop.depth {
            let Some(mut next) = self.step(hop, &frontier)? else {
                return Ok(None);
            };
            next.retain(|node| seen.insert(*node));
            if next.is_empty() {
                break;
            }
            nodes.extend_from_slice(&next);
            frontier = next;
        }
        nodes.sort_unstable();
        Ok(Some(nodes))
    }

    /// The nodes one edge away from `nodes`, by ascending id.
    fn step(&mut self, hop: &PatternHop, nodes: &[NodeId]) -> Result<Option<Vec<NodeId>>> {
        let mut found = Vec::new();
        for &node in nodes {
            if let Some(error) = self.deadline.as_mut().and_then(DeadlinePoll::breached) {
                return Err(error);
            }
            if !self.append_neighbors(hop, node, &mut found) {
                return Ok(None);
            }
        }
        found.sort_unstable();
        found.dedup();
        Ok(Some(found))
    }

    /// Append the far nodes of the edges that lead to `node`. `false` when there
    /// are too many edges.
    fn append_neighbors(&mut self, hop: &PatternHop, node: NodeId, out: &mut Vec<NodeId>) -> bool {
        let current = self.current;
        let source = |edge| current.get_edge_source(edge).ok();
        let target = |edge| current.get_edge_target(edge).ok();
        let max_degree = self.edges_left.saturating_mul(MAX_SKIPPED_EDGES);
        let mut fits = true;
        if matches!(hop.direction, Direction::Outgoing | Direction::Both) {
            let all = current.get_incoming_edges_iter(node);
            if all.size_hint().1.is_some_and(|degree| degree > max_degree) {
                return false;
            }
            if hop.labels.is_empty() {
                fits = self.append(all.filter_map(source), out);
            } else {
                drop(all);
                for label in &hop.labels {
                    let edges = current.get_incoming_edges_with_label_iter(node, label);
                    fits = fits && self.append(edges.filter_map(source), out);
                }
            }
        }
        if fits && matches!(hop.direction, Direction::Incoming | Direction::Both) {
            let all = current.get_outgoing_edges_iter(node);
            if all.size_hint().1.is_some_and(|degree| degree > max_degree) {
                return false;
            }
            if hop.labels.is_empty() {
                fits = self.append(all.filter_map(target), out);
            } else {
                drop(all);
                for label in &hop.labels {
                    let edges = current.get_outgoing_edges_with_label_iter(node, label);
                    fits = fits && self.append(edges.filter_map(target), out);
                }
            }
        }
        fits
    }

    fn append(&mut self, nodes: impl Iterator<Item = NodeId>, out: &mut Vec<NodeId>) -> bool {
        for node in nodes {
            let Some(left) = self.edges_left.checked_sub(1) else {
                return false;
            };
            self.edges_left = left;
            out.push(node);
        }
        true
    }
}

#[cfg(test)]
mod tests;
