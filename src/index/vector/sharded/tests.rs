use super::*;
use crate::index::vector::OrderedFloat;

// ============================================================
// Configuration Tests
// ============================================================

#[test]
fn test_sharded_config_defaults() {
    let config = ShardedVectorConfig::default();
    assert_eq!(config.num_shards, DEFAULT_NUM_SHARDS);
    assert_eq!(config.strategy, ShardingStrategy::HashBased);
}

#[test]
fn test_sharded_config_builder() {
    let hnsw_config = HnswConfig::new(128, DistanceMetric::Cosine);
    let config = ShardedVectorConfig::new(8)
        .with_strategy(ShardingStrategy::RangeBased)
        .with_hnsw_config(hnsw_config)
        .with_rebalance_config(RebalanceConfig::new().with_imbalance_threshold(1.5));

    assert_eq!(config.num_shards, 8);
    assert_eq!(config.strategy, ShardingStrategy::RangeBased);
    assert_eq!(config.hnsw_config.dimensions, 128);
    assert!((config.rebalance_config.imbalance_threshold - 1.5).abs() < 0.001);
}

#[test]
fn test_sharded_config_clamps_num_shards() {
    let config = ShardedVectorConfig::new(0);
    assert_eq!(config.num_shards, 1);
}

#[test]
fn test_rebalance_config_defaults() {
    let config = RebalanceConfig::default();
    assert!((config.imbalance_threshold - 2.0).abs() < 0.001);
    assert_eq!(config.batch_size, 1000);
}

#[test]
fn test_rebalance_config_clamps_threshold() {
    let config = RebalanceConfig::new().with_imbalance_threshold(0.5);
    assert!((config.imbalance_threshold - 1.0).abs() < 0.001);
}

// ============================================================
// Creation Tests
// ============================================================

#[test]
fn test_create_sharded_index() -> Result<()> {
    let config =
        ShardedVectorConfig::new(4).with_hnsw_config(HnswConfig::new(128, DistanceMetric::Cosine));
    let index = ShardedVectorIndex::new(config)?;

    assert_eq!(index.num_shards(), 4);
    assert_eq!(index.dimensions(), 128);
    assert_eq!(index.distance_metric(), DistanceMetric::Cosine);
    assert_eq!(index.len(), 0);
    assert!(index.is_empty());

    Ok(())
}

#[test]
fn test_create_with_defaults() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(256, DistanceMetric::Euclidean, 2)?;

    assert_eq!(index.num_shards(), 2);
    assert_eq!(index.dimensions(), 256);
    assert_eq!(index.distance_metric(), DistanceMetric::Euclidean);

    Ok(())
}

#[test]
fn test_create_fails_with_zero_dimensions() {
    let config =
        ShardedVectorConfig::new(4).with_hnsw_config(HnswConfig::new(0, DistanceMetric::Cosine));
    let result = ShardedVectorIndex::new(config);

    assert!(result.is_err());
}

// ============================================================
// Add/Remove Tests
// ============================================================

#[test]
fn test_add_single_vector() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    let node = NodeId::new(1).unwrap();
    let vector = vec![1.0, 0.0, 0.0, 0.0];
    index.add(node, &vector)?;

    assert_eq!(index.len(), 1);
    assert!(!index.is_empty());

    Ok(())
}

#[test]
fn test_add_multiple_vectors() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    for i in 1..=100 {
        let node = NodeId::new(i).unwrap();
        let vector = vec![i as f32, 0.0, 0.0, 0.0];
        index.add(node, &vector)?;
    }

    assert_eq!(index.len(), 100);

    Ok(())
}

#[test]
fn test_add_dimension_mismatch() {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4).unwrap();

    let node = NodeId::new(1).unwrap();
    let wrong_dim_vector = vec![1.0, 0.0]; // Only 2 dimensions, expected 4

    let result = index.add(node, &wrong_dim_vector);
    assert!(result.is_err());
}

