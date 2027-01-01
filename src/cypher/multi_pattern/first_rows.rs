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

/// How many node ids the first read of a scan takes. A read of a page walks
/// all ids of the label, so the second read takes all that are left.
const FIRST_PAGE: usize = 256;

/// The nodes that can be the first node of a pattern, in order of id. A node is
/// read and checked when the matcher asks for it.
struct FirstNodes<'q> {
    patt: &'q CypherNodePattern,
    own: Vec<&'q CypherExpr>,
    /// Ids that are not read yet, in order of id.
    ids: std::vec::IntoIter<NodeId>,
    /// Where the next page of ids starts. `None` if there are no more pages.
    after: Option<NodeId>,
    /// The nodes that passed the checks. Each base binding reads them again.
    nodes: Vec<Node>,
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
        let source = source.get_or_insert_with(|| self.first_nodes(first));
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

    /// The candidates for the first node `patt`: from an index if there is one,
    /// or from the ids of its label, or from all ids.
    fn first_nodes<'q>(&'q self, patt: &'q CypherNodePattern) -> FirstNodes<'q> {
        let (ids, after) = match self.indexed_first_nodes(patt) {
            Some(mut ids) => {
                ids.sort_unstable();
                (ids, None)
            }
            None => {
                let ids = self.scan_page(patt, None, FIRST_PAGE);
                let after = ids.last().copied().filter(|_| ids.len() == FIRST_PAGE);
                (ids, after)
            }
        };
        FirstNodes {
            patt,
            own: self.own_conjuncts(patt),
            ids: ids.into_iter(),
            after,
            nodes: Vec::new(),
        }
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
                let Some(after) = source.after.take() else {
                    return Ok(None);
                };
                source.ids = self
                    .scan_page(source.patt, Some(after), usize::MAX)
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
