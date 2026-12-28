//! Reads over a valid-time range at one transaction time (`BETWEEN`).

use super::{HistoricalStorage, VersionRef};
use crate::core::version::{EdgeVersion, NodeVersion};
use crate::core::{EdgeId, EntityId, InternedString, NodeId, TimeRange, Timestamp, VersionId};

impl HistoricalStorage {
    /// The versions of `node_id` recorded at `transaction_time` whose valid
    /// time overlaps `valid_range`, in no set order.
    ///
    /// The transaction-time test is the one a point-in-time `AS OF` uses. So
    /// these are the versions that `AS OF (v, transaction_time)` finds, over
    /// every instant `v` of the range. A version closed by a later correction
    /// or retraction is not one of them.
    pub(crate) fn node_versions_during(
        &self,
        node_id: NodeId,
        valid_range: TimeRange,
        transaction_time: Timestamp,
    ) -> impl Iterator<Item = VersionRef<'_, NodeVersion>> {
        // Over the cold tier, a chain walk reads every version of the node from
        // disk. The index names the few that the range needs.
        let indexed = self.indexed_during(node_id.into(), valid_range);
        let head = match &indexed {
            Some(_) => None,
            None => self.get_current_node_version(node_id),
        };
        let chain = std::iter::successors(
            head.and_then(|id| self.node_version_any_tier(id)),
            move |version| self.node_version_any_tier(version.prev_version?),
        );
        indexed
            .into_iter()
            .flatten()
            .filter_map(move |id| self.node_version_any_tier(id))
            .chain(chain)
            .filter(move |version| {
                version
                    .temporal
                    .transaction_time()
                    .contains(transaction_time)
                    && version.temporal.valid_time().overlaps(&valid_range)
            })
    }

    /// The edge twin of [`Self::node_versions_during`].
    pub(crate) fn edge_versions_during(
        &self,
        edge_id: EdgeId,
        valid_range: TimeRange,
        transaction_time: Timestamp,
    ) -> impl Iterator<Item = VersionRef<'_, EdgeVersion>> {
        // Over the cold tier, a chain walk reads every version of the edge from
        // disk. The index names the few that the range needs.
        let indexed = self.indexed_during(edge_id.into(), valid_range);
        let head = match &indexed {
            Some(_) => None,
            None => self.get_current_edge_version(edge_id),
        };
        let chain = std::iter::successors(
            head.and_then(|id| self.edge_version_any_tier(id)),
            move |version| self.edge_version_any_tier(version.prev_version?),
        );
        indexed
            .into_iter()
            .flatten()
            .filter_map(move |id| self.edge_version_any_tier(id))
            .chain(chain)
            .filter(move |version| {
                version
                    .temporal
                    .transaction_time()
                    .contains(transaction_time)
                    && version.temporal.valid_time().overlaps(&valid_range)
            })
    }

    /// The versions of `entity` whose valid time overlaps `valid_range`, by the
    /// temporal index. `None` if the history is all in memory, or if there is
    /// no index: then the caller walks the chain.
    fn indexed_during(&self, entity: EntityId, valid_range: TimeRange) -> Option<Vec<VersionId>> {
        #[cfg(not(target_arch = "wasm32"))]
        if self.tiered_storage.is_some()
            && let Some(indexes) = &self.temporal_indexes
        {
            return Some(match entity {
                EntityId::Node(id) => {
                    indexes.find_node_versions_in_valid_time_range(id, valid_range)
                }
                EntityId::Edge(id) => {
                    indexes.find_edge_versions_in_valid_time_range(id, valid_range)
                }
            });
        }
        let _ = (entity, valid_range);
        None
    }

    /// Outgoing edges of `source` that the temporal adjacency index holds as
    /// valid at some instant of `valid_range`. Empty if no index is configured.
    pub(crate) fn outgoing_edges_during(
        &self,
        source: NodeId,
        label: Option<InternedString>,
        valid_range: &TimeRange,
        transaction_time: Timestamp,
    ) -> Vec<EdgeId> {
        self.temporal_adjacency_index
            .as_ref()
            .map(|index| index.get_outgoing_during(source, label, valid_range, transaction_time))
            .unwrap_or_default()
    }

    /// The incoming twin of [`Self::outgoing_edges_during`].
    pub(crate) fn incoming_edges_during(
        &self,
        target: NodeId,
        label: Option<InternedString>,
        valid_range: &TimeRange,
        transaction_time: Timestamp,
    ) -> Vec<EdgeId> {
        self.temporal_adjacency_index
            .as_ref()
            .map(|index| index.get_incoming_during(target, label, valid_range, transaction_time))
            .unwrap_or_default()
    }
}
