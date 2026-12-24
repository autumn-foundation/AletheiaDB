//! Reads over a valid-time range at one transaction time (`BETWEEN`).

use super::HistoricalStorage;
use crate::core::version::{EdgeVersion, NodeVersion};
use crate::core::{EdgeId, InternedString, NodeId, TimeRange, Timestamp};

impl HistoricalStorage {
    /// The versions of `node_id` recorded at `transaction_time` whose valid
    /// time overlaps `valid_range`, newest first.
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
    ) -> impl Iterator<Item = &NodeVersion> {
        let head = self
            .get_current_node_version(node_id)
            .and_then(|id| self.get_node_version(id));
        std::iter::successors(head, |version| {
            version
                .prev_version
                .and_then(|id| self.get_node_version(id))
        })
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
    ) -> impl Iterator<Item = &EdgeVersion> {
        let head = self
            .get_current_edge_version(edge_id)
            .and_then(|id| self.get_edge_version(id));
        std::iter::successors(head, |version| {
            version
                .prev_version
                .and_then(|id| self.get_edge_version(id))
        })
        .filter(move |version| {
            version
                .temporal
                .transaction_time()
                .contains(transaction_time)
                && version.temporal.valid_time().overlaps(&valid_range)
        })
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
