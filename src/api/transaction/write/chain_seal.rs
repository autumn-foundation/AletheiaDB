//! What a committed transaction hands to the provenance hash chain
//! (Issue #3351).

use super::super::BufferedWrite;
use super::WriteTransaction;
use crate::core::id::VersionId;
use crate::core::temporal::Timestamp;
use crate::provenance_chain::{EntityKind, PendingTx};

impl WriteTransaction {
    /// The versions this committed transaction wrote.
    ///
    /// A create or an update carries its version id in the buffer. A delete or
    /// a retraction takes the next one of `closing_version_ids`, in buffer
    /// order, as the apply step did. The structural versions an update appends
    /// are not in the list: replay mints their ids again, so verification
    /// derives them from the sealed ones instead.
    pub(super) fn pending_chain_tx(
        &self,
        commit_ts: Timestamp,
        closing_version_ids: &[VersionId],
    ) -> PendingTx {
        let mut closing = closing_version_ids.iter().copied();
        let entity_refs = self
            .buffer
            .operations()
            .iter()
            .filter_map(|op| {
                let (kind, id, version) = match op {
                    BufferedWrite::CreateNode {
                        node_id,
                        version_id,
                        ..
                    }
                    | BufferedWrite::UpdateNode {
                        node_id,
                        version_id,
                        ..
                    } => (EntityKind::Node, node_id.as_u64(), Some(*version_id)),
                    BufferedWrite::CreateEdge {
                        edge_id,
                        version_id,
                        ..
                    }
                    | BufferedWrite::UpdateEdge {
                        edge_id,
                        version_id,
                        ..
                    } => (EntityKind::Edge, edge_id.as_u64(), Some(*version_id)),
                    BufferedWrite::DeleteNode { node_id, .. }
                    | BufferedWrite::RetractNode { node_id, .. } => {
                        (EntityKind::Node, node_id.as_u64(), closing.next())
                    }
                    BufferedWrite::DeleteEdge { edge_id, .. }
                    | BufferedWrite::RetractEdge { edge_id, .. } => {
                        (EntityKind::Edge, edge_id.as_u64(), closing.next())
                    }
                };
                version.map(|v| (kind, id, v.as_u64()))
            })
            .collect();
        PendingTx {
            commit_ts_micros: commit_ts.wallclock(),
            commit_ts_logical: commit_ts.logical(),
            tx_id: self.tx_id.as_u64(),
            anchor_lsn: self.wal.current_lsn().0,
            entity_refs,
        }
    }
}