#[test]
fn test_add_with_nan() {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4).unwrap();

    let node = NodeId::new(1).unwrap();
    let nan_vector = vec![1.0, f32::NAN, 0.0, 0.0];

    let result = index.add(node, &nan_vector);
    assert!(result.is_err());
}

#[test]
fn test_remove_vector() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    let node = NodeId::new(1).unwrap();
    let vector = vec![1.0, 0.0, 0.0, 0.0];

    index.add(node, &vector)?;
    assert_eq!(index.len(), 1);

    index.remove(node)?;
    assert_eq!(index.len(), 0);

    Ok(())
}

#[test]
fn test_remove_nonexistent() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    let node = NodeId::new(1).unwrap();
    // Remove should be a no-op for nonexistent nodes
    index.remove(node)?;

    assert_eq!(index.len(), 0);

    Ok(())
}

// ============================================================
// Batch Operation Tests
// ============================================================

#[test]
fn test_add_batch() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    let items: Vec<(NodeId, Vec<f32>)> = (1..=10)
        .map(|i| (NodeId::new(i).unwrap(), vec![i as f32, 0.0, 0.0, 0.0]))
        .collect();

    index.add_batch(&items)?;

    assert_eq!(index.len(), 10);

    Ok(())
}

#[test]
fn test_remove_batch() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    // Add vectors
    for i in 1..=10 {
        let node = NodeId::new(i).unwrap();
        index.add(node, &[i as f32, 0.0, 0.0, 0.0])?;
    }
    assert_eq!(index.len(), 10);

    // Remove half
    let ids_to_remove: Vec<NodeId> = (1..=5).map(|i| NodeId::new(i).unwrap()).collect();
    index.remove_batch(&ids_to_remove)?;

    assert_eq!(index.len(), 5);

    Ok(())
}

// ============================================================
// Search Tests
// ============================================================

#[test]
fn test_search_empty_index() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    let query = vec![1.0, 0.0, 0.0, 0.0];
    let results = index.search(&query, 10)?;

    assert!(results.is_empty());

    Ok(())
}

#[test]
fn test_search_basic() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    let node1 = NodeId::new(1).unwrap();
    let node2 = NodeId::new(2).unwrap();
    let node3 = NodeId::new(3).unwrap();

    index.add(node1, &[1.0, 0.0, 0.0, 0.0])?;
    index.add(node2, &[0.9, 0.1, 0.0, 0.0])?;
    index.add(node3, &[0.0, 1.0, 0.0, 0.0])?;

    let query = vec![1.0, 0.0, 0.0, 0.0];
    let results = index.search(&query, 3)?;

    assert_eq!(results.len(), 3);
    // node1 should be most similar (identical to query)
    assert_eq!(results[0].0, node1);
    // node2 should be second (very similar)
    assert_eq!(results[1].0, node2);

    Ok(())
}

#[test]
fn test_search_k_larger_than_index() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    let node1 = NodeId::new(1).unwrap();
    let node2 = NodeId::new(2).unwrap();

    index.add(node1, &[1.0, 0.0, 0.0, 0.0])?;
    index.add(node2, &[0.0, 1.0, 0.0, 0.0])?;

    // Request more results than available
    let query = vec![1.0, 0.0, 0.0, 0.0];
    let results = index.search(&query, 100)?;

    // Should return all available (2)
    assert_eq!(results.len(), 2);

    Ok(())
}

#[test]
fn test_search_dimension_mismatch() {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4).unwrap();

    let node = NodeId::new(1).unwrap();
    index.add(node, &[1.0, 0.0, 0.0, 0.0]).unwrap();

    let wrong_dim_query = vec![1.0, 0.0]; // Only 2 dimensions

    let result = index.search(&wrong_dim_query, 10);
    assert!(result.is_err());
}

// ============================================================
// Filtered Search Tests
// ============================================================

