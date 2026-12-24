use super::*;
use crate::core::graph::{Edge, Node};
use crate::core::id::TxId;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::version::VersionMetadata;
use crate::storage::wal::concurrent_system::ConcurrentWalSystemConfig;
use tempfile::tempdir;

#[test]
fn replay_constraint_declarations_declare_and_drop() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let label = GLOBAL_INTERNER.intern("RcvTestLabel").unwrap();
    let prop = GLOBAL_INTERNER.intern("rcvTestProp").unwrap();

    // Declare then drop: net result = not active.
    wal.append(WalOperation::DeclareUniqueConstraint {
        label,
        property: prop,
    })
    .unwrap();
    wal.append(WalOperation::DropUniqueConstraint {
        label,
        property: prop,
    })
    .unwrap();
    wal.flush().unwrap();

    let registry = ConstraintRegistry::new();
    replay_constraint_declarations_from_wal(&wal, &registry).unwrap();

    assert!(
        !registry.is_constrained(label, prop),
        "net declare+drop must leave constraint inactive"
    );
}

/// Issue #3230: `RetractNode`/`RetractEdge` replay must reconstruct the
/// retraction exactly — close the head's transaction time, append a
/// version whose valid interval honors the logged `valid_to` (NOT the
/// replay/commit time, unlike the historical DeleteNode behavior), and
/// remove the entity from current storage.
#[test]
fn replay_retract_node_honors_valid_to() {
    use crate::core::interning::GLOBAL_INTERNER;
    use crate::core::property::PropertyMap;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let node_id = crate::core::NodeId::new(1).unwrap();
    let label = GLOBAL_INTERNER.intern("RcvRetractNode").unwrap();
    let now = time::now().wallclock();
    let valid_from = crate::core::hlc::HybridTimestamp::new(now - 3_600_000_000, 0).unwrap();
    let valid_to = crate::core::hlc::HybridTimestamp::new(now - 1_800_000_000, 0).unwrap();

    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id,
        label,
        properties: PropertyMap::new(),
        valid_from,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::RetractNode {
        node_id,
        valid_to,
        version_id: None,
        provenance: None,
    })
    .unwrap();
    wal.flush().unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 1).unwrap();

    // Removed from current state.
    assert!(current.get_node(node_id).is_err());

    // The head version carries the closed valid interval
    // [valid_from, valid_to) — honoring the logged valid_to.
    let head_id = historical.get_current_node_version(node_id).unwrap();
    let head = historical.get_node_version(head_id).unwrap();
    assert_eq!(head.temporal.valid_time().start(), valid_from);
    assert_eq!(
        head.temporal.valid_time().end(),
        valid_to,
        "replay must honor the logged valid_to, not the replay time"
    );

    // Bi-temporal reads: visible strictly before valid_to, not at/after.
    let probe_before = crate::core::hlc::HybridTimestamp::new(now - 2_700_000_000, 0).unwrap();
    assert!(
        historical
            .get_node_at_time(node_id, probe_before, time::now())
            .is_ok()
    );
    assert!(
        historical
            .get_node_at_time(node_id, valid_to, time::now())
            .is_err()
    );
    assert!(
        historical
            .get_node_at_time(node_id, time::now(), time::now())
            .is_err()
    );

    // Append-only AS OF SYSTEM_TIME contract, post-replay (fix-round
    // #8): the PRE-retraction head must still carry an OPEN valid
    // interval with its transaction time closed at the LOGGED
    // RetractNode entry timestamp — replay must not substitute the
    // replay time, and must never rewrite the pre-retraction record.
    let entries = wal.read_from(LSN::initial()).unwrap();
    let logged_retract_ts = entries
        .iter()
        .find(|e| matches!(e.operation, WalOperation::RetractNode { .. }))
        .expect("RetractNode entry must be in the WAL")
        .timestamp;
    let logged_create_ts = entries
        .iter()
        .find(|e| matches!(e.operation, WalOperation::CreateNode { .. }))
        .expect("CreateNode entry must be in the WAL")
        .timestamp;

    let history = historical.get_node_history(node_id).unwrap();
    assert_eq!(history.version_count(), 2, "create + retraction versions");
    let pre_retraction_head = &history.versions[0];
    assert!(
        pre_retraction_head.temporal.valid_time().is_current(),
        "pre-retraction head's valid interval must stay open-ended after replay"
    );
    assert!(
        !pre_retraction_head.temporal.transaction_time().is_current(),
        "pre-retraction head's transaction time must be closed after replay"
    );
    assert_eq!(
        pre_retraction_head.temporal.transaction_time().end(),
        logged_retract_ts,
        "transaction time must close at the LOGGED entry timestamp, not the replay time"
    );

    // Anchoring AS OF SYSTEM_TIME before the retraction's logged commit
    // shows the fact open-ended (valid even at valid times >= valid_to);
    // anchoring at the retraction's commit does not.
    assert!(
        historical
            .get_node_at_time(node_id, time::now(), logged_create_ts)
            .is_ok(),
        "AS OF SYSTEM_TIME before the retraction must show the fact open-ended"
    );
    assert!(
        historical
            .get_node_at_time(node_id, time::now(), logged_retract_ts)
            .is_err()
    );
}

/// Issue #3427 (R6): a WAL segment containing a `DeleteNode` and a
/// `RetractNode` that carry a `Some(Provenance)` bundle (v11 format) replays
/// so the reconstructed tombstone/retraction historical versions carry the
/// acting principal — the attribution now survives crash recovery, closing
/// the #3427 gap.
#[test]
fn replay_delete_and_retract_preserve_provenance_principal() {
    use crate::core::interning::GLOBAL_INTERNER;
    use crate::core::property::PropertyMap;
    use crate::core::provenance::Provenance;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let del_node = crate::core::NodeId::new(1).unwrap();
    let ret_node = crate::core::NodeId::new(2).unwrap();
    let label = GLOBAL_INTERNER.intern("RcvProv3427").unwrap();
    let now = time::now().wallclock();
    let valid_from = crate::core::hlc::HybridTimestamp::new(now - 3_600_000_000, 0).unwrap();
    let valid_to = crate::core::hlc::HybridTimestamp::new(now - 1_800_000_000, 0).unwrap();

    let del_prov = Provenance::builder()
        .source("mcp")
        .principal("svc-deleter")
        .build()
        .unwrap();
    let ret_prov = Provenance::builder()
        .principal("svc-retractor")
        .build()
        .unwrap();

    // Delete path.
    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id: del_node,
        label,
        properties: PropertyMap::new(),
        valid_from,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::DeleteNode {
        node_id: del_node,
        valid_from: time::now(),
        version_id: None,
        provenance: Some(del_prov),
    })
    .unwrap();

    // Retract path.
    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id: ret_node,
        label,
        properties: PropertyMap::new(),
        valid_from,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::RetractNode {
        node_id: ret_node,
        valid_to,
        version_id: None,
        provenance: Some(ret_prov),
    })
    .unwrap();
    wal.flush().unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 1).unwrap();

    // The delete tombstone version (versions[1]) carries the deleter's
    // principal after WAL replay.
    let del_history = historical.get_node_history(del_node).unwrap();
    assert_eq!(del_history.version_count(), 2, "create + tombstone");
    let tombstone_vid = del_history.versions[1].version_id;
    let tombstone_prov = historical
        .get_node_version_provenance(tombstone_vid)
        .unwrap()
        .expect("tombstone version must carry provenance after replay");
    assert_eq!(
        tombstone_prov.principal(),
        Some("svc-deleter"),
        "delete principal must survive WAL replay (#3427)"
    );
    assert_eq!(tombstone_prov.source(), Some("mcp"));

    // The retraction version (versions[1]) carries the retractor's principal.
    let ret_history = historical.get_node_history(ret_node).unwrap();
    assert_eq!(ret_history.version_count(), 2, "create + retraction");
    let retraction_vid = ret_history.versions[1].version_id;
    let retraction_prov = historical
        .get_node_version_provenance(retraction_vid)
        .unwrap()
        .expect("retraction version must carry provenance after replay");
    assert_eq!(
        retraction_prov.principal(),
        Some("svc-retractor"),
        "retract principal must survive WAL replay (#3427)"
    );
}

