use super::*;
use crate::storage::sharding::network::{MockShardClient, NodeData};
use crate::storage::sharding::rebalance::{MigrationPlan, MigrationReason};

fn make_shard_id(id: u16) -> ShardId {
    ShardId::new(id).unwrap()
}

fn make_mock_plan() -> MigrationPlan {
    MigrationPlan::new(
        1,
        make_shard_id(0),
        make_shard_id(1),
        vec!["Person".to_string()],
        100,
        200,
        MigrationReason::Imbalance,
    )
}

// ==================== MigrationError Tests ====================

#[test]
fn test_migration_error_display() {
    let err = MigrationError::ChecksumMismatch {
        batch_number: 1,
        expected: 100,
        actual: 200,
    };
    assert!(format!("{}", err).contains("Checksum"));

    let err = MigrationError::Cancelled(42);
    assert!(format!("{}", err).contains("cancelled"));

    let err = MigrationError::SourceUnavailable(make_shard_id(0));
    assert!(format!("{}", err).contains("Source"));
}

#[test]
fn test_migration_error_from_network() {
    let net_err = NetworkError::ShardUnavailable(make_shard_id(0));
    let mig_err: MigrationError = net_err.into();
    assert!(matches!(mig_err, MigrationError::NetworkError(_)));
}

// ==================== MigrationConfig Tests ====================

#[test]
fn test_migration_config_default() {
    let config = MigrationConfig::default();
    assert_eq!(config.batch_size, 1000);
    assert_eq!(config.batch_retries, 3);
    assert!(config.verification_sample_rate > 0.0);
}

// ==================== DualWriteRouter Tests ====================

#[test]
fn test_dual_write_router_creation() {
    let router = DualWriteRouter::new();
    assert_eq!(router.active_migration_count(), 0);
}

#[test]
fn test_dual_write_router_register() {
    let router = DualWriteRouter::new();

    router.register_migration(&["Person".to_string()], make_shard_id(0), make_shard_id(1));

    assert!(router.is_label_migrating("Person"));
    assert!(!router.is_label_migrating("Place"));
    assert_eq!(router.active_migration_count(), 1);
}

#[test]
fn test_dual_write_router_unregister() {
    let router = DualWriteRouter::new();

    router.register_migration(&["Person".to_string()], make_shard_id(0), make_shard_id(1));
    router.unregister_migration(&["Person".to_string()]);

    assert!(!router.is_label_migrating("Person"));
    assert_eq!(router.active_migration_count(), 0);
}

#[test]
fn test_dual_write_router_route() {
    let router = DualWriteRouter::new();

    // Before migration, route to primary only
    let targets = router.route_write("Person", make_shard_id(0));
    assert_eq!(targets, vec![make_shard_id(0)]);

    // During migration, route to both
    router.register_migration(&["Person".to_string()], make_shard_id(0), make_shard_id(1));
    let targets = router.route_write("Person", make_shard_id(0));
    assert_eq!(targets.len(), 2);
    assert!(targets.contains(&make_shard_id(0)));
    assert!(targets.contains(&make_shard_id(1)));
}

#[test]
fn test_dual_write_router_node_tracking() {
    let router = DualWriteRouter::new();

    let node_id = NodeId::new(1).unwrap();
    assert!(!router.is_node_migrating(node_id));

    router.register_nodes(&[node_id]);
    assert!(router.is_node_migrating(node_id));

    router.unregister_nodes(&[node_id]);
    assert!(!router.is_node_migrating(node_id));
}

// ==================== MigrationExecutor Tests ====================

#[test]
fn test_executor_creation() {
    let router = Arc::new(DualWriteRouter::new());
    let executor: MigrationExecutor<MockShardClient> =
        MigrationExecutor::new(MigrationConfig::default(), router);

    let stats = executor.stats();
    assert_eq!(stats.batches_transferred, 0);
    assert_eq!(stats.active_migrations, 0);
}

#[test]
fn test_executor_register_client() {
    let router = Arc::new(DualWriteRouter::new());
    let mut executor: MigrationExecutor<MockShardClient> =
        MigrationExecutor::new(MigrationConfig::default(), router);

    let client = Arc::new(MockShardClient::new(make_shard_id(0)));
    executor.register_client(make_shard_id(0), client);
}