#[test]
fn test_search_with_filter() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    for i in 1..=10 {
        let node = NodeId::new(i).unwrap();
        index.add(node, &[i as f32, 0.0, 0.0, 0.0])?;
    }

    let query = vec![5.0, 0.0, 0.0, 0.0];
    // Only return nodes with even IDs
    let results = index.search_with_filter(&query, 10, |id| id.as_u64() % 2 == 0)?;

    // Should only have even IDs
    for (id, _) in &results {
        assert_eq!(id.as_u64() % 2, 0);
    }

    Ok(())
}

#[test]
fn test_search_with_filter_no_matches() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    let node = NodeId::new(1).unwrap();
    index.add(node, &[1.0, 0.0, 0.0, 0.0])?;

    let query = vec![1.0, 0.0, 0.0, 0.0];
    // Filter that matches nothing
    let results = index.search_with_filter(&query, 10, |_| false)?;

    assert!(results.is_empty());

    Ok(())
}

// ============================================================
// Sharding Distribution Tests
// ============================================================

#[test]
fn test_hash_based_distribution() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    // Add many vectors
    for i in 1..=1000 {
        let node = NodeId::new(i).unwrap();
        index.add(node, &[i as f32, 0.0, 0.0, 0.0])?;
    }

    // Check distribution - should be roughly even
    let stats = index.stats();
    assert_eq!(stats.total_vectors, 1000);

    // With 4 shards and 1000 vectors, expect ~250 per shard
    // Allow some variance (between 150 and 350 per shard)
    for size in &stats.shard_sizes {
        assert!(*size >= 100, "Shard too small: {size}");
        assert!(*size <= 400, "Shard too large: {size}");
    }

    Ok(())
}

#[test]
fn test_range_based_distribution() -> Result<()> {
    let config = ShardedVectorConfig::new(4)
        .with_strategy(ShardingStrategy::RangeBased)
        .with_hnsw_config(HnswConfig::new(4, DistanceMetric::Cosine));
    let index = ShardedVectorIndex::new(config)?;

    // Add vectors with sequential IDs
    for i in 1..=100 {
        let node = NodeId::new(i).unwrap();
        index.add(node, &[i as f32, 0.0, 0.0, 0.0])?;
    }

    assert_eq!(index.len(), 100);

    // Range-based should put sequential IDs in the same shard
    // (until range boundary)
    let stats = index.stats();
    assert_eq!(stats.total_vectors, 100);

    Ok(())
}

#[test]
fn test_range_based_distribution_even() -> Result<()> {
    // Test that range-based distribution is even across the full ID space
    let config = ShardedVectorConfig::new(4)
        .with_strategy(ShardingStrategy::RangeBased)
        .with_hnsw_config(HnswConfig::new(4, DistanceMetric::Cosine));
    let index = ShardedVectorIndex::new(config)?;

    // Add vectors spread across the u64 range
    let test_ids: Vec<u64> = vec![
        0,
        u64::MAX / 4,
        u64::MAX / 2,
        u64::MAX / 4 * 3,
        u64::MAX - 1000, // near max
    ];

    for id in test_ids {
        if let Ok(node) = NodeId::new(id) {
            index.add(node, &[id as f32, 0.0, 0.0, 0.0])?;
        }
    }

    // Verify vectors are distributed across different shards
    let stats = index.stats();
    let non_empty_shards = stats.shard_sizes.iter().filter(|&&s| s > 0).count();
    assert!(
        non_empty_shards >= 2,
        "Vectors should be in multiple shards"
    );

    Ok(())
}

#[test]
fn test_consistent_routing() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    // Same NodeId should always route to the same shard
    let node = NodeId::new(42).unwrap();
    let shard1 = index.shard_for_id(node);
    let shard2 = index.shard_for_id(node);
    let shard3 = index.shard_for_id(node);

    assert_eq!(shard1, shard2);
    assert_eq!(shard2, shard3);

    Ok(())
}