/// Issue #3427 (R7) / #3407 / #3492 regression: threading provenance through
/// the delete replay arm must NOT disturb the DELIBERATELY-KEPT explicit
/// transaction-time close. An in-ONE-framed-transaction create+delete of the
/// same node shares a single `commit_timestamp`, so the `add_node_version`
/// helper's strict `new_tx_start > prev_tx_start` guard would SKIP closing
/// the superseded create head — the explicit close keeps it consistent with
/// the live path. Assert the pre-delete head's transaction time is closed.
#[test]
fn replay_framed_create_then_delete_still_closes_superseded_tx_time() {
    use crate::core::interning::GLOBAL_INTERNER;
    use crate::core::property::PropertyMap;
    use crate::core::provenance::Provenance;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let node_id = crate::core::NodeId::new(1).unwrap();
    let label = GLOBAL_INTERNER.intern("RcvFramedDel3427").unwrap();
    let now = time::now().wallclock();
    let valid_from = crate::core::hlc::HybridTimestamp::new(now - 3_600_000_000, 0).unwrap();
    // One shared commit timestamp for the whole framed transaction.
    let commit_ts = crate::core::hlc::HybridTimestamp::new(now, 0).unwrap();
    let tx_id = 77u64;

    // Frame: BeginTx, CreateNode, DeleteNode, CommitTx — LSN-contiguous so
    // resolve_transaction_frames pairs both data ops with `commit_ts`.
    wal.append(WalOperation::BeginTx { tx_id }).unwrap();
    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id,
        label,
        properties: PropertyMap::new(),
        valid_from,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::DeleteNode {
        node_id,
        valid_from: commit_ts,
        version_id: None,
        provenance: Some(
            Provenance::builder()
                .principal("svc-deleter")
                .build()
                .unwrap(),
        ),
    })
    .unwrap();
    wal.append(WalOperation::CommitTx {
        tx_id,
        entry_count: 2,
        commit_timestamp: commit_ts,
    })
    .unwrap();
    wal.flush().unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 1).unwrap();

    let history = historical.get_node_history(node_id).unwrap();
    assert_eq!(history.version_count(), 2, "create + tombstone");
    let pre_delete_head = &history.versions[0];
    assert!(
        !pre_delete_head.temporal.transaction_time().is_current(),
        "superseded create head's transaction time must be CLOSED even when \
             create+delete share one framed commit_timestamp (#3407/#3492 kept close)"
    );
    assert_eq!(
        pre_delete_head.temporal.transaction_time().end(),
        commit_ts,
        "must close at the shared framed commit timestamp"
    );
    // The delete principal still lands on the tombstone (provenance threaded
    // orthogonally to the kept close).
    let tombstone_vid = history.versions[1].version_id;
    assert_eq!(
        historical
            .get_node_version_provenance(tombstone_vid)
            .unwrap()
            .and_then(|p| p.principal().map(String::from))
            .as_deref(),
        Some("svc-deleter"),
    );
}

/// Issue #3230: RetractEdge replay — same contract as RetractNode.
#[test]
fn replay_retract_edge_honors_valid_to() {
    use crate::core::interning::GLOBAL_INTERNER;
    use crate::core::property::PropertyMap;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let source = crate::core::NodeId::new(1).unwrap();
    let target = crate::core::NodeId::new(2).unwrap();
    let edge_id = crate::core::EdgeId::new(1).unwrap();
    let node_label = GLOBAL_INTERNER.intern("RcvRetractEdgeNode").unwrap();
    let edge_label = GLOBAL_INTERNER.intern("RCV_RETRACT_EDGE").unwrap();
    let now = time::now().wallclock();
    let valid_from = crate::core::hlc::HybridTimestamp::new(now - 3_600_000_000, 0).unwrap();
    let valid_to = crate::core::hlc::HybridTimestamp::new(now - 1_800_000_000, 0).unwrap();

    for node_id in [source, target] {
        wal.append(WalOperation::CreateNode {
            version_id: None,
            node_id,
            label: node_label,
            properties: PropertyMap::new(),
            valid_from,
            provenance: None,
        })
        .unwrap();
    }
    wal.append(WalOperation::CreateEdge {
        version_id: None,
        edge_id,
        source,
        target,
        label: edge_label,
        properties: PropertyMap::new(),
        valid_from,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::RetractEdge {
        edge_id,
        valid_to,
        version_id: None,
        provenance: None,
    })
    .unwrap();
    wal.flush().unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 1).unwrap();

    assert!(current.get_edge(edge_id).is_err());
    let head_id = historical.get_current_edge_version(edge_id).unwrap();
    let head = historical.get_edge_version(head_id).unwrap();
    assert_eq!(head.temporal.valid_time().start(), valid_from);
    assert_eq!(head.temporal.valid_time().end(), valid_to);

    let probe_before = crate::core::hlc::HybridTimestamp::new(now - 2_700_000_000, 0).unwrap();
    assert!(
        historical
            .get_edge_at_time(edge_id, probe_before, time::now())
            .is_ok()
    );
    assert!(
        historical
            .get_edge_at_time(edge_id, valid_to, time::now())
            .is_err()
    );

    // Append-only AS OF SYSTEM_TIME contract, post-replay — symmetric with
    // the RetractNode twin (Issue #3407 review gap): the PRE-retraction
    // head must still carry an OPEN valid interval with its TRANSACTION
    // time closed at the LOGGED RetractEdge entry timestamp (never the
    // replay time, never rewriting the pre-retraction record). This pins
    // the `close_edge_version_transaction_time` call in the RetractEdge
    // replay arm — the one Issue #3407 initially proposed removing.
    let entries = wal.read_from(LSN::initial()).unwrap();
    let logged_retract_ts = entries
        .iter()
        .find(|e| matches!(e.operation, WalOperation::RetractEdge { .. }))
        .expect("RetractEdge entry must be in the WAL")
        .timestamp;
    let logged_create_ts = entries
        .iter()
        .find(|e| matches!(e.operation, WalOperation::CreateEdge { .. }))
        .expect("CreateEdge entry must be in the WAL")
        .timestamp;

    let history = historical.get_edge_history(edge_id).unwrap();
    assert_eq!(history.version_count(), 2, "create + retraction versions");
    let pre_retraction_head = &history.versions[0];
    assert!(
        pre_retraction_head.temporal.valid_time().is_current(),
        "pre-retraction edge head's valid interval must stay open-ended after replay"
    );
    assert!(
        !pre_retraction_head.temporal.transaction_time().is_current(),
        "pre-retraction edge head's transaction time must be closed after replay"
    );
    assert_eq!(
        pre_retraction_head.temporal.transaction_time().end(),
        logged_retract_ts,
        "edge transaction time must close at the LOGGED entry timestamp, not the replay time"
    );

    // Anchoring AS OF SYSTEM_TIME before the retraction's logged commit
    // shows the edge open-ended; anchoring at the retraction's commit does
    // not.
    assert!(
        historical
            .get_edge_at_time(edge_id, time::now(), logged_create_ts)
            .is_ok(),
        "AS OF SYSTEM_TIME before the retraction must show the edge open-ended"
    );
    assert!(
        historical
            .get_edge_at_time(edge_id, time::now(), logged_retract_ts)
            .is_err()
    );
}

#[test]
fn replay_constraint_declarations_declare_survives() {
    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let label = GLOBAL_INTERNER.intern("RcvSurviveLabel").unwrap();
    let prop = GLOBAL_INTERNER.intern("rcvSurviveProp").unwrap();

    wal.append(WalOperation::DeclareUniqueConstraint {
        label,
        property: prop,
    })
    .unwrap();
    wal.flush().unwrap();

    let registry = ConstraintRegistry::new();
    replay_constraint_declarations_from_wal(&wal, &registry).unwrap();

    assert!(
        registry.is_constrained(label, prop),
        "declare without drop must leave constraint active after replay"
    );
}

