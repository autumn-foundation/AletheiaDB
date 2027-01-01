//! State that no sealed leaf binds, checked against the state that one does.
//!
//! The chain seals the versions a transaction *writes*. A reader is also
//! answered from two copies the engine derives from those versions:
//!
//! - **Structural versions** (ADR-0061). An update keeps the old value for the
//!   valid time before it in a carry-forward version, and a backfill
//!   re-asserts the head. Their ids are not logged, so replay mints them
//!   again and they cannot be sealed. The leaf of the next write binds only
//!   which kind of structural version it links to (`RestatedLink`).
//! - **Current storage** and its adjacency lists, which answer `get_node`,
//!   listings, traversals and queries.
//! - **The links of the cold tier** (ADR-0089). An open fills the temporal
//!   indexes from them and does not read the versions on disk.
//!
//! Each is persisted in its own right, so an at-rest edit to one changes what
//! the database answers and leaves every sealed leaf intact. Sealing a copy
//! would add nothing: its content is fixed by the versions it copies. Thus
//! this module derives what each copy must be and compares.
//!
//! Every write-path change to history and current storage happens under
//! `historical.write()`, so a caller that holds `historical.read()` sees the
//! two in step.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::interning::InternedString;
use crate::core::property::PropertyMap;
use crate::core::provenance::Provenance;
use crate::core::temporal::{BiTemporalInterval, TIMESTAMP_MAX, TimeRange, Timestamp};
use crate::provenance_chain::{DerivedStateFault, EntityKind};
use crate::storage::current::CurrentStorage;
use crate::storage::historical::{HistoricalStorage, is_open_slice, plan_update};

/// The fields of a node or edge version that the checks read.
struct Facts {
    id: VersionId,
    entity: u64,
    prev: Option<VersionId>,
    temporal: BiTemporalInterval,
    label: InternedString,
    endpoints: Option<(NodeId, NodeId)>,
    provenance: Option<Arc<Provenance>>,
    /// The cold tier's link of this version agrees with it.
    link_matches: bool,
}

impl Facts {
    fn is_tombstone(&self) -> bool {
        let valid = self.temporal.valid_time();
        valid.start() == valid.end()
    }

    /// Whether current storage must hold the entity when this is its head.
    fn is_live_head(&self) -> bool {
        is_open_slice(&self.temporal) && self.temporal.valid_time().is_current()
    }
}

/// One entity's versions, oldest first.
struct Chain {
    versions: Vec<Facts>,
    /// The walk stopped at a sealed link to a version no tier holds.
    truncated: bool,
}

/// Check the derived state of `scope`, or of the whole database for `None`.
///
/// A scoped check covers the versions linked from the entity's head. Only the
/// full check finds a version that no chain links.
pub(crate) fn check(
    historical: &HistoricalStorage,
    current: &CurrentStorage,
    scope: Option<(EntityKind, u64)>,
) -> Option<DerivedStateFault> {
    let view = View {
        historical,
        current,
    };
    match scope {
        Some((kind, id)) => view
            .check_entity(kind, id, &mut 0)
            .or_else(|| view.check_adjacency(Some((kind, id)))),
        None => view
            .check_kind(EntityKind::Node)
            .or_else(|| view.check_kind(EntityKind::Edge))
            .or_else(|| view.check_adjacency(None)),
    }
}

struct View<'a> {
    historical: &'a HistoricalStorage,
    current: &'a CurrentStorage,
}

