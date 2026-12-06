use super::*;

#[test]
fn test_shard_definition_creation() {
    let def = ShardDefinition::new(0, "localhost:9000", vec!["Person", "User"]);
    assert_eq!(def.id.as_u16(), 0);
    assert_eq!(def.endpoint, "localhost:9000");
    assert_eq!(def.labels, vec!["Person", "User"]);
    assert!(def.replicas.is_empty());
    assert_eq!(def.weight, 100);
}

#[test]
fn test_shard_definition_with_replicas() {
    let def = ShardDefinition::new(0, "primary:9000", vec!["Person"])
        .with_replicas(vec!["replica1:9000", "replica2:9000"])
        .with_weight(150);

    assert_eq!(def.replicas.len(), 2);
    assert_eq!(def.weight, 150);
}

#[test]
fn test_shard_config_creation() {
    let config = ShardConfig::new(vec![
        ShardDefinition::new(0, "shard0:9000", vec!["Person", "User"]),
        ShardDefinition::new(1, "shard1:9000", vec!["Place", "Location"]),
    ]);

    assert_eq!(config.num_shards(), 2);
    assert_eq!(config.default_shard.as_u16(), 0);
}

#[test]
fn test_shard_config_single_shard() {
    let config = ShardConfig::single_shard();
    assert_eq!(config.num_shards(), 1);
}

#[test]
fn test_shard_config_label_map() {
    let config = ShardConfig::new(vec![
        ShardDefinition::new(0, "shard0:9000", vec!["Person", "User"]),
        ShardDefinition::new(1, "shard1:9000", vec!["Place", "Location"]),
    ]);

    let label_map = config.build_label_map();
    assert_eq!(label_map.get("Person").unwrap().as_u16(), 0);
    assert_eq!(label_map.get("User").unwrap().as_u16(), 0);
    assert_eq!(label_map.get("Place").unwrap().as_u16(), 1);
    assert_eq!(label_map.get("Location").unwrap().as_u16(), 1);
    assert!(!label_map.contains_key("Unknown"));
}

#[test]
fn test_shard_config_get_shard() {
    let config = ShardConfig::new(vec![
        ShardDefinition::new(0, "shard0:9000", vec!["Person"]),
        ShardDefinition::new(1, "shard1:9000", vec!["Place"]),
    ]);

    let shard = config.get_shard(ShardId::new(1).unwrap());
    assert!(shard.is_some());
    assert_eq!(shard.unwrap().endpoint, "shard1:9000");

    assert!(config.get_shard(ShardId::new(99).unwrap()).is_none());
}

#[test]
fn test_shard_config_validation() {
    // Valid config
    let config = ShardConfig::new(vec![
        ShardDefinition::new(0, "shard0:9000", vec!["Person"]),
        ShardDefinition::new(1, "shard1:9000", vec!["Place"]),
    ]);
    assert!(config.validate().is_ok());

    // Duplicate shard IDs
    let bad_config = ShardConfig::new(vec![
        ShardDefinition::new(0, "shard0:9000", vec!["Person"]),
        ShardDefinition::new(0, "shard1:9000", vec!["Place"]),
    ]);
    assert!(bad_config.validate().is_err());

    // Duplicate labels
    let bad_config = ShardConfig::new(vec![
        ShardDefinition::new(0, "shard0:9000", vec!["Person"]),
        ShardDefinition::new(1, "shard1:9000", vec!["Person"]),
    ]);
    assert!(bad_config.validate().is_err());
}

#[test]
fn test_shard_config_default_shard_validation() {
    let mut config = ShardConfig::new(vec![ShardDefinition::new(0, "shard0:9000", vec!["Person"])]);

    // Set invalid default shard
    config.default_shard = ShardId::new(99).unwrap();
    assert!(config.validate().is_err());
}

#[test]
fn test_shard_discovery_default() {
    let discovery = ShardDiscovery::default();
    assert!(matches!(discovery, ShardDiscovery::Static(_)));
}

#[test]
fn test_rebalance_config_defaults() {
    let config = RebalanceConfig::new();
    assert!((config.imbalance_threshold - 0.3).abs() < 0.001);
    assert_eq!(config.batch_size, 10_000);
    assert!(config.auto_rebalance);
}

#[test]
fn test_rebalance_config_builders() {
    let config = RebalanceConfig::new()
        .with_imbalance_threshold(0.5)
        .with_batch_size(5000)
        .with_auto_rebalance(false);

    assert!((config.imbalance_threshold - 0.5).abs() < 0.001);
    assert_eq!(config.batch_size, 5000);
    assert!(!config.auto_rebalance);
}

#[test]
fn test_rebalance_config_threshold_clamping() {
    let config = RebalanceConfig::new().with_imbalance_threshold(1.5);
    assert!((config.imbalance_threshold - 1.0).abs() < 0.001);

    let config = RebalanceConfig::new().with_imbalance_threshold(-0.5);
    assert!((config.imbalance_threshold - 0.0).abs() < 0.001);
}

#[test]
fn test_rebalance_config_should_rebalance() {
    let config = RebalanceConfig::new().with_imbalance_threshold(0.3);

    // Below threshold
    assert!(!config.should_rebalance(0.2));

    // Above threshold
    assert!(config.should_rebalance(0.4));

    // Disabled auto-rebalance
    let disabled = config.with_auto_rebalance(false);
    assert!(!disabled.should_rebalance(0.5));
}
