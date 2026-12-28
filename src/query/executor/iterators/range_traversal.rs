//! Graph traversal over a valid-time range (`BETWEEN`, Issue #4149).

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::RwLock;

use super::{DeadlinePoll, PathArena, ResultIterator};
use crate::core::error::{Result, StorageError};
use crate::core::graph::{Edge, Node};
use crate::core::hasher::IdHashBuilder;
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::namespace::ResolvedScope;
use crate::core::{EdgeId, NodeId, TimeRange, Timestamp, VersionId};
use crate::query::executor::instants::ValidInstants;
use crate::query::executor::results::{CrossedEdge, EntityId, EntityResult, QueryRow};
use crate::query::ir::Direction;
use crate::storage::current::CurrentStorage;
use crate::storage::historical::HistoricalStorage;

/// The edges, depths and time range a [`RangeTraversalIterator`] follows.
#[derive(Debug, Clone)]
pub(crate) struct RangeHops {
    pub(crate) direction: Direction,
    /// Edge labels to follow: an edge with any of them matches. Empty means
    /// every edge.
    pub(crate) labels: Vec<String>,
    /// Smallest depth (inclusive) at which a reached node gives a row.
    pub(crate) min_depth: usize,
    /// Largest depth (inclusive).
    pub(crate) max_depth: usize,
    pub(crate) valid_range: TimeRange,
    pub(crate) transaction_time: Timestamp,
}

/// Breadth-first traversal over every instant of a valid-time range.
///
/// # Rows
///
/// The rows are the union, over each instant `v` of the range, of the rows of
/// the same traversal `AS OF (v, transaction_time)`. So a path matches only if
/// its nodes and edges are all valid together at one instant or more. This is
/// the meaning the `BETWEEN` label scan already has.
///
/// A single fixed-length hop gives one row for each pair of edge version and
/// target node version (Issue #4100), whether or not the query reads the edge.
/// A variable-length hop gives one row for each target version, however many
/// paths lead to it, and the start node too if its minimum is 0. A row's `timestamp` is the start of the target version's
/// valid time, as in the label scan.
///
/// As in [`TraversalIterator`](super::TraversalIterator), an undirected hop
/// crosses a self-loop once, and a hop skips the edges that the earlier single
/// hops of its row crossed.
///
/// # Instants
///
/// Each step keeps the set of instants at which its whole path is valid, and a
/// step with no instant left is dropped. An emitted row carries its set in
/// [`QueryRow::valid_instants`], and the next hop of the pattern starts from
/// it. So `(a)-->(b)-->(c)` does not join an edge of 2001 to an edge of 2004.
///
/// At each instant a node is reached once, at its shortest depth, as in
/// [`TraversalIterator`](super::TraversalIterator). A node can therefore be
/// reached again at a greater depth, but only for the instants at which no
/// shorter path exists.
///
/// The search for one input row runs to its end before the first row leaves,
/// because a later path can add instants to a target already found. Properties
/// are rebuilt only for the rows that are pulled.
pub(crate) struct RangeTraversalIterator {
    input: Box<dyn ResultIterator>,
    hops: RangeHops,
    current: Arc<CurrentStorage>,
    historical: Arc<RwLock<HistoricalStorage>>,
    /// Attach the traversed edge to each row (see
    /// [`TraversalIterator::bind_edges`](super::TraversalIterator::bind_edges)).
    bind_edge: bool,
    /// Record on each row the edges it crossed, for the later hops (see
    /// [`TraversalIterator::record_crossed`](super::TraversalIterator::record_crossed)).
    record_crossed: bool,
    /// The edges that the earlier hops crossed to reach the current input row.
    crossed: Option<Arc<CrossedEdge>>,
    emit_paths: bool,
    /// Edges and nodes outside this scope are not crossed.
    scope: ResolvedScope,
    deadline: Option<DeadlinePoll>,
    paths: PathArena,
    /// The targets of the current input row that are not yet emitted.
    targets: std::vec::IntoIter<Target>,
    /// The saved `MATCH` variables of the current input row (Issue #4001).
    saved_variables: Option<Vec<(String, EntityResult)>>,
    /// Set after a deadline breach: the query is over.
    stopped: bool,
}

/// One node of the breadth-first frontier.
struct Step {
    node: NodeId,
    path_head: usize,
    /// When the whole path to `node` is valid.
    instants: ValidInstants,
}