#[test]
fn test_executor_source_unavailable() {
    let router = Arc::new(DualWriteRouter::new());
    let executor: MigrationExecutor<MockShardClient> =
        MigrationExecutor::new(MigrationConfig::default(), router);

    let mut plan = make_mock_plan();
    let result = executor.execute(&mut plan);

    assert!(matches!(result, Err(MigrationError::SourceUnavailable(_))));
}

#[test]
fn test_executor_target_unavailable() {
    let router = Arc::new(DualWriteRouter::new());
    let mut executor: MigrationExecutor<MockShardClient> =
        MigrationExecutor::new(MigrationConfig::default(), router);

    // Only register source
    let source_client = Arc::new(MockShardClient::new(make_shard_id(0)));
    executor.register_client(make_shard_id(0), source_client);

    let mut plan = make_mock_plan();
    let result = executor.execute(&mut plan);

    assert!(matches!(result, Err(MigrationError::TargetUnavailable(_))));
}

#[test]
fn test_executor_successful_migration() {
    let router = Arc::new(DualWriteRouter::new());
    let mut executor: MigrationExecutor<MockShardClient> =
        MigrationExecutor::new(MigrationConfig::default(), router.clone());

    let source_client = Arc::new(MockShardClient::new(make_shard_id(0)));
    let target_client = Arc::new(MockShardClient::new(make_shard_id(1)));

    // Set up target to have some data after migration
    let mut target_state = crate::storage::sharding::types::ShardState::new(make_shard_id(1));
    target_state.node_count = 100;
    target_client.set_state(target_state);

    executor.register_client(make_shard_id(0), source_client);
    executor.register_client(make_shard_id(1), target_client);

    let mut plan = make_mock_plan();
    let result = executor.execute(&mut plan);

    assert!(result.is_ok());
    assert_eq!(plan.state, MigrationState::Completed);
}

#[test]
fn test_executor_cancel() {
    let router = Arc::new(DualWriteRouter::new());
    let executor: MigrationExecutor<MockShardClient> =
        MigrationExecutor::new(MigrationConfig::default(), router);

    // Can't cancel non-existent migration
    assert!(!executor.cancel(999));
}

// ==================== MigrationStats Tests ====================

#[test]
fn test_migration_stats() {
    let stats = MigrationStats {
        migration_id: 1,
        total_time: Duration::from_secs(10),
        batches_transferred: 100,
        nodes_transferred: 10000,
        edges_transferred: 50000,
        bytes_transferred: 1024 * 1024,
        verification_passed: true,
    };

    assert_eq!(stats.migration_id, 1);
    assert!(stats.verification_passed);
}

// ==================== Helper Function Tests ====================

#[test]
fn test_estimate_batch_size() {
    let batch = MigrationBatch {
        migration_id: 1,
        batch_number: 0,
        is_last: true,
        nodes: vec![NodeData {
            id: NodeId::new(1).unwrap(),
            label: "Person".to_string(),
            properties: vec![0; 100],
            valid_from: 0,
            valid_to: None,
        }],
        edges: vec![],
        checksum: 0,
    };

    let size = estimate_batch_size(&batch);
    assert!(size > 100); // At least the properties size
}

// ==================== RoutingToken Tests ====================

#[test]
fn test_routing_token_generation() {
    let router = DualWriteRouter::new();

    // Token without active migration
    let token = router.generate_routing_token("Person", make_shard_id(0));
    assert_eq!(token.label, "Person");
    assert_eq!(token.primary_shard, make_shard_id(0));
    assert_eq!(token.targets, vec![make_shard_id(0)]);
    assert_eq!(token.migration_version, 0);
}

#[test]
fn test_routing_token_with_migration() {
    let router = DualWriteRouter::new();
    router.register_migration(&["Person".to_string()], make_shard_id(0), make_shard_id(1));

    let token = router.generate_routing_token("Person", make_shard_id(0));
    assert_eq!(token.targets.len(), 2);
    assert!(token.targets.contains(&make_shard_id(0)));
    assert!(token.targets.contains(&make_shard_id(1)));
    assert_eq!(token.migration_version, 1);
}

