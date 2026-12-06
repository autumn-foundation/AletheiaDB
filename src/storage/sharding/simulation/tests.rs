use super::*;

fn create_test_simulation() -> ShardingSimulation {
    let mut sim = ShardingSimulation::with_defaults();

    let mut mapping = HashMap::new();
    mapping.insert("Person".to_string(), ShardId::new_unchecked(0));
    mapping.insert("Place".to_string(), ShardId::new_unchecked(1));
    mapping.insert("Event".to_string(), ShardId::new_unchecked(2));
    sim.set_domain_mapping(mapping);

    sim
}

#[test]
fn test_simulation_result_balance_ratio() {
    let mut result = SimulationResult::new(100, 200, 3);
    result.nodes_per_shard.insert(ShardId::new_unchecked(0), 40);
    result.nodes_per_shard.insert(ShardId::new_unchecked(1), 30);
    result.nodes_per_shard.insert(ShardId::new_unchecked(2), 30);

    let ratio = result.node_balance_ratio();
    assert!(ratio > 0.0);
    assert!(ratio < 0.5); // Relatively balanced
}

#[test]
fn test_edge_cut_analysis() {
    let mut analysis = EdgeCutAnalysis::new(300, 700);
    assert_eq!(analysis.cross_shard_edges, 300);
    assert_eq!(analysis.local_edges, 700);
    assert!((analysis.cross_shard_ratio - 0.3).abs() < 0.01);

    analysis.add_shard_pair_cut(ShardId::new_unchecked(0), ShardId::new_unchecked(1), 100);
    analysis.add_shard_pair_cut(ShardId::new_unchecked(1), ShardId::new_unchecked(0), 50); // Same pair

    let (_pair, count) = analysis.most_connected_pair().unwrap();
    assert_eq!(count, 150);
}

#[test]
fn test_latency_estimates() {
    let estimates = LatencyEstimates::estimate(0.3, 3);

    assert!(estimates.single_node_lookup_us < 10.0);
    assert!(estimates.single_hop_us < 100.0);
    assert!(estimates.multi_hop_us > estimates.single_hop_us);
    assert!(estimates.three_hop_estimated_us > estimates.multi_hop_us);
}

#[test]
fn test_latency_estimates_zero_cross_shard() {
    let estimates = LatencyEstimates::estimate(0.0, 3);

    // With no cross-shard edges, multi-hop should equal single-hop * hops
    assert!((estimates.multi_hop_us - estimates.single_hop_us).abs() < 1.0);
}

#[test]
fn test_storage_analysis() {
    let analysis = StorageAnalysis::calculate(1000, 5000, 1000);

    assert!(analysis.base_storage_bytes > 0);
    assert!(analysis.replication_overhead_bytes > 0);
    assert_eq!(
        analysis.total_storage_bytes,
        analysis.base_storage_bytes + analysis.replication_overhead_bytes
    );
    assert!(analysis.overhead_ratio < 0.5);
}

#[test]
fn test_storage_analysis_no_cross_shard() {
    let analysis = StorageAnalysis::calculate(1000, 5000, 0);

    assert_eq!(analysis.replication_overhead_bytes, 0);
    assert_eq!(analysis.total_storage_bytes, analysis.base_storage_bytes);
    assert_eq!(analysis.overhead_ratio, 0.0);
}

#[test]
fn test_simulation_domain_based() {
    let sim = create_test_simulation();
    let result = sim.run(ShardingStrategy::DomainBased);

    assert_eq!(result.total_nodes, 100_000);
    assert_eq!(result.total_edges, 500_000);
    assert_eq!(result.num_shards, 3);

    // Domain-based should have lower cross-shard ratio than random
    // because same-label edges stay local
    assert!(result.edge_cuts.cross_shard_ratio < 0.7);
}

#[test]
fn test_simulation_hash_based() {
    let sim = create_test_simulation();
    let result = sim.run(ShardingStrategy::HashBased);

    // Hash-based distributes evenly
    let min_nodes = result.nodes_per_shard.values().min().unwrap();
    let max_nodes = result.nodes_per_shard.values().max().unwrap();
    assert!((*max_nodes - *min_nodes) < 100); // Very balanced

    // But has high cross-shard ratio
    assert!(result.edge_cuts.cross_shard_ratio > 0.5);
}

#[test]
fn test_simulation_comparison() {
    let sim = create_test_simulation();
    let results = sim.compare_strategies();

    assert_eq!(results.len(), 3);
    assert!(results.contains_key(&ShardingStrategy::DomainBased));
    assert!(results.contains_key(&ShardingStrategy::HashBased));
    assert!(results.contains_key(&ShardingStrategy::Random));

    // Domain-based should have lower cross-shard ratio
    let domain_ratio = results[&ShardingStrategy::DomainBased]
        .edge_cuts
        .cross_shard_ratio;
    let hash_ratio = results[&ShardingStrategy::HashBased]
        .edge_cuts
        .cross_shard_ratio;

    assert!(domain_ratio < hash_ratio);
}

#[test]
fn test_simulation_report() {
    let sim = create_test_simulation();
    let result = sim.run(ShardingStrategy::DomainBased);
    let report = sim.generate_report(&result);

    assert!(report.contains("Sharding Simulation Report"));
    assert!(report.contains("Nodes:"));
    assert!(report.contains("Edges:"));
    assert!(report.contains("Cross-shard ratio:"));
    assert!(report.contains("Latency Estimates:"));
    assert!(report.contains("Storage Analysis:"));
}

#[test]
fn test_coefficient_of_variation() {
    // Equal values should have CV = 0
    assert_eq!(coefficient_of_variation(&[100, 100, 100]), 0.0);

    // Empty should return 0
    assert_eq!(coefficient_of_variation(&[]), 0.0);

    // All zeros should return 0
    assert_eq!(coefficient_of_variation(&[0, 0, 0]), 0.0);

    // Unequal values should have CV > 0
    let cv = coefficient_of_variation(&[100, 200, 300]);
    assert!(cv > 0.0);
    assert!(cv < 1.0);
}

#[test]
fn test_simulation_config_default() {
    let config = SimulationConfig::default();
    assert_eq!(config.num_nodes, 100_000);
    assert_eq!(config.num_edges, 500_000);
    assert_eq!(config.num_shards, 3);
    assert!(!config.label_distribution.is_empty());
    assert!(!config.edge_distribution.is_empty());
}

#[test]
fn test_simulation_empty_graph() {
    let config = SimulationConfig {
        num_nodes: 0,
        num_edges: 0,
        ..Default::default()
    };

    let sim = ShardingSimulation::new(config);
    let result = sim.run(ShardingStrategy::DomainBased);

    assert_eq!(result.total_nodes, 0);
    assert_eq!(result.total_edges, 0);
    assert_eq!(result.edge_cuts.cross_shard_ratio, 0.0);
}

#[test]
fn test_sharding_strategy_equality() {
    assert_eq!(ShardingStrategy::DomainBased, ShardingStrategy::DomainBased);
    assert_ne!(ShardingStrategy::DomainBased, ShardingStrategy::HashBased);
}
