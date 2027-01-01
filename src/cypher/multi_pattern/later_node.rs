//! First nodes of a pattern, found from the index of a later node.
//!
//! `MATCH (p:Person)-[:WORKS_AT]->(c:Company {name: 'X'}) RETURN p, c` tries each
//! `Person`, although an index leads to the company and its incoming edges lead
//! to the people. The planner does the same for a pattern that needs one binding
//! (`src/query/planner/pattern_end.rs`).
//!
//! # Invariant
//!
//! The walk returns every first node that can reach a node the index returns. It
//! can return more: the matcher checks the whole pattern and the `WHERE` from
//! each of them as before. So the rows and their order do not change.

use super::MultiEval;
use crate::core::id::NodeId;
use crate::cypher::ast::{
    CypherDirection, CypherNodePattern, CypherPattern, CypherPatternElement, CypherRelPattern,
};
use crate::cypher::error::CypherError;
use crate::query::executor::iterators::DeadlinePoll;
use crate::query::executor::pattern_end::nodes_that_reach;
use crate::query::ir::Direction;
use crate::query::planner::MIN_SELECTIVITY;
use crate::query::planner::physical::PatternHop;

impl MultiEval<'_> {
    /// How many nodes a scan for `patt` tests further than their labels.
    pub(super) fn scanned_rows(&self, patt: &CypherNodePattern) -> usize {
        let current = &self.db.current;
        let labels = patt.labels.iter();
        labels
            .map(|label| current.label_node_count(label))
            .min()
            .unwrap_or_else(|| current.node_count())
    }

    /// Every node from which `pattern` can reach a node that an index gives for
    /// a later element. The list can hold other nodes too.
    ///
    /// `None` if no index gives far fewer nodes than `first_rows`, which is how
    /// many first nodes the matcher tries otherwise, or if the walk back from
    /// them takes too many edges.
    ///
    /// # Errors
    ///
    /// [`CypherError::ResourceExhausted`] when the deadline passes.
    pub(super) fn start_from_a_later_node(
        &self,
        pattern: &CypherPattern,
        first_rows: usize,
    ) -> Result<Option<Vec<NodeId>>, CypherError> {
        let max_edges = first_rows / MIN_SELECTIVITY;
        if max_edges == 0 {
            return Ok(None);
        }
        let mut hops = Vec::new();
        // On a tie, the end with fewer hops.
        let mut best: Option<(usize, Vec<NodeId>)> = None;
        for element in pattern.elements.iter().skip(1) {
            match element {
                CypherPatternElement::Relationship(rel) => match hop(rel) {
                    Some(hop) => hops.push(hop),
                    None => break,
                },
                CypherPatternElement::Node(patt) => {
                    let below = best.as_ref().map_or(max_edges + 1, |(_, ids)| ids.len());
                    if let Some(ids) = self.indexed_ids(patt, below) {
                        best = Some((hops.len(), ids));
                    }
                }
            }
        }
        let Some((count, ends)) = best else {
            return Ok(None);
        };
        hops.truncate(count);
        let deadline = self.deadline.map(|at| DeadlinePoll::new(at, None));
        nodes_that_reach(&self.db.current, deadline, &hops, ends, max_edges)
            .map_err(|_| self.deadline_breach())
    }

    /// Every node that `patt` and the pushed conjuncts on it alone can keep, from
    /// the index that gives the fewest, if one gives fewer than `below`.
    ///
    /// Each index is counted before it is read: a later node can have a label
    /// with many more nodes than the first one.
    fn indexed_ids(&self, patt: &CypherNodePattern, below: usize) -> Option<Vec<NodeId>> {
        let current = &self.db.current;
        let mut best: Option<Vec<NodeId>> = None;
        let limit = |best: &Option<Vec<NodeId>>| best.as_ref().map_or(below, Vec::len);
        for a in self.index_anchors(patt) {
            let rows = current.indexed_property_match_count(a.label, a.key, &a.value);
            if rows.is_some_and(|rows| rows < limit(&best)) {
                best = Some(current.find_nodes_by_property(a.label, a.key, &a.value));
            }
        }
        for (label, key, values) in self.indexed_value_lists(patt) {
            // A value that the list repeats counts again.
            let rows = values.iter().try_fold(0_usize, |rows, value| {
                Some(rows + current.indexed_property_match_count(label, key, value)?)
            });
            if rows.is_some_and(|rows| rows < limit(&best))
                && let Some(ids) = current.find_nodes_by_query_in(label, key, &values)
            {
                best = Some(ids);
            }
        }
        match self.range_anchor(patt, Some(limit(&best))) {
            Some((index, range)) => Some(index.ids_in(&range)),
            None => best,
        }
    }
}

/// `rel` as a hop of the walk. `None` for a relationship of variable length.
fn hop(rel: &CypherRelPattern) -> Option<PatternHop> {
    rel.depth.is_none().then(|| PatternHop {
        direction: match rel.direction {
            CypherDirection::Outgoing => Direction::Outgoing,
            CypherDirection::Incoming => Direction::Incoming,
            CypherDirection::Both => Direction::Both,
        },
        labels: rel.rel_types.clone(),
        min_depth: 1,
        depth: 1,
    })
}

#[cfg(test)]
mod tests;
