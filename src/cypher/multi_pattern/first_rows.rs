//! Matching only the first rows of a multi-variable pattern.
//!
//! `MATCH (a)-[r]->(b) RETURN a, r, b LIMIT 25` needs 25 rows. The full match
//! copies every first node, then binds every row, then drops all but 25. This
//! matcher reads first nodes in order of id, completes the rows of one node
//! before it reads the next, and stops at the row that fills the `LIMIT`.
//!
//! The rows and their order are those of [`MultiEval::match_env`]. That
//! function is a nested loop over the patterns, each over its first nodes in
//! order of id. This one runs the same loop depth first.

use super::{
    CypherError, CypherExpr, CypherNodePattern, CypherPattern, CypherPatternElement, Matches,
    MultiEval, Node, NodeId, PartialBinding, lookup,
};
use crate::core::interning::GLOBAL_INTERNER;

/// How many first nodes the match tries before it reads the rest of the ids.
///
/// Most pages fill from these. If one does not, the rows are rare, and then the
/// walk back from the index of a later node pays. A scan walks all ids of the
/// label for each read, so there are two reads, not many.
const FIRST_PAGE: usize = 256;

/// The nodes that can be the first node of a pattern, in order of id. A node is
/// read and checked when the matcher asks for it.
struct FirstNodes<'q> {
    pattern: &'q CypherPattern,
    patt: &'q CypherNodePattern,
    own: Vec<&'q CypherExpr>,
    /// Ids that are not read yet, in order of id.
    ids: std::vec::IntoIter<NodeId>,
    /// The ids after the first page. `None` if they are read, or if there are
    /// none.
    rest: Option<Rest>,
    /// The nodes that passed the checks. Each base binding reads them again.
    nodes: Vec<Node>,
}

/// The ids of first nodes that follow the first page.
struct Rest {
    /// The last id of the first page.
    after: NodeId,
    /// The ids, in order, if an index gave them. `None` for a scan.
    anchored: Option<Vec<NodeId>>,
}

