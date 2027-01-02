//! Provenance hash chain integration on [`AletheiaDB`] (Issue #3351).
//!
//! This module wires the opt-in tamper-evident chain into the database:
//! - rebuilding the unsealed tail from replayed history at startup,
//! - checking the state that no sealed leaf binds ([`coverage`]), and
//! - the public verification / anchor-export API.
//!
//! The commit path hands each transaction to the sealer itself
//! (`api::transaction::write::chain_seal`).
//!
//! When the chain is disabled (the default), none of this runs and the verify
//! API returns a clear "not enabled" error, so behavior is byte-identical to a
//! database without the feature.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::core::error::{Error, Result};
use crate::core::id::{EntityId, VersionId};
use crate::core::temporal::Timestamp;
use crate::db::AletheiaDB;
use crate::provenance_chain::{
    ChainHead, ChainVerification, EntityKind, PendingTx, ProvenanceChain,
};

pub(crate) mod coverage;

/// A single version reference: `(kind, entity_id, version_id)`.
type VersionRef = (EntityKind, u64, u64);

/// Restored versions grouped by their exact commit timestamp `(wallclock,
/// logical)` — one group per recovered transaction, keyed for ascending order.
type CommitGroups = BTreeMap<(i64, u32), Vec<VersionRef>>;

/// How far behind the head the startup scan still seals a version that the
/// chain does not bind, in microseconds.
///
/// A commit is handed to the sealer just after it becomes visible, so a crash
/// can catch it with a later commit already sealed. Such a version is as
/// recent as the unsealed tail and is sealed with it. An older one was put
/// there after its time was sealed.
const LATE_SEAL_WINDOW_MICROS: i64 = 1_000_000;

impl AletheiaDB {
    /// Bring the chain in line with restored history (Issue #3351 AC6).
    ///
    /// Groups every write in history by its exact commit timestamp (a
    /// transaction's versions share one HLC stamp) and seals each group beyond
    /// the loaded head, in commit order, so the chain covers the full recovered
    /// prefix. Structural versions are skipped, as on the live path.
    ///
    /// A write at or before the head must be sealed already. One that is not
    /// is sealed late if it is within [`LATE_SEAL_WINDOW_MICROS`] of the head,
    /// and noted as unsealed otherwise, which fails verification: it was
    /// inserted into stored history after its time was sealed.
    ///
    /// Call this only while nothing else commits: at startup, after WAL replay
    /// and before the sealer thread starts, and when a replica is promoted.
    pub(crate) fn rebuild_chain_tail(&self, chain: &Arc<ProvenanceChain>) {
        let anchor_lsn = chain.head().anchor_lsn;
        let head = chain.last_sealed_commit();
        let sealed = chain.sealed_refs();

        // Group version refs by their full commit Timestamp so two transactions
        // sharing a wallclock (different logical) stay distinct.
        let mut groups: CommitGroups = BTreeMap::new();
        {
            let historical = self.historical.read();
            let mut add = |ts: Timestamp, kind, id: u64, vid: VersionId| {
                let version = (kind, id, vid.as_u64());
                if !vid.is_structural() && !sealed.contains(&version) {
                    groups
                        .entry((ts.wallclock(), ts.logical()))
                        .or_default()
                        .push(version);
                }
            };
            for (vid, v) in historical.get_node_versions() {
                let ts = v.temporal.transaction_time().start();
                add(ts, EntityKind::Node, v.node_id.as_u64(), *vid);
            }
            for (vid, v) in historical.get_edge_versions() {
                let ts = v.temporal.transaction_time().start();
                add(ts, EntityKind::Edge, v.edge_id.as_u64(), *vid);
            }
            // A version can reach the disk before the sealer binds it. wasm32 has no
            // cold tier.
            #[cfg(not(target_arch = "wasm32"))]
            {
                let read = historical.visit_cold_versions(|entity, vid, ts| match entity {
                    EntityId::Node(id) => add(ts, EntityKind::Node, id.as_u64(), vid),
                    EntityId::Edge(id) => add(ts, EntityKind::Edge, id.as_u64(), vid),
                });
                if let Err(_error) = read {
                    #[cfg(feature = "observability")]
                    tracing::error!(error = %_error, "could not read the cold tier for the provenance chain");
                }
            }
        }

        for ((wallclock, logical), refs) in groups {
            if let Some(head) = head
                && (wallclock, logical) <= head
                && wallclock < head.0.saturating_sub(LATE_SEAL_WINDOW_MICROS)
            {
                for (kind, id, version_id) in refs {
                    chain.note_unsealed(kind, id, version_id, wallclock);
                }
                continue;
            }
            let pending = PendingTx {
                commit_ts_micros: wallclock,
                // The full HLC commit timestamp (wallclock + logical) is what the
                // digest binds — identical in the live-seal and rebuild paths, so
                // a rebuilt chain reproduces the live head (Issue #3351 finding 4).
                commit_ts_logical: logical,
                // Synthetic tx id for rebuilt records: the WAL does not carry the
                // original tx id, and it is NOT folded into the digest — it is
                // record metadata only, so any stable value is fine.
                tx_id: wallclock as u64,
                anchor_lsn,
                entity_refs: refs,
            };
            let _ = chain.seal_pending_sync(pending);
        }
        let _ = chain.checkpoint();
    }

