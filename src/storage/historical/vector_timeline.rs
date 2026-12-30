//! Read the vector timeline of one property from history (Issue #3888).
//!
//! The temporal vector index follows current storage: a node has a vector
//! from the commit that sets it until the commit that removes it (update,
//! delete, or retract). Current storage holds the open head of each node. At
//! commit `c`, that head is the version visible at
//! `(valid = MAX_VALID_TIMESTAMP, tx = c)`:
//!
//! - A normal or backdated update leaves an open head with the new content.
//! - A backfill update keeps the open head, so the content stays.
//! - Structural carry-forward versions have a closed valid interval, so they
//!   are not visible at the far-future valid time.
//! - Delete and retract leave no open head, so the read gives "no vector".

use std::sync::Arc;

use super::HistoricalStorage;
use crate::core::hlc::HybridTimestamp;
use crate::core::id::NodeId;
use crate::core::property::PropertyValue;
use crate::core::temporal::{MAX_VALID_TIMESTAMP, Timestamp};
use crate::core::version::FastHashMap;
use crate::index::vector::temporal::VectorChange;

/// The vector timeline of one property, read from history.
#[derive(Debug, Default)]
pub(crate) struct VectorTimeline {
    /// One entry for each commit that changed the vector of a node. Not sorted.
    pub(crate) changes: Vec<VectorChange>,
    /// Number of change points that could not be read: the cold tier gave an
    /// error, or the properties cannot be rebuilt. The previous value is kept
    /// for these points.
    pub(crate) unreadable: usize,
}

/// The vector of a node at one commit.
enum Probe {
    Known(Option<Arc<[f32]>>),
    Unknown,
}

impl HistoricalStorage {
    /// Get each change to the `property` vector of each node, from both tiers.
    ///
    /// `vector: None` in a change means the node has no vector after that
    /// commit. A change point that cannot be read is counted in
    /// [`VectorTimeline::unreadable`] and does not stop the read.
    pub(crate) fn node_vector_changes(&self, property: &str) -> VectorTimeline {
        let mut commits: FastHashMap<NodeId, Vec<Timestamp>> = FastHashMap::default();
        for version in self.node_versions.values() {
            commits
                .entry(version.node_id)
                .or_default()
                .push(version.commit_timestamp);
        }

        let mut timeline = VectorTimeline::default();
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(tiered) = &self.tiered_storage {
            let read = tiered.cold_storage().visit_links(
                &mut |version| {
                    if let Some(times) = commits.get_mut(&version.node_id) {
                        times.push(version.commit_timestamp);
                    }
                },
                &mut |_| {},
            );
            if let Err(_error) = read {
                timeline.unreadable += 1;
                #[cfg(feature = "observability")]
                tracing::error!(error = %_error, "could not read the cold tier for a vector timeline");
            }
        }
        for (node, mut times) in commits {
            times.sort_unstable();
            times.dedup();
            let mut previous: Option<Arc<[f32]>> = None;
            for at in times {
                let vector = match self.probe_vector(node, at, property) {
                    Probe::Known(vector) => vector,
                    Probe::Unknown => {
                        timeline.unreadable += 1;
                        continue;
                    }
                };
                if vector != previous {
                    timeline.changes.push(VectorChange {
                        at,
                        node,
                        vector: vector.clone(),
                    });
                    previous = vector;
                }
            }
        }
        timeline
    }

    /// Read the `property` vector of `node` as current storage held it after
    /// the commit at `at`.
    fn probe_vector(&self, node: NodeId, at: Timestamp, property: &str) -> Probe {
        let far_valid = HybridTimestamp::new_unchecked(MAX_VALID_TIMESTAMP, 0);
        let Some(version_id) = self.find_node_version_at_time(node, far_valid, at) else {
            return Probe::Known(None);
        };
        match self.reconstruct_node_properties(version_id) {
            Ok(properties) => match properties.get(property) {
                Some(PropertyValue::Vector(v)) => Probe::Known(Some(Arc::clone(v))),
                _ => Probe::Known(None),
            },
            Err(_) => Probe::Unknown,
        }
    }
}

#[cfg(test)]
mod tests;