impl View<'_> {
    fn check_kind(&self, kind: EntityKind) -> Option<DerivedStateFault> {
        let mut hot: HashMap<u64, usize> = HashMap::new();
        match kind {
            EntityKind::Node => {
                for v in self.historical.get_node_versions().values() {
                    *hot.entry(v.node_id.as_u64()).or_default() += 1;
                }
            }
            EntityKind::Edge => {
                for v in self.historical.get_edge_versions().values() {
                    *hot.entry(v.edge_id.as_u64()).or_default() += 1;
                }
            }
        }
        for (&id, &expected) in &hot {
            let mut linked = 0;
            if let Some(fault) = self.check_entity(kind, id, &mut linked) {
                return Some(fault);
            }
            if linked < expected {
                return Some(fault(
                    kind,
                    id,
                    None,
                    "history holds a version that the entity's version chain does not link",
                ));
            }
        }

        // An entity that only current storage knows.
        let mut unknown = None;
        match kind {
            EntityKind::Node => self.current.visit_nodes(|n| {
                if self.historical.get_current_node_version(n.id).is_none() {
                    unknown = Some(n.id.as_u64());
                }
            }),
            EntityKind::Edge => self.current.visit_edges(|e| {
                if self.historical.get_current_edge_version(e.id).is_none() {
                    unknown = Some(e.id.as_u64());
                }
            }),
        }
        unknown.map(|id| fault(kind, id, None, "current state has no history"))
    }

    /// Check one entity. `linked_hot` receives the number of hot versions its
    /// chain links (every version, when the chain is truncated).
    fn check_entity(
        &self,
        kind: EntityKind,
        id: u64,
        linked_hot: &mut usize,
    ) -> Option<DerivedStateFault> {
        let head = match kind {
            EntityKind::Node => self
                .historical
                .get_current_node_version(NodeId::new(id).ok()?),
            EntityKind::Edge => self
                .historical
                .get_current_edge_version(EdgeId::new(id).ok()?),
        };
        let chain = match self.walk(kind, id, head) {
            Ok(chain) => chain,
            Err(fault) => return Some(fault),
        };
        *linked_hot = if chain.truncated {
            usize::MAX
        } else {
            chain
                .versions
                .iter()
                .filter(|v| match kind {
                    EntityKind::Node => self.historical.get_node_version(v.id).is_some(),
                    EntityKind::Edge => self.historical.get_edge_version(v.id).is_some(),
                })
                .count()
        };
        self.check_slices(kind, id, &chain)
            .or_else(|| self.check_current(kind, id, chain.versions.last()))
    }

    fn facts(&self, kind: EntityKind, id: VersionId) -> Option<Facts> {
        match kind {
            EntityKind::Node => {
                let v = self.historical.get_node_version_tiered(id).ok().flatten()?;
                Some(Facts {
                    id: v.id,
                    entity: v.node_id.as_u64(),
                    prev: v.prev_version,
                    temporal: v.temporal,
                    label: v.label,
                    endpoints: None,
                    provenance: v.provenance.clone(),
                    link_matches: self.historical.node_link_matches(&v),
                })
            }
            EntityKind::Edge => {
                let v = self.historical.get_edge_version_tiered(id).ok().flatten()?;
                Some(Facts {
                    id: v.id,
                    entity: v.edge_id.as_u64(),
                    prev: v.prev_version,
                    temporal: v.temporal,
                    label: v.label,
                    endpoints: Some((v.source, v.target)),
                    provenance: v.provenance.clone(),
                    link_matches: self.historical.edge_link_matches(&v),
                })
            }
        }
    }

    fn properties(&self, kind: EntityKind, id: VersionId) -> Option<PropertyMap> {
        match kind {
            EntityKind::Node => self.historical.reconstruct_node_properties(id).ok(),
            EntityKind::Edge => self.historical.reconstruct_edge_properties(id).ok(),
        }
    }

    /// Follow the `prev_version` links from the head.
    fn walk(
        &self,
        kind: EntityKind,
        id: u64,
        head: Option<VersionId>,
    ) -> Result<Chain, DerivedStateFault> {
        let mut versions: Vec<Facts> = Vec::new();
        let mut seen = HashSet::new();
        let mut truncated = false;
        let mut cursor = head;
        while let Some(vid) = cursor {
            if !seen.insert(vid) {
                return Err(fault(kind, id, None, "the version chain links to itself"));
            }
            let Some(version) = self.facts(kind, vid) else {
                // A write's link is bound by its leaf, so a missing write is
                // for the sealed-version check to report. Nothing else covers
                // a link to or from a structural version.
                let from_structural = versions.last().is_none_or(|v| v.id.is_structural());
                if vid.is_structural() || from_structural {
                    return Err(fault(
                        kind,
                        id,
                        versions.last(),
                        "the version chain links to a missing version",
                    ));
                }
                truncated = true;
                break;
            };
            if version.entity != id {
                return Err(fault(
                    kind,
                    id,
                    Some(&version),
                    "the version chain links to a version of another entity",
                ));
            }
            if !version.link_matches {
                return Err(fault(
                    kind,
                    id,
                    Some(&version),
                    "the cold tier's link differs from the version it stands for",
                ));
            }
            cursor = version.prev;
            versions.push(version);
        }
        versions.reverse();
        Ok(Chain {
            versions,
            truncated,
        })
    }

    /// Repeat the entity's writes and compare each version with the outcome.
    ///
    /// A write fixes which slices it closes and which structural versions it
    /// appends ([`plan_update`]), so the writes, which leaves bind, decide
    /// every structural version and every transaction-time end.
    fn check_slices(&self, kind: EntityKind, id: u64, chain: &Chain) -> Option<DerivedStateFault> {
        if chain.truncated {
            return None;
        }
        let versions = &chain.versions;
        let mut replay = Replay::new(versions);
        let mut next = 0;
        while next < versions.len() {
            match replay.step(next) {
                Ok(step) => {
                    for (copy, original) in step.restated.into_iter().flatten() {
                        if !self.restates(kind, &versions[copy], &versions[original]) {
                            return Some(fault(
                                kind,
                                id,
                                Some(&versions[copy]),
                                "a structural version differs from the version it restates",
                            ));
                        }
                    }
                    next = step.next;
                }
                Err((at, reason)) => return Some(fault(kind, id, Some(&versions[at]), reason)),
            }
        }
        versions
            .iter()
            .zip(&replay.ends)
            .find(|(v, end)| !end.allows(v.temporal.transaction_time().end()))
            .map(|(v, _)| {
                fault(
                    kind,
                    id,
                    Some(v),
                    "timeline inconsistency: a version's transaction_to is not the commit of \
                     the write that superseded it",
                )
            })
    }

    fn restates(&self, kind: EntityKind, copy: &Facts, original: &Facts) -> bool {
        copy.label == original.label
            && copy.endpoints == original.endpoints
            && copy.provenance == original.provenance
            && self.same_properties(kind, copy.id, original.id)
    }

    fn same_properties(&self, kind: EntityKind, a: VersionId, b: VersionId) -> bool {
        match (self.properties(kind, a), self.properties(kind, b)) {
            (Some(a), Some(b)) => same_map(&a, &b),
            _ => false,
        }
    }

    /// Current storage must hold exactly what the head version says.
    fn check_current(
        &self,
        kind: EntityKind,
        id: u64,
        head: Option<&Facts>,
    ) -> Option<DerivedStateFault> {
        let stored = match kind {
            EntityKind::Node => self
                .current
                .get_node(NodeId::new(id).ok()?)
                .ok()
                .map(|n| (n.current_version, n.label, None, n.properties)),
            EntityKind::Edge => self.current.get_edge(EdgeId::new(id).ok()?).ok().map(|e| {
                (
                    e.current_version,
                    e.label,
                    Some((e.source, e.target)),
                    e.properties,
                )
            }),
        };
        let live = head.filter(|h| h.is_live_head());
        let reason = match (live, stored) {
            (None, None) => return None,
            (None, Some(_)) => "current state holds an entity whose history has ended",
            (Some(_), None) => "current state is missing an entity whose history is live",
            (Some(h), Some((version, label, endpoints, properties))) => {
                if version == h.id
                    && label == h.label
                    && endpoints == h.endpoints
                    && self
                        .properties(kind, h.id)
                        .is_some_and(|p| same_map(&p, &properties))
                {
                    return None;
                }
                "current state differs from the entity's latest version"
            }
        };
        Some(fault(kind, id, head, reason))
    }

    /// Each current edge must be in the outgoing list of its source and the
    /// incoming list of its target, one time, and the lists must hold nothing
    /// else.
    fn check_adjacency(&self, scope: Option<(EntityKind, u64)>) -> Option<DerivedStateFault> {
        let mut outgoing: HashMap<NodeId, HashSet<EdgeId>> = HashMap::new();
        let mut incoming: HashMap<NodeId, HashSet<EdgeId>> = HashMap::new();
        match scope {
            None => {
                self.current.visit_nodes(|n| {
                    outgoing.entry(n.id).or_default();
                    incoming.entry(n.id).or_default();
                });
                self.current.visit_edges(|e| {
                    outgoing.entry(e.source).or_default().insert(e.id);
                    incoming.entry(e.target).or_default().insert(e.id);
                });
            }
            Some((EntityKind::Edge, id)) => {
                let edge = self.current.get_edge(EdgeId::new(id).ok()?).ok()?;
                let listed = self
                    .current
                    .get_outgoing_edges(edge.source)
                    .contains(&edge.id)
                    && self
                        .current
                        .get_incoming_edges(edge.target)
                        .contains(&edge.id);
                return (!listed).then(|| adjacency_fault(EntityKind::Edge, id));
            }
            // A node's lists are the edges' state, not the node's.
            Some((EntityKind::Node, _)) => return None,
        }
        let differs = |listed: Vec<EdgeId>, expected: &HashSet<EdgeId>| {
            listed.len() != expected.len() || listed.iter().any(|e| !expected.contains(e))
        };
        outgoing
            .iter()
            .find(|(n, edges)| differs(self.current.get_outgoing_edges(**n), edges))
            .or_else(|| {
                incoming
                    .iter()
                    .find(|(n, edges)| differs(self.current.get_incoming_edges(**n), edges))
            })
            .map(|(n, _)| adjacency_fault(EntityKind::Node, n.as_u64()))
    }
}

