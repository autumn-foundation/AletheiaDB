use super::*;
use crate::storage::sharding::config::{ShardConfig, ShardDefinition};
use crate::storage::sharding::network::MockShardClient;

fn make_shard_id(id: u16) -> ShardId {
    ShardId::new(id).unwrap()
}

fn test_config() -> ShardConfig {
    ShardConfig::new(vec![
        ShardDefinition::new(0, "shard0:9000", vec!["Person", "User", "Account"]),
        ShardDefinition::new(1, "shard1:9000", vec!["Place", "Location", "Address"]),
        ShardDefinition::new(2, "shard2:9000", vec!["Event", "Transaction", "Activity"]),
    ])
}

fn test_router() -> ShardRouter {
    ShardRouter::new(test_config())
}

// ==================== ExecutorError Tests ====================

#[test]
fn test_executor_error_display() {
    let err = ExecutorError::NoShardsAvailable;
    assert!(format!("{}", err).contains("No shards"));

    let err = ExecutorError::InvalidQuery("bad".into());
    assert!(format!("{}", err).contains("Invalid"));

    let err = ExecutorError::AllShardsFailed {
        query_id: 1,
        failures: vec![],
    };
    assert!(format!("{}", err).contains("failed on all"));
}

// ==================== DistributedQuery Tests ====================

#[test]
fn test_distributed_query_creation() {
    let query = DistributedQuery::new(1, vec![1, 2, 3]);
    assert_eq!(query.id, 1);
    assert_eq!(query.data, vec![1, 2, 3]);
    assert!(query.target_shards.is_none());
}

#[test]
fn test_distributed_query_builders() {
    let query = DistributedQuery::new(1, vec![])
        .with_shards(vec![make_shard_id(0), make_shard_id(1)])
        .with_timeout(Duration::from_secs(10))
        .with_aggregation(AggregationStrategy::Sum);

    assert_eq!(query.target_shards.unwrap().len(), 2);
    assert_eq!(query.timeout.unwrap(), Duration::from_secs(10));
    assert_eq!(query.aggregation, AggregationStrategy::Sum);
}

// ==================== QueryResult Tests ====================

#[test]
fn test_query_result_complete() {
    let result = QueryResult {
        query_id: 1,
        data: vec![],
        shard_results: vec![],
        total_time: Duration::from_millis(100),
        shards_queried: 3,
        shards_succeeded: 3,
        total_results: 10,
    };

    assert!(result.is_complete());
    assert!((result.success_rate() - 1.0).abs() < 0.001);
}

#[test]
fn test_query_result_partial() {
    let result = QueryResult {
        query_id: 1,
        data: vec![],
        shard_results: vec![],
        total_time: Duration::from_millis(100),
        shards_queried: 3,
        shards_succeeded: 2,
        total_results: 5,
    };

    assert!(!result.is_complete());
    assert!((result.success_rate() - 0.666).abs() < 0.01);
}

// ==================== QueryExecutor Tests ====================

#[test]
fn test_executor_creation() {
    let executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    assert_eq!(executor.stats().registered_clients, 0);
    assert_eq!(executor.stats().queries_executed, 0);
}

#[test]
fn test_executor_register_client() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let client = Arc::new(MockShardClient::new(make_shard_id(0)));
    executor.register_client(make_shard_id(0), client);

    assert_eq!(executor.stats().registered_clients, 1);
}

#[test]
fn test_executor_unregister_client() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let client = Arc::new(MockShardClient::new(make_shard_id(0)));
    executor.register_client(make_shard_id(0), client);
    executor.unregister_client(make_shard_id(0));

    assert_eq!(executor.stats().registered_clients, 0);
}

#[test]
fn test_executor_no_shards() {
    let executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let query = DistributedQuery::new(1, vec![]);
    let result = executor.execute(query);

    assert!(matches!(result, Err(ExecutorError::NoShardsAvailable)));
}

