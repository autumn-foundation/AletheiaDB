//! Write conflict detection for Snapshot Isolation.
//!
//! This module implements the "First-Committer-Wins" rule, ensuring that two
//! concurrent transactions cannot modify the same entity.
//!
//! # Snapshot Isolation
//!
//! In Snapshot Isolation, a transaction T1 must abort if it attempts to modify
//! an entity that was modified by another transaction T2 that committed after
//! T1 started.
//!
//! # Mechanism
//!
//! We iterate through all entities modified in the write buffer and check their
//! current version in storage. If the current version's `commit_timestamp` is
//! greater than our `snapshot_timestamp`, a conflict has occurred.

#![warn(clippy::too_many_lines)]

use super::WriteTransaction;
use super::cas::CasTarget;
use crate::api::transaction::BufferedWrite;
use crate::core::error::{Result, TransactionError};
use crate::core::id::{EdgeId, EntityId, NodeId};
use crate::core::temporal::Timestamp;
use std::collections::HashSet;

/// Detect write-write conflicts for Snapshot Isolation.
///
/// Runs two checks in this order:
/// 1. [`check_cas_preconditions`]: the pre-lock CAS fast path (Issue #3577).
/// 2. [`check_snapshot_isolation`]: First-Committer-Wins for each buffered
///    update, delete, and retract.
///
/// # Errors
///
/// - `TransactionError::CasMismatch` if a pure CAS expects a stale version.
/// - `TransactionError::SerializationFailure` if a write-write conflict occurs.
pub(crate) fn detect_conflicts(tx: &WriteTransaction) -> Result<()> {
    check_cas_preconditions(tx)?;
    check_snapshot_isolation(tx)
}

/// Pre-lock CAS fast path (Issue #3577).
///
/// Rejects a pure CAS (`lease: None`) whose expected version is not the
/// committed head. It only reads current storage and holds no write-path
/// lock, so it adds no lock site.
///
/// This is an optimization only. The authoritative check is
/// `cas::detect_cas_precondition_violations`, which runs before the WAL
/// append (Issue #3413). This check lets a stale CAS fail before the commit
/// takes `current_timestamp`.
///
/// It is sound for a pure CAS: the committed head only moves forward, so a
/// mismatch now cannot become a match at commit. It is not sound for a lease
/// claim: the lease can expire before the commit timestamp. Thus lease claims
/// skip this check. A fenced claim always has a lease today
/// (`claim_with_lease_fenced_impl`). A future fence-only claim must also
/// skip this check.
///
/// # Errors
///
/// Returns `TransactionError::CasMismatch` for the first stale pure CAS.
fn check_cas_preconditions(tx: &WriteTransaction) -> Result<()> {
    for precondition in &tx.cas_preconditions {
        if precondition.lease.is_some() {
            continue;
        }
        let actual = match precondition.target {
            CasTarget::Node(node_id) => {
                tx.current.get_node(node_id).ok().map(|n| n.current_version)
            }
            CasTarget::Edge(edge_id) => {
                tx.current.get_edge(edge_id).ok().map(|e| e.current_version)
            }
        };
        if actual != Some(precondition.expected_version) {
            return Err(TransactionError::CasMismatch {
                expected: precondition.expected_version,
                actual,
            }
            .into());
        }
    }
    Ok(())
}

/// The ids this transaction creates (Issue #3417).
///
/// A same-transaction create cannot conflict: its id is new, so no other
/// transaction has a version for it. A later write to it reads the buffered
/// create, so a missing committed row is expected, not a concurrent delete.
#[derive(Debug, Default)]
struct SameTxCreates {
    nodes: HashSet<NodeId>,
    edges: HashSet<EdgeId>,
}

impl SameTxCreates {
    fn collect(tx: &WriteTransaction) -> Self {
        let mut created = Self::default();
        for write in tx.buffer.operations() {
            match write {
                BufferedWrite::CreateNode { node_id, .. } => {
                    created.nodes.insert(*node_id);
                }
                BufferedWrite::CreateEdge { edge_id, .. } => {
                    created.edges.insert(*edge_id);
                }
                _ => {}
            }
        }
        created
    }
}