/// The transaction-time end a version must have.
#[derive(Clone, Copy)]
enum End {
    Open,
    At(Timestamp),
    /// The writes do not tell a delete from a retraction to a zero-length
    /// interval, and only the first closes this slice.
    OpenOrAt(Timestamp),
}

impl End {
    fn allows(self, stored: Timestamp) -> bool {
        match self {
            Self::Open => stored == TIMESTAMP_MAX,
            Self::At(end) => stored == end,
            Self::OpenOrAt(end) => stored == TIMESTAMP_MAX || stored == end,
        }
    }
}

/// What one write accounts for.
struct Step {
    /// `(copy, original)`: positions of the structural versions it appended.
    restated: [Option<(usize, usize)>; 2],
    /// Position after the last version it appended.
    next: usize,
}

type ReplayResult<T> = Result<T, (usize, &'static str)>;

/// Repeats one entity's writes on its slices.
struct Replay<'a> {
    versions: &'a [Facts],
    position: HashMap<VersionId, usize>,
    ends: Vec<End>,
    /// Still-recorded slices, the head last.
    open: Vec<usize>,
}

impl<'a> Replay<'a> {
    fn new(versions: &'a [Facts]) -> Self {
        Self {
            versions,
            position: versions
                .iter()
                .enumerate()
                .map(|(i, v)| (v.id, i))
                .collect(),
            ends: vec![End::Open; versions.len()],
            open: Vec::new(),
        }
    }

