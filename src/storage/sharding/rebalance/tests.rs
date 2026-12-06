use super::*;

fn make_shard_state(id: u16, node_count: u64) -> ShardState {
    let mut state = ShardState::new(ShardId::new(id).unwrap());
    state.node_count = node_count;
    state
}

#[test]
fn test_migration_state_display() {
    assert_eq!(format!("{}", MigrationState::Planned), "Planned");
    assert_eq!(format!("{}", MigrationState::DualWrite), "DualWrite");
    assert_eq!(format!("{}", MigrationState::Copying), "Copying");
    assert_eq!(format!("{}", MigrationState::Completed), "Completed");
}

#[test]
fn test_migration_progress() {
    let mut progress = MigrationProgress::new(100, 200);
    assert_eq!(progress.percentage(), 0.0);
    assert!(!progress.is_complete());

    progress.update(50, 100, 1024);
    assert!((progress.percentage() - 50.0).abs() < 0.1);

    progress.update(50, 100, 1024);
    assert!((progress.percentage() - 100.0).abs() < 0.1);
    assert!(progress.is_complete());
}

#[test]
fn test_migration_progress_error_tracking() {
    let mut progress = MigrationProgress::new(100, 100);
    assert_eq!(progress.errors, 0);

    progress.record_error();
    progress.record_error();
    assert_eq!(progress.errors, 2);
}

#[test]
fn test_migration_plan_creation() {
    let plan = MigrationPlan::new(
        1,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec!["Person".to_string()],
        100,
        200,
        MigrationReason::Imbalance,
    );

    assert_eq!(plan.id, 1);
    assert_eq!(plan.source_shard.as_u16(), 0);
    assert_eq!(plan.target_shard.as_u16(), 1);
    assert_eq!(plan.state, MigrationState::Planned);
    assert!(!plan.is_terminal());
    assert!(!plan.is_active());
}

#[test]
fn test_migration_plan_for_nodes() {
    let nodes = vec![
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        NodeId::new(3).unwrap(),
    ];
    let plan = MigrationPlan::for_nodes(
        1,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        nodes.clone(),
        10,
        MigrationReason::Manual,
    );

    assert_eq!(plan.nodes_to_migrate.as_ref().unwrap().len(), 3);
    assert_eq!(plan.progress.total_nodes, 3);
}

#[test]
fn test_migration_plan_state_transitions() {
    let mut plan = MigrationPlan::new(
        1,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec![],
        10,
        20,
        MigrationReason::Imbalance,
    );

    assert_eq!(plan.state, MigrationState::Planned);

    plan.advance_state().unwrap();
    assert_eq!(plan.state, MigrationState::DualWrite);
    assert!(plan.is_active());

    plan.advance_state().unwrap();
    assert_eq!(plan.state, MigrationState::Copying);

    plan.advance_state().unwrap();
    assert_eq!(plan.state, MigrationState::Verifying);

    plan.advance_state().unwrap();
    assert_eq!(plan.state, MigrationState::Cutover);

    plan.advance_state().unwrap();
    assert_eq!(plan.state, MigrationState::Cleanup);

    plan.advance_state().unwrap();
    assert_eq!(plan.state, MigrationState::Completed);
    assert!(plan.is_terminal());

    // Can't advance from terminal state
    assert!(plan.advance_state().is_err());
}

#[test]
fn test_migration_plan_failure() {
    let mut plan = MigrationPlan::new(
        1,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec![],
        10,
        20,
        MigrationReason::Imbalance,
    );

    plan.mark_failed("test failure");
    assert_eq!(plan.state, MigrationState::Failed);
    assert!(plan.is_terminal());
}

#[test]
fn test_migration_plan_cancel() {
    let mut plan = MigrationPlan::new(
        1,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec![],
        10,
        20,
        MigrationReason::Imbalance,
    );

    plan.cancel();
    assert_eq!(plan.state, MigrationState::Cancelled);
    assert!(plan.is_terminal());
}