/// Whether a write needs its entity to still exist at commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presence {
    /// Update and retract: a missing entity means a concurrent delete.
    Required,
    /// Delete: a missing entity is not a conflict.
    Optional,
}

/// First-Committer-Wins for each buffered update, delete, and retract.
///
/// Skips same-transaction creates ([`SameTxCreates`]). Also skips CAS
/// targets of an update: their conflict rule is the CAS version check under
/// the `historical.write()` guard. A first-committer-wins failure here would
/// give a retriable `SerializationFailure` where the caller must get the
/// non-retriable `CasMismatch`. Creates need no check.
///
/// # Errors
///
/// Returns `TransactionError::SerializationFailure` for the first conflict.
fn check_snapshot_isolation(tx: &WriteTransaction) -> Result<()> {
    let created = SameTxCreates::collect(tx);
    let cas_nodes = tx.cas_target_nodes();
    let cas_edges = tx.cas_target_edges();
    for write in tx.buffer.operations() {
        let (entity, presence) = match write {
            BufferedWrite::UpdateNode { node_id, .. } if !cas_nodes.contains(node_id) => {
                (EntityId::Node(*node_id), Presence::Required)
            }
            BufferedWrite::UpdateEdge { edge_id, .. } if !cas_edges.contains(edge_id) => {
                (EntityId::Edge(*edge_id), Presence::Required)
            }
            BufferedWrite::RetractNode { node_id, .. } => {
                (EntityId::Node(*node_id), Presence::Required)
            }
            BufferedWrite::RetractEdge { edge_id, .. } => {
                (EntityId::Edge(*edge_id), Presence::Required)
            }
            BufferedWrite::DeleteNode { node_id, .. } => {
                (EntityId::Node(*node_id), Presence::Optional)
            }
            BufferedWrite::DeleteEdge { edge_id, .. } => {
                (EntityId::Edge(*edge_id), Presence::Optional)
            }
            _ => continue,
        };
        match entity {
            EntityId::Node(id) if !created.nodes.contains(&id) => {
                let found = tx.current.get_node(id).ok();
                let commit_ts = found.map(|n| n.metadata.commit_timestamp);
                check_entity(tx, entity, commit_ts, presence)?;
            }
            EntityId::Edge(id) if !created.edges.contains(&id) => {
                let found = tx.current.get_edge(id).ok();
                let commit_ts = found.map(|e| e.metadata.commit_timestamp);
                check_entity(tx, entity, commit_ts, presence)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Check one entity against the transaction snapshot.
///
/// `found` is `None` if the entity is not in current storage. Else it is the
/// commit timestamp; a missing timestamp is not a conflict. Visibility is
/// strict (`commit_ts < snapshot_ts`). A snapshot taken during a commit
/// parks on that commit's stamp, so a version committed at the snapshot
/// stamp is not visible: `commit_ts >= snapshot_ts` is a conflict.
///
/// The error text is built only on a conflict: this runs on every commit.
fn check_entity(
    tx: &WriteTransaction,
    entity: EntityId,
    found: Option<Option<Timestamp>>,
    presence: Presence,
) -> Result<()> {
    let snapshot_ts = tx.snapshot.snapshot_timestamp;
    let reason = match found {
        Some(Some(commit_ts)) if commit_ts >= snapshot_ts => {
            format!("Version committed at {commit_ts} after snapshot at {snapshot_ts}")
        }
        None if presence == Presence::Required => {
            let kind = if entity.is_node() { "Node" } else { "Edge" };
            format!("{kind} was deleted by another transaction")
        }
        _ => return Ok(()),
    };
    let entity = match entity {
        EntityId::Node(id) => format!("{id:?}"),
        EntityId::Edge(id) => format!("{id:?}"),
    };
    Err(TransactionError::SerializationFailure { entity, reason }.into())
}

#[cfg(test)]
mod tests;
