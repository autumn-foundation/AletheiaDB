use super::*;

#[test]
fn test_enable_temporal_vector_index_missing_config() {
    let db = AletheiaDB::new().unwrap();
    // Don't enable vector index first
    // Provide config without HNSW config
    let config = TemporalVectorConfig::default();

    let result = db.enable_temporal_vector_index("embedding", config);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(format!("{}", err).contains("HNSW configuration is required"));
}

// --- Issue #383: per-entity snapshot policy wrappers, end-to-end through AletheiaDB ---
//
// These exercise the public `AletheiaDB` surface end-to-end (set/get/clear/
// default, node + edge) through the historical `RwLock`. The *behavioral*
// proof that the policy gates the pre-anchor snapshot hook per entity lives
// in `src/storage/historical/tests.rs` (recording-hook tests), where the
// anchor-hook trigger is observed directly and in isolation from the
// orthogonal transaction-strategy snapshot path.

use crate::core::id::EdgeId;
use crate::storage::historical::SnapshotPolicy;

/// The default resolved policy is `Snapshot` for both nodes and edges,
/// preserving pre-#383 behavior when nothing is configured.
#[test]
fn test_snapshot_policy_wrappers_default_is_snapshot() {
    let db = AletheiaDB::new().unwrap();
    assert_eq!(
        db.node_vector_snapshot_policy(NodeId::new(1).unwrap()),
        SnapshotPolicy::Snapshot
    );
    assert_eq!(
        db.edge_vector_snapshot_policy(EdgeId::new(1).unwrap()),
        SnapshotPolicy::Snapshot
    );
}

/// Setting, reading back, and clearing a per-node override round-trips
/// through the historical `RwLock`.
#[test]
fn test_snapshot_policy_wrappers_node_set_get_clear() {
    let db = AletheiaDB::new().unwrap();
    let node = NodeId::new(7).unwrap();

    db.set_node_vector_snapshot_policy(node, SnapshotPolicy::Skip);
    assert_eq!(db.node_vector_snapshot_policy(node), SnapshotPolicy::Skip);

    assert_eq!(
        db.clear_node_vector_snapshot_policy(node),
        Some(SnapshotPolicy::Skip)
    );
    assert_eq!(
        db.node_vector_snapshot_policy(node),
        SnapshotPolicy::Snapshot,
        "cleared override reverts to default"
    );
}

/// The default-node policy setter creates an opt-in model; edges are a
/// separate registry and remain at their own default.
#[test]
fn test_snapshot_policy_wrappers_default_opt_in_node_edge_independent() {
    let db = AletheiaDB::new().unwrap();

    db.set_default_node_vector_snapshot_policy(SnapshotPolicy::Skip);
    // Every unset node now resolves to Skip...
    assert_eq!(
        db.node_vector_snapshot_policy(NodeId::new(99).unwrap()),
        SnapshotPolicy::Skip
    );
    // ...but a specific node can be opted back in.
    db.set_node_vector_snapshot_policy(NodeId::new(1).unwrap(), SnapshotPolicy::Snapshot);
    assert_eq!(
        db.node_vector_snapshot_policy(NodeId::new(1).unwrap()),
        SnapshotPolicy::Snapshot
    );

    // Edges are an independent registry — unaffected by the node default.
    assert_eq!(
        db.edge_vector_snapshot_policy(EdgeId::new(1).unwrap()),
        SnapshotPolicy::Snapshot
    );
    db.set_default_edge_vector_snapshot_policy(SnapshotPolicy::Skip);
    db.set_edge_vector_snapshot_policy(EdgeId::new(2).unwrap(), SnapshotPolicy::Snapshot);
    assert_eq!(
        db.edge_vector_snapshot_policy(EdgeId::new(1).unwrap()),
        SnapshotPolicy::Skip
    );
    assert_eq!(
        db.edge_vector_snapshot_policy(EdgeId::new(2).unwrap()),
        SnapshotPolicy::Snapshot
    );
}