#[test]
fn test_rebalance_manager_creation() {
    let config = RebalanceConfig::new();
    let manager = RebalanceManager::new(config);

    assert_eq!(manager.active_count(), 0);
    assert_eq!(manager.queued_count(), 0);
    assert!(!manager.has_active_migrations());
}

#[test]
fn test_rebalance_manager_plan_rebalance() {
    let config = RebalanceConfig::new().with_imbalance_threshold(0.3);
    let mut manager = RebalanceManager::new(config);

    let states = vec![make_shard_state(0, 1000), make_shard_state(1, 100)];

    let plans = manager.plan_rebalance(&states).unwrap();
    assert!(!plans.is_empty());

    let plan = &plans[0];
    assert_eq!(plan.source_shard.as_u16(), 0);
    assert_eq!(plan.target_shard.as_u16(), 1);
    assert_eq!(plan.reason, MigrationReason::Imbalance);
}

#[test]
fn test_rebalance_manager_cooldown() {
    let config = RebalanceConfig::new().with_cooldown(Duration::from_secs(3600));
    let mut manager = RebalanceManager::new(config);

    let states = vec![make_shard_state(0, 1000), make_shard_state(1, 100)];

    // First rebalance should succeed
    let _ = manager.plan_rebalance(&states).unwrap();

    // Second should fail due to cooldown
    let result = manager.plan_rebalance(&states);
    assert!(result.is_err());
    if let Err(RebalanceError::CooldownNotElapsed { .. }) = result {
        // Expected
    } else {
        panic!("Expected CooldownNotElapsed error");
    }

    // Reset cooldown and try again
    manager.reset_cooldown();
    let _ = manager.plan_rebalance(&states).unwrap();
}

#[test]
fn test_rebalance_manager_queue_migration() {
    let config = RebalanceConfig::new();
    let mut manager = RebalanceManager::new(config);

    let plan1 = MigrationPlan::new(
        1,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec![],
        100,
        200,
        MigrationReason::Imbalance,
    )
    .with_priority(1);

    let plan2 = MigrationPlan::new(
        2,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec![],
        100,
        200,
        MigrationReason::Manual,
    )
    .with_priority(10);

    manager.queue_migration(plan1);
    manager.queue_migration(plan2);

    assert_eq!(manager.queued_count(), 2);

    // Higher priority should be first
    let queued = manager.queued_migrations();
    assert_eq!(queued[0].priority, 10);
}

#[test]
fn test_rebalance_manager_start_migration() {
    let config = RebalanceConfig::new();
    let mut manager = RebalanceManager::new(config);

    let plan = MigrationPlan::new(
        1,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec![],
        100,
        200,
        MigrationReason::Imbalance,
    );

    manager.queue_migration(plan);
    assert_eq!(manager.queued_count(), 1);

    let id = manager.start_next_migration().unwrap();
    assert_eq!(id, Some(1));
    assert_eq!(manager.queued_count(), 0);
    assert_eq!(manager.active_count(), 1);
    assert!(manager.has_active_migrations());

    let active = manager.get_migration(1).unwrap();
    assert_eq!(active.state, MigrationState::DualWrite);
}

#[test]
fn test_rebalance_manager_max_concurrent() {
    let config = RebalanceConfig::new();
    let mut manager = RebalanceManager::new(config);

    // Queue multiple migrations
    for i in 0..5 {
        let plan = MigrationPlan::new(
            i,
            ShardId::new(0).unwrap(),
            ShardId::new(1).unwrap(),
            vec![],
            100,
            200,
            MigrationReason::Imbalance,
        );
        manager.queue_migration(plan);
    }

    // Start up to max concurrent
    let max = manager.config.max_concurrent_migrations;
    for _ in 0..max {
        manager.start_next_migration().unwrap();
    }

    // Next should fail
    let result = manager.start_next_migration();
    assert!(result.is_err());
}