#[test]
fn test_range_based_max_id_edge_case() -> Result<()> {
    // Test that u64::MAX doesn't cause index-out-of-bounds
    let config = ShardedVectorConfig::new(4)
        .with_strategy(ShardingStrategy::RangeBased)
        .with_hnsw_config(HnswConfig::new(4, DistanceMetric::Cosine));
    let index = ShardedVectorIndex::new(config)?;

    // Test edge case IDs that could cause overflow or out-of-bounds
    let edge_ids: Vec<u64> = vec![
        0,
        1,
        u64::MAX - 1,
        u64::MAX, // This was previously causing index-out-of-bounds
    ];

    for id in edge_ids {
        if let Ok(node) = NodeId::new(id) {
            let shard = index.shard_for_id(node);
            assert!(shard < 4, "Shard index {shard} out of bounds for id {id}");
        }
    }

    Ok(())
}

// ============================================================
// Stats and Rebalancing Tests
// ============================================================

#[test]
fn test_stats_empty_index() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    let stats = index.stats();
    assert_eq!(stats.total_vectors, 0);
    assert_eq!(stats.shard_sizes.len(), 4);
    assert!((stats.imbalance_ratio - 1.0).abs() < 0.001);

    Ok(())
}

#[test]
fn test_needs_rebalancing() -> Result<()> {
    let config = ShardedVectorConfig::new(4)
        .with_hnsw_config(HnswConfig::new(4, DistanceMetric::Cosine))
        .with_rebalance_config(RebalanceConfig::new().with_imbalance_threshold(2.0));
    let index = ShardedVectorIndex::new(config)?;

    // Empty index - balanced
    assert!(!index.needs_rebalancing());

    Ok(())
}

#[test]
fn test_estimate_rebalance_cost() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    // Add evenly distributed vectors
    for i in 1..=100 {
        let node = NodeId::new(i).unwrap();
        index.add(node, &[i as f32, 0.0, 0.0, 0.0])?;
    }

    // Estimate rebalancing cost
    let cost = index.estimate_rebalance_cost()?;
    // May or may not need rebalancing depending on hash distribution
    assert!(cost <= 100);

    Ok(())
}

// ============================================================
// Memory Usage Tests
// ============================================================

#[test]
fn test_memory_usage() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(128, DistanceMetric::Cosine, 4)?;

    // Empty index has some baseline memory
    let empty_usage = index.memory_usage();
    assert!(empty_usage > 0);

    // Add vectors
    for i in 1..=100 {
        let node = NodeId::new(i).unwrap();
        let vector: Vec<f32> = (0..128).map(|j| (i * j) as f32).collect();
        index.add(node, &vector)?;
    }

    // Memory should increase
    let usage_with_vectors = index.memory_usage();
    assert!(usage_with_vectors > empty_usage);

    Ok(())
}

// ============================================================
// Thread Safety Tests
// ============================================================