impl MultiEval<'_> {
    /// The first `goal` bindings of `pattern`, in the order of
    /// [`Self::match_env`].
    ///
    /// The cap on bindings counts the rows that the match holds at one time, so
    /// a small `LIMIT` on a large graph is not refused.
    ///
    /// Use this only if `WHERE` is pushed down: it does not apply a
    /// [`super::WhereFilter::Post`] filter.
    pub(super) fn match_first_rows(
        &self,
        pattern: &[CypherPattern],
        goal: usize,
    ) -> Result<Vec<PartialBinding>, CypherError> {
        let mut out = Matches::first(goal);
        if !out.is_full() && self.constant_conjuncts_hold()? {
            let mut sources: Vec<Option<FirstNodes<'_>>> = pattern.iter().map(|_| None).collect();
            self.extend_patterns(pattern, &mut sources, &PartialBinding::default(), &mut out)?;
        }
        Ok(out.rows)
    }

    /// Extend `base` by each match of all of `patterns`, until `out` is full.
    /// `sources` holds the first nodes of each pattern.
    fn extend_patterns<'q>(
        &'q self,
        patterns: &'q [CypherPattern],
        sources: &mut [Option<FirstNodes<'q>>],
        base: &PartialBinding,
        out: &mut Matches,
    ) -> Result<(), CypherError> {
        let (Some((pattern, later)), Some((source, later_sources))) =
            (patterns.split_first(), sources.split_first_mut())
        else {
            return self.push_binding(out, base.clone());
        };
        let first = match pattern.elements.first() {
            Some(CypherPatternElement::Node(first)) if !is_bound(first, base) => first,
            // The base binding has the first node, or the pattern is malformed.
            _ => return self.extend_pattern(pattern, &[], later, later_sources, base, out),
        };
        let source = source.get_or_insert_with(|| self.first_nodes(pattern, first));
        let mut index = 0;
        while !out.is_full()
            && let Some(node) = self.first_node(source, index)?
        {
            let node = std::slice::from_ref(node);
            self.extend_pattern(pattern, node, later, later_sources, base, out)?;
            index += 1;
        }
        Ok(())
    }

    /// Extend `base` by each match of `pattern` that starts at a node of
    /// `first`, and then by the patterns `later`.
    fn extend_pattern<'q>(
        &'q self,
        pattern: &'q CypherPattern,
        first: &[Node],
        later: &'q [CypherPattern],
        later_sources: &mut [Option<FirstNodes<'q>>],
        base: &PartialBinding,
        out: &mut Matches,
    ) -> Result<(), CypherError> {
        if later.is_empty() {
            return self.match_pattern_extends(pattern, base, first, out);
        }
        let mut step = Matches::all();
        self.match_pattern_extends(pattern, base, first, &mut step)?;
        for binding in &step.rows {
            if out.is_full() {
                break;
            }
            self.extend_patterns(later, later_sources, binding, out)?;
        }
        Ok(())
    }

    /// The candidates for `patt`, the first node of `pattern`: from an index on
    /// it if there is one, or from the ids of its label, or from all ids.
    fn first_nodes<'q>(
        &'q self,
        pattern: &'q CypherPattern,
        patt: &'q CypherNodePattern,
    ) -> FirstNodes<'q> {
        let (ids, anchored) = match self.indexed_first_nodes(patt) {
            Some(mut ids) => {
                ids.sort_unstable();
                let rest = ids.split_off(ids.len().min(FIRST_PAGE));
                (ids, Some(rest))
            }
            None => (self.scan_page(patt, None, FIRST_PAGE), None),
        };
        let rest = ids
            .last()
            .filter(|_| ids.len() == FIRST_PAGE)
            .map(|&after| Rest { after, anchored });
        FirstNodes {
            pattern,
            patt,
            own: self.own_conjuncts(patt),
            ids: ids.into_iter(),
            rest,
            nodes: Vec::new(),
        }
    }

    /// The ids of `rest`, in order. If the index of a later node leads to far
    /// fewer first nodes, only those ([`Self::start_from_a_later_node`]): the
    /// others start no match.
    fn rest_of_first_nodes(
        &self,
        pattern: &CypherPattern,
        patt: &CypherNodePattern,
        rest: Rest,
    ) -> Result<Vec<NodeId>, CypherError> {
        let first_rows = rest
            .anchored
            .as_ref()
            .map_or_else(|| self.scanned_rows(patt), Vec::len);
        if let Some(mut ids) = self.start_from_a_later_node(pattern, first_rows)? {
            ids.retain(|&id| id > rest.after);
            ids.sort_unstable();
            return Ok(ids);
        }
        Ok(rest
            .anchored
            .unwrap_or_else(|| self.scan_page(patt, Some(rest.after), usize::MAX)))
    }

    /// The `limit` smallest ids above `after` of the nodes that have the first
    /// label of `patt`, in order. [`Self::first_node_matches`] checks the rest.
    fn scan_page(
        &self,
        patt: &CypherNodePattern,
        after: Option<NodeId>,
        limit: usize,
    ) -> Vec<NodeId> {
        let label = match patt.labels.first() {
            // No node has a label that the interner does not know.
            Some(label) => match GLOBAL_INTERNER.get_id(label) {
                Some(id) => Some(id),
                None => return Vec::new(),
            },
            None => None,
        };
        let after = after.map(|id| id.as_u64());
        self.db.current.collect_node_id_page(after, limit, label)
    }

    /// The node at `index` in `source`, or `None` past the last one.
    fn first_node<'s>(
        &self,
        source: &'s mut FirstNodes<'_>,
        index: usize,
    ) -> Result<Option<&'s Node>, CypherError> {
        while source.nodes.len() <= index {
            let Some(id) = source.ids.next() else {
                let Some(rest) = source.rest.take() else {
                    return Ok(None);
                };
                source.ids = self
                    .rest_of_first_nodes(source.pattern, source.patt, rest)?
                    .into_iter();
                continue;
            };
            self.tick()?;
            // Check the node in place, and copy it only if it matches. A node
            // that was deleted after the read of its id is not a match.
            let checked = self.db.current.with_node(id, |node| {
                self.first_node_matches(node, source.patt, &source.own)
                    .map(|matches| matches.then(|| node.clone()))
            });
            if let Ok(node) = checked {
                source.nodes.extend(node?);
            }
        }
        Ok(source.nodes.get(index))
    }
}

/// Whether `base` has a binding for the variable of `patt`.
fn is_bound(patt: &CypherNodePattern, base: &PartialBinding) -> bool {
    patt.variable
        .as_deref()
        .is_some_and(|var| lookup(&base.vars, var).is_some())
}

#[cfg(test)]
mod tests;
