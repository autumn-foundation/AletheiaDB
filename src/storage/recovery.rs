//! WAL recovery logic.
//!
//! This module provides the shared logic for replaying Write-Ahead Log (WAL) entries
//! back into the database's storage engines. It acts as the bridge between durable
//! disk storage and the in-memory/disk-backed data structures.
//!
//! # The "Resurrection" Process
//!
//! When AletheiaDB experiences an ungraceful shutdown (a crash or power failure),
//! the data in memory is lost. To ensure data durability (the 'D' in ACID), every
//! committed transaction is first written to the WAL on disk.
//!
//! Upon restart, this module reads those persisted WAL entries and "replays" them.
//! It reconstructs the exact state of the database by systematically applying every
//! recorded `Create`, `Update`, and `Delete` operation to both the `CurrentStorage`
//! (the hot, current state of the graph) and the `HistoricalStorage` (the temporal,
//! versioned state of the graph).
//!
//! # Why is it needed?
//!
//! Replaying the WAL is necessary because building the database's optimized read
//! structures (like the CSR adjacency matrices or vector indexes) is expensive and
//! typically done in memory. Instead of syncing these complex structures to disk on
//! every write, we sync a simple, sequential log of operations. The recovery process
//! uses this log to rebuild the complex structures exactly as they were.

use crate::core::constraint::ConstraintRegistry;
use crate::core::error::Result;
use crate::core::id::{EdgeId, NodeId, VersionId, strip_structural_tag};
use crate::core::interning::InternedString;
use crate::core::property::PropertyMap;
use crate::core::temporal::Timestamp;
use crate::storage::current::CurrentStorage;
use crate::storage::historical::HistoricalStorage;
use crate::storage::wal::concurrent_system::ConcurrentWalSystem;
use crate::storage::wal::{LSN, WalEntry, WalOperation};
use std::collections::HashSet;

mod replay;

