use super::*;
use crate::AletheiaDB;
use crate::api::transaction::WriteOps;
use crate::api::transaction::write::cas::{CasPrecondition, CasTarget, LeaseCondition};
use crate::core::error::Error;
use crate::core::id::VersionId;
use crate::core::property::{PropertyMap, PropertyMapBuilder};

fn props(n: i64) -> PropertyMap {
    PropertyMapBuilder::new().insert("n", n).build()
}

/// A database with two committed nodes and one committed edge between them.
fn seeded() -> (AletheiaDB, NodeId, NodeId, EdgeId) {
    let db = AletheiaDB::new().unwrap();
    let a = db.create_node("T", props(0)).unwrap();
    let b = db.create_node("T", props(0)).unwrap();
    let e = db.create_edge(a, b, "R", props(0)).unwrap();
    (db, a, b, e)
}

fn pure_cas(target: CasTarget, expected: VersionId) -> CasPrecondition {
    CasPrecondition {
        target,
        expected_version: expected,
        lease: None,
        fence: None,
    }
}

fn serialization_reason(err: Error) -> String {
    match err {
        Error::Transaction(TransactionError::SerializationFailure { reason, .. }) => reason,
        other => panic!("expected SerializationFailure, got {other:?}"),
    }
}

#[test]
fn cas_check_accepts_matching_head() {
    let (db, a, _, _) = seeded();
    let head = db.get_node(a).unwrap().current_version;
    let mut tx = db.write_transaction().unwrap();
    tx.cas_preconditions
        .push(pure_cas(CasTarget::Node(a), head));
    assert!(check_cas_preconditions(&tx).is_ok());
}

#[test]
fn cas_check_rejects_stale_node_version() {
    let (db, a, _, _) = seeded();
    let head = db.get_node(a).unwrap().current_version;
    let stale = VersionId::new(head.as_u64() + 1_000).unwrap();
    let mut tx = db.write_transaction().unwrap();
    tx.cas_preconditions
        .push(pure_cas(CasTarget::Node(a), stale));
    match check_cas_preconditions(&tx) {
        Err(Error::Transaction(TransactionError::CasMismatch { expected, actual })) => {
            assert_eq!(expected, stale);
            assert_eq!(actual, Some(head));
        }
        other => panic!("expected CasMismatch, got {other:?}"),
    }
}

#[test]
fn cas_check_reports_missing_edge_as_none() {
    let (db, _, _, _) = seeded();
    let missing = EdgeId::new(9_999).unwrap();
    let expected = VersionId::new(1).unwrap();
    let mut tx = db.write_transaction().unwrap();
    tx.cas_preconditions
        .push(pure_cas(CasTarget::Edge(missing), expected));
    match check_cas_preconditions(&tx) {
        Err(Error::Transaction(TransactionError::CasMismatch { actual, .. })) => {
            assert_eq!(actual, None);
        }
        other => panic!("expected CasMismatch, got {other:?}"),
    }
}

#[test]
fn cas_check_skips_lease_claims() {
    let (db, a, _, _) = seeded();
    let stale = VersionId::new(9_999).unwrap();
    let mut tx = db.write_transaction().unwrap();
    let mut claim = pure_cas(CasTarget::Node(a), stale);
    claim.lease = Some(LeaseCondition {
        lease_until_key: "lease_until".to_string(),
    });
    tx.cas_preconditions.push(claim);
    assert!(check_cas_preconditions(&tx).is_ok());
}

#[test]
fn same_tx_creates_lists_created_ids_only() {
    let (db, a, b, _) = seeded();
    let mut tx = db.write_transaction().unwrap();
    let n = tx.create_node("T", props(1)).unwrap();
    let e = tx.create_edge(a, b, "R", props(1)).unwrap();
    tx.update_node(a, props(2)).unwrap();
    let created = SameTxCreates::collect(&tx);
    assert!(created.nodes.contains(&n));
    assert!(!created.nodes.contains(&a));
    assert!(created.edges.contains(&e));
    assert_eq!(created.edges.len(), 1);
}

#[test]
fn snapshot_check_accepts_unchanged_entities() {
    let (db, a, _, e) = seeded();
    let mut tx = db.write_transaction().unwrap();
    tx.update_node(a, props(1)).unwrap();
    tx.update_edge(e, props(1)).unwrap();
    assert!(check_snapshot_isolation(&tx).is_ok());
}

#[test]
fn snapshot_check_rejects_node_updated_after_snapshot() {
    let (db, a, _, _) = seeded();
    let mut tx = db.write_transaction().unwrap();
    tx.update_node(a, props(1)).unwrap();
    db.write(|other| other.update_node(a, props(2))).unwrap();
    let reason = serialization_reason(check_snapshot_isolation(&tx).unwrap_err());
    assert!(reason.contains("after snapshot"), "{reason}");
}

#[test]
fn snapshot_check_rejects_update_of_node_deleted_after_snapshot() {
    let (db, a, _, e) = seeded();
    let mut tx = db.write_transaction().unwrap();
    tx.update_node(a, props(1)).unwrap();
    db.write(|other| {
        other.delete_edge(e)?;
        other.delete_node(a)
    })
    .unwrap();
    let reason = serialization_reason(check_snapshot_isolation(&tx).unwrap_err());
    assert_eq!(reason, "Node was deleted by another transaction");
}

#[test]
fn snapshot_check_accepts_delete_of_node_deleted_after_snapshot() {
    let (db, a, _, e) = seeded();
    db.write(|tx| tx.delete_edge(e)).unwrap();
    let mut tx = db.write_transaction().unwrap();
    tx.delete_node(a).unwrap();
    db.write(|other| other.delete_node(a)).unwrap();
    assert!(check_snapshot_isolation(&tx).is_ok());
}