/// One row to emit.
struct Target {
    node_version: VersionId,
    /// The last edge of the first path found, and its version. `None` for the
    /// start node.
    edge: Option<(EdgeId, VersionId)>,
    path_head: usize,
    instants: ValidInstants,
}

/// One edge version and one version of the node at its far end, with the
/// instants at which the path through both is valid.
struct Hop {
    node: NodeId,
    node_version: VersionId,
    edge: EdgeId,
    edge_version: VersionId,
    instants: ValidInstants,
}

impl RangeTraversalIterator {
    pub(crate) fn new(
        input: Box<dyn ResultIterator>,
        hops: RangeHops,
        current: Arc<CurrentStorage>,
        historical: Arc<RwLock<HistoricalStorage>>,
    ) -> Self {
        Self {
            input,
            hops,
            current,
            historical,
            bind_edge: false,
            record_crossed: false,
            crossed: None,
            emit_paths: true,
            scope: ResolvedScope::All,
            deadline: None,
            paths: PathArena::default(),
            targets: Vec::new().into_iter(),
            saved_variables: None,
            stopped: false,
        }
    }

    #[must_use]
    pub(crate) fn bind_edges(mut self, enabled: bool) -> Self {
        self.bind_edge = enabled;
        self
    }

    #[must_use]
    pub(crate) fn record_crossed(mut self, enabled: bool) -> Self {
        self.record_crossed = enabled;
        self
    }

    /// Whether this is a single fixed-length hop, which gives one row per edge
    /// version and target version.
    fn is_single_hop(&self) -> bool {
        self.hops.min_depth == 1 && self.hops.max_depth == 1
    }

    #[must_use]
    pub(crate) fn emit_paths(mut self, enabled: bool) -> Self {
        self.emit_paths = enabled;
        self
    }

    #[must_use]
    pub(crate) fn with_namespace_scope(mut self, scope: ResolvedScope) -> Self {
        self.scope = scope;
        self
    }

    /// Check `deadline` before each node is expanded.
    #[must_use]
    pub(crate) fn with_deadline_poll(mut self, deadline: Option<DeadlinePoll>) -> Self {
        self.deadline = deadline;
        self
    }

    /// When the pattern matched so far by `row` is valid, inside the range.
    ///
    /// After a hop the row says so itself. Before the first hop it is the valid
    /// time of the node version on the row, or of every version of the node if
    /// the row names no version.
    fn start_instants(&self, row: &QueryRow, node_id: NodeId) -> ValidInstants {
        let range = self.hops.valid_range;
        if let Some(instants) = &row.valid_instants {
            return instants.within(range);
        }
        let historical = self.historical.read();
        if let EntityResult::Node(node) = &row.entity {
            return historical
                .node_version_any_tier(node.current_version)
                .map(|version| ValidInstants::from(version.temporal.valid_time()).within(range))
                .unwrap_or_default();
        }
        let mut instants = ValidInstants::default();
        for version in historical.node_versions_during(node_id, range, self.hops.transaction_time) {
            instants.insert_all(&version.temporal.valid_time().into());
        }
        instants.within(range)
    }

    /// The start node as a target at depth 0 (`*0..n`, Issue #4202): one for
    /// each state it has during `instants`.
    fn start_targets(
        &self,
        start: NodeId,
        path_head: usize,
        instants: &ValidInstants,
    ) -> Vec<Target> {
        let historical = self.historical.read();
        let mut versions: Vec<_> = historical
            .node_versions_during(start, self.hops.valid_range, self.hops.transaction_time)
            .collect();
        versions.sort_by_key(|v| (v.temporal.valid_time().start(), v.id));
        versions
            .into_iter()
            .map(|version| Target {
                node_version: version.id,
                edge: None,
                path_head,
                instants: instants.within(version.temporal.valid_time()),
            })
            .filter(|target| !target.instants.is_empty())
            .collect()
    }

