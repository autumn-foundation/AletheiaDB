use super::*;

#[test]
fn test_shard_id_creation() {
    let id = ShardId::new(42).unwrap();
    assert_eq!(id.as_u16(), 42);
    assert_eq!(id.as_u64(), 42);
}

#[test]
fn test_shard_id_validation() {
    // Valid IDs should be accepted
    assert!(ShardId::new(0).is_ok());
    assert!(ShardId::new(1000).is_ok());
    assert!(ShardId::new(MAX_SHARD_ID).is_ok());

    // MAX_SHARD_ID + 1 should be rejected
    let result = ShardId::new(MAX_SHARD_ID + 1);
    assert!(result.is_err());
    if let Err(StorageError::InvalidId { id_type, .. }) = result {
        assert_eq!(id_type, "shard");
    } else {
        panic!("Expected InvalidId error");
    }
}

#[test]
fn test_shard_id_display() {
    let id = ShardId::new(5).unwrap();
    assert_eq!(format!("{}", id), "Shard(5)");
}

#[test]
fn test_shard_id_try_from_u16() {
    let id: ShardId = 42u16.try_into().unwrap();
    assert_eq!(id.as_u16(), 42);

    // Invalid ID should fail
    let result: Result<ShardId, _> = (MAX_SHARD_ID + 1).try_into();
    assert!(result.is_err());
}

#[test]
fn test_remote_node_ref() {
    let node_id = NodeId::new(100).unwrap();
    let shard_id = ShardId::new(1).unwrap();
    let remote = RemoteNodeRef::new(node_id, shard_id);

    assert_eq!(remote.node_id, node_id);
    assert_eq!(remote.shard_id, shard_id);
    assert_eq!(format!("{}", remote), "Node(100)@Shard(1)");
}

#[test]
fn test_remote_edge_ref() {
    let edge_id = EdgeId::new(50).unwrap();
    let shard0 = ShardId::new(0).unwrap();
    let shard1 = ShardId::new(1).unwrap();

    // Cross-shard edge
    let cross = RemoteEdgeRef::new(edge_id, shard0, shard1);
    assert!(cross.is_cross_shard());
    assert_eq!(format!("{}", cross), "Edge(50)(Shard(0)->Shard(1))");

    // Same-shard edge
    let same = RemoteEdgeRef::new(edge_id, shard0, shard0);
    assert!(!same.is_cross_shard());
    assert_eq!(format!("{}", same), "Edge(50)@Shard(0)");
}

#[test]
fn test_shard_status_display() {
    assert_eq!(format!("{}", ShardStatus::Healthy), "Healthy");
    assert_eq!(format!("{}", ShardStatus::Degraded), "Degraded");
    assert_eq!(format!("{}", ShardStatus::Unavailable), "Unavailable");
    assert_eq!(format!("{}", ShardStatus::Joining), "Joining");
    assert_eq!(format!("{}", ShardStatus::Leaving), "Leaving");
    assert_eq!(format!("{}", ShardStatus::Rebalancing), "Rebalancing");
}

#[test]
fn test_shard_state() {
    let shard_id = ShardId::new(0).unwrap();
    let mut state = ShardState::new(shard_id);

    assert_eq!(state.shard_id, shard_id);
    assert_eq!(state.status, ShardStatus::Healthy);
    assert_eq!(state.node_count, 0);
    assert_eq!(state.edge_count, 0);
    assert_eq!(state.cross_shard_edge_count, 0);

    // Test cross-shard ratio
    assert_eq!(state.cross_shard_ratio(), 0.0);

    state.edge_count = 100;
    state.cross_shard_edge_count = 30;
    assert!((state.cross_shard_ratio() - 0.3).abs() < 0.001);
}

#[test]
fn test_shard_metrics() {
    let metrics = ShardMetrics::new();

    // Record queries
    metrics.record_query(false);
    metrics.record_query(true);
    metrics.record_query(false);

    assert_eq!(metrics.queries_total.load(Ordering::Relaxed), 3);
    assert_eq!(metrics.cross_shard_queries.load(Ordering::Relaxed), 1);
    assert!((metrics.cross_shard_query_ratio() - 0.333).abs() < 0.01);

    // Record writes
    metrics.record_write(false);
    metrics.record_write(true);

    assert_eq!(metrics.writes_total.load(Ordering::Relaxed), 2);
    assert_eq!(metrics.distributed_writes.load(Ordering::Relaxed), 1);
    assert!((metrics.distributed_write_ratio() - 0.5).abs() < 0.001);

    // Record latency
    metrics.record_latency(100);
    metrics.record_latency(200);
    metrics.record_latency(300);

    assert!((metrics.average_latency_us() - 200.0).abs() < 0.001);
}

#[test]
fn test_shard_metrics_default_ratios() {
    let metrics = ShardMetrics::new();

    // With no data, ratios should be 0
    assert_eq!(metrics.cross_shard_query_ratio(), 0.0);
    assert_eq!(metrics.distributed_write_ratio(), 0.0);
    assert_eq!(metrics.average_latency_us(), 0.0);
}