#[test]
fn test_concurrent_add() -> Result<()> {
    use std::thread;

    let index = Arc::new(ShardedVectorIndex::with_defaults(
        4,
        DistanceMetric::Cosine,
        4,
    )?);

    let mut handles = vec![];

    for t in 0..4 {
        let index = Arc::clone(&index);
        let handle = thread::spawn(move || {
            for i in 0..25 {
                let id = t * 25 + i + 1;
                let node = NodeId::new(id as u64).unwrap();
                let vector = vec![id as f32, 0.0, 0.0, 0.0];
                index.add(node, &vector).unwrap();
            }
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }

    assert_eq!(index.len(), 100);

    Ok(())
}

#[test]
fn test_concurrent_search() -> Result<()> {
    use std::thread;

    let index = Arc::new(ShardedVectorIndex::with_defaults(
        4,
        DistanceMetric::Cosine,
        4,
    )?);

    // Add some vectors
    for i in 1..=50 {
        let node = NodeId::new(i).unwrap();
        index.add(node, &[i as f32, 0.0, 0.0, 0.0])?;
    }

    let mut handles = vec![];

    for _ in 0..4 {
        let index = Arc::clone(&index);
        let handle = thread::spawn(move || {
            for i in 1..=10 {
                let query = vec![i as f32, 0.0, 0.0, 0.0];
                let results = index.search(&query, 5).unwrap();
                assert!(!results.is_empty());
            }
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }

    Ok(())
}

// ============================================================
// Quantization Tests
// ============================================================

#[test]
fn test_quantization() -> Result<()> {
    let config = ShardedVectorConfig::new(4).with_hnsw_config(
        HnswConfig::new(4, DistanceMetric::Cosine).with_quantization(Quantization::F16),
    );
    let index = ShardedVectorIndex::new(config)?;

    assert_eq!(index.quantization(), Quantization::F16);

    Ok(())
}

// ============================================================
// Cross-Shard Search Tests
// ============================================================

#[test]
fn test_cross_shard_search_merging() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    // Add vectors that will be distributed across different shards
    // due to hash-based routing
    for i in 1..=100 {
        let node = NodeId::new(i).unwrap();
        // Use i as the first component so vectors have different similarities to query
        index.add(node, &[i as f32, 0.0, 0.0, 0.0])?;
    }

    // Query should find results from all shards
    let query = vec![50.0, 0.0, 0.0, 0.0];
    let results = index.search(&query, 10)?;

    assert_eq!(results.len(), 10);

    // Results should be sorted by similarity (highest first)
    for i in 0..results.len() - 1 {
        assert!(
            results[i].1 >= results[i + 1].1,
            "Results not sorted by similarity"
        );
    }

    Ok(())
}

#[test]
fn test_search_results_from_multiple_shards() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    // Add 4 vectors that should definitely go to different shards
    // (hash distribution)
    let vectors = vec![
        (1u64, [1.0f32, 0.0, 0.0, 0.0]),
        (1000, [0.9, 0.1, 0.0, 0.0]),
        (2000, [0.8, 0.2, 0.0, 0.0]),
        (3000, [0.7, 0.3, 0.0, 0.0]),
    ];

    for (id, vec) in &vectors {
        let node = NodeId::new(*id).unwrap();
        index.add(node, vec)?;
    }

    let stats = index.stats();
    assert_eq!(stats.total_vectors, 4);

    // Search should return all 4
    let query = vec![1.0, 0.0, 0.0, 0.0];
    let results = index.search(&query, 10)?;

    assert_eq!(results.len(), 4);

    Ok(())
}

// ============================================================
// Heap-based Merging Tests
// ============================================================

#[test]
fn test_merge_results_empty() {
    let results = ShardedVectorIndex::merge_results(vec![], 10);
    assert!(results.is_empty());
}

#[test]
fn test_merge_results_single_shard() {
    let shard_results = vec![vec![
        (NodeId::new(1).unwrap(), 0.9),
        (NodeId::new(2).unwrap(), 0.8),
        (NodeId::new(3).unwrap(), 0.7),
    ]];

    let merged = ShardedVectorIndex::merge_results(shard_results, 2);
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].0, NodeId::new(1).unwrap());
    assert_eq!(merged[1].0, NodeId::new(2).unwrap());
}

#[test]
fn test_merge_results_multiple_shards() {
    let shard_results = vec![
        vec![
            (NodeId::new(1).unwrap(), 0.9),
            (NodeId::new(2).unwrap(), 0.7),
        ],
        vec![
            (NodeId::new(3).unwrap(), 0.85),
            (NodeId::new(4).unwrap(), 0.6),
        ],
    ];

    let merged = ShardedVectorIndex::merge_results(shard_results, 3);
    assert_eq!(merged.len(), 3);
    // Should be sorted: 0.9, 0.85, 0.7
    assert_eq!(merged[0].0, NodeId::new(1).unwrap());
    assert_eq!(merged[1].0, NodeId::new(3).unwrap());
    assert_eq!(merged[2].0, NodeId::new(2).unwrap());
}

#[test]
fn test_merge_results_k_zero() {
    let shard_results = vec![vec![(NodeId::new(1).unwrap(), 0.9)]];
    let merged = ShardedVectorIndex::merge_results(shard_results, 0);
    assert!(merged.is_empty());
}

// ============================================================
// Path Validation Tests
// ============================================================