    /// The slice at `at` as it stood before any later write closed it.
    fn slice(&self, at: usize) -> (VersionId, BiTemporalInterval) {
        let v = &self.versions[at];
        let recorded = TimeRange::from(v.temporal.transaction_time().start());
        let slice = BiTemporalInterval::new(v.temporal.valid_time(), recorded);
        (v.id, slice)
    }

    fn close(&mut self, at: usize, end: End) {
        self.ends[at] = end;
        self.open.retain(|&o| o != at);
    }

    /// Apply the write whose first version is at `at`.
    fn step(&mut self, at: usize) -> ReplayResult<Step> {
        let write_at = if self.versions[at].id.is_structural() {
            at + 1
        } else {
            at
        };
        let Some(write) = self
            .versions
            .get(write_at)
            .filter(|w| !w.id.is_structural())
        else {
            return Err((at, "a structural version was not made by any write"));
        };
        let commit = write.temporal.transaction_time().start();
        let valid = write.temporal.valid_time();
        let carry = (write_at > at).then_some(at);
        let Some(&head) = self.open.last() else {
            if carry.is_some() {
                return Err((at, "a structural version was not made by any write"));
            }
            self.open.push(write_at);
            return Ok(Step {
                restated: [None, None],
                next: write_at + 1,
            });
        };

        let head_valid = self.versions[head].temporal.valid_time();
        let withdraws =
            write.is_tombstone() || (valid.start() == head_valid.start() && !valid.is_current());
        if withdraws {
            if carry.is_some() {
                return Err((at, "a structural version was not made by any write"));
            }
            // A retraction starts where the head does and closes only it. A
            // delete closes every slice.
            let others = match (write.is_tombstone(), valid.start() == head_valid.start()) {
                (true, true) => Some(End::OpenOrAt(commit)),
                (true, false) => Some(End::At(commit)),
                (false, _) => None,
            };
            for slice in self.open.clone() {
                if slice == head {
                    self.close(slice, End::At(commit));
                } else if let Some(end) = others {
                    self.close(slice, end);
                }
            }
            self.open.push(write_at);
            return Ok(Step {
                restated: [None, None],
                next: write_at + 1,
            });
        }

        let plan = plan_update(
            Some(self.slice(head)),
            self.open
                .iter()
                .filter(|&&o| o != head)
                .map(|&o| self.slice(o)),
            valid.start(),
        );
        let open_ended = plan.new_valid_to.is_none();
        // Before ADR-0061 an update superseded the head and appended nothing
        // else. The leaf binds the write's link and valid end, so a version
        // removed on disk does not look like that.
        let legacy =
            carry.is_none() && valid.is_current() && (plan.carry_from.is_some() || !open_ended);
        if legacy {
            self.close(head, End::At(commit));
            self.open.push(write_at);
            return Ok(Step {
                restated: [None, None],
                next: write_at + 1,
            });
        }

        let predecessor = plan.predecessor.map(|p| self.position[&p]);
        let reassert = plan.reassert.map(|p| self.position[&p]);
        if valid.end() != plan.new_valid_to.unwrap_or(TIMESTAMP_MAX) {
            return Err((write_at, "a write does not end where the next slice starts"));
        }
        let carried = match (carry, plan.carry_from.zip(predecessor)) {
            (None, None) => None,
            (Some(copy), Some((from, original))) => {
                self.expect_copy(copy, from, valid.start(), commit)?;
                Some((copy, original))
            }
            _ => {
                return Err((
                    at,
                    "the versions that restate earlier values do not match the write",
                ));
            }
        };
        let mut next = write_at + 1;
        let reasserted = match reassert {
            None => None,
            Some(original) => {
                let from = self.versions[original].temporal.valid_time().start();
                if next == self.versions.len() {
                    return Err((write_at, "the version that restates the head is missing"));
                }
                self.expect_copy(next, from, TIMESTAMP_MAX, commit)?;
                next += 1;
                Some((next - 1, original))
            }
        };

        match (predecessor, reassert) {
            (None, None) => self.close(head, End::At(commit)),
            (a, b) => {
                for slice in a.into_iter().chain(b) {
                    self.close(slice, End::At(commit));
                }
            }
        }
        self.open.extend(carry);
        self.open.push(write_at);
        self.open.extend(reasserted.map(|(copy, _)| copy));
        Ok(Step {
            restated: [carried, reasserted],
            next,
        })
    }