#[test]
fn test_executor_single_shard_success() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let client = Arc::new(MockShardClient::new(make_shard_id(0)));
    executor.register_client(make_shard_id(0), client);

    let query = DistributedQuery::new(1, vec![1, 2, 3]).with_shards(vec![make_shard_id(0)]);

    let result = executor.execute(query).unwrap();
    assert_eq!(result.shards_queried, 1);
    assert_eq!(result.shards_succeeded, 1);
    assert!(result.is_complete());
}

#[test]
fn test_executor_multiple_shards_success() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    for i in 0..3 {
        let client = Arc::new(MockShardClient::new(make_shard_id(i)));
        executor.register_client(make_shard_id(i), client);
    }

    let query = DistributedQuery::new(1, vec![]).with_shards(vec![
        make_shard_id(0),
        make_shard_id(1),
        make_shard_id(2),
    ]);

    let result = executor.execute(query).unwrap();
    assert_eq!(result.shards_queried, 3);
    assert_eq!(result.shards_succeeded, 3);
}

#[test]
fn test_executor_partial_failure() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let client0 = Arc::new(MockShardClient::new(make_shard_id(0)));
    let client1 = Arc::new(MockShardClient::new(make_shard_id(1)));
    client1.set_healthy(false);

    executor.register_client(make_shard_id(0), client0);
    executor.register_client(make_shard_id(1), client1);

    let query =
        DistributedQuery::new(1, vec![]).with_shards(vec![make_shard_id(0), make_shard_id(1)]);

    let result = executor.execute(query);
    assert!(matches!(result, Err(ExecutorError::PartialFailure { .. })));
}

#[test]
fn test_executor_partial_allowed() {
    let config = ExecutorConfig {
        allow_partial_results: true,
        ..Default::default()
    };
    let mut executor: QueryExecutor<MockShardClient> = QueryExecutor::new(config, test_router());

    let client0 = Arc::new(MockShardClient::new(make_shard_id(0)));
    let client1 = Arc::new(MockShardClient::new(make_shard_id(1)));
    client1.set_healthy(false);

    executor.register_client(make_shard_id(0), client0);
    executor.register_client(make_shard_id(1), client1);

    let query =
        DistributedQuery::new(1, vec![]).with_shards(vec![make_shard_id(0), make_shard_id(1)]);

    let result = executor.execute(query).unwrap();
    assert_eq!(result.shards_queried, 2);
    assert_eq!(result.shards_succeeded, 1);
}

#[test]
fn test_executor_all_failed() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let client0 = Arc::new(MockShardClient::new(make_shard_id(0)));
    client0.set_healthy(false);

    executor.register_client(make_shard_id(0), client0);

    let query = DistributedQuery::new(1, vec![]).with_shards(vec![make_shard_id(0)]);

    let result = executor.execute(query);
    assert!(matches!(result, Err(ExecutorError::AllShardsFailed { .. })));
}

// ==================== Aggregation Tests ====================

#[test]
fn test_aggregation_concat() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let client0 = Arc::new(MockShardClient::new(make_shard_id(0)));
    let client1 = Arc::new(MockShardClient::new(make_shard_id(1)));

    executor.register_client(make_shard_id(0), client0);
    executor.register_client(make_shard_id(1), client1);

    let query = DistributedQuery::new(1, vec![])
        .with_shards(vec![make_shard_id(0), make_shard_id(1)])
        .with_aggregation(AggregationStrategy::Concat);

    let result = executor.execute(query).unwrap();
    assert!(result.is_complete());
}

#[test]
fn test_aggregation_merge_nodes() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let client0 = Arc::new(MockShardClient::new(make_shard_id(0)));
    // Simulate client0 returning some data
    client0.set_query_response(vec![1, 2, 3]);

    let client1 = Arc::new(MockShardClient::new(make_shard_id(1)));
    // Simulate client1 returning a larger vector, so the merge node logic actually matches it
    client1.set_query_response(vec![1, 2, 3, 4, 5]);

    executor.register_client(make_shard_id(0), client0);
    executor.register_client(make_shard_id(1), client1);

    let query = DistributedQuery::new(1, vec![])
        .with_shards(vec![make_shard_id(0), make_shard_id(1)])
        .with_aggregation(AggregationStrategy::MergeNodes);

    let result = executor.execute(query).unwrap();
    assert!(result.is_complete());
    // Aggregation should select the largest result
    assert_eq!(result.data, vec![1, 2, 3, 4, 5]);
}