#[test]
fn snapshot_check_rejects_update_of_edge_deleted_after_snapshot() {
    let (db, _, _, e) = seeded();
    let mut tx = db.write_transaction().unwrap();
    tx.update_edge(e, props(1)).unwrap();
    db.write(|other| other.delete_edge(e)).unwrap();
    let reason = serialization_reason(check_snapshot_isolation(&tx).unwrap_err());
    assert_eq!(reason, "Edge was deleted by another transaction");
}

#[test]
fn snapshot_check_rejects_edge_delete_after_concurrent_update() {
    let (db, _, _, e) = seeded();
    let mut tx = db.write_transaction().unwrap();
    tx.delete_edge(e).unwrap();
    db.write(|other| other.update_edge(e, props(2))).unwrap();
    let reason = serialization_reason(check_snapshot_isolation(&tx).unwrap_err());
    assert!(reason.contains("after snapshot"), "{reason}");
}

#[test]
fn snapshot_check_skips_same_tx_creates() {
    let (db, _, _, _) = seeded();
    let mut tx = db.write_transaction().unwrap();
    let n = tx.create_node("T", props(1)).unwrap();
    tx.update_node(n, props(2)).unwrap();
    assert!(check_snapshot_isolation(&tx).is_ok());
}

#[test]
fn snapshot_check_skips_cas_targets() {
    let (db, a, _, _) = seeded();
    let head = db.get_node(a).unwrap().current_version;
    let mut tx = db.write_transaction().unwrap();
    tx.update_node(a, props(1)).unwrap();
    tx.cas_preconditions
        .push(pure_cas(CasTarget::Node(a), head));
    db.write(|other| other.update_node(a, props(2))).unwrap();
    assert!(check_snapshot_isolation(&tx).is_ok());
}

#[test]
fn detect_conflicts_runs_cas_check_first() {
    let (db, a, _, _) = seeded();
    let stale = VersionId::new(9_999).unwrap();
    let mut tx = db.write_transaction().unwrap();
    tx.update_node(a, props(1)).unwrap();
    tx.cas_preconditions
        .push(pure_cas(CasTarget::Node(a), stale));
    db.write(|other| other.update_node(a, props(2))).unwrap();
    assert!(matches!(
        detect_conflicts(&tx),
        Err(Error::Transaction(TransactionError::CasMismatch { .. }))
    ));
}

/// A database with one committed node that has no edges.
fn lone_node() -> (AletheiaDB, NodeId) {
    let db = AletheiaDB::new().unwrap();
    let n = db.create_node("T", props(0)).unwrap();
    (db, n)
}

#[test]
fn snapshot_check_rejects_retract_of_node_deleted_after_snapshot() {
    let (db, n) = lone_node();
    let mut tx = db.write_transaction().unwrap();
    tx.retract_node(n, crate::core::temporal::time::now())
        .unwrap();
    db.write(|other| other.delete_node(n)).unwrap();
    let reason = serialization_reason(check_snapshot_isolation(&tx).unwrap_err());
    assert_eq!(reason, "Node was deleted by another transaction");
}

#[test]
fn snapshot_check_rejects_retract_of_edge_updated_after_snapshot() {
    let (db, _, _, e) = seeded();
    let mut tx = db.write_transaction().unwrap();
    tx.retract_edge(e, crate::core::temporal::time::now())
        .unwrap();
    db.write(|other| other.update_edge(e, props(2))).unwrap();
    let reason = serialization_reason(check_snapshot_isolation(&tx).unwrap_err());
    assert!(reason.contains("after snapshot"), "{reason}");
}

#[test]
fn snapshot_check_does_not_skip_retract_of_cas_target() {
    // The CAS skip covers updates only.
    let (db, n) = lone_node();
    let head = db.get_node(n).unwrap().current_version;
    let mut tx = db.write_transaction().unwrap();
    tx.retract_node(n, crate::core::temporal::time::now())
        .unwrap();
    tx.cas_preconditions
        .push(pure_cas(CasTarget::Node(n), head));
    db.write(|other| other.update_node(n, props(2))).unwrap();
    let reason = serialization_reason(check_snapshot_isolation(&tx).unwrap_err());
    assert!(reason.contains("after snapshot"), "{reason}");
}

#[test]
fn snapshot_check_does_not_skip_delete_of_cas_target() {
    let (db, n) = lone_node();
    let head = db.get_node(n).unwrap().current_version;
    let mut tx = db.write_transaction().unwrap();
    tx.delete_node(n).unwrap();
    tx.cas_preconditions
        .push(pure_cas(CasTarget::Node(n), head));
    db.write(|other| other.update_node(n, props(2))).unwrap();
    let reason = serialization_reason(check_snapshot_isolation(&tx).unwrap_err());
    assert!(reason.contains("after snapshot"), "{reason}");
}

#[test]
fn snapshot_check_accepts_create_then_delete_in_one_tx() {
    let (db, _) = lone_node();
    let mut tx = db.write_transaction().unwrap();
    let n = tx.create_node("T", props(1)).unwrap();
    tx.delete_node(n).unwrap();
    assert!(check_snapshot_isolation(&tx).is_ok());
}

#[test]
fn snapshot_check_names_the_entity_in_the_error() {
    let (db, _, _, e) = seeded();
    let mut tx = db.write_transaction().unwrap();
    tx.update_edge(e, props(1)).unwrap();
    db.write(|other| other.update_edge(e, props(2))).unwrap();
    match check_snapshot_isolation(&tx).unwrap_err() {
        Error::Transaction(TransactionError::SerializationFailure { entity, .. }) => {
            assert_eq!(entity, format!("{e:?}"));
        }
        other => panic!("expected SerializationFailure, got {other:?}"),
    }
}
