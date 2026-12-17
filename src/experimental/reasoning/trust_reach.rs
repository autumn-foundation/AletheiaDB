//! Trust reach: every live fact whose computed confidence reads a given fact.
//!
//! Derivation lineage ([`AletheiaDB::downstream_lineage`], Issue #3371) is
//! version-pinned: it follows the exact version a conclusion cited. Trust
//! propagation ([`AletheiaDB::computed_confidence`], Issue #3382) is not: it
//! resolves every reference to the entity's visible head and follows the
//! head's lineage. The two graphs differ as soon as a fact is corrected with
//! new justification. If `C` cites `B@v1` and `B` is corrected to `B@v2`
//! derived from `A`, then `C`'s confidence runs `C -> B@v2 -> A`, yet no
//! version-pinned walk from `A` reaches `C` (Issue #4042).
//!
//! [`AletheiaDB::trust_dependents`] walks the graph the evaluator walks. It
//! answers "if this fact's confidence moves, whose confidence can move with
//! it?", which is the candidate set a retraction preview, a confidence
//! tripwire, or an agent deciding what to re-derive needs.
//!
//! # Rule
//!
//! At transaction time `tt` (default now), valid time now:
//!
//! 1. Fact `E` **reads** fact `X` iff `E`'s visible head is live (not
//!    retracted, deleted, or unrecorded at `tt`) and its visible lineage record
//!    cites some version of `X`. This is one hop of the scalar evaluator in
//!    `src/db/trust.rs`, taken from the evaluator itself.
//! 2. The dependents of the roots are the facts reachable from a root over
//!    reversed **reads** edges, within `max_depth` hops, roots excluded.
//! 3. Each dependent carries its minimum hop depth and `via`, the fact it
//!    reads on one shortest path (the smallest such fact on the first level
//!    that reaches it).
//! 4. Head-following can close an entity-level cycle (`A@v2` derived from `B`,
//!    `B` derived from `A@v1`). Each fact is visited once, so a cycle ends the
//!    walk.
//!
//! # Cost and safety
//!
//! Read-only: no write, no stored index, no new lock. One call reads every
//! lineage record once and resolves each derived fact's head under one
//! `historical` read guard, so it is `O(lineage records)` whatever the roots.
//! Gated behind `semantic-reasoning`.
//!
//! Plan: `docs/plans/2026-12-14-trust-reach.md`.
//!
//! # Example
//!
//! ```rust
//! # #[cfg(feature = "semantic-reasoning")]
//! # fn main() -> aletheiadb::core::error::Result<()> {
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::core::id::EntityId;
//! use aletheiadb::core::property::PropertyMap;
//! use aletheiadb::experimental::reasoning::trust_reach::TrustReachQuery;
//!
//! let db = AletheiaDB::new()?;
//! let source = db.create_node("Report", PropertyMap::new())?;
//! let reach = db.trust_dependents(&TrustReachQuery::new([EntityId::Node(source)]))?;
//! for dependent in &reach.dependents {
//!     println!("{:?} reads it at {} hop(s), via {:?}", dependent.fact, dependent.depth, dependent.via);
//! }
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "semantic-reasoning"))]
//! # fn main() {}
//! ```

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::AletheiaDB;
use crate::core::error::{Error, QueryError, Result};
use crate::core::id::EntityId;
use crate::core::lineage::{LineageQueryOptions, LineageRef};
use crate::core::temporal::{Timestamp, time};

/// What to walk: the facts whose readers are wanted, how far, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustReachQuery {
    /// The facts whose dependents are wanted. Duplicates are ignored.
    pub roots: Vec<EntityId>,
    /// Hops followed from the roots.
    pub max_depth: usize,
    /// Transaction time to evaluate at; `None` is now.
    pub as_of: Option<Timestamp>,
}

impl TrustReachQuery {
    /// The dependents of `roots` now, with the default lineage depth bound.
    #[must_use]
    pub fn new(roots: impl IntoIterator<Item = EntityId>) -> Self {
        Self {
            roots: roots.into_iter().collect(),
            max_depth: LineageQueryOptions::DEFAULT_MAX_DEPTH,
            as_of: None,
        }
    }

    /// Follow at most `max_depth` hops.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }

    /// Evaluate as of transaction time `tt`.
    #[must_use]
    pub fn with_as_of(mut self, tt: Timestamp) -> Self {
        self.as_of = Some(tt);
        self
    }
}

/// One live fact whose computed confidence reads a root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrustDependent {
    /// The dependent fact.
    pub fact: EntityId,
    /// Its visible head at the evaluation time, the version whose lineage the
    /// evaluator follows.
    pub head: LineageRef,
    /// Minimum hops from any root.
    pub depth: usize,
    /// The fact it reads on a shortest path from a root.
    pub via: EntityId,
}

/// The answer to [`AletheiaDB::trust_dependents`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustReach {
    /// Dependents by depth, then entity id.
    pub dependents: Vec<TrustDependent>,
    /// `max_depth` stopped the walk with unvisited readers left.
    pub truncated: bool,
}