#[test]
fn test_rebalance_manager_advance_migration() {
    let config = RebalanceConfig::new();
    let mut manager = RebalanceManager::new(config);

    let plan = MigrationPlan::new(
        1,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec![],
        100,
        200,
        MigrationReason::Imbalance,
    );

    manager.queue_migration(plan);
    manager.start_next_migration().unwrap();

    // Advance through all states
    for _ in 0..5 {
        manager.advance_migration(1).unwrap();
    }

    // Should now be completed and in history
    assert_eq!(manager.active_count(), 0);
    assert_eq!(manager.completed_migrations().len(), 1);

    let completed = manager.get_migration(1).unwrap();
    assert_eq!(completed.state, MigrationState::Completed);
}

#[test]
fn test_rebalance_manager_update_progress() {
    let config = RebalanceConfig::new();
    let mut manager = RebalanceManager::new(config);

    let plan = MigrationPlan::new(
        1,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec![],
        100,
        200,
        MigrationReason::Imbalance,
    );

    manager.queue_migration(plan);
    manager.start_next_migration().unwrap();

    manager.update_progress(1, 50, 100, 1024).unwrap();

    let active = manager.get_migration(1).unwrap();
    assert_eq!(active.progress.migrated_nodes, 50);
    assert_eq!(active.progress.migrated_edges, 100);
}

#[test]
fn test_rebalance_manager_fail_migration() {
    let config = RebalanceConfig::new();
    let mut manager = RebalanceManager::new(config);

    let plan = MigrationPlan::new(
        1,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec![],
        100,
        200,
        MigrationReason::Imbalance,
    );

    manager.queue_migration(plan);
    manager.start_next_migration().unwrap();

    manager.fail_migration(1, "test failure").unwrap();

    assert_eq!(manager.active_count(), 0);
    let failed = manager.get_migration(1).unwrap();
    assert_eq!(failed.state, MigrationState::Failed);
}

#[test]
fn test_rebalance_manager_cancel_migration() {
    let config = RebalanceConfig::new();
    let mut manager = RebalanceManager::new(config);

    // Cancel from queue
    let plan = MigrationPlan::new(
        1,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec![],
        100,
        200,
        MigrationReason::Imbalance,
    );
    manager.queue_migration(plan);
    manager.cancel_migration(1).unwrap();
    assert_eq!(manager.queued_count(), 0);

    // Cancel active migration
    let plan = MigrationPlan::new(
        2,
        ShardId::new(0).unwrap(),
        ShardId::new(1).unwrap(),
        vec![],
        100,
        200,
        MigrationReason::Imbalance,
    );
    manager.queue_migration(plan);
    manager.start_next_migration().unwrap();
    manager.cancel_migration(2).unwrap();
    assert_eq!(manager.active_count(), 0);
}

#[test]
fn test_rebalance_error_display() {
    let err = RebalanceError::TooManyConcurrentMigrations { current: 3, max: 2 };
    assert!(format!("{}", err).contains("Too many concurrent"));

    let err = RebalanceError::ShardUnavailable(ShardId::new(1).unwrap());
    assert!(format!("{}", err).contains("unavailable"));

    let err = RebalanceError::Timeout {
        migration_id: 1,
        phase: MigrationState::Copying,
    };
    assert!(format!("{}", err).contains("timed out"));
}

#[test]
fn test_migration_reason_display() {
    assert_eq!(format!("{}", MigrationReason::Imbalance), "Imbalance");
    assert_eq!(format!("{}", MigrationReason::NewShard), "NewShard");
    assert_eq!(format!("{}", MigrationReason::Manual), "Manual");
}

#[test]
fn test_rebalance_manager_debug() {
    let config = RebalanceConfig::new();
    let manager = RebalanceManager::new(config);
    let debug = format!("{:?}", manager);
    assert!(debug.contains("RebalanceManager"));
}