/// Issue #3419 boundary semantics pin: WAL replay must be **idempotent**
/// for entries whose effects are already present in storage.
///
/// Since the manifest LSN is the next-to-allocate LSN captured *before*
/// the snapshot is read, an entry at LSN >= manifest.lsn can already be
/// reflected in the snapshot (a write racing a background persist), and
/// startup replays from the manifest LSN inclusive. Re-applying such an
/// entry must be a no-op. Replaying the same WAL twice into the same
/// storage is exactly that boundary case, maximized.
///
/// Empirically observed WITHOUT the guards:
/// - a re-applied `CreateNode` appended a duplicate version to the node's
///   bi-temporal history (1 version became 2 for a node created once);
/// - a re-applied `UpdateNode` appended its version with ITSELF as the
///   previous head, creating a self-referential delta chain that made
///   `get_node_history` loop until the process was OOM-killed.
#[test]
fn replay_is_idempotent_for_already_applied_entries() {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let node_id = crate::core::NodeId::new(1).unwrap();
    let node_label = GLOBAL_INTERNER.intern("RcvIdemNode").unwrap();
    let other_id = crate::core::NodeId::new(2).unwrap();
    let edge_id = crate::core::EdgeId::new(1).unwrap();
    let edge_label = GLOBAL_INTERNER.intern("RCV_IDEM_EDGE").unwrap();

    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id,
        label: node_label,
        properties: PropertyMapBuilder::new().insert("v", 1i64).build(),
        valid_from: time::now(),
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id: other_id,
        label: node_label,
        properties: PropertyMapBuilder::new().build(),
        valid_from: time::now(),
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CreateEdge {
        version_id: None,
        edge_id,
        source: node_id,
        target: other_id,
        label: edge_label,
        properties: PropertyMapBuilder::new().build(),
        valid_from: time::now(),
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::UpdateNode {
        node_id,
        version_id: crate::core::VersionId::new(50).unwrap(),
        label: node_label,
        properties: PropertyMapBuilder::new().insert("v", 2i64).build(),
        valid_from: time::now(),
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::UpdateEdge {
        edge_id,
        version_id: crate::core::VersionId::new(51).unwrap(),
        label: edge_label,
        properties: PropertyMapBuilder::new().insert("w", 1i64).build(),
        valid_from: time::now(),
        provenance: None,
    })
    .unwrap();
    wal.flush().unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    let (_, _, _, next_vid) =
        replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 1).unwrap();

    let node_history_len = historical.get_node_history(node_id).unwrap().versions.len();
    let edge_history_len = historical.get_edge_history(edge_id).unwrap().versions.len();
    assert_eq!(node_history_len, 2, "create + update");
    assert_eq!(edge_history_len, 2, "create + update");

    // Boundary re-application: replay the SAME entries again.
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), next_vid)
        .expect("re-replay of already-applied entries must succeed");

    // History must not grow, and reconstruction must still terminate.
    assert_eq!(
        historical.get_node_history(node_id).unwrap().versions.len(),
        node_history_len,
        "re-applied entries must not duplicate node history"
    );
    assert_eq!(
        historical.get_edge_history(edge_id).unwrap().versions.len(),
        edge_history_len,
        "re-applied entries must not duplicate edge history"
    );

    // Current state converged to the logged updates.
    let node = current.get_node(node_id).unwrap();
    assert_eq!(
        node.current_version,
        crate::core::VersionId::new(50).unwrap()
    );
    let edge = current.get_edge(edge_id).unwrap();
    assert_eq!(
        edge.current_version,
        crate::core::VersionId::new(51).unwrap()
    );
}

/// PR #3428 review round 2: an in-WAL `create X → delete X → create X`
/// sequence with the SAME id (exactly what the recovery property suite
/// generates) is a RE-CREATION, not a boundary duplicate. The pre-fix
/// guard treated the tombstone head as "create already applied", reused
/// the TOMBSTONE's version id for the current-storage insert, and
/// appended no history version — current then pointed at the dead
/// incarnation's tombstone and the new incarnation had no bi-temporal
/// history at all (observed as the property-suite failure
/// "Current storage label differs from latest version").
#[test]
fn replay_recreates_node_after_delete_with_same_id() {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let node_id = crate::core::NodeId::new(1).unwrap();
    let label_first = GLOBAL_INTERNER.intern("RcvRecreateFirst").unwrap();
    let label_second = GLOBAL_INTERNER.intern("RcvRecreateSecond").unwrap();
    let now = time::now().wallclock();
    let vf_first = crate::core::hlc::HybridTimestamp::new(now - 3_600_000_000, 0).unwrap();
    let vf_second = crate::core::hlc::HybridTimestamp::new(now - 1_800_000_000, 0).unwrap();

    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id,
        label: label_first,
        properties: PropertyMapBuilder::new().insert("v", 1i64).build(),
        valid_from: vf_first,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::DeleteNode {
        node_id,
        valid_from: time::now(),
        version_id: None,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id,
        label: label_second,
        properties: PropertyMapBuilder::new().insert("v", 2i64).build(),
        valid_from: vf_second,
        provenance: None,
    })
    .unwrap();
    wal.flush().unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 1).unwrap();

    // Current state is the SECOND incarnation.
    let node = current.get_node(node_id).unwrap();
    assert_eq!(node.label, label_second, "current must be the re-creation");
    assert_eq!(node.properties.get("v"), Some(&2i64.into()));

    // History holds create + tombstone + create (3 versions).
    let history = historical.get_node_history(node_id).unwrap();
    assert_eq!(
        history.version_count(),
        3,
        "history must be create + tombstone + re-create"
    );
    assert_eq!(history.versions[0].label, "RcvRecreateFirst");
    assert!(
        !history.versions[1].temporal.valid_time().is_current(),
        "middle version must be the delete tombstone (closed valid interval)"
    );
    assert_eq!(history.versions[2].label, "RcvRecreateSecond");
    assert!(
        history.versions[2].temporal.valid_time().is_current(),
        "re-created head must be live"
    );

    // Current points at the re-creation's version, and that version id is
    // NOT the tombstone's (the pre-fix corruption).
    assert_eq!(node.current_version, history.versions[2].version_id);
    assert_ne!(node.current_version, history.versions[1].version_id);

    // Point-in-time reads across all three states.
    let entries = wal.read_from(LSN::initial()).unwrap();
    let first_create_ts = entries[0].timestamp;
    // Anchoring both dimensions before the delete recalls incarnation 1.
    let recalled = historical
        .get_node_at_time(node_id, first_create_ts, first_create_ts)
        .expect("first incarnation must be recallable before the delete");
    assert_eq!(recalled.label, label_first);
    // At (now, now) the second incarnation is visible.
    let now_node = historical
        .get_node_at_time(node_id, time::now(), time::now())
        .expect("re-created node must be visible now");
    assert_eq!(now_node.label, label_second);
    // Before the re-creation's valid_from (tx = now) nothing is visible.
    let probe = crate::core::hlc::HybridTimestamp::new(now - 2_700_000_000, 0).unwrap();
    assert!(
        historical
            .get_node_at_time(node_id, probe, time::now())
            .is_err(),
        "between delete and re-create (as known now) the node must not exist"
    );
}