/// The reversed **reads** graph at one transaction time.
#[derive(Debug, Clone, Default)]
pub(crate) struct ReachIndex {
    /// Fact -> the facts that read it, sorted, deduplicated.
    readers: HashMap<EntityId, Vec<EntityId>>,
    /// Visible head of every fact that reads something.
    heads: HashMap<EntityId, LineageRef>,
}

impl ReachIndex {
    /// Build an index from `(head, sources)` pairs as returned by the trust
    /// evaluator's one-hop view.
    pub(crate) fn from_inputs(inputs: Vec<(LineageRef, Vec<LineageRef>)>) -> Self {
        let mut index = Self::default();
        for (head, sources) in inputs {
            for source in sources {
                index
                    .readers
                    .entry(source.entity)
                    .or_default()
                    .push(head.entity);
            }
            index.heads.insert(head.entity, head);
        }
        for readers in index.readers.values_mut() {
            readers.sort_unstable();
            readers.dedup();
        }
        index
    }

    /// The dependents of `roots` within `max_depth` hops.
    pub(crate) fn reach(&self, roots: &BTreeSet<EntityId>, max_depth: usize) -> TrustReach {
        let (found, truncated) = reach_levels(&self.readers, roots, max_depth);
        let dependents = found
            .into_iter()
            .filter_map(|(fact, depth, via)| {
                self.heads.get(&fact).map(|head| TrustDependent {
                    fact,
                    head: *head,
                    depth,
                    via,
                })
            })
            .collect();
        TrustReach {
            dependents,
            truncated,
        }
    }
}

/// Breadth-first walk over `readers` from `roots`: each reached fact with its
/// minimum depth and the smallest fact on the previous level that reaches it,
/// ordered by depth then fact; and whether `max_depth` left a reader
/// unvisited. Roots are never reported.
pub(crate) fn reach_levels(
    readers: &HashMap<EntityId, Vec<EntityId>>,
    roots: &BTreeSet<EntityId>,
    max_depth: usize,
) -> (Vec<(EntityId, usize, EntityId)>, bool) {
    let mut seen: BTreeSet<EntityId> = roots.clone();
    let mut found = Vec::new();
    let mut frontier: Vec<EntityId> = roots.iter().copied().collect();
    let mut depth = 0;
    while !frontier.is_empty() {
        // `frontier` is sorted, so the first parent to claim a reader is the
        // smallest one on this level.
        let mut next: BTreeMap<EntityId, EntityId> = BTreeMap::new();
        for &fact in &frontier {
            for &reader in readers.get(&fact).map_or(&[][..], Vec::as_slice) {
                if !seen.contains(&reader) {
                    next.entry(reader).or_insert(fact);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        if depth == max_depth {
            return (found, true);
        }
        depth += 1;
        frontier = next.keys().copied().collect();
        for (reader, via) in next {
            seen.insert(reader);
            found.push((reader, depth, via));
        }
    }
    (found, false)
}

fn invalid(parameter: &str, reason: &str) -> Error {
    Error::Query(QueryError::InvalidParameter {
        parameter: parameter.to_string(),
        reason: reason.to_string(),
    })
}

impl AletheiaDB {
    /// Every live fact whose computed confidence reads one of `query.roots`,
    /// directly or through other facts, with hop depth and a shortest-path
    /// predecessor. Nothing is written.
    ///
    /// See the [module docs](self) for the rule.
    ///
    /// # Errors
    ///
    /// - `QueryError::InvalidParameter` (`INVALID_ARGUMENT`) for an empty root
    ///   list or a zero `max_depth`.
    /// - A not-found storage error if a root does not exist.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn trust_dependents(&self, query: &TrustReachQuery) -> Result<TrustReach> {
        if query.roots.is_empty() {
            return Err(invalid("roots", "must name at least one fact"));
        }
        if query.max_depth == 0 {
            return Err(invalid("max_depth", "must be at least 1"));
        }
        for root in &query.roots {
            match *root {
                EntityId::Node(id) => self.get_node_history(id)?,
                EntityId::Edge(id) => self.get_edge_history(id)?,
            };
        }
        let roots: BTreeSet<EntityId> = query.roots.iter().copied().collect();
        let tt = query.as_of.unwrap_or_else(time::now);
        Ok(self.trust_reach_index(tt).reach(&roots, query.max_depth))
    }

    /// The reversed **reads** graph at transaction time `tt`: one pass over
    /// every lineage record, one evaluator hop per derived fact.
    pub(crate) fn trust_reach_index(&self, tt: Timestamp) -> ReachIndex {
        let derived: BTreeMap<EntityId, LineageRef> = self
            .lineage
            .records()
            .into_iter()
            .map(|record| (record.derived.entity, record.derived))
            .collect();
        let facts: Vec<LineageRef> = derived.into_values().collect();
        ReachIndex::from_inputs(self.trust_inputs_as_of(&facts, tt))
    }
}

#[cfg(test)]
mod tests;