    /// Verify the entire provenance hash chain against stored history
    /// (Issue #3351 AC2). Returns the earliest broken sequence number on tamper.
    ///
    /// Also fails when the database holds state the chain does not account for:
    /// a write from behind the head that was never sealed, or a carry-forward
    /// version, a current-state copy or an adjacency list that differs from the
    /// sealed versions it comes from.
    ///
    /// # Errors
    ///
    /// Returns [`Error::FailedPrecondition`] when the provenance hash chain is not enabled on
    /// this database (see [`ChainConfig`](crate::provenance_chain::ChainConfig)).
    pub fn verify_chain(&self) -> Result<ChainVerification> {
        Ok(self.require_chain()?.verify_full())
    }

    /// Verify only one entity's contribution to the chain (Issue #3351 AC2),
    /// recomputing just that entity's leaves.
    ///
    /// # Errors
    ///
    /// Returns [`Error::FailedPrecondition`] when the chain is not enabled.
    pub fn verify_entity_chain(&self, kind: EntityKind, id: u64) -> Result<ChainVerification> {
        Ok(self.require_chain()?.verify_entity(kind, id))
    }

    /// Export the current chain head as an external anchor (Issue #3351 AC4).
    ///
    /// # Errors
    ///
    /// Returns [`Error::FailedPrecondition`] when the chain is not enabled.
    pub fn export_chain_head(&self) -> Result<ChainHead> {
        Ok(self.require_chain()?.export_head())
    }

    /// Prove the current chain append-only-extends a previously exported anchor
    /// (Issue #3351 AC4); detects rollback (truncation) and fork (divergence).
    ///
    /// # Errors
    ///
    /// Returns [`Error::FailedPrecondition`] when the chain is not enabled.
    pub fn verify_chain_against(&self, anchor: &ChainHead) -> Result<ChainVerification> {
        Ok(self.require_chain()?.verify_against_anchor(anchor))
    }

    #[cfg(feature = "semantic-reasoning")]
    /// Sequence number of the sealed transaction that binds `(kind, id)` at
    /// `version_id`, or `None` if that version is not sealed yet or predates
    /// the chain's genesis.
    ///
    /// # Errors
    ///
    /// Returns [`Error::FailedPrecondition`] when the chain is not enabled.
    pub(crate) fn chain_sealed_seq(
        &self,
        kind: EntityKind,
        id: u64,
        version_id: u64,
    ) -> Result<Option<u64>> {
        Ok(self.require_chain()?.sealed_seq(kind, id, version_id))
    }

    #[cfg(feature = "semantic-reasoning")]
    /// The genesis head the chain was seeded with: its `commit_ts` is the
    /// wallclock (microseconds) at which the chain was enabled.
    ///
    /// # Errors
    ///
    /// Returns [`Error::FailedPrecondition`] when the chain is not enabled.
    pub(crate) fn chain_genesis(&self) -> Result<ChainHead> {
        Ok(self.require_chain()?.genesis())
    }

    fn require_chain(&self) -> Result<&Arc<ProvenanceChain>> {
        self.chain.as_ref().ok_or_else(|| {
            Error::FailedPrecondition(
                "provenance hash chain is not enabled (set ChainConfig::enabled = true)"
                    .to_string(),
            )
        })
    }
}

#[cfg(test)]
mod tamper_tests;

#[cfg(test)]
mod cold_link_tests;

#[cfg(all(test, feature = "audit-export"))]
mod crypto_shred_ac4_tests;