    /// Find every target reachable from `start` during `instants`.
    fn search(&mut self, start: NodeId, instants: ValidInstants) -> Result<Vec<Target>> {
        // A label that is not interned matches no edge.
        let labels: Vec<(String, InternedString)> = self
            .hops
            .labels
            .iter()
            .filter_map(|name| Some((name.clone(), GLOBAL_INTERNER.get_id(name)?)))
            .collect();
        // One row per edge: parallel edges and self-loops are not skipped. The
        // search ends without `reached`, because it takes one step only.
        let per_edge = self.is_single_hop();

        let mut target_of: HashMap<(VersionId, Option<VersionId>), usize> = HashMap::new();
        // The instants at which each node is already reached.
        let mut reached: HashMap<NodeId, ValidInstants, IdHashBuilder> = HashMap::default();
        reached.insert(start, instants.clone());
        let start_head = self.paths.push(None, EntityId::Node(start));
        let mut targets = if self.hops.min_depth == 0 {
            self.start_targets(start, start_head, &instants)
        } else {
            Vec::new()
        };
        if labels.is_empty() && !self.hops.labels.is_empty() {
            return Ok(targets);
        }
        let mut frontier = vec![Step {
            node: start,
            path_head: start_head,
            instants,
        }];

        for depth in 1..=self.hops.max_depth {
            let mut next = Vec::new();
            for step in &frontier {
                if let Some(error) = self.deadline.as_mut().and_then(DeadlinePoll::breached) {
                    self.stopped = true;
                    return Err(error);
                }
                for mut hop in self.hops_from(step, &labels) {
                    if !per_edge {
                        let reached = reached.entry(hop.node).or_default();
                        hop.instants = hop.instants.without(reached);
                        if hop.instants.is_empty() {
                            continue;
                        }
                        reached.insert_all(&hop.instants);
                    }
                    let edge_step = self
                        .paths
                        .push(Some(step.path_head), EntityId::Edge(hop.edge));
                    let path_head = self.paths.push(Some(edge_step), EntityId::Node(hop.node));
                    if depth >= self.hops.min_depth {
                        let key = (hop.node_version, per_edge.then_some(hop.edge_version));
                        match target_of.get(&key) {
                            Some(&found) => targets[found].instants.insert_all(&hop.instants),
                            None => {
                                target_of.insert(key, targets.len());
                                targets.push(Target {
                                    node_version: hop.node_version,
                                    edge: Some((hop.edge, hop.edge_version)),
                                    path_head,
                                    instants: hop.instants.clone(),
                                });
                            }
                        }
                    }
                    if depth < self.hops.max_depth {
                        next.push(Step {
                            node: hop.node,
                            path_head,
                            instants: hop.instants,
                        });
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        Ok(targets)
    }

    /// Every hop from `step`, in ascending edge id order in each direction.
    ///
    /// The candidate edges come from the temporal adjacency index and from the
    /// current adjacency, as in an `AS OF` traversal: the index finds an edge
    /// that has ended, and the current adjacency finds an edge with no index
    /// entry. The edge and node versions then decide what is valid. An empty
    /// `labels` follows every edge.
    fn hops_from(&self, step: &Step, labels: &[(String, InternedString)]) -> Vec<Hop> {
        let RangeHops {
            direction,
            valid_range,
            transaction_time,
            ..
        } = &self.hops;
        // One read lock for all edges of this step.
        let historical = self.historical.read();
        let mut hops = Vec::new();
        if matches!(direction, Direction::Outgoing | Direction::Both) {
            let mut edges = Vec::new();
            if labels.is_empty() {
                edges = historical.outgoing_edges_during(
                    step.node,
                    None,
                    valid_range,
                    *transaction_time,
                );
                edges.extend(self.current.get_outgoing_edges_iter(step.node));
            }
            for (name, id) in labels {
                edges.extend(historical.outgoing_edges_during(
                    step.node,
                    Some(*id),
                    valid_range,
                    *transaction_time,
                ));
                edges.extend(
                    self.current
                        .get_outgoing_edges_with_label_iter(step.node, name),
                );
            }
            self.follow(&historical, step, edges, true, &mut hops);
        }
        if matches!(direction, Direction::Incoming | Direction::Both) {
            let mut edges = Vec::new();
            if labels.is_empty() {
                edges = historical.incoming_edges_during(
                    step.node,
                    None,
                    valid_range,
                    *transaction_time,
                );
                edges.extend(self.current.get_incoming_edges_iter(step.node));
            }
            for (name, id) in labels {
                edges.extend(historical.incoming_edges_during(
                    step.node,
                    Some(*id),
                    valid_range,
                    *transaction_time,
                ));
                edges.extend(
                    self.current
                        .get_incoming_edges_with_label_iter(step.node, name),
                );
            }
            self.follow(&historical, step, edges, false, &mut hops);
        }
        hops
    }

    /// Append to `hops` each valid hop from `step` over the candidate `edges`.
    fn follow(
        &self,
        historical: &HistoricalStorage,
        step: &Step,
        mut edges: Vec<EdgeId>,
        outgoing: bool,
        hops: &mut Vec<Hop>,
    ) {
        let range = self.hops.valid_range;
        let transaction_time = self.hops.transaction_time;
        edges.sort_unstable();
        edges.dedup();
        for edge_id in edges {
            // An earlier hop of this pattern crossed this edge (Issue #4100).
            if CrossedEdge::contains(self.crossed.as_ref(), edge_id) {
                continue;
            }
            let mut edge_versions: Vec<_> = historical
                .edge_versions_during(edge_id, range, transaction_time)
                .collect();
            edge_versions.sort_by_key(|v| (v.temporal.valid_time().start(), v.id));
            for edge in edge_versions {
                let on_edge = step.instants.within(edge.temporal.valid_time());
                if on_edge.is_empty() {
                    continue;
                }
                if !self
                    .scope
                    .contains_by(|id| historical.edge_version_namespace_id(&edge) == id)
                {
                    continue;
                }
                let far = if outgoing { edge.target } else { edge.source };
                // The outgoing half of an undirected hop gave this self-loop.
                if !outgoing && far == step.node && self.hops.direction == Direction::Both {
                    continue;
                }
                let mut node_versions: Vec<_> = historical
                    .node_versions_during(far, range, transaction_time)
                    .collect();
                node_versions.sort_by_key(|v| (v.temporal.valid_time().start(), v.id));
                for node in node_versions {
                    let instants = on_edge.within(node.temporal.valid_time());
                    if instants.is_empty()
                        || !self
                            .scope
                            .contains_by(|id| historical.node_version_namespace_id(&node) == id)
                    {
                        continue;
                    }
                    hops.push(Hop {
                        node: far,
                        node_version: node.id,
                        edge: edge_id,
                        edge_version: edge.id,
                        instants,
                    });
                }
            }
        }
    }

    /// Build the row of `target`.
    fn row(&self, target: Target) -> Result<QueryRow> {
        let historical = self.historical.read();
        let version = historical
            .node_version_any_tier(target.node_version)
            .ok_or(StorageError::VersionNotFound(target.node_version))?;
        let node = Node::new(
            version.node_id,
            version.label,
            historical.reconstruct_node_properties(version.id)?,
            version.id,
        );
        let mut row = QueryRow::from_entity(EntityResult::Node(node))
            .at_time(version.temporal.valid_time().start());
        if self.emit_paths || self.bind_edge {
            // A path is [Node(start), (Edge, Node) * depth].
            row.path = Some(
                self.paths
                    .materialize(target.path_head, 2 * self.hops.max_depth + 1),
            );
        }
        if self.bind_edge
            && let Some((_, edge_version)) = target.edge
        {
            let version = historical
                .edge_version_any_tier(edge_version)
                .ok_or(StorageError::VersionNotFound(edge_version))?;
            row = row.with_edge_binding(Edge::new(
                version.edge_id,
                version.label,
                version.source,
                version.target,
                historical.reconstruct_edge_properties(version.id)?,
                version.id,
            ));
        }
        row.bindings.clone_from(&self.saved_variables);
        if self.record_crossed {
            row.crossed = match target.edge {
                Some((edge, _)) if self.is_single_hop() => Some(Arc::new(CrossedEdge {
                    edge,
                    earlier: self.crossed.clone(),
                })),
                _ => self.crossed.clone(),
            };
        }
        row.valid_instants = Some(Box::new(target.instants));
        Ok(row)
    }
}

impl ResultIterator for RangeTraversalIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        loop {
            if self.stopped {
                return None;
            }
            if let Some(target) = self.targets.next() {
                return Some(self.row(target));
            }
            let row = match self.input.next()? {
                Ok(row) => row,
                Err(error) => return Some(Err(error)),
            };
            let Some(start) = row.entity.node_id() else {
                continue;
            };
            let instants = self.start_instants(&row, start);
            if instants.is_empty() {
                continue;
            }
            self.saved_variables = row.bindings;
            self.crossed = row.crossed;
            self.paths.clear();
            match self.search(start, instants) {
                Ok(targets) => self.targets = targets.into_iter(),
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

#[cfg(test)]
mod tests;