/// PR #3428 review round 2: edge variant of re-creation after delete.
#[test]
fn replay_recreates_edge_after_delete_with_same_id() {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let source = crate::core::NodeId::new(1).unwrap();
    let target = crate::core::NodeId::new(2).unwrap();
    let edge_id = crate::core::EdgeId::new(1).unwrap();
    let node_label = GLOBAL_INTERNER.intern("RcvRecreateEdgeNode").unwrap();
    let label_first = GLOBAL_INTERNER.intern("RCV_RECREATE_FIRST").unwrap();
    let label_second = GLOBAL_INTERNER.intern("RCV_RECREATE_SECOND").unwrap();

    for node_id in [source, target] {
        wal.append(WalOperation::CreateNode {
            version_id: None,
            node_id,
            label: node_label,
            properties: PropertyMapBuilder::new().build(),
            valid_from: time::now(),
            provenance: None,
        })
        .unwrap();
    }
    wal.append(WalOperation::CreateEdge {
        version_id: None,
        edge_id,
        source,
        target,
        label: label_first,
        properties: PropertyMapBuilder::new().build(),
        valid_from: time::now(),
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::DeleteEdge {
        edge_id,
        valid_from: time::now(),
        version_id: None,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CreateEdge {
        version_id: None,
        edge_id,
        source,
        target,
        label: label_second,
        properties: PropertyMapBuilder::new().build(),
        valid_from: time::now(),
        provenance: None,
    })
    .unwrap();
    wal.flush().unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 1).unwrap();

    let edge = current.get_edge(edge_id).unwrap();
    assert_eq!(edge.label, label_second);

    let history = historical.get_edge_history(edge_id).unwrap();
    assert_eq!(history.version_count(), 3, "create + tombstone + re-create");
    assert!(!history.versions[1].temporal.valid_time().is_current());
    assert_eq!(edge.current_version, history.versions[2].version_id);
    assert_ne!(edge.current_version, history.versions[1].version_id);
}

/// PR #3428 review round 2 (fix 3, case a): background persistence can
/// snapshot the two stores at different LSNs. If the node is still in the
/// CURRENT snapshot but the tombstone is ALREADY in the historical
/// snapshot, replaying the boundary delete must remove the node from
/// current WITHOUT appending a second tombstone.
#[test]
fn replay_delete_skips_historical_side_when_tombstone_already_applied() {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let node_id = crate::core::NodeId::new(1).unwrap();
    let edge_id = crate::core::EdgeId::new(1).unwrap();
    let other_id = crate::core::NodeId::new(2).unwrap();
    let node_label = GLOBAL_INTERNER.intern("RcvAsymDelNode").unwrap();
    let edge_label = GLOBAL_INTERNER.intern("RCV_ASYM_DEL_EDGE").unwrap();
    let props = PropertyMapBuilder::new().insert("v", 1i64).build();
    let t_create = time::now();

    // Current snapshot: node + edge still present.
    let current = CurrentStorage::new();
    let metadata = VersionMetadata::new(TxId::new(0), t_create);
    current
        .insert_node_direct(
            Node::with_metadata(
                node_id,
                node_label,
                props.clone(),
                VersionId::new(1).unwrap(),
                metadata,
            ),
            t_create,
        )
        .unwrap();
    current
        .insert_edge_direct(Edge::with_metadata(
            edge_id,
            edge_label,
            node_id,
            other_id,
            props.clone(),
            VersionId::new(3).unwrap(),
            metadata,
        ))
        .unwrap();

    // Historical snapshot: the delete was ALREADY applied (newer
    // snapshot): create version closed + tombstone appended.
    let mut historical = HistoricalStorage::new();
    let t_delete = time::now();
    historical
        .add_node_version(
            node_id,
            VersionId::new(1).unwrap(),
            t_create,
            t_create,
            node_label,
            props.clone(),
            false,
        )
        .unwrap();
    historical
        .close_node_version_transaction_time(VersionId::new(1).unwrap(), t_delete)
        .unwrap();
    historical
        .add_node_version(
            node_id,
            VersionId::new(2).unwrap(),
            t_delete,
            t_delete,
            node_label,
            props.clone(),
            true, // tombstone already present
        )
        .unwrap();
    historical
        .add_edge_version(
            edge_id,
            VersionId::new(3).unwrap(),
            t_create,
            t_create,
            edge_label,
            node_id,
            other_id,
            props.clone(),
            false,
        )
        .unwrap();
    historical
        .close_edge_version_transaction_time(VersionId::new(3).unwrap(), t_delete)
        .unwrap();
    historical
        .add_edge_version(
            edge_id,
            VersionId::new(4).unwrap(),
            t_delete,
            t_delete,
            edge_label,
            node_id,
            other_id,
            props,
            true, // tombstone already present
        )
        .unwrap();

    wal.append(WalOperation::DeleteEdge {
        edge_id,
        valid_from: time::now(),
        version_id: None,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::DeleteNode {
        node_id,
        valid_from: time::now(),
        version_id: None,
        provenance: None,
    })
    .unwrap();
    wal.flush().unwrap();

    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 10).unwrap();

    // Current side applied; historical side untouched (no 2nd tombstone).
    assert!(current.get_node(node_id).is_err(), "node must be removed");
    assert!(current.get_edge(edge_id).is_err(), "edge must be removed");
    assert_eq!(
        historical
            .get_node_history(node_id)
            .unwrap()
            .version_count(),
        2,
        "no duplicate node tombstone may be appended"
    );
    assert_eq!(
        historical
            .get_edge_history(edge_id)
            .unwrap()
            .version_count(),
        2,
        "no duplicate edge tombstone may be appended"
    );
}

/// PR #3428 review round 2 (fix 3, case b): node already ABSENT from the
/// current snapshot but the historical head is still LIVE (older
/// historical snapshot). The pre-fix code gated the whole delete on
/// current presence and skipped entirely — leaving the head open forever.
/// The historical closure + tombstone must be applied from history alone.
#[test]
fn replay_delete_closes_historical_head_when_current_already_removed() {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let node_id = crate::core::NodeId::new(1).unwrap();
    let edge_id = crate::core::EdgeId::new(1).unwrap();
    let other_id = crate::core::NodeId::new(2).unwrap();
    let node_label = GLOBAL_INTERNER.intern("RcvAsymDel2Node").unwrap();
    let edge_label = GLOBAL_INTERNER.intern("RCV_ASYM_DEL2_EDGE").unwrap();
    let props = PropertyMapBuilder::new().insert("v", 7i64).build();
    let t_create = time::now();

    // Current snapshot: entity already gone. Historical: head still live.
    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    historical
        .add_node_version(
            node_id,
            VersionId::new(1).unwrap(),
            t_create,
            t_create,
            node_label,
            props.clone(),
            false,
        )
        .unwrap();
    historical
        .add_edge_version(
            edge_id,
            VersionId::new(2).unwrap(),
            t_create,
            t_create,
            edge_label,
            node_id,
            other_id,
            props,
            false,
        )
        .unwrap();

    wal.append(WalOperation::DeleteEdge {
        edge_id,
        valid_from: time::now(),
        version_id: None,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::DeleteNode {
        node_id,
        valid_from: time::now(),
        version_id: None,
        provenance: None,
    })
    .unwrap();
    wal.flush().unwrap();

    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 10).unwrap();

    // Historical side applied even though current had nothing to remove.
    let node_history = historical.get_node_history(node_id).unwrap();
    assert_eq!(node_history.version_count(), 2, "create + tombstone");
    assert!(
        !node_history.versions[0]
            .temporal
            .transaction_time()
            .is_current(),
        "prior node head's transaction time must be closed"
    );
    assert!(
        !node_history.versions[1].temporal.valid_time().is_current(),
        "node head must now be a tombstone"
    );
    let edge_history = historical.get_edge_history(edge_id).unwrap();
    assert_eq!(edge_history.version_count(), 2, "create + tombstone");
    assert!(
        !edge_history.versions[1].temporal.valid_time().is_current(),
        "edge head must now be a tombstone"
    );
    assert!(current.get_node(node_id).is_err());
    assert!(current.get_edge(edge_id).is_err());
}

/// PR #3428 review round 2 (fix 4): when the entity is in the CURRENT
/// snapshot but missing from the historical snapshot, the boundary create
/// must reuse the current entity's `current_version` as the historical
/// version id so `current.current_version == historical head id`.
#[test]
fn replay_create_aligns_history_with_current_only_snapshot() {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let node_id = crate::core::NodeId::new(1).unwrap();
    let edge_id = crate::core::EdgeId::new(1).unwrap();
    let other_id = crate::core::NodeId::new(2).unwrap();
    let node_label = GLOBAL_INTERNER.intern("RcvAlignCurNode").unwrap();
    let edge_label = GLOBAL_INTERNER.intern("RCV_ALIGN_CUR_EDGE").unwrap();
    let props = PropertyMapBuilder::new().insert("v", 1i64).build();
    let t_create = time::now();
    let node_vid = VersionId::new(7).unwrap();
    let edge_vid = VersionId::new(8).unwrap();

    // Current snapshot has the entities with their persisted version ids;
    // the historical snapshot lagged and has nothing.
    let current = CurrentStorage::new();
    let metadata = VersionMetadata::new(TxId::new(0), t_create);
    current
        .insert_node_direct(
            Node::with_metadata(node_id, node_label, props.clone(), node_vid, metadata),
            t_create,
        )
        .unwrap();
    current
        .insert_edge_direct(Edge::with_metadata(
            edge_id,
            edge_label,
            node_id,
            other_id,
            props.clone(),
            edge_vid,
            metadata,
        ))
        .unwrap();
    let mut historical = HistoricalStorage::new();

    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id,
        label: node_label,
        properties: props.clone(),
        valid_from: t_create,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CreateEdge {
        version_id: None,
        edge_id,
        source: node_id,
        target: other_id,
        label: edge_label,
        properties: props,
        valid_from: t_create,
        provenance: None,
    })
    .unwrap();
    wal.flush().unwrap();

    // Deliberately pass a next_version_id that would NOT match: the
    // replay must align to current, not allocate 100/101.
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 100).unwrap();

    let node_history = historical.get_node_history(node_id).unwrap();
    assert_eq!(node_history.version_count(), 1);
    assert_eq!(
        node_history.versions[0].version_id, node_vid,
        "historical version id must reuse current.current_version"
    );
    assert_eq!(current.get_node(node_id).unwrap().current_version, node_vid);

    let edge_history = historical.get_edge_history(edge_id).unwrap();
    assert_eq!(edge_history.version_count(), 1);
    assert_eq!(
        edge_history.versions[0].version_id, edge_vid,
        "historical version id must reuse current.current_version"
    );
    assert_eq!(current.get_edge(edge_id).unwrap().current_version, edge_vid);
}