#[test]
fn test_path_validation_traversal() {
    let path = Path::new("/data/../etc/passwd");
    let result = ShardedVectorIndex::validate_path(path);
    assert!(result.is_err());
}

#[test]
fn test_path_validation_no_filename() {
    let path = Path::new("/");
    let result = ShardedVectorIndex::validate_path(path);
    assert!(result.is_err());
}

#[test]
fn test_path_validation_valid() {
    let path = Path::new("/data/index");
    let result = ShardedVectorIndex::validate_path(path);
    assert!(result.is_ok());
}

// ============================================================
// Save/Load Tests
// ============================================================

#[test]
fn test_save_and_load() -> Result<()> {
    use tempfile::tempdir;

    let dir = tempdir().map_err(Error::Io)?;
    let path = dir.path().join("test_index");

    let config =
        ShardedVectorConfig::new(2).with_hnsw_config(HnswConfig::new(4, DistanceMetric::Cosine));

    // Create and populate index
    let index = ShardedVectorIndex::new(config.clone())?;
    let vector = |i: u64| [i as f32, 1.0, 0.0, 0.0];
    for i in 1..=10 {
        index.add(NodeId::new(i).unwrap(), &vector(i))?;
    }
    assert_eq!(index.len(), 10);

    // Save
    index.save(&path)?;

    // Load into new index
    let loaded = ShardedVectorIndex::load(&path, config)?;
    assert_eq!(loaded.len(), 10);
    assert_eq!(loaded.num_shards(), 2);

    // Each shard kept its own mappings, so each vector finds its node.
    for i in 1..=10 {
        let results = loaded.search(&vector(i), 1)?;
        assert_eq!(results[0].0, NodeId::new(i).unwrap());
    }

    Ok(())
}

// ============================================================
// OrderedFloat Tests
// ============================================================

#[test]
fn test_ordered_float_ordering() {
    let a = OrderedFloat(0.5);
    let b = OrderedFloat(0.7);
    let c = OrderedFloat(0.5);

    assert!(a < b);
    assert!(b > a);
    assert_eq!(a, c);
}

#[test]
fn test_ordered_float_nan_handling() {
    let nan = OrderedFloat(f32::NAN);
    let normal = OrderedFloat(0.5);

    // NaN should be less than normal values
    assert!(nan < normal);
    assert!(normal > nan);
}

// ============================================================
// Add Batch Ref Tests
// ============================================================

#[test]
fn test_add_batch_ref() -> Result<()> {
    let index = ShardedVectorIndex::with_defaults(4, DistanceMetric::Cosine, 4)?;

    let vectors: Vec<Vec<f32>> = (1..=10).map(|i| vec![i as f32, 0.0, 0.0, 0.0]).collect();

    let items: Vec<(NodeId, &[f32])> = vectors
        .iter()
        .enumerate()
        .map(|(i, v)| (NodeId::new((i + 1) as u64).unwrap(), v.as_slice()))
        .collect();

    index.add_batch_ref(&items)?;

    assert_eq!(index.len(), 10);

    Ok(())
}

/// A release before 0.7 wrote `path.shard_N`. With one shard no other shard
/// wrote over its mappings, so its files still load.
#[test]
fn test_load_of_the_old_shard_file_name() -> Result<()> {
    let dir = tempfile::tempdir().map_err(Error::Io)?;
    let path = dir.path().join("test_index");
    let config =
        ShardedVectorConfig::new(1).with_hnsw_config(HnswConfig::new(4, DistanceMetric::Cosine));
    let shard = HnswIndex::new(config.hnsw_config.clone())?;
    let node = NodeId::new(1).unwrap();
    shard.add(node, &[1.0, 0.0, 0.0, 0.0])?;
    shard.save(&dir.path().join("test_index.shard_0"))?;

    let loaded = ShardedVectorIndex::load(&path, config)?;
    assert_eq!(loaded.search(&[1.0, 0.0, 0.0, 0.0], 1)?[0].0, node);
    Ok(())
}
