//! Break loops in a persisted version history.
//!
//! The versions of an entity are a chain: each one names the version before
//! it. Before 0.5.0, WAL replay could give one version id two times
//! (Issue #4072). The second write took the version for the head of its own
//! chain, so the version named itself. A later save put that link in the
//! file.
//!
//! Such a chain has no end and no anchor. `count_since_anchor` walked it for
//! good at each open, so the open never returned and gave no error. The
//! restore breaks each loop before it builds the chains.

use std::collections::{HashMap, HashSet};

use crate::storage::index_persistence::formats::{
    EdgeVersionEntry, NodeVersionEntry, PersistedPropertyMap, PersistedVersionType,
    TemporalIndexData,
};

/// One version in a persisted history.
trait Version {
    /// The id of the version.
    fn id(&self) -> u64;
    /// The id of its node or its edge.
    fn entity(&self) -> u64;
    /// Its place in time: when it was written, then its id.
    fn order(&self) -> (i64, u32, u64);
    /// The id of the version before it.
    fn before(&self) -> Option<u64>;
    /// The link to the version before it.
    fn prev(&mut self) -> &mut Option<u64>;
    /// The link to the version after it.
    fn next(&mut self) -> &mut Option<u64>;
    /// True when it holds only what changed since the version before it.
    fn is_delta(&self) -> bool;
    /// Makes it a full copy: of `all` when that is known, else of what it
    /// holds.
    fn fill(&mut self, all: Option<PersistedPropertyMap>);
}

macro_rules! version {
    ($entry:ty, $entity:ident) => {
        impl Version for $entry {
            fn id(&self) -> u64 {
                self.version_id
            }
            fn entity(&self) -> u64 {
                self.$entity
            }
            fn order(&self) -> (i64, u32, u64) {
                (self.tx_time, self.tx_time_logical, self.version_id)
            }
            fn before(&self) -> Option<u64> {
                self.prev_version
            }
            fn prev(&mut self) -> &mut Option<u64> {
                &mut self.prev_version
            }
            fn next(&mut self) -> &mut Option<u64> {
                &mut self.next_version
            }
            fn is_delta(&self) -> bool {
                matches!(self.version_type, PersistedVersionType::Delta { .. })
            }
            fn fill(&mut self, all: Option<PersistedPropertyMap>) {
                if let Some(all) = all {
                    self.properties = all;
                }
                self.version_type = PersistedVersionType::Anchor;
            }
        }
    };
}

version!(NodeVersionEntry, node_id);
version!(EdgeVersionEntry, edge_id);

/// For each version, the place of the version before it, when the history
/// holds that one.
fn links<V: Version>(versions: &[V]) -> Vec<Option<usize>> {
    let places: HashMap<u64, usize> = versions
        .iter()
        .enumerate()
        .map(|(at, version)| (version.id(), at))
        .collect();
    versions
        .iter()
        .map(|version| version.before().and_then(|id| places.get(&id).copied()))
        .collect()
}

/// Each loop of `prev`, as the places on it. The walk visits each place
/// once.
fn loops(prev: &[Option<usize>]) -> Vec<Vec<usize>> {
    // The walk that first came to a place. Zero is none yet.
    let mut seen = vec![0_usize; prev.len()];
    let mut found = Vec::new();
    for start in 0..prev.len() {
        let walk = start + 1;
        let mut path = Vec::new();
        let mut at = Some(start);
        while let Some(here) = at {
            if seen[here] == walk {
                let from = path.iter().position(|&place| place == here).unwrap_or(0);
                found.push(path.split_off(from));
                break;
            }
            if seen[here] != 0 {
                break;
            }
            seen[here] = walk;
            path.push(here);
            at = prev[here];
        }
    }
    found
}

/// True when a walk back from `from` comes to `to`. The chains hold no loop
/// at this point.
fn reaches(prev: &[Option<usize>], from: usize, to: usize) -> bool {
    std::iter::successors(Some(from), |&at| prev[at]).any(|at| at == to)
}

/// Breaks each loop in `versions`, and gives the number of loops.
/// `current` gives the live version of an entity and all it holds.
///
/// The oldest version of a loop has the wrong link, because no version can
/// come after itself. It takes the version that names it as its next one,
/// or it becomes the first of its chain. The first of a chain must be a
/// full copy. The second write of the loop also cost the change that the
/// version held. So the live version becomes a full copy of what the graph
/// holds, and what the memory knows now stays exact.
fn mend_versions<V: Version>(
    versions: &mut [V],
    current: impl Fn(u64) -> Option<(u64, PersistedPropertyMap)>,
) -> usize {
    let mut prev = links(versions);
    let found = loops(&prev);
    let mut starts = Vec::new();
    for places in &found {
        let Some(&first) = places.iter().min_by_key(|&&at| versions[at].order()) else {
            continue;
        };
        let id = versions[first].id();
        *versions[first].prev() = None;
        if let Some(wrong) = prev[first].take()
            && *versions[wrong].next() == Some(id)
        {
            *versions[wrong].next() = None;
        }
        starts.push(first);
    }
    let mut named: HashMap<u64, Vec<usize>> = HashMap::new();
    if !starts.is_empty() {
        for (at, version) in versions.iter_mut().enumerate() {
            if let Some(next) = *version.next() {
                named.entry(next).or_default().push(at);
            }
        }
    }
    for &first in &starts {
        let (id, entity) = (versions[first].id(), versions[first].entity());
        let before = named
            .get(&id)
            .into_iter()
            .flatten()
            .copied()
            .filter(|&at| versions[at].entity() == entity && !reaches(&prev, at, first))
            .max_by_key(|&at| versions[at].order());
        if let Some(before) = before {
            *versions[first].prev() = Some(versions[before].id());
            prev[first] = Some(before);
        } else if versions[first].is_delta() {
            versions[first].fill(None);
        }
    }
    let entities: HashSet<u64> = starts.iter().map(|&at| versions[at].entity()).collect();
    let live: HashMap<u64, PersistedPropertyMap> =
        entities.into_iter().filter_map(&current).collect();
    if !live.is_empty() {
        for version in versions.iter_mut() {
            if let Some(all) = live.get(&version.id()) {
                version.fill(Some(all.clone()));
            }
        }
    }
    found.len()
}

/// True when a version of `data` comes after itself.
pub(super) fn has_loop(data: &TemporalIndexData) -> bool {
    !loops(&links(&data.node_versions)).is_empty() || !loops(&links(&data.edge_versions)).is_empty()
}

/// Breaks each loop in `data`, and gives the number of loops. `node` and
/// `edge` give the live version of an entity and its properties, when the
/// caller knows them.
pub(super) fn mend(
    data: &mut TemporalIndexData,
    node: impl Fn(u64) -> Option<(u64, PersistedPropertyMap)>,
    edge: impl Fn(u64) -> Option<(u64, PersistedPropertyMap)>,
) -> usize {
    let found =
        mend_versions(&mut data.node_versions, node) + mend_versions(&mut data.edge_versions, edge);
    if found > 0 {
        eprintln!(
            "Warning: {found} version chain(s) of the saved history came back to themselves. \
             The restore broke each loop. Current state is complete, but an as-of read can miss \
             a change of these chains."
        );
    }
    found
}

#[cfg(test)]
mod tests;