/// PR #3428 review round 2 (fix 4, mirror order): entity in the
/// HISTORICAL snapshot but missing from the current snapshot — the
/// current insert must reuse the historical head's version id
/// (pre-existing behavior, pinned here alongside the new mirror case).
#[test]
fn replay_create_aligns_current_with_historical_only_snapshot() {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let node_id = crate::core::NodeId::new(1).unwrap();
    let edge_id = crate::core::EdgeId::new(1).unwrap();
    let other_id = crate::core::NodeId::new(2).unwrap();
    let node_label = GLOBAL_INTERNER.intern("RcvAlignHistNode").unwrap();
    let edge_label = GLOBAL_INTERNER.intern("RCV_ALIGN_HIST_EDGE").unwrap();
    let props = PropertyMapBuilder::new().insert("v", 1i64).build();
    let t_create = time::now();
    let node_vid = VersionId::new(9).unwrap();
    let edge_vid = VersionId::new(10).unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    historical
        .add_node_version(
            node_id,
            node_vid,
            t_create,
            t_create,
            node_label,
            props.clone(),
            false,
        )
        .unwrap();
    historical
        .add_edge_version(
            edge_id,
            edge_vid,
            t_create,
            t_create,
            edge_label,
            node_id,
            other_id,
            props.clone(),
            false,
        )
        .unwrap();

    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id,
        label: node_label,
        properties: props.clone(),
        valid_from: t_create,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CreateEdge {
        version_id: None,
        edge_id,
        source: node_id,
        target: other_id,
        label: edge_label,
        properties: props,
        valid_from: t_create,
        provenance: None,
    })
    .unwrap();
    wal.flush().unwrap();

    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 100).unwrap();

    assert_eq!(
        current.get_node(node_id).unwrap().current_version,
        node_vid,
        "current must adopt the historical head's version id"
    );
    assert_eq!(
        current.get_edge(edge_id).unwrap().current_version,
        edge_vid,
        "current must adopt the historical head's version id"
    );
    assert_eq!(
        historical
            .get_node_history(node_id)
            .unwrap()
            .version_count(),
        1,
        "no duplicate history version may be appended"
    );
    assert_eq!(
        historical
            .get_edge_history(edge_id)
            .unwrap()
            .version_count(),
        1,
        "no duplicate history version may be appended"
    );
}