/// Replay WAL entries starting from a given LSN into existing storage instances.
///
/// # Arguments
///
/// * `wal` - The concurrent WAL system to read entries from
/// * `current` - Current storage to apply updates to
/// * `historical` - Historical storage to apply updates to
/// * `start_lsn` - The LSN to start replaying from (inclusive)
/// * `next_version_id` - The starting version ID for new versions created during replay
///
/// # Returns
///
/// A tuple containing:
/// - The final LSN reached after replay (current LSN of the WAL)
/// - The maximum node ID observed (if any)
/// - The maximum edge ID observed (if any)
/// - The next version ID to use (updated after replay)
///
/// # Examples
///
/// ```rust,ignore
/// # use tempfile::tempdir;
/// # use std::sync::Arc;
/// # use aletheiadb::WalConfigBuilder;
/// # use aletheiadb::storage::wal::{LSN, WalOperation};
/// # use aletheiadb::storage::wal::concurrent_system::ConcurrentWalSystem;
/// # use aletheiadb::storage::current::CurrentStorage;
/// # use aletheiadb::storage::historical::HistoricalStorage;
/// # // Note: This function is pub(crate) and generally called internally by
/// # // AletheiaDB::new() or CheckpointManager::recover().
/// # use aletheiadb::core::id::{NodeId, VersionId, TxId};
/// # use aletheiadb::core::interning::InternedString;
/// # use aletheiadb::core::property::PropertyMap;
/// # use aletheiadb::core::temporal::Timestamp;
/// # use aletheiadb::core::GLOBAL_INTERNER;
/// # fn main() -> aletheiadb::core::error::Result<()> {
/// // 1. Set up a temporary directory and WAL system
/// let dir = tempdir().unwrap();
/// let mut config = WalConfigBuilder::new().build();
/// config.wal_dir = dir.path().to_path_buf();
/// let wal = ConcurrentWalSystem::new(&config)?;
///
/// // 2. Simulate a crash: Write a raw entry directly to the WAL
/// let node_id = NodeId::new(1).unwrap();
/// let label = GLOBAL_INTERNER.intern("User").unwrap();
/// let ts = Timestamp::from(100);
///
/// let op = WalOperation::CreateNode {
///     node_id,
///     version_id: None,
///     label,
///     properties: PropertyMap::default(),
///     valid_from: ts,
/// };
/// wal.append(op)?; // Append takes just the operation, timestamp is assigned by WAL
/// wal.flush()?;
///
/// // 3. The Resurrection: Create empty storage instances
/// let current = CurrentStorage::new();
/// let mut historical = HistoricalStorage::new();
///
/// // 4. Replay the WAL into storage
/// let start_lsn = LSN::initial();
/// let initial_version_id = 1;
///
/// // Internally, AletheiaDB calls this during initialization
/// let (final_lsn, max_node, _, next_vid) = replay_wal_into_storage(
///     &wal,
///     &current,
///     &mut historical,
///     start_lsn,
///     initial_version_id
/// )?;
///
/// // 5. Verify the state was reconstructed
/// assert_eq!(max_node, Some(1));
/// assert!(current.get_node(node_id).is_ok(), "Node was recovered!");
/// # Ok(())
/// # }
/// ```
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn replay_wal_into_storage(
    wal: &ConcurrentWalSystem,
    current: &CurrentStorage,
    historical: &mut HistoricalStorage,
    start_lsn: LSN,
    next_version_id: u64,
) -> Result<(LSN, Option<u64>, Option<u64>, u64)> {
    replay_wal_into_storage_with_constraints(
        wal,
        current,
        historical,
        start_lsn,
        next_version_id,
        None,
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn replay_wal_into_storage_with_constraints(
    wal: &ConcurrentWalSystem,
    current: &CurrentStorage,
    historical: &mut HistoricalStorage,
    start_lsn: LSN,
    next_version_id: u64,
    constraint_registry: Option<&ConstraintRegistry>,
) -> Result<(LSN, Option<u64>, Option<u64>, u64)> {
    // Read the segment directory once, then apply. Callers that have already
    // read the WAL for startup (Issue #3429) skip this read entirely and call
    // `replay_entries_into_storage_with_constraints` directly with the
    // pre-decoded entries, avoiding a redundant full decode of the WAL.
    let wal_entries = wal.read_from(start_lsn)?;
    replay_entries_into_storage_with_constraints(
        wal,
        wal_entries,
        current,
        historical,
        next_version_id,
        constraint_registry,
    )
}

/// Advance the replay's next synthesized version id past `id`, ignoring the
/// structural-version tag (a structural id must never push the synthesizer into
/// the tagged range).
#[inline]
fn bump_next_version_id(next_version_id: u64, id: VersionId) -> u64 {
    next_version_id.max(strip_structural_tag(id.as_u64()).saturating_add(1))
}

/// Mint a structural (carry-forward / re-assertion) version id for replay.
///
/// Consumes one sequence number from the replay synthesizer exactly as the
/// live write path consumes one from the version-id generator per structural
/// version, keeping replay's synthesized ids in step with the primary's
/// allocation (the incremental-replication applier depends on this: jumping
/// ahead would collide with ids logged in a later batch). The tag bit keeps a
/// structural id disjoint from every ordinary id.
fn mint_structural_version_id(next_version_id: &mut u64) -> Result<VersionId> {
    let id = VersionId::structural(*next_version_id)?;
    *next_version_id = next_version_id.saturating_add(1);
    Ok(id)
}

/// If the node's head is a live structural re-assertion (a backfill left the
/// open head re-asserted), return the state current storage must hold.
#[allow(clippy::type_complexity)]
fn live_structural_node_head(
    historical: &HistoricalStorage,
    node_id: NodeId,
) -> Result<Option<(VersionId, InternedString, PropertyMap)>> {
    let Some(head) = historical.get_current_node_version(node_id) else {
        return Ok(None);
    };
    match historical.get_node_version(head) {
        Some(v) if head.is_structural() && v.temporal.is_current() => Ok(Some((
            head,
            v.label,
            historical.reconstruct_node_properties(head)?,
        ))),
        _ => Ok(None),
    }
}

/// Edge counterpart of [`live_structural_node_head`].
#[allow(clippy::type_complexity)]
fn live_structural_edge_head(
    historical: &HistoricalStorage,
    edge_id: EdgeId,
) -> Result<Option<(VersionId, InternedString, PropertyMap)>> {
    let Some(head) = historical.get_current_edge_version(edge_id) else {
        return Ok(None);
    };
    match historical.get_edge_version(head) {
        Some(v) if head.is_structural() && v.temporal.is_current() => Ok(Some((
            head,
            v.label,
            historical.reconstruct_edge_properties(head)?,
        ))),
        _ => Ok(None),
    }
}

/// Apply an already-decoded WAL entry stream to storage (Issue #3429).
///
/// This is the body of [`replay_wal_into_storage_with_constraints`] with the
/// segment read hoisted out. The startup path decodes the WAL exactly once and
/// feeds the resulting entries here (filtered to `>= start_lsn`) so recovery no
/// longer re-reads the segment directory for the differential replay. `wal` is
/// retained only to report the post-replay `current_lsn()`; every operation
/// applied comes from `wal_entries`, never from a fresh read.
///
/// The caller MUST pass exactly the entries with `LSN >= start_lsn` (in the
/// same LSN-sorted order [`ConcurrentWalSystem::read_from`] produces): the
/// transaction-framing resolver below is order-sensitive and expects the same
/// contiguous suffix a direct `read_from(start_lsn)` would return.
pub(crate) fn replay_entries_into_storage_with_constraints(
    wal: &ConcurrentWalSystem,
    wal_entries: Vec<WalEntry>,
    current: &CurrentStorage,
    historical: &mut HistoricalStorage,
    next_version_id: u64,
    constraint_registry: Option<&ConstraintRegistry>,
) -> Result<(LSN, Option<u64>, Option<u64>, u64)> {
    if !wal_entries.is_empty() {
        #[cfg(feature = "observability")]
        tracing::info!("Replaying {} WAL entries", wal_entries.len());
        #[cfg(not(feature = "observability"))]
        eprintln!("Replaying {} WAL entries", wal_entries.len());
    }

    // Resolve transaction framing (Issue #3413) BEFORE applying: pair every
    // operation with the timestamp it must be recorded at, and drop any
    // uncommitted transaction tail. Framed data ops committed by a durable
    // `CommitTx` are paired with that marker's authoritative commit timestamp
    // (so an atomic batch's versions all share ONE transaction time); legacy
    // (pre-v7) and non-transactional entries keep their own logged timestamp.
    let resolved = resolve_transaction_frames(wal_entries);

    let logged_ids = resolved
        .iter()
        .filter_map(|(operation, _)| logged_version_id(operation))
        .collect();
    let mut replayer = replay::Replayer::new(
        current,
        historical,
        next_version_id,
        logged_ids,
        constraint_registry,
    );
    // On a replica the temporal vector indexes are live. The snapshot that an
    // anchor asked for must hold the whole commit, so make it after the last
    // operation with that commit time (Issue #4227).
    let mut operations = resolved.into_iter().peekable();
    while let Some((operation, commit_timestamp)) = operations.next() {
        replayer.apply(operation, commit_timestamp)?;
        if operations
            .peek()
            .is_none_or(|(_, next)| *next != commit_timestamp)
        {
            current.create_requested_vector_snapshots(commit_timestamp)?;
        }
    }

    let (max_node_id, max_edge_id, next_version_id) = replayer.finish();
    Ok((wal.current_lsn(), max_node_id, max_edge_id, next_version_id))
}

/// The version id that `operation` logs, if any. The creates (Issue #4143) and
/// the closes (Issue #3406) of old segments log none.
const fn logged_version_id(operation: &WalOperation) -> Option<VersionId> {
    match operation {
        WalOperation::UpdateNode { version_id, .. }
        | WalOperation::UpdateEdge { version_id, .. } => Some(*version_id),
        WalOperation::CreateNode { version_id, .. }
        | WalOperation::CreateEdge { version_id, .. }
        | WalOperation::DeleteNode { version_id, .. }
        | WalOperation::DeleteEdge { version_id, .. }
        | WalOperation::RetractNode { version_id, .. }
        | WalOperation::RetractEdge { version_id, .. } => *version_id,
        _ => None,
    }
}

/// The `(begin_lsn, tx_id)` keys of every band that a framed
/// [`WalOperation::AbortTx`] record names (Issue #3799).
pub(crate) fn aborted_band_keys(entries: &[WalEntry]) -> HashSet<(LSN, u64)> {
    entries
        .iter()
        .filter(|e| e.framed)
        .filter_map(|e| match e.operation {
            WalOperation::AbortTx { tx_id, begin_lsn } => Some((begin_lsn, tx_id)),
            _ => None,
        })
        .collect()
}

/// Remove every aborted band and every abort record (Issue #3799).
///
/// A band is aborted when a framed `AbortTx` names its `BeginTx` LSN and
/// `tx_id`. The record position does not matter. The band ends at its
/// `CommitTx`, or (if it is torn) at the next `BeginTx`, abort record, control
/// op, or unframed entry. That entry stays (an abort record never stays). All other entries stay, in order. With no
/// abort record, the input is returned as it is.
pub(crate) fn drop_aborted_frames(entries: Vec<WalEntry>) -> Vec<WalEntry> {
    drop_aborted_frames_counted(entries).0
}

/// [`drop_aborted_frames`], plus the number of dropped data ops (the markers
/// and abort records are not counted).
fn drop_aborted_frames_counted(entries: Vec<WalEntry>) -> (Vec<WalEntry>, usize) {
    if !entries
        .iter()
        .any(|e| matches!(e.operation, WalOperation::AbortTx { .. }))
    {
        return (entries, 0);
    }
    let aborted = aborted_band_keys(&entries);
    let mut kept = Vec::with_capacity(entries.len());
    // Ops dropped from the band that is open now, if any.
    let mut dropping: Option<usize> = None;
    let mut total_dropped = 0;

    for entry in entries {
        if let Some(dropped) = dropping.as_mut() {
            // Like the resolver, a band ends at any record that cannot be
            // inside a band, including an abort record.
            let in_band = entry.framed
                && !matches!(
                    entry.operation,
                    WalOperation::BeginTx { .. }
                        | WalOperation::AbortTx { .. }
                        | WalOperation::Checkpoint { .. }
                        | WalOperation::DeclareUniqueConstraint { .. }
                        | WalOperation::DropUniqueConstraint { .. }
                );
            if in_band {
                if matches!(entry.operation, WalOperation::CommitTx { .. }) {
                    warn_discarded_frame("the frame has an AbortTx record", *dropped);
                    total_dropped += *dropped;
                    dropping = None;
                } else {
                    *dropped += 1;
                }
                continue;
            }
            warn_discarded_frame("the frame has an AbortTx record (torn frame)", *dropped);
            total_dropped += *dropped;
            dropping = None;
        }
        if matches!(entry.operation, WalOperation::AbortTx { .. }) {
            continue;
        }
        if entry.framed
            && let WalOperation::BeginTx { tx_id } = entry.operation
            && aborted.contains(&(entry.lsn, tx_id))
        {
            dropping = Some(0);
            continue;
        }
        kept.push(entry);
    }
    if let Some(dropped) = dropping {
        warn_discarded_frame("the frame has an AbortTx record (torn frame)", dropped);
        total_dropped += dropped;
    }
    (kept, total_dropped)
}

/// Warn about a discarded (torn / uncommitted) transaction frame during replay.
fn warn_discarded_frame(reason: &str, dropped: usize) {
    #[cfg(feature = "observability")]
    tracing::warn!(
        "Discarding {} buffered WAL op(s) during recovery: {}",
        dropped,
        reason
    );
    #[cfg(not(feature = "observability"))]
    eprintln!(
        "WARNING: discarding {} buffered WAL op(s) during recovery: {}",
        dropped, reason
    );
}

/// Are the buffered ops' LSNs strictly consecutive (`l, l+1, l+2, …`)?
///
/// A committing transaction owns one contiguous LSN band (single atomic
/// `allocate_batch`), so a gap means the buffer does not correspond to an
/// intact batch and the frame must be rejected (Issue #3413, integrity check
/// R4).
fn lsns_contiguous(pending: &[(LSN, WalOperation)]) -> bool {
    pending
        .windows(2)
        .all(|w| w[1].0.0 == w[0].0.0.wrapping_add(1))
}

/// Resolve transaction framing (Issue #3413), turning the raw, LSN-ordered WAL
/// entry stream into the ordered list of `(operation, transaction_timestamp)`
/// pairs that replay must apply — with uncommitted transaction tails removed.
///
/// # Load-bearing invariant: replay begins at a transaction-frame boundary
///
/// This resolver assumes the entry stream it is handed **never begins in the
/// middle of a `[BeginTx .. CommitTx]` band** — i.e. `start_lsn` is always a
/// band start (or a legacy/unframed boundary), never a data op or `CommitTx`
/// whose `BeginTx` was already skipped. Production guarantees this: startup
/// replays from an inclusive `start_lsn = manifest.lsn` (see `db::config`), and
/// the manifest LSN is the observable next-to-allocate LSN, which
/// `allocate_batch` only ever advances by a WHOLE `[BeginTx .. CommitTx]` band
/// in one atomic step — so it can never fall mid-band. If that invariant were
/// ever violated (see the note on `checkpoint.rs`'s exclusive `.next()`
/// convention, currently test-only and unwired), a `CommitTx` could arrive with
/// no open frame; this resolver treats that as a **benign skip** (its `BeginTx`
/// lies below `start_lsn`, so there are no buffered ops to apply) rather than a
/// "failed validation" corruption warning.
///
/// # Framed-replay invariant
///
/// A committing `WriteTransaction` writes `[BeginTx, ..data ops.., CommitTx]`
/// as one atomic, contiguous LSN band inside a single flush epoch (see
/// `api::transaction::write::wal::log_operations_to_wal`). Because the durable
/// suffix of the WAL is always an LSN-ordered *prefix* of what was appended,
/// the terminal `CommitTx` marker is present on disk **iff** every op of its
/// batch is — so:
///
/// * A `BeginTx … data … CommitTx` frame whose marker validated (matching
///   `tx_id`, `entry_count` equal to the buffered op count, contiguous LSNs)
///   is applied **atomically**, and every one of its ops is stamped with the
///   marker's single `commit_timestamp`. This is what makes an atomic batch's
///   versions share one transaction time so `AS OF SYSTEM_TIME` can never
///   observe a half-batch.
/// * A frame whose marker never reached disk (a crash tail), or that fails the
///   integrity checks, is **discarded whole** — never applied as a torn prefix.
/// * A frame named by an `AbortTx` record (a commit that failed after its
///   append, Issue #3799) is removed first by [`drop_aborted_frames`], even
///   if its marker validated.
/// * Entries from pre-v7 segments (`!framed`), and any op appended outside a
///   frame (raw `append`/`append_async`, control ops such as checkpoints and
///   constraint declarations), keep the legacy **immediate-apply** path using
///   their own logged timestamp. This preserves the behavior of every existing
///   non-transactional WAL producer unchanged.
fn resolve_transaction_frames(entries: Vec<WalEntry>) -> Vec<(WalOperation, Timestamp)> {
    // Issue #3799: a failed commit's band never replays.
    let entries = drop_aborted_frames(entries);
    let mut resolved: Vec<(WalOperation, Timestamp)> = Vec::with_capacity(entries.len());
    // Buffered data ops of the currently-open frame, with their LSNs.
    let mut pending: Vec<(LSN, WalOperation)> = Vec::new();
    // `(tx_id, begin_lsn)` of the currently-open frame, if any. The `BeginTx`
    // LSN is retained so the terminal `CommitTx` can bracket-check the band
    // (Issue #3413 integrity check R5): the whole `[BeginTx .. CommitTx]` band
    // must be gap-free at BOTH ends, not just internally contiguous.
    let mut open_tx: Option<(u64, LSN)> = None;

    for entry in entries {
        // Legacy / non-transactional entries apply immediately with their own
        // logged timestamp (pre-v7 segments never carry framing markers).
        if !entry.framed {
            resolved.push((entry.operation, entry.timestamp));
            continue;
        }

        // Copy the header fields we need before moving `operation` out.
        let entry_lsn = entry.lsn;
        let entry_ts = entry.timestamp;

        match entry.operation {
            WalOperation::BeginTx { tx_id } => {
                if !pending.is_empty() {
                    warn_discarded_frame(
                        "new BeginTx encountered before the previous frame committed",
                        pending.len(),
                    );
                    pending.clear();
                }
                open_tx = Some((tx_id, entry_lsn));
            }
            WalOperation::CommitTx {
                tx_id,
                entry_count,
                commit_timestamp,
            } => {
                match open_tx {
                    // Benign skip (see the load-bearing invariant on this fn): a
                    // `CommitTx` with no open frame is a band whose `BeginTx`
                    // lies below `start_lsn`. Under the production invariant this
                    // never happens; if it ever did, `pending` is empty and there
                    // is nothing to apply — quietly skip rather than emit a
                    // spurious corruption warning.
                    None => {
                        debug_assert!(
                            pending.is_empty(),
                            "a CommitTx with no open frame must have no buffered ops"
                        );
                    }
                    Some((open_id, begin_lsn)) => {
                        // Bracket check (R5): the band must be gap-free at both
                        // ends — the first data op immediately follows BeginTx
                        // and CommitTx immediately follows the last data op — in
                        // addition to being internally contiguous (R4) and
                        // matching the marker's tx_id / entry_count.
                        let brackets_ok = pending.first().map(|(l, _)| l.0)
                            == Some(begin_lsn.0.wrapping_add(1))
                            && pending.last().map(|(l, _)| l.0.wrapping_add(1))
                                == Some(entry_lsn.0);
                        let valid = open_id == tx_id
                            && pending.len() == entry_count as usize
                            && lsns_contiguous(&pending)
                            && brackets_ok;
                        if valid {
                            // Commit the frame atomically: every op takes the
                            // marker's authoritative commit timestamp.
                            for (_lsn, op) in pending.drain(..) {
                                resolved.push((op, commit_timestamp));
                            }
                        } else {
                            warn_discarded_frame(
                                "CommitTx failed validation (tx_id / entry_count / LSN contiguity / band brackets)",
                                pending.len(),
                            );
                            pending.clear();
                        }
                    }
                }
                open_tx = None;
            }
            // Self-committing control ops are never written inside a
            // transaction batch; if a frame is somehow open it is torn, so
            // discard it, then apply the control op immediately.
            op @ (WalOperation::Checkpoint { .. }
            | WalOperation::DeclareUniqueConstraint { .. }
            | WalOperation::DropUniqueConstraint { .. }) => {
                if !pending.is_empty() {
                    warn_discarded_frame(
                        "control op encountered inside an open transaction frame",
                        pending.len(),
                    );
                    pending.clear();
                }
                open_tx = None;
                resolved.push((op, entry_ts));
            }
            // Never reached: `drop_aborted_frames` (above) removed every abort
            // record. The arm exists for match exhaustiveness only.
            WalOperation::AbortTx { .. } => {}
            // A framed data op.
            op => {
                if open_tx.is_some() {
                    pending.push((entry_lsn, op));
                } else {
                    // ⚠️ LANDMINE (Issue #3413): a framed data op with NO open
                    // frame falls through to immediate-apply with its OWN
                    // per-entry timestamp — exactly the per-op timestamp
                    // bisection transaction framing exists to prevent. This is
                    // deliberately reachable ONLY for raw `append`/`append_async`
                    // into a v7+ segment (test/tooling paths), which carry the
                    // `framed` flag from the segment version yet legitimately
                    // have no `BeginTx`; for them immediate-apply is correct.
                    // The real committing producer (`log_operations_to_wal`)
                    // ALWAYS brackets its data ops in a `[BeginTx .. CommitTx]`
                    // band, so a *transactional* op never lands here. If any
                    // future producer raw-appends framed data ops that were
                    // meant to share a commit timestamp, this branch would
                    // silently re-bisect them — audit this path before adding
                    // one.
                    resolved.push((op, entry_ts));
                }
            }
        }
    }

    // Any buffer still open at end-of-stream is an uncommitted crash tail.
    if !pending.is_empty() {
        warn_discarded_frame(
            "WAL ended with an uncommitted transaction frame (crash tail)",
            pending.len(),
        );
    }

    resolved
}

/// Replay ONLY constraint declaration/drop entries from the full WAL history.
///
/// Because constraint declarations are written to the WAL before the
/// corresponding node data, they may lie at LSNs below the persisted snapshot
/// LSN and therefore be skipped by the normal differential replay. This reads
/// every WAL entry from LSN 0 and replays only the two constraint-related
/// operations, giving the net constraint state.
///
/// As of Issue #3429 the startup path no longer calls this: it decodes the WAL
/// once and folds the constraint net-state out of the already-read entries via
/// [`apply_constraint_declarations`], avoiding a dedicated full read. This
/// wrapper (a thin `read_from` + `apply_constraint_declarations`) is retained
/// for the recovery unit tests that exercise the read-and-apply path directly.
#[cfg(test)]
pub(crate) fn replay_constraint_declarations_from_wal(
    wal: &ConcurrentWalSystem,
    registry: &ConstraintRegistry,
) -> Result<()> {
    let all_entries = wal.read_from(LSN::initial())?;
    apply_constraint_declarations(&all_entries, registry);
    Ok(())
}

/// Fold the constraint declare/drop net-state out of an already-decoded WAL
/// entry stream (Issue #3429).
///
/// Same net effect as [`replay_constraint_declarations_from_wal`] but operates
/// on entries the startup path has *already* read from disk, so recovery does
/// not decode the segment directory a second time just to recover constraint
/// state. `entries` is expected to span the full WAL history (from
/// [`LSN::initial()`]) so declarations that predate the index snapshot LSN --
/// and would be skipped by the differential replay -- are still applied.
///
/// Declares and drops are replayed in stream order; the net set is
/// order-dependent (declare then drop == dropped), matching the prior full-read
/// pass exactly. Borrows the entries (does not consume them) so the same vector
/// can then be filtered and handed to the differential replay.
pub(crate) fn apply_constraint_declarations(entries: &[WalEntry], registry: &ConstraintRegistry) {
    for entry in entries {
        match entry.operation {
            WalOperation::DeclareUniqueConstraint { label, property } => {
                registry.declare(label, property);
            }
            WalOperation::DropUniqueConstraint { label, property } => {
                registry.undeclare(label, property);
            }
            _ => {}
        }
    }
}

/// Unit tests for the `resolve_transaction_frames` framing resolver
/// (Issue #3413). These exercise the buffer-until-marker logic directly on
/// synthetic `WalEntry` streams, independent of disk/replay.
#[cfg(test)]
mod framing_tests;

#[cfg(test)]
mod tests;
