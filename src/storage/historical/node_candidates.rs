//! The ids of the nodes with recorded history, in ascending order, from a
//! given id on.
//!
//! A cursor page resumes here. Node ids come from a counter, so they are
//! dense: the ids that follow `from` are found by probing, and the cost of a
//! page does not depend on how many nodes earlier pages returned. When the ids
//! are sparse, or `from` is near the end, one pass over the version heads
//! collects what is left.

use std::vec::IntoIter;

use super::HistoricalStorage;
use crate::core::id::{NodeId, cap_ids};

/// How many ids past `from` are probed for each id wanted, before the ids
/// count as sparse.
const PROBES_PER_ID: usize = 4;

/// Ascending ids of nodes with a recorded version, at most
/// `max_schema_as_of_entities` of them.
///
/// Every call takes the storage, so the caller chooses how long the read lock
/// is held.
pub(crate) struct NodeCandidates {
    buffered: IntoIter<NodeId>,
    /// The lowest id that is not buffered yet.
    from: u64,
    /// How many more ids the cap allows.
    left: usize,
    /// No id at `from` or above has a version.
    exhausted: bool,
}

impl NodeCandidates {
    /// The candidates whose id is `from` or higher.
    pub(crate) fn starting_at(from: u64, historical: &HistoricalStorage) -> Self {
        Self {
            buffered: Vec::new().into_iter(),
            from,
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
        let ids = match historical.probe_versioned_nodes(self.from, chunk.clamp(1, self.left)) {
            Some(ids) => ids,
            None => {
                let (ids, more) = historical.versioned_nodes_from(self.from, self.left);
                self.exhausted = !more;
                ids
            }
        };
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
        let more = !self.exhausted
            && (historical.probe_versioned_nodes(self.from, 1).is_some()
                || !historical.versioned_nodes_from(self.from, 1).0.is_empty());
        more.then_some(self.from)
    }
}

impl HistoricalStorage {
    /// The `count` lowest ids of nodes with a version, from `from` on, or
    /// `None` when probing the ids after `from` does not find that many.
    fn probe_versioned_nodes(&self, from: u64, count: usize) -> Option<Vec<NodeId>> {
        let probes = count.saturating_mul(PROBES_PER_ID);
        // One pass over so few heads costs no more than the probes.
        if self.node_version_heads.len() <= probes {
            return None;
        }
        let mut ids = Vec::with_capacity(count);
        for raw in from..from.saturating_add(probes as u64) {
            // An id past the valid range: nothing follows it.
            let id = NodeId::new(raw).ok()?;
            if self.node_version_heads.contains_key(&id) {
                ids.push(id);
                if ids.len() == count {
                    return Some(ids);
                }
            }
        }
        None
    }

    /// The `max` lowest ids of nodes with a version, from `from` on, and
    /// whether more follow them. Reads every version head.
    fn versioned_nodes_from(&self, from: u64, max: usize) -> (Vec<NodeId>, bool) {
        let mut ids: Vec<NodeId> = self
            .node_version_heads
            .keys()
            .copied()
            .filter(|id| id.as_u64() >= from)
            .collect();
        let more = cap_ids(&mut ids, max);
        ids.sort_unstable();
        (ids, more)
    }
}

#[cfg(test)]
mod tests;