/// Guards the LOAD-BEARING tx-time close in the UpdateEdge replay arm
/// (`Replayer::update_edge`, Issue #3407/#3492). Two UpdateEdge ops on the SAME
/// edge in ONE framed transaction share a single `commit_timestamp` T, so
/// the successor's tx-start EQUALS the intermediate version's tx-start and
/// `chain::supersede`'s STRICT `>` guard SKIPS the close.
/// The explicit unconditional close in the arm is what closes the
/// intermediate (first-update) version's transaction time to the empty
/// `[T, T)` interval, matching the live write path. Removing the close
/// leaves it OPEN `[T, MAX)`, so an `AS OF SYSTEM_TIME = T` read could
/// wrongly surface the superseded edge version.
#[test]
fn replay_framed_double_update_same_edge_in_one_tx_closes_intermediate() {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let source = crate::core::NodeId::new(1).unwrap();
    let target = crate::core::NodeId::new(2).unwrap();
    let edge_id = crate::core::EdgeId::new(1).unwrap();
    let node_label = GLOBAL_INTERNER.intern("RcvDblUpdEdgeNode").unwrap();
    let edge_label = GLOBAL_INTERNER.intern("RCV_DBL_UPD_EDGE").unwrap();
    let now = time::now().wallclock();
    let valid_from = crate::core::hlc::HybridTimestamp::new(now - 3_600_000_000, 0).unwrap();
    // Shared framed commit timestamp, strictly AFTER the (unframed) create
    // timestamps so only the equal-timestamp intermediate close is at stake.
    let commit_ts = crate::core::hlc::HybridTimestamp::new(now + 3_600_000_000, 0).unwrap();
    let tx_id = 91u64;

    // Committed creates (unframed → each applies with its own earlier ts).
    for node_id in [source, target] {
        wal.append(WalOperation::CreateNode {
            version_id: None,
            node_id,
            label: node_label,
            properties: PropertyMapBuilder::new().build(),
            valid_from,
            provenance: None,
        })
        .unwrap();
    }
    wal.append(WalOperation::CreateEdge {
        version_id: None,
        edge_id,
        source,
        target,
        label: edge_label,
        properties: PropertyMapBuilder::new().insert("v", 1i64).build(),
        valid_from,
        provenance: None,
    })
    .unwrap();

    // ONE framed transaction: two updates of the SAME edge share commit_ts.
    wal.append(WalOperation::BeginTx { tx_id }).unwrap();
    wal.append(WalOperation::UpdateEdge {
        edge_id,
        version_id: crate::core::VersionId::new(10).unwrap(),
        label: edge_label,
        properties: PropertyMapBuilder::new().insert("v", 2i64).build(),
        valid_from,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::UpdateEdge {
        edge_id,
        version_id: crate::core::VersionId::new(11).unwrap(),
        label: edge_label,
        properties: PropertyMapBuilder::new().insert("v", 3i64).build(),
        valid_from,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CommitTx {
        tx_id,
        entry_count: 2,
        commit_timestamp: commit_ts,
    })
    .unwrap();
    wal.flush().unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 1).unwrap();

    let history = historical.get_edge_history(edge_id).unwrap();
    assert_eq!(
        history.version_count(),
        3,
        "create + two same-edge updates must yield three versions"
    );
    // versions[1] is the first (now superseded) update.
    let intermediate = &history.versions[1];
    assert!(
        !intermediate.temporal.transaction_time().is_current(),
        "superseded intermediate edge update's tx time must be CLOSED even when \
             both updates share one framed commit_timestamp (#3407/#3492 kept close)"
    );
    assert_eq!(
        intermediate.temporal.transaction_time().end(),
        commit_ts,
        "must close at the shared framed commit timestamp, forming the empty [T, T)"
    );
    // The head update stays current.
    assert!(
        history.versions[2].temporal.transaction_time().is_current(),
        "head update's tx time must stay open"
    );
}

/// Guards the LOAD-BEARING tx-time close in the DeleteEdge replay arm
/// (`Replayer::delete_edge`, Issue #3407/#3492). An UpdateEdge then a DeleteEdge
/// of the SAME edge in ONE framed transaction share `commit_timestamp` T;
/// the helper's STRICT `>` guard skips closing the superseded pre-delete
/// (update) version's transaction time (`T > T` is false). The explicit
/// unconditional close in the arm closes it at T — leaving it open to MAX
/// would let an `AS OF SYSTEM_TIME = T` read surface the pre-delete edge.
#[test]
fn replay_framed_update_then_delete_same_edge_closes_superseded_tx_time() {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let source = crate::core::NodeId::new(1).unwrap();
    let target = crate::core::NodeId::new(2).unwrap();
    let edge_id = crate::core::EdgeId::new(1).unwrap();
    let node_label = GLOBAL_INTERNER.intern("RcvUpdDelEdgeNode").unwrap();
    let edge_label = GLOBAL_INTERNER.intern("RCV_UPD_DEL_EDGE").unwrap();
    let now = time::now().wallclock();
    let valid_from = crate::core::hlc::HybridTimestamp::new(now - 3_600_000_000, 0).unwrap();
    // Shared framed commit timestamp, strictly AFTER the create timestamps.
    let commit_ts = crate::core::hlc::HybridTimestamp::new(now + 3_600_000_000, 0).unwrap();
    let tx_id = 93u64;

    for node_id in [source, target] {
        wal.append(WalOperation::CreateNode {
            version_id: None,
            node_id,
            label: node_label,
            properties: PropertyMapBuilder::new().build(),
            valid_from,
            provenance: None,
        })
        .unwrap();
    }
    wal.append(WalOperation::CreateEdge {
        version_id: None,
        edge_id,
        source,
        target,
        label: edge_label,
        properties: PropertyMapBuilder::new().insert("v", 1i64).build(),
        valid_from,
        provenance: None,
    })
    .unwrap();

    // ONE framed transaction: update then delete the SAME edge, sharing T.
    wal.append(WalOperation::BeginTx { tx_id }).unwrap();
    wal.append(WalOperation::UpdateEdge {
        edge_id,
        version_id: crate::core::VersionId::new(10).unwrap(),
        label: edge_label,
        properties: PropertyMapBuilder::new().insert("v", 2i64).build(),
        valid_from,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::DeleteEdge {
        edge_id,
        valid_from: commit_ts,
        version_id: None,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CommitTx {
        tx_id,
        entry_count: 2,
        commit_timestamp: commit_ts,
    })
    .unwrap();
    wal.flush().unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 1).unwrap();

    assert!(
        current.get_edge(edge_id).is_err(),
        "edge deleted from current"
    );
    let history = historical.get_edge_history(edge_id).unwrap();
    assert_eq!(
        history.version_count(),
        3,
        "create + update + tombstone versions"
    );
    // versions[1] is the pre-delete (update) head that the delete supersedes.
    let pre_delete_head = &history.versions[1];
    assert!(
        !pre_delete_head.temporal.transaction_time().is_current(),
        "superseded pre-delete edge head's tx time must be CLOSED even when the \
             update + delete share one framed commit_timestamp (#3407/#3492 kept close)"
    );
    assert_eq!(
        pre_delete_head.temporal.transaction_time().end(),
        commit_ts,
        "must close at the shared framed commit timestamp (not left open to MAX)"
    );
}

/// Guards the LOAD-BEARING tx-time close in the CreateNode (recreate-
/// after-tombstone) replay method (`Replayer::create_node`, Issue #3407/#3492).
/// Within ONE framed transaction, create → delete → re-create the SAME
/// node id: the delete tombstone and the re-creation share
/// `commit_timestamp` T, so `chain::supersede`'s STRICT `>`
/// guard SKIPS closing the tombstone head. The explicit unconditional
/// close in the recreate branch closes the tombstone's transaction time to
/// the empty `[T, T)` interval, so `AS OF SYSTEM_TIME = T` yields only the
/// re-created version. Removing the close leaves the tombstone OPEN
/// `[T, MAX)`, overlapping the re-creation.
#[test]
fn replay_framed_recreate_same_node_id_in_one_tx_closes_superseded() {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let node_id = crate::core::NodeId::new(1).unwrap();
    let label_first = GLOBAL_INTERNER.intern("RcvFramedRecreateFirst").unwrap();
    let label_second = GLOBAL_INTERNER.intern("RcvFramedRecreateSecond").unwrap();
    let now = time::now().wallclock();
    let vf_first = crate::core::hlc::HybridTimestamp::new(now - 3_600_000_000, 0).unwrap();
    let vf_second = crate::core::hlc::HybridTimestamp::new(now - 1_800_000_000, 0).unwrap();
    // Shared framed commit timestamp for the whole create→delete→recreate.
    let commit_ts = crate::core::hlc::HybridTimestamp::new(now, 0).unwrap();
    let tx_id = 92u64;

    wal.append(WalOperation::BeginTx { tx_id }).unwrap();
    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id,
        label: label_first,
        properties: PropertyMapBuilder::new().insert("v", 1i64).build(),
        valid_from: vf_first,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::DeleteNode {
        node_id,
        valid_from: commit_ts,
        version_id: None,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CreateNode {
        version_id: None,
        node_id,
        label: label_second,
        properties: PropertyMapBuilder::new().insert("v", 2i64).build(),
        valid_from: vf_second,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CommitTx {
        tx_id,
        entry_count: 3,
        commit_timestamp: commit_ts,
    })
    .unwrap();
    wal.flush().unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 1).unwrap();

    let history = historical.get_node_history(node_id).unwrap();
    assert_eq!(
        history.version_count(),
        3,
        "history must be create + tombstone + re-create"
    );
    // versions[1] is the delete tombstone that the re-creation supersedes.
    let tombstone = &history.versions[1];
    assert!(
        !tombstone.temporal.valid_time().is_current(),
        "middle version must be the delete tombstone (closed valid interval)"
    );
    assert!(
        !tombstone.temporal.transaction_time().is_current(),
        "superseded tombstone head's tx time must be CLOSED when the delete + \
             re-creation share one framed commit_timestamp (#3407/#3492 kept close)"
    );
    assert_eq!(
        tombstone.temporal.transaction_time().end(),
        commit_ts,
        "must close at the shared framed commit timestamp, forming the empty [T, T)"
    );
    // Re-created head stays current; AS OF SYSTEM_TIME = T yields it only.
    assert_eq!(history.versions[2].label, "RcvFramedRecreateSecond");
    assert!(
        history.versions[2].temporal.transaction_time().is_current(),
        "re-created head's tx time must stay open"
    );
    let recalled = historical
        .get_node_at_time(node_id, time::now(), commit_ts)
        .expect("re-creation must be visible AS OF SYSTEM_TIME = T");
    assert_eq!(recalled.label, label_second);
}

/// Guards the LOAD-BEARING tx-time close in the CreateEdge (recreate-
/// after-tombstone) replay method (`Replayer::create_edge`, Issue #3407/#3492) — the
/// edge analogue of the CreateNode-recreate guard above. Within ONE framed
/// transaction, create → delete → re-create the SAME edge id sharing
/// `commit_timestamp` T; the helper's STRICT `>` guard skips closing the
/// tombstone head, and the explicit unconditional close in the recreate
/// branch closes it to the empty `[T, T)` interval so `AS OF SYSTEM_TIME =
/// T` yields only the re-creation.
#[test]
fn replay_framed_recreate_same_edge_id_in_one_tx_closes_superseded() {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let config = ConcurrentWalSystemConfig::new(dir.path());
    let wal = ConcurrentWalSystem::new(config).unwrap();

    let source = crate::core::NodeId::new(1).unwrap();
    let target = crate::core::NodeId::new(2).unwrap();
    let edge_id = crate::core::EdgeId::new(1).unwrap();
    let node_label = GLOBAL_INTERNER.intern("RcvFramedRecreateEdgeNode").unwrap();
    let label_first = GLOBAL_INTERNER.intern("RCV_FRAMED_RECREATE_FIRST").unwrap();
    let label_second = GLOBAL_INTERNER
        .intern("RCV_FRAMED_RECREATE_SECOND")
        .unwrap();
    let now = time::now().wallclock();
    let vf_first = crate::core::hlc::HybridTimestamp::new(now - 3_600_000_000, 0).unwrap();
    let vf_second = crate::core::hlc::HybridTimestamp::new(now - 1_800_000_000, 0).unwrap();
    let commit_ts = crate::core::hlc::HybridTimestamp::new(now, 0).unwrap();
    let tx_id = 94u64;

    // Endpoints exist before the frame (unframed → own earlier timestamps).
    for node_id in [source, target] {
        wal.append(WalOperation::CreateNode {
            version_id: None,
            node_id,
            label: node_label,
            properties: PropertyMapBuilder::new().build(),
            valid_from: vf_first,
            provenance: None,
        })
        .unwrap();
    }

    wal.append(WalOperation::BeginTx { tx_id }).unwrap();
    wal.append(WalOperation::CreateEdge {
        version_id: None,
        edge_id,
        source,
        target,
        label: label_first,
        properties: PropertyMapBuilder::new().insert("v", 1i64).build(),
        valid_from: vf_first,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::DeleteEdge {
        edge_id,
        valid_from: commit_ts,
        version_id: None,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CreateEdge {
        version_id: None,
        edge_id,
        source,
        target,
        label: label_second,
        properties: PropertyMapBuilder::new().insert("v", 2i64).build(),
        valid_from: vf_second,
        provenance: None,
    })
    .unwrap();
    wal.append(WalOperation::CommitTx {
        tx_id,
        entry_count: 3,
        commit_timestamp: commit_ts,
    })
    .unwrap();
    wal.flush().unwrap();

    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    replay_wal_into_storage(&wal, &current, &mut historical, LSN::initial(), 1).unwrap();

    let history = historical.get_edge_history(edge_id).unwrap();
    assert_eq!(
        history.version_count(),
        3,
        "history must be create + tombstone + re-create"
    );
    // versions[1] is the delete tombstone that the re-creation supersedes.
    let tombstone = &history.versions[1];
    assert!(
        !tombstone.temporal.valid_time().is_current(),
        "middle version must be the delete tombstone (closed valid interval)"
    );
    assert!(
        !tombstone.temporal.transaction_time().is_current(),
        "superseded tombstone head's tx time must be CLOSED when the delete + \
             re-creation share one framed commit_timestamp (#3407/#3492 kept close)"
    );
    assert_eq!(
        tombstone.temporal.transaction_time().end(),
        commit_ts,
        "must close at the shared framed commit timestamp, forming the empty [T, T)"
    );
    // Re-created head stays current; AS OF SYSTEM_TIME = T yields it only.
    assert_eq!(history.versions[2].label, "RCV_FRAMED_RECREATE_SECOND");
    assert!(
        history.versions[2].temporal.transaction_time().is_current(),
        "re-created edge head's tx time must stay open"
    );
    let recalled = historical
        .get_edge_at_time(edge_id, time::now(), commit_ts)
        .expect("re-creation must be visible AS OF SYSTEM_TIME = T");
    assert_eq!(recalled.label, label_second);
}

/// Builds a WAL that creates, updates, deletes, re-creates, retracts, and
/// re-creates one node, and creates and updates a second node. Then it does
/// the same to an edge, which ends live.
fn lifecycle_wal(dir: &std::path::Path) -> ConcurrentWalSystem {
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    let wal = ConcurrentWalSystem::new(ConcurrentWalSystemConfig::new(dir)).unwrap();
    let one = crate::core::NodeId::new(1).unwrap();
    let two = crate::core::NodeId::new(2).unwrap();
    let three = crate::core::NodeId::new(3).unwrap();
    let edge = crate::core::EdgeId::new(1).unwrap();
    let label = GLOBAL_INTERNER.intern("RcvAheadLifecycle").unwrap();
    let props = |v: i64| PropertyMapBuilder::new().insert("v", v).build();
    let create = |node_id, v| WalOperation::CreateNode {
        version_id: None,
        node_id,
        label,
        properties: props(v),
        valid_from: time::now(),
        provenance: None,
    };
    let update = |node_id, vid, v| WalOperation::UpdateNode {
        node_id,
        version_id: VersionId::new(vid).unwrap(),
        label,
        properties: props(v),
        valid_from: time::now(),
        provenance: None,
    };
    let edge_create = || WalOperation::CreateEdge {
        version_id: None,
        edge_id: edge,
        source: two,
        target: three,
        label,
        properties: props(1),
        valid_from: time::now(),
        provenance: None,
    };
    let delete = |node_id, vid| WalOperation::DeleteNode {
        node_id,
        valid_from: time::now(),
        version_id: Some(VersionId::new(vid).unwrap()),
        provenance: None,
    };
    let ops = vec![
        create(one, 1),
        create(two, 1),
        update(one, 101, 2),
        update(two, 102, 2),
        delete(one, 103),
        create(one, 3),
        update(one, 104, 4),
        WalOperation::RetractNode {
            node_id: one,
            valid_to: time::now(),
            version_id: Some(VersionId::new(105).unwrap()),
            provenance: None,
        },
        create(one, 5),
        update(two, 106, 3),
        delete(one, 107),
        create(three, 1),
        edge_create(),
        WalOperation::UpdateEdge {
            edge_id: edge,
            version_id: VersionId::new(108).unwrap(),
            label,
            properties: props(2),
            valid_from: time::now(),
            provenance: None,
        },
        WalOperation::DeleteEdge {
            edge_id: edge,
            valid_from: time::now(),
            version_id: Some(VersionId::new(109).unwrap()),
            provenance: None,
        },
        edge_create(),
        WalOperation::RetractEdge {
            edge_id: edge,
            valid_to: time::now(),
            version_id: Some(VersionId::new(110).unwrap()),
            provenance: None,
        },
        edge_create(),
    ];
    for op in ops {
        wal.append(op).unwrap();
    }
    wal.flush().unwrap();
    wal
}

/// Replays `entries[..upto]` into fresh stores.
fn replay_prefix(
    wal: &ConcurrentWalSystem,
    entries: &[WalEntry],
    upto: usize,
) -> (CurrentStorage, HistoricalStorage) {
    let current = CurrentStorage::new();
    let mut historical = HistoricalStorage::new();
    replay_entries_into_storage_with_constraints(
        wal,
        entries[..upto].to_vec(),
        &current,
        &mut historical,
        1,
        None,
    )
    .unwrap();
    (current, historical)
}

/// Background persistence takes the manifest LSN first, then saves the
/// graph and the temporal index one after the other while writes go on.
/// So each saved store can hold writes past the manifest LSN, and startup
/// replays entries that a store already holds.
///
/// The sweep starts replay at every LSN `start`. The current store holds
/// the prefix up to `cur` and the history holds the prefix up to `hist`,
/// with both at or after `start`. Each replay must succeed and reach the
/// state of a full replay.
///
/// Before the fix, a create that the history held, with a later delete or
/// retraction as its head, closed that head at an earlier transaction time.
/// The open failed with "a temporal rule was violated".
#[test]
fn replay_succeeds_when_the_snapshot_is_ahead_of_the_manifest() {
    let dir = tempdir().unwrap();
    let wal = lifecycle_wal(dir.path());
    let entries = wal.read_from(LSN::initial()).unwrap();
    let n = entries.len();
    let (full_current, full_historical) = replay_prefix(&wal, &entries, n);
    let one = crate::core::NodeId::new(1).unwrap();
    let two = crate::core::NodeId::new(2).unwrap();

    for start in 0..=n {
        for cur in start..=n {
            for hist in start..=n {
                let (current, _) = replay_prefix(&wal, &entries, cur);
                let (_, mut historical) = replay_prefix(&wal, &entries, hist);
                let result = replay_entries_into_storage_with_constraints(
                    &wal,
                    entries[start..].to_vec(),
                    &current,
                    &mut historical,
                    1_000,
                    None,
                );
                assert!(
                    result.is_ok(),
                    "start {start}, current {cur}, history {hist}: {result:?}"
                );
                assert!(current.get_node(one).is_err(), "node 1 ends deleted");
                assert_eq!(
                    current.get_node(two).unwrap().properties,
                    full_current.get_node(two).unwrap().properties,
                    "start {start}, current {cur}, history {hist}"
                );
                for node in [one, two] {
                    let heads = |h: &HistoricalStorage| {
                        let v = h.get_node_version(h.get_current_node_version(node).unwrap());
                        v.map(|v| (v.temporal.valid_time().is_current(), v.label))
                    };
                    assert_eq!(
                        heads(&historical),
                        heads(&full_historical),
                        "start {start}, current {cur}, history {hist}, node {node}"
                    );
                }
                let edge = crate::core::EdgeId::new(1).unwrap();
                assert_eq!(
                    current.get_edge(edge).unwrap().properties,
                    full_current.get_edge(edge).unwrap().properties,
                    "start {start}, current {cur}, history {hist}"
                );
                let edge_head = |h: &HistoricalStorage| {
                    let v = h.get_edge_version(h.get_current_edge_version(edge).unwrap());
                    v.map(|v| (v.temporal.valid_time().is_current(), v.label))
                };
                assert_eq!(
                    edge_head(&historical),
                    edge_head(&full_historical),
                    "start {start}, current {cur}, history {hist}"
                );
            }
        }
    }
}

/// Replays `entries` onto the given stores.
fn replay_onto(
    wal: &ConcurrentWalSystem,
    entries: &[WalEntry],
    current: &CurrentStorage,
    historical: &mut HistoricalStorage,
    next_version_id: u64,
) -> u64 {
    replay_entries_into_storage_with_constraints(
        wal,
        entries.to_vec(),
        current,
        historical,
        next_version_id,
        None,
    )
    .unwrap()
    .3
}

/// Issue #4072: the logged version ids of these operations are also the ids
/// that replay would mint for the creates before them. The live path logs this
/// when a transaction takes its ids and another one commits first.
///
/// `split` is where a second pass starts, as for a second replica batch. Every
/// operation must be in history, whichever pass minted the id, and a repeat of
/// the last pass must change nothing.
#[test]
fn replay_keeps_every_operation_when_a_logged_id_is_in_use() {
    use crate::core::temporal::time;

    let dir = tempdir().unwrap();
    let wal = ConcurrentWalSystem::new(ConcurrentWalSystemConfig::new(dir.path())).unwrap();
    let label = GLOBAL_INTERNER.intern("RcvReusedId").unwrap();
    let node = |n| crate::core::NodeId::new(n).unwrap();
    let edge = |n| crate::core::EdgeId::new(n).unwrap();
    let vid = |v| VersionId::new(v).unwrap();
    let props = |k: i64| {
        crate::core::property::PropertyMapBuilder::new()
            .insert("k", k)
            .build()
    };
    let create = |n| WalOperation::CreateNode {
        version_id: None,
        node_id: node(n),
        label,
        properties: props(0),
        valid_from: time::now(),
        provenance: None,
    };
    let create_edge = |e| WalOperation::CreateEdge {
        version_id: None,
        edge_id: edge(e),
        source: node(1),
        target: node(2),
        label,
        properties: props(0),
        valid_from: time::now(),
        provenance: None,
    };
    // Replay starts at id 0, so with no care the creates get 0 to 7.
    let mut ops: Vec<WalOperation> = (1..=4).map(create).collect();
    ops.extend((1..=4).map(create_edge));
    let creates = ops.len();
    ops.extend([
        WalOperation::UpdateNode {
            node_id: node(1),
            version_id: vid(1),
            label,
            properties: props(1),
            valid_from: time::now(),
            provenance: None,
        },
        // The id that replay would mint for the create of node 2 itself.
        WalOperation::UpdateNode {
            node_id: node(2),
            version_id: vid(1),
            label,
            properties: props(2),
            valid_from: time::now(),
            provenance: None,
        },
        WalOperation::DeleteNode {
            node_id: node(3),
            valid_from: time::now(),
            version_id: Some(vid(3)),
            provenance: None,
        },
        WalOperation::RetractNode {
            node_id: node(4),
            valid_to: time::now(),
            version_id: Some(vid(2)),
            provenance: None,
        },
        WalOperation::UpdateEdge {
            edge_id: edge(1),
            version_id: vid(5),
            label,
            properties: props(1),
            valid_from: time::now(),
            provenance: None,
        },
        WalOperation::UpdateEdge {
            edge_id: edge(2),
            version_id: vid(5),
            label,
            properties: props(2),
            valid_from: time::now(),
            provenance: None,
        },
        WalOperation::DeleteEdge {
            edge_id: edge(3),
            valid_from: time::now(),
            version_id: Some(vid(7)),
            provenance: None,
        },
        WalOperation::RetractEdge {
            edge_id: edge(4),
            valid_to: time::now(),
            version_id: Some(vid(6)),
            provenance: None,
        },
    ]);
    for op in ops {
        wal.append(op).unwrap();
    }
    wal.flush().unwrap();
    let entries = wal.read_from(LSN::initial()).unwrap();

    for split in creates..=entries.len() {
        let current = CurrentStorage::new();
        let mut historical = HistoricalStorage::new();
        let next = replay_onto(&wal, &entries[..split], &current, &mut historical, 0);
        let next = replay_onto(&wal, &entries[split..], &current, &mut historical, next);
        let before = historical.stats();
        replay_onto(&wal, &entries[split..], &current, &mut historical, next);
        let after = historical.stats();
        assert_eq!(
            (before.total_node_versions, before.total_edge_versions),
            (after.total_node_versions, after.total_edge_versions),
            "split {split}: a repeat adds nothing"
        );

        for n in 1..=4 {
            // The chain ends at the create, and each version is this entity's.
            let mut next = historical.get_current_node_version(node(n));
            let mut chain = Vec::new();
            while let Some(version) = next.and_then(|id| historical.get_node_version(id)) {
                assert_eq!(version.node_id, node(n), "split {split}, node {n}");
                chain.push(version.id);
                next = version.prev_version;
            }
            assert!(chain.len() >= 2, "split {split}, node {n}: {chain:?}");
            let first = historical.reconstruct_node_properties(*chain.last().unwrap());
            assert_eq!(first.unwrap(), props(0), "split {split}, node {n}");

            let mut next = historical.get_current_edge_version(edge(n));
            let mut chain = Vec::new();
            while let Some(version) = next.and_then(|id| historical.get_edge_version(id)) {
                assert_eq!(version.edge_id, edge(n), "split {split}, edge {n}");
                chain.push(version.id);
                next = version.prev_version;
            }
            assert!(chain.len() >= 2, "split {split}, edge {n}: {chain:?}");
            let first = historical.reconstruct_edge_properties(*chain.last().unwrap());
            assert_eq!(first.unwrap(), props(0), "split {split}, edge {n}");
        }
        for n in 1..=2 {
            let live = current.get_node(node(n)).unwrap();
            assert_eq!(live.properties, props(i64::try_from(n).unwrap()));
            assert_eq!(
                Some(live.current_version),
                historical.get_current_node_version(node(n)),
                "split {split}: both stores name one head"
            );
            let live = current.get_edge(edge(n)).unwrap();
            assert_eq!(
                Some(live.current_version),
                historical.get_current_edge_version(edge(n))
            );
        }
        assert!(current.get_node(node(3)).is_err());
        assert!(current.get_node(node(4)).is_err());

        // One pass sees every logged id, so each first user of an id keeps it.
        if split == entries.len() {
            for (n, id) in [(1, 1), (3, 3), (4, 2)] {
                let head = historical.get_current_node_version(node(n));
                assert_eq!(head, Some(vid(id)), "node {n}");
            }
            for (n, id) in [(1, 5), (3, 7), (4, 6)] {
                let head = historical.get_current_edge_version(edge(n));
                assert_eq!(head, Some(vid(id)), "edge {n}");
            }
        }
    }
}
