//! The ids of the nodes with recorded history, in ascending order, from a
//! given id on.
//!
//! A cursor page resumes here. Node ids come from a counter, so they are
//! dense: the ids that follow `from` are found by probing, and the cost of a
//! page does not depend on how many nodes earlier pages returned. When the ids
//! are sparse, or `from` is near the end, one pass over the version heads
//! collects what is left.

use std::ops::Range;
use std::vec::IntoIter;

use super::HistoricalStorage;
use crate::core::id::{NodeId, cap_ids};

/// How many ids past `from` are probed for each id wanted, before the ids
/// count as sparse.
const PROBES_PER_ID: usize = 4;

/// The end of an id range that takes every later id. No node has this id.
pub(crate) const NO_END: u64 = u64::MAX;

/// Ascending ids of nodes with a recorded version, at most
/// `max_schema_as_of_entities` of them.
///
/// Every call takes the storage, so the caller chooses how long the read lock
/// is held.
pub(crate) struct NodeCandidates {
    buffered: IntoIter<NodeId>,
    /// The lowest id that is not buffered yet.
    from: u64,
    /// The end of the range, not included.
    until: u64,
    /// How many more ids the cap allows.
    left: usize,
    /// No id from `from` to the end has a version.
    exhausted: bool,
}

impl NodeCandidates {
    /// The candidates whose id is in `ids`.
    pub(crate) fn within(ids: Range<u64>, historical: &HistoricalStorage) -> Self {
        Self {
            buffered: Vec::new().into_iter(),
            from: ids.start,
            until: ids.end,
            // At least one, so that a cursor over these always advances.
            left: historical.max_schema_as_of_entities().max(1),
            exhausted: false,
        }
    }

    /// The next id. `chunk` is how many ids to look up at a time.
    pub(crate) fn next(&mut self, historical: &HistoricalStorage, chunk: usize) -> Option<NodeId> {
        if let Some(id) = self.buffered.next() {
            return Some(id);
        }
        if self.exhausted || self.left == 0 {
            return None;
        }
        let wanted = chunk.clamp(1, self.left);
        let (ids, more) = historical.versioned_nodes_in(self.from, self.until, wanted, self.left);
        self.exhausted = !more;
        self.left -= ids.len();
        if let Some(last) = ids.last() {
            self.from = last.as_u64() + 1;
        }
        self.buffered = ids.into_iter();
        self.buffered.next()
    }

    /// Up to `max` more ids.
    pub(crate) fn take(&mut self, historical: &HistoricalStorage, max: usize) -> Vec<NodeId> {
        std::iter::from_fn(|| self.next(historical, max))
            .take(max)
            .collect()
    }

    /// Where to resume when the cap ended the candidates before their end.
    /// `None` when there are none left. Call it after `next` returns `None`.
    pub(crate) fn resume_from(&self, historical: &HistoricalStorage) -> Option<u64> {
        if self.exhausted {
            return None;
        }
        let (next, _) = historical.versioned_nodes_in(self.from, self.until, 1, 1);
        next.first().map(|_| self.from)
    }
}

impl HistoricalStorage {
    /// The lowest ids in `from..until` of nodes with a version, and whether
    /// more can follow them. Returns `wanted` ids when probing finds them, and
    /// up to `max` when it has to read every version head.
    fn versioned_nodes_in(
        &self,
        from: u64,
        until: u64,
        wanted: usize,
        max: usize,
    ) -> (Vec<NodeId>, bool) {
        self.probe_versioned_nodes(from, until, wanted)
            .unwrap_or_else(|| self.read_versioned_nodes(from, until, max))
    }

    /// The `wanted` lowest ids in `from..until`, or all of them when the
    /// probes reach `until`, and whether more can follow. `None` when the ids
    /// are too sparse to probe.
    fn probe_versioned_nodes(
        &self,
        from: u64,
        until: u64,
        wanted: usize,
    ) -> Option<(Vec<NodeId>, bool)> {
        let end = until.min(from.saturating_add(wanted.saturating_mul(PROBES_PER_ID) as u64));
        // One pass over so few heads costs no more than the probes.
        if self.node_version_heads.len() as u64 <= end.saturating_sub(from) {
            return None;
        }
        let mut ids = Vec::with_capacity(wanted);
        for raw in from..end {
            // An id past the valid range: nothing follows it.
            let Ok(id) = NodeId::new(raw) else {
                return Some((ids, false));
            };
            if self.node_version_heads.contains_key(&id) {
                ids.push(id);
                if ids.len() == wanted {
                    return Some((ids, true));
                }
            }
        }
        (end == until).then_some((ids, false))
    }

    /// The `max` lowest ids in `from..until` of nodes with a version, and
    /// whether more follow them. Reads every version head.
    fn read_versioned_nodes(&self, from: u64, until: u64, max: usize) -> (Vec<NodeId>, bool) {
        let mut ids: Vec<NodeId> = self
            .node_version_heads
            .keys()
            .copied()
            .filter(|id| (from..until).contains(&id.as_u64()))
            .collect();
        let more = cap_ids(&mut ids, max);
        ids.sort_unstable();
        (ids, more)
    }
}

/// Split all node ids into at most `parts` ranges that hold about the same
/// number of `ids`. Every id is in exactly one range: the first starts at 0,
/// and the last one has no end.
pub(crate) fn split_ids(mut ids: Vec<NodeId>, parts: usize) -> Vec<Range<u64>> {
    ids.sort_unstable();
    let parts = parts.clamp(1, ids.len().max(1));
    let mut ranges = Vec::with_capacity(parts);
    let mut from = 0;
    for part in 1..parts {
        let until = ids[part * ids.len() / parts].as_u64();
        ranges.push(from..until);
        from = until;
    }
    ranges.push(from..NO_END);
    ranges
}

#[cfg(test)]
mod tests;