#[test]
fn test_aggregation_count() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let client = Arc::new(MockShardClient::new(make_shard_id(0)));
    executor.register_client(make_shard_id(0), client);

    let query = DistributedQuery::new(1, vec![])
        .with_shards(vec![make_shard_id(0)])
        .with_aggregation(AggregationStrategy::Count);

    let result = executor.execute(query).unwrap();
    assert_eq!(result.data.len(), 8); // u64
}

#[test]
fn test_aggregation_by_shard() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let client0 = Arc::new(MockShardClient::new(make_shard_id(0)));
    let client1 = Arc::new(MockShardClient::new(make_shard_id(1)));

    executor.register_client(make_shard_id(0), client0);
    executor.register_client(make_shard_id(1), client1);

    let query = DistributedQuery::new(1, vec![])
        .with_shards(vec![make_shard_id(0), make_shard_id(1)])
        .with_aggregation(AggregationStrategy::ByShard);

    let result = executor.execute(query).unwrap();

    // Verify structure: [count: u32] ([shard_id: u16] [len: u32] [data...])*
    let mut offset = 0;

    // Count
    let shard_count = u32::from_le_bytes([
        result.data[offset],
        result.data[offset + 1],
        result.data[offset + 2],
        result.data[offset + 3],
    ]);
    offset += 4;
    assert_eq!(shard_count, 2);

    // Result 1
    let shard_id_1 = u16::from_le_bytes([result.data[offset], result.data[offset + 1]]);
    offset += 2;
    // MockClient returns empty vec by default for query
    let len_1 = u32::from_le_bytes([
        result.data[offset],
        result.data[offset + 1],
        result.data[offset + 2],
        result.data[offset + 3],
    ]);
    offset += 4;
    assert_eq!(len_1, 0);

    // Result 2
    let shard_id_2 = u16::from_le_bytes([result.data[offset], result.data[offset + 1]]);
    offset += 2;
    let len_2 = u32::from_le_bytes([
        result.data[offset],
        result.data[offset + 1],
        result.data[offset + 2],
        result.data[offset + 3],
    ]);
    // offset += 4; // Not needed for further checks
    assert_eq!(len_2, 0);

    // Check IDs are valid (0 and 1, order depends on iteration)
    assert!(shard_id_1 == 0 || shard_id_1 == 1);
    assert!(shard_id_2 == 0 || shard_id_2 == 1);
    assert_ne!(shard_id_1, shard_id_2);
}

// ==================== Serialization Tests ====================