#[test]
fn test_routing_token_verification() {
    let router = DualWriteRouter::new();

    // Generate token without migration
    let token = router.generate_routing_token("Person", make_shard_id(0));
    assert!(router.verify_routing_token(&token));

    // Add migration - token should still be valid if targets match
    router.register_migration(&["Place".to_string()], make_shard_id(1), make_shard_id(2));
    assert!(router.verify_routing_token(&token)); // Person not affected

    // Add migration for Person - token should be invalid
    router.register_migration(&["Person".to_string()], make_shard_id(0), make_shard_id(1));
    assert!(!router.verify_routing_token(&token)); // Now invalid
}

#[test]
fn test_routing_token_debug() {
    let token = RoutingToken {
        label: "Person".to_string(),
        primary_shard: make_shard_id(0),
        targets: vec![make_shard_id(0)],
        migration_version: 0,
    };

    let debug = format!("{:?}", token);
    assert!(debug.contains("label"));
    assert!(debug.contains("Person"));
}

// ==================== with_route_write Tests ====================

#[test]
fn test_with_route_write_no_migration() {
    let router = DualWriteRouter::new();

    let result = router.with_route_write("Person", make_shard_id(0), |targets| {
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0], make_shard_id(0));
        42
    });

    assert_eq!(result, Some(42));
}

#[test]
fn test_with_route_write_during_migration() {
    let router = DualWriteRouter::new();
    router.register_migration(&["Person".to_string()], make_shard_id(0), make_shard_id(1));

    let result = router.with_route_write("Person", make_shard_id(0), |targets| {
        assert_eq!(targets.len(), 2);
        assert!(targets.contains(&make_shard_id(0)));
        assert!(targets.contains(&make_shard_id(1)));
        "success"
    });

    assert_eq!(result, Some("success"));
}

#[test]
fn test_with_route_write_different_primary() {
    let router = DualWriteRouter::new();
    router.register_migration(&["Person".to_string()], make_shard_id(0), make_shard_id(1));

    // Primary is not the source, should route to primary only
    let result = router.with_route_write("Person", make_shard_id(2), |targets| {
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0], make_shard_id(2));
        true
    });

    assert_eq!(result, Some(true));
}

// ==================== DualWriteRouter Default Tests ====================

#[test]
fn test_dual_write_router_default() {
    let router = DualWriteRouter::default();
    assert_eq!(router.active_migration_count(), 0);
}

// ==================== MigrationConfig Tests ====================

#[test]
fn test_migration_config_debug() {
    let config = MigrationConfig::default();
    let debug = format!("{:?}", config);
    assert!(debug.contains("batch_size"));
    assert!(debug.contains("batch_retries"));
}

// ==================== ExecutorStats Tests ====================

#[test]
fn test_executor_stats_default() {
    let stats = ExecutorStats {
        batches_transferred: 0,
        bytes_transferred: 0,
        active_migrations: 0,
    };

    assert_eq!(stats.batches_transferred, 0);
    assert_eq!(stats.active_migrations, 0);
}

// ==================== Migration Error Tests ====================

#[test]
fn test_migration_error_target_unavailable() {
    let err = MigrationError::TargetUnavailable(make_shard_id(1));
    let msg = format!("{}", err);
    assert!(msg.contains("Target"));
}

#[test]
fn test_migration_error_verification_failed() {
    let err = MigrationError::VerificationFailed {
        migration_id: 42,
        reason: "test reason".to_string(),
    };
    let msg = format!("{}", err);
    assert!(msg.contains("verification failed"));
}

#[test]
fn test_migration_error_batch_rejected() {
    let err = MigrationError::BatchRejected {
        batch_number: 5,
        reason: "network error".to_string(),
    };
    let msg = format!("{}", err);
    assert!(msg.contains("Batch"));
    assert!(msg.contains("5"));
}

#[test]
fn test_migration_error_timeout() {
    let err = MigrationError::Timeout {
        migration_id: 1,
        phase: MigrationState::Copying,
        elapsed: Duration::from_secs(30),
    };
    let msg = format!("{}", err);
    assert!(msg.contains("timed out"));
}

#[test]
fn test_migration_error_invalid_state() {
    let err = MigrationError::InvalidState {
        migration_id: 1,
        expected: MigrationState::DualWrite,
        actual: MigrationState::Completed,
    };
    let msg = format!("{}", err);
    assert!(msg.contains("invalid state"));
}