    /// The version at `at` must be structural and hold exactly
    /// `[from, to)`, recorded at `commit`.
    fn expect_copy(
        &self,
        at: usize,
        from: Timestamp,
        to: Timestamp,
        commit: Timestamp,
    ) -> ReplayResult<()> {
        let v = &self.versions[at];
        let valid = v.temporal.valid_time();
        if v.id.is_structural()
            && valid.start() == from
            && valid.end() == to
            && v.temporal.transaction_time().start() == commit
        {
            return Ok(());
        }
        Err((
            at,
            "a structural version does not hold the interval its write gave it",
        ))
    }
}

/// Equal content, with a NaN equal to itself: both sides are copies of the
/// same bytes, not numbers to compare.
fn same_map(a: &PropertyMap, b: &PropertyMap) -> bool {
    a == b || matches!((a.serialize(), b.serialize()), (Ok(a), Ok(b)) if a == b)
}

fn adjacency_fault(kind: EntityKind, id: u64) -> DerivedStateFault {
    fault(
        kind,
        id,
        None,
        "the adjacency lists differ from the current edges",
    )
}

fn fault(kind: EntityKind, id: u64, version: Option<&Facts>, reason: &str) -> DerivedStateFault {
    let what = match kind {
        EntityKind::Node => "node",
        EntityKind::Edge => "edge",
    };
    let at = version.map_or_else(String::new, |v| format!(" (version {})", v.id.as_u64()));
    DerivedStateFault {
        commit_ts: version.map(|v| v.temporal.transaction_time().start().wallclock()),
        reason: format!("{what} {id}{at}: {reason}"),
    }
}

#[cfg(test)]
mod tests;