#[test]
fn test_serialize_traversal_plan() {
    use crate::storage::sharding::router::{TraversalPlan, TraversalStep};
    use std::collections::HashSet;

    let executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let mut plan = TraversalPlan {
        start_shard: make_shard_id(0),
        involved_shards: HashSet::new(),
        steps: vec![],
        is_distributed: false,
        estimated_cost: 0.0,
    };

    plan.involved_shards.insert(make_shard_id(0));
    plan.involved_shards.insert(make_shard_id(1));

    plan.steps.push(TraversalStep {
        shard_id: make_shard_id(0),
        edge_labels: vec!["KNOWS".to_string(), "FRIEND".to_string()],
        may_cross_shard: true,
    });

    plan.steps.push(TraversalStep {
        shard_id: make_shard_id(1),
        edge_labels: vec!["WORKS_AT".to_string()],
        may_cross_shard: false,
    });

    let serialized = executor.serialize_traversal_plan(&plan);

    // Expected length calculation
    // 4 bytes for number of steps
    // Step 1: 2 (shard_id) + 4 (num labels) + (4 + 5) (KNOWS) + (4 + 6) (FRIEND) + 1 (cross shard) = 26 bytes
    // Step 2: 2 (shard_id) + 4 (num labels) + (4 + 8) (WORKS_AT) + 1 (cross shard) = 19 bytes
    // Total = 4 + 26 + 19 = 49 bytes
    assert_eq!(serialized.len(), 49);

    let mut offset = 0;

    // Num steps
    let num_steps = u32::from_le_bytes([
        serialized[offset],
        serialized[offset + 1],
        serialized[offset + 2],
        serialized[offset + 3],
    ]);
    assert_eq!(num_steps, 2);
    offset += 4;

    // Step 1
    let shard_1 = u16::from_le_bytes([serialized[offset], serialized[offset + 1]]);
    assert_eq!(shard_1, 0);
    offset += 2;

    let num_labels_1 = u32::from_le_bytes([
        serialized[offset],
        serialized[offset + 1],
        serialized[offset + 2],
        serialized[offset + 3],
    ]);
    assert_eq!(num_labels_1, 2);
    offset += 4;

    // Label 1
    let label_1_len = u32::from_le_bytes([
        serialized[offset],
        serialized[offset + 1],
        serialized[offset + 2],
        serialized[offset + 3],
    ]);
    assert_eq!(label_1_len, 5);
    offset += 4;

    let label_1 = std::str::from_utf8(&serialized[offset..offset + 5]).unwrap();
    assert_eq!(label_1, "KNOWS");

    // Skip rest of checks, ensuring the capacity matches actual output is the main goal
    assert_eq!(serialized.capacity(), serialized.len());
}

// ==================== ExecutorStats Tests ====================

#[test]
fn test_executor_stats() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let client = Arc::new(MockShardClient::new(make_shard_id(0)));
    executor.register_client(make_shard_id(0), client);

    // Execute a successful query
    let query = DistributedQuery::new(1, vec![]).with_shards(vec![make_shard_id(0)]);
    let _ = executor.execute(query);

    let stats = executor.stats();
    assert_eq!(stats.queries_executed, 1);
    assert_eq!(stats.queries_failed, 0);
    assert!((stats.success_rate() - 1.0).abs() < 0.001);
}

#[test]
fn test_executor_stats_with_failures() {
    let mut executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let client = Arc::new(MockShardClient::new(make_shard_id(0)));
    client.set_healthy(false);
    executor.register_client(make_shard_id(0), client);

    // Execute a failing query
    let query = DistributedQuery::new(1, vec![]).with_shards(vec![make_shard_id(0)]);
    let _ = executor.execute(query);

    let stats = executor.stats();
    assert_eq!(stats.queries_failed, 1);
}

#[test]
fn test_query_id_generation() {
    let executor: QueryExecutor<MockShardClient> =
        QueryExecutor::new(ExecutorConfig::default(), test_router());

    let id1 = executor.next_query_id();
    let id2 = executor.next_query_id();
    let id3 = executor.next_query_id();

    assert_eq!(id1, 1);
    assert_eq!(id2, 2);
    assert_eq!(id3, 3);
}

#[test]
fn test_execute_traversal() {
    // 🛡️ Sentry test: This tests that `execute_traversal` correctly populates `target_shards`
    // from the `TraversalPlan::involved_shards`. Previously, this would crash with `NoShardsAvailable`
    // because it erroneously read from `plan.steps` which is intentionally empty for multi-shard plans.
    let router = test_router();
    let config = ExecutorConfig::default();
    let mut executor = QueryExecutor::new(config, router);

    let shard0 = make_shard_id(0);
    let shard1 = make_shard_id(1);

    executor.register_client(shard0, Arc::new(MockShardClient::new(shard0)));
    executor.register_client(shard1, Arc::new(MockShardClient::new(shard1)));

    let start_node = NodeId::new(42).unwrap();
    // Person maps to shard0. Place maps to shard1. Company is not in test_config, so it won't map to anything and route_node probably hashes it or falls back?
    // Let's use "Place" to ensure we hit shard1 as well.
    let result = executor
        .execute_traversal(start_node, "Person", &["Place"])
        .unwrap();

    assert_eq!(result.shards_queried, 2);
}
