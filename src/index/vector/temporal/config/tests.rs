use super::*;

#[test]
fn test_temporal_vector_config_default() {
    // This test ensures the Default implementation is covered
    let config = TemporalVectorConfig::default();
    let expected = TemporalVectorConfig::default_temporal_only();
    assert_eq!(config, expected);

    // Verify defaults
    assert_eq!(
        config.snapshot_strategy,
        SnapshotStrategy::TransactionInterval(10)
    );
    assert_eq!(config.retention_policy, RetentionPolicy::KeepAll);
    assert_eq!(config.max_snapshots, DEFAULT_MAX_SNAPSHOTS);
    assert_eq!(config.full_snapshot_interval, 10);
    assert!(config.hnsw_config.is_none());
}
