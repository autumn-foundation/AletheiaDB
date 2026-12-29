use super::*;

#[test]
fn test_wal_config_defaults() {
    let config = WalConfig::default();
    assert_eq!(config.num_stripes, 16);
    assert_eq!(config.stripe_capacity, 1024);
    assert_eq!(config.write_buffer_size, 64 * 1024);
    assert_eq!(config.segment_size, 64 * 1024 * 1024);
    assert_eq!(config.flush_interval_ms, 10);
}

#[test]
fn test_wal_config_builder() {
    let config = WalConfigBuilder::new()
        .num_stripes(32)
        .unwrap()
        .stripe_capacity(2048)
        .unwrap()
        .write_buffer_size(128 * 1024)
        .unwrap()
        .segment_size(128 * 1024 * 1024)
        .unwrap()
        .flush_interval_ms(20)
        .unwrap()
        .build();

    assert_eq!(config.num_stripes, 32);
    assert_eq!(config.stripe_capacity, 2048);
    assert_eq!(config.write_buffer_size, 128 * 1024);
    assert_eq!(config.segment_size, 128 * 1024 * 1024);
    assert_eq!(config.flush_interval_ms, 20);
}

#[test]
fn test_wal_config_builder_rounds_stripes_to_power_of_two() {
    let config = WalConfigBuilder::new()
        .num_stripes(30)
        .unwrap() // Not a power of 2
        .build();

    assert_eq!(config.num_stripes, 32); // Rounded up to next power of 2
}

#[test]
fn test_wal_config_with_validated() {
    let config = WalConfigBuilder::new()
        .with_validated(
            32,               // num_stripes
            2048,             // stripe_capacity
            128 * 1024,       // write_buffer_size
            64 * 1024 * 1024, // segment_size
            10,               // segments_to_retain
            20,               // flush_interval_ms
        )
        .unwrap() // Single unwrap!
        .build();

    assert_eq!(config.num_stripes, 32);
    assert_eq!(config.stripe_capacity, 2048);
    assert_eq!(config.write_buffer_size, 128 * 1024);
    assert_eq!(config.segment_size, 64 * 1024 * 1024);
    assert_eq!(config.segments_to_retain, 10);
    assert_eq!(config.flush_interval_ms, 20);
}

#[test]
fn test_wal_config_with_validated_invalid() {
    // Test that invalid values are caught
    let result = WalConfigBuilder::new().with_validated(
        0, // invalid: 0 stripes
        2048,
        128 * 1024,
        64 * 1024 * 1024,
        10,
        20,
    );
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_historical_config_defaults() {
    let config = HistoricalConfig::default();
    assert_eq!(
        config.max_versions_per_entity,
        crate::storage::historical::DEFAULT_MAX_VERSIONS_PER_ENTITY
    );
    assert_eq!(config.max_versions_per_entity, 1_000_000);
    assert_eq!(config.max_reconstruction_depth, 100);
    assert_eq!(config.reconstruction_cache_size, 10000);
    assert_eq!(config.anchor_interval, 10);
    assert_eq!(config.max_delta_chain, 20);
    assert_eq!(config.max_schema_as_of_entities, 50_000);
}

#[test]
fn test_historical_config_builder() {
    let config = HistoricalConfigBuilder::new()
        .max_versions_per_entity(5000)
        .unwrap()
        .max_reconstruction_depth(200)
        .unwrap()
        .reconstruction_cache_size(20000)
        .unwrap()
        .anchor_interval(5)
        .unwrap()
        .max_delta_chain(10)
        .unwrap()
        .max_schema_as_of_entities(100_000)
        .build();

    assert_eq!(config.max_versions_per_entity, 5000);
    assert_eq!(config.max_reconstruction_depth, 200);
    assert_eq!(config.reconstruction_cache_size, 20000);
    assert_eq!(config.anchor_interval, 5);
    assert_eq!(config.max_delta_chain, 10);
    assert_eq!(config.max_schema_as_of_entities, 100_000);
}

#[test]
fn test_vector_config_defaults() {
    let config = VectorIndexConfig::default();
    assert_eq!(config.max_k, 10000);
    assert_eq!(config.max_layer, 16);
}

#[test]
fn test_vector_config_builder() {
    let config = VectorIndexConfigBuilder::new()
        .max_k(20000)
        .unwrap()
        .max_layer(32)
        .unwrap()
        .build();

    assert_eq!(config.max_k, 20000);
    assert_eq!(config.max_layer, 32);
}

#[test]
fn test_unified_config_defaults() {
    let config = AletheiaDBConfig::default();
    assert_eq!(config.wal, WalConfig::default());
    assert_eq!(config.historical, HistoricalConfig::default());
    assert_eq!(config.vector, VectorIndexConfig::default());
}

#[test]
fn test_unified_config_builder() {
    let config = AletheiaDBConfig::builder()
        .wal(WalConfigBuilder::new().num_stripes(32).unwrap().build())
        .historical(
            HistoricalConfigBuilder::new()
                .max_versions_per_entity(5000)
                .unwrap()
                .build(),
        )
        .vector(
            VectorIndexConfigBuilder::new()
                .max_k(20000)
                .unwrap()
                .build(),
        )
        .build();

    assert_eq!(config.wal.num_stripes, 32);
    assert_eq!(config.historical.max_versions_per_entity, 5000);
    assert_eq!(config.vector.max_k, 20000);
}

#[test]
fn test_wal_config_fluent_api() {
    // Test that builder methods return self for chaining
    let config = WalConfigBuilder::new()
        .num_stripes(8)
        .unwrap()
        .stripe_capacity(512)
        .unwrap()
        .build();

    assert_eq!(config.num_stripes, 8);
    assert_eq!(config.stripe_capacity, 512);
}

#[test]
fn test_embedded_system_config() {
    // Embedded systems need smaller buffers
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .num_stripes(4)
                .unwrap()
                .stripe_capacity(256)
                .unwrap()
                .write_buffer_size(16 * 1024)
                .unwrap()
                .segment_size(16 * 1024 * 1024)
                .unwrap()
                .build(),
        )
        .historical(
            HistoricalConfigBuilder::new()
                .max_versions_per_entity(100)
                .unwrap()
                .reconstruction_cache_size(1000)
                .unwrap()
                .build(),
        )
        .build();

    assert_eq!(config.wal.num_stripes, 4);
    assert_eq!(config.wal.write_buffer_size, 16 * 1024);
    assert_eq!(config.historical.max_versions_per_entity, 100);
}

#[test]
fn test_cloud_deployment_config() {
    // Cloud deployments can afford larger capacities
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .num_stripes(64)
                .unwrap()
                .stripe_capacity(4096)
                .unwrap()
                .write_buffer_size(256 * 1024)
                .unwrap()
                .segment_size(256 * 1024 * 1024)
                .unwrap()
                .build(),
        )
        .historical(
            HistoricalConfigBuilder::new()
                .max_versions_per_entity(10000)
                .unwrap()
                .reconstruction_cache_size(100000)
                .unwrap()
                .build(),
        )
        .build();

    assert_eq!(config.wal.num_stripes, 64);
    assert_eq!(config.wal.write_buffer_size, 256 * 1024);
    assert_eq!(config.historical.max_versions_per_entity, 10000);
}

#[test]
fn test_batch_processing_config() {
    // Batch processing needs different flush intervals
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .flush_interval_ms(100)
                .unwrap() // Longer interval for batching
                .build(),
        )
        .build();

    assert_eq!(config.wal.flush_interval_ms, 100);
}

// TOML configuration tests

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_serialization() {
    let config = AletheiaDBConfig::default();
    let toml_string = config.to_toml_string().unwrap();

    // Should contain all sections
    assert!(toml_string.contains("[wal]"));
    assert!(toml_string.contains("[historical]"));
    assert!(toml_string.contains("[vector]"));

    // Should contain some key values
    assert!(toml_string.contains("num_stripes"));
    assert!(toml_string.contains("max_versions_per_entity"));
    assert!(toml_string.contains("max_k"));
    assert!(toml_string.contains("anchor_interval"));
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_adjacency_section_round_trips() {
    use crate::index::adjacency_maintenance::AdjacencyMaintenanceConfig;

    // Background adjacency maintenance (Issue #3810) must be tunable from
    // an on-disk config, and -- because it is ON by default -- an existing
    // config with no `[adjacency]` section must keep the default policy.
    let toml_str = r#"
[adjacency]
enabled = false
tick_interval_ms = 25
quiet_ticks = 3
duty_cycle_percent = 50
quiescent_amortization = 0
        "#;

    let config = AletheiaDBConfig::from_toml_str(toml_str).unwrap();
    assert!(!config.adjacency.enabled);
    assert_eq!(config.adjacency.tick_interval_ms, 25);
    assert_eq!(config.adjacency.quiet_ticks, 3);
    assert_eq!(config.adjacency.duty_cycle_percent, 50);
    assert_eq!(config.adjacency.quiescent_amortization, 0);
    // Unspecified keys keep their defaults.
    assert_eq!(
        config.adjacency.min_compaction_interval_ms,
        AdjacencyMaintenanceConfig::default().min_compaction_interval_ms
    );

    let rendered = config.to_toml_string().unwrap();
    assert!(
        rendered.contains("[adjacency]"),
        "rendered TOML: {rendered}"
    );
    let reparsed = AletheiaDBConfig::from_toml_str(&rendered).unwrap();
    assert_eq!(reparsed.adjacency, config.adjacency);

    // Omitting the section leaves maintenance enabled: without it the
    // frozen-CSR read fast path is unreachable (Issue #3810).
    let bare = AletheiaDBConfig::from_toml_str("[wal]\nnum_stripes = 4\n").unwrap();
    assert_eq!(bare.adjacency, AdjacencyMaintenanceConfig::default());
    assert!(bare.adjacency.enabled);
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_chain_section_round_trips() {
    // The opt-in provenance hash chain (Issue #3351) must round-trip
    // through TOML via the `[chain]` section so `aletheia verify` can be
    // driven by an on-disk config that enables the chain.
    use crate::provenance_chain::ChainFsyncMode;

    let toml_str = r#"
[chain]
enabled = true
fsync = "per_transaction"
dir = "/var/lib/aletheia/chain"
        "#;

    let config = AletheiaDBConfig::from_toml_str(toml_str).unwrap();
    assert!(config.chain.enabled, "[chain] enabled must deserialize");
    assert_eq!(config.chain.fsync, ChainFsyncMode::PerTransaction);
    assert_eq!(
        config.chain.dir,
        Some(std::path::PathBuf::from("/var/lib/aletheia/chain"))
    );

    // Serialize back out and confirm the section is present and re-parses
    // to an identical config (full round-trip, no field loss).
    let rendered = config.to_toml_string().unwrap();
    assert!(rendered.contains("[chain]"), "rendered TOML: {rendered}");
    assert!(rendered.contains("enabled = true"));
    let reparsed = AletheiaDBConfig::from_toml_str(&rendered).unwrap();
    assert_eq!(reparsed.chain, config.chain);

    // Omitting the section keeps the chain disabled by default (byte-
    // identical behavior for existing configs).
    let no_chain = AletheiaDBConfig::from_toml_str("[wal]\nnum_stripes = 16\n").unwrap();
    assert!(!no_chain.chain.enabled);
    assert_eq!(no_chain.chain.fsync, ChainFsyncMode::Batched);
    assert!(no_chain.chain.dir.is_none());
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_deserialization_partial() {
    // Test partial config - only override WAL settings
    let toml_str = r#"
[wal]
num_stripes = 32
stripe_capacity = 2048

[historical]
max_versions_per_entity = 1000
max_reconstruction_depth = 100
reconstruction_cache_size = 10000

[vector]
max_k = 10000
max_layer = 16
        "#;

    let config = AletheiaDBConfig::from_toml_str(toml_str).unwrap();

    assert_eq!(config.wal.num_stripes, 32);
    assert_eq!(config.wal.stripe_capacity, 2048);
    // Other values should have defaults
    assert_eq!(config.wal.write_buffer_size, 64 * 1024);
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_deserialization_complete() {
    let toml_str = r#"
[wal]
num_stripes = 32
stripe_capacity = 2048
write_buffer_size = 131072
segment_size = 134217728
flush_interval_ms = 20

[historical]
max_versions_per_entity = 5000
max_reconstruction_depth = 200
reconstruction_cache_size = 20000
anchor_interval = 5
max_delta_chain = 10

[vector]
max_k = 20000
max_layer = 32
        "#;

    let config = AletheiaDBConfig::from_toml_str(toml_str).unwrap();

    // WAL config
    assert_eq!(config.wal.num_stripes, 32);
    assert_eq!(config.wal.stripe_capacity, 2048);
    assert_eq!(config.wal.write_buffer_size, 131072);
    assert_eq!(config.wal.segment_size, 134217728);
    assert_eq!(config.wal.flush_interval_ms, 20);

    // Historical config
    assert_eq!(config.historical.max_versions_per_entity, 5000);
    assert_eq!(config.historical.max_reconstruction_depth, 200);
    assert_eq!(config.historical.reconstruction_cache_size, 20000);
    assert_eq!(config.historical.anchor_interval, 5);
    assert_eq!(config.historical.max_delta_chain, 10);

    // Vector config
    assert_eq!(config.vector.max_k, 20000);
    assert_eq!(config.vector.max_layer, 32);
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_round_trip() {
    // Create config with custom values
    let original = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .num_stripes(32)
                .unwrap()
                .stripe_capacity(2048)
                .unwrap()
                .build(),
        )
        .historical(
            HistoricalConfigBuilder::new()
                .max_versions_per_entity(5000)
                .unwrap()
                .build(),
        )
        .vector(
            VectorIndexConfigBuilder::new()
                .max_k(20000)
                .unwrap()
                .build(),
        )
        .build();

    // Serialize to TOML
    let toml_string = original.to_toml_string().unwrap();

    // Deserialize back
    let deserialized = AletheiaDBConfig::from_toml_str(&toml_string).unwrap();

    // Should be equal
    assert_eq!(original, deserialized);
}

/// Issue #3798 review round: the two WAL stall bounds are documented with
/// a `0 = restore the legacy unbounded behavior` escape hatch, which is
/// only real if an operator can actually set them from a config file.
#[test]
#[cfg(feature = "config-toml")]
fn test_toml_carries_the_wal_stall_bounds() {
    let toml_str = r#"
[wal]
max_append_block_ms = 0
acquire_timeout_ms = 250
        "#;

    let config = AletheiaDBConfig::from_toml_str(toml_str).unwrap();
    assert_eq!(
        config.wal.max_append_block_ms, 0,
        "`0` must survive as the documented unbounded escape hatch"
    );
    assert_eq!(config.wal.acquire_timeout_ms, 250);

    // Omitting them keeps the shipped defaults...
    let defaults = AletheiaDBConfig::from_toml_str("[wal]\nnum_stripes = 16\n").unwrap();
    assert_eq!(defaults.wal.max_append_block_ms, 30_000);
    assert_eq!(defaults.wal.acquire_timeout_ms, 120_000);

    // ...and both survive a serialize/parse round trip.
    let rendered = config.to_toml_string().unwrap();
    let reparsed = AletheiaDBConfig::from_toml_str(&rendered).unwrap();
    assert_eq!(reparsed.wal, config.wal);
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_file_save_and_load() {
    use tempfile::NamedTempFile;

    let config = AletheiaDBConfig::builder()
        .wal(WalConfigBuilder::new().num_stripes(64).unwrap().build())
        .build();

    // Create a temporary file
    let temp_file = NamedTempFile::new().unwrap();
    let path = temp_file.path();

    // Save to file
    config.to_toml_file(path).unwrap();

    // Load from file
    let loaded = AletheiaDBConfig::from_toml_file(path).unwrap();

    // Should be equal
    assert_eq!(config, loaded);
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_embedded_system_example() {
    let toml_str = r#"
# Embedded system configuration
[wal]
num_stripes = 4
stripe_capacity = 256
write_buffer_size = 16384
segment_size = 16777216

[historical]
max_versions_per_entity = 100
max_reconstruction_depth = 50
reconstruction_cache_size = 1000

[vector]
max_k = 1000
max_layer = 8
        "#;

    let config = AletheiaDBConfig::from_toml_str(toml_str).unwrap();

    assert_eq!(config.wal.num_stripes, 4);
    assert_eq!(config.wal.stripe_capacity, 256);
    assert_eq!(config.historical.max_versions_per_entity, 100);
    assert_eq!(config.vector.max_k, 1000);
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_cloud_deployment_example() {
    let toml_str = r#"
# Cloud deployment configuration
[wal]
num_stripes = 64
stripe_capacity = 4096
write_buffer_size = 262144
segment_size = 268435456

[historical]
max_versions_per_entity = 10000
max_reconstruction_depth = 200
reconstruction_cache_size = 100000

[vector]
max_k = 50000
max_layer = 24
        "#;

    let config = AletheiaDBConfig::from_toml_str(toml_str).unwrap();

    assert_eq!(config.wal.num_stripes, 64);
    assert_eq!(config.wal.stripe_capacity, 4096);
    assert_eq!(config.historical.max_versions_per_entity, 10000);
    assert_eq!(config.vector.max_k, 50000);
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_parse_error() {
    let invalid_toml = "this is not valid toml {]";
    let result = AletheiaDBConfig::from_toml_str(invalid_toml);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::ParseError(_)));
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_durability_mode_group_commit() {
    let toml_str = r#"
[wal]
num_stripes = 32

[wal.durability_mode.GroupCommit]
max_delay_ms = 10
max_batch_size = 200
        "#;
    let config = AletheiaDBConfig::from_toml_str(toml_str).unwrap();
    assert_eq!(config.wal.num_stripes, 32);
    match config.wal.durability_mode {
        crate::storage::wal::DurabilityMode::GroupCommit {
            max_delay_ms,
            max_batch_size,
        } => {
            assert_eq!(max_delay_ms, 10);
            assert_eq!(max_batch_size, 200);
        }
        _ => panic!("Expected GroupCommit durability mode"),
    }
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_durability_mode_async() {
    let toml_str = r#"
[wal]
[wal.durability_mode.Async]
flush_interval_ms = 100
        "#;
    let config = AletheiaDBConfig::from_toml_str(toml_str).unwrap();
    match config.wal.durability_mode {
        crate::storage::wal::DurabilityMode::Async { flush_interval_ms } => {
            assert_eq!(flush_interval_ms, 100);
        }
        _ => panic!("Expected Async durability mode"),
    }
}

#[test]
#[cfg(feature = "config-toml")]
fn test_toml_wal_dir() {
    use std::path::PathBuf;
    let toml_str = r#"
[wal]
wal_dir = "/custom/path/to/wal"
        "#;
    let config = AletheiaDBConfig::from_toml_str(toml_str).unwrap();
    assert_eq!(config.wal.wal_dir, PathBuf::from("/custom/path/to/wal"));
}

/// Issue #3388: with `#[serde(default)]`, a TOML `[persistence]` section
/// that sets other fields but omits `enabled` must inherit the disabled
/// default — it must not silently re-enable persistence.
#[test]
#[cfg(feature = "config-toml")]
fn toml_persistence_omitting_enabled_stays_disabled() {
    let c = AletheiaDBConfig::from_toml_str("[persistence]\ndata_dir = \"custom\"\n").unwrap();
    assert!(
        !c.persistence.enabled,
        "TOML [persistence] without `enabled` must inherit the disabled default (Issue #3388)"
    );
    let c = AletheiaDBConfig::from_toml_str("").unwrap();
    assert!(!c.persistence.enabled);
}

/// The interner has no limit by default but the size of an ID.
#[test]
fn persistence_default_has_no_interner_limit() {
    use crate::storage::index_persistence::PersistenceConfig;
    assert_eq!(
        PersistenceConfig::default().max_interned_strings,
        u32::MAX as usize
    );
}

/// Configurable interner cap: `max_interned_strings` round-trips through the
/// unified config builder.
#[test]
fn persistence_max_interned_strings_builder_round_trip() {
    use crate::storage::index_persistence::PersistenceConfig;
    let config = AletheiaDBConfig::builder()
        .persistence(PersistenceConfig {
            enabled: true,
            max_interned_strings: 1234,
            ..Default::default()
        })
        .build();
    assert_eq!(config.persistence.max_interned_strings, 1234);
}

/// Configurable interner cap: `max_interned_strings` round-trips through
/// TOML, and a partial `[persistence]` table that omits it inherits the
/// default (field-level serde default).
#[test]
#[cfg(feature = "config-toml")]
fn persistence_max_interned_strings_toml_round_trip() {
    let c = AletheiaDBConfig::from_toml_str(
        "[persistence]\nenabled = true\nmax_interned_strings = 1234\n",
    )
    .unwrap();
    assert_eq!(c.persistence.max_interned_strings, 1234);

    // Omitted field: no limit (not 0).
    let c = AletheiaDBConfig::from_toml_str("[persistence]\ndata_dir = \"custom\"\n").unwrap();
    assert_eq!(c.persistence.max_interned_strings, u32::MAX as usize);
}

/// `persist_on_shutdown` defaults to on, and a partial `[persistence]` table
/// that omits it keeps that default.
#[test]
#[cfg(feature = "config-toml")]
fn persistence_persist_on_shutdown_toml_round_trip() {
    let c =
        AletheiaDBConfig::from_toml_str("[persistence]\npersist_on_shutdown = false\n").unwrap();
    assert!(!c.persistence.persist_on_shutdown);

    let c = AletheiaDBConfig::from_toml_str("[persistence]\ndata_dir = \"custom\"\n").unwrap();
    assert!(c.persistence.persist_on_shutdown);
}

/// The canonical durable entry point must keep persistence enabled with
/// explicit directories, unaffected by the Issue #3388 default flip.
#[test]
fn durable_config_keeps_persistence_enabled() {
    let c = durable_config_for_data_dir("/some/root");
    assert!(c.persistence.enabled);
    assert_eq!(
        c.persistence.data_dir,
        std::path::Path::new("/some/root/indexes")
    );
    assert!(c.persistence.load_on_startup);
}

/// Every way to get a group-commit default gives the same one (Issue #4267): a
/// config file with no durability setting and a database opened by path must
/// commit at the same speed.
#[test]
fn every_group_commit_default_is_the_same() {
    use crate::storage::wal::DurabilityMode;
    use crate::storage::wal::group_commit::GroupCommitConfig;

    let expected = DurabilityMode::GroupCommit {
        max_delay_ms: 1,
        max_batch_size: 200,
    };
    assert_eq!(DurabilityMode::group_commit_default(), expected);
    assert_eq!(WalConfig::default().durability_mode, expected);
    assert_eq!(
        durable_config_for_data_dir("/some/root")
            .wal
            .durability_mode,
        expected
    );
    let coordinator = GroupCommitConfig::default();
    assert_eq!(coordinator.max_delay_ms, 1);
    assert_eq!(coordinator.max_batch_size, 200);
}

// Validation error tests

#[test]
fn test_wal_config_zero_num_stripes() {
    let result = WalConfigBuilder::new().num_stripes(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_wal_config_zero_stripe_capacity() {
    let result = WalConfigBuilder::new().stripe_capacity(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_wal_config_zero_write_buffer_size() {
    let result = WalConfigBuilder::new().write_buffer_size(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_wal_config_zero_segment_size() {
    let result = WalConfigBuilder::new().segment_size(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_wal_config_segment_size_too_small() {
    let result = WalConfigBuilder::new().segment_size(256); // Less than 512 bytes
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_wal_config_zero_segments_to_retain() {
    let result = WalConfigBuilder::new().segments_to_retain(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_wal_config_zero_flush_interval() {
    let result = WalConfigBuilder::new().flush_interval_ms(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_historical_config_zero_max_versions() {
    let result = HistoricalConfigBuilder::new().max_versions_per_entity(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_historical_config_zero_max_reconstruction_depth() {
    let result = HistoricalConfigBuilder::new().max_reconstruction_depth(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_historical_config_max_reconstruction_depth_too_large() {
    let result = HistoricalConfigBuilder::new().max_reconstruction_depth(2000);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_historical_config_zero_cache_size() {
    let result = HistoricalConfigBuilder::new().reconstruction_cache_size(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_historical_config_zero_anchor_interval() {
    let result = HistoricalConfigBuilder::new().anchor_interval(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_historical_config_zero_max_delta_chain() {
    let result = HistoricalConfigBuilder::new().max_delta_chain(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_historical_config_build_checked_cold_storage_missing_path() {
    let result = HistoricalConfigBuilder::new()
        .enable_cold_storage(true)
        .build_checked();
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_historical_config_build_checked_cold_storage_valid_path() {
    use std::path::PathBuf;
    let result = HistoricalConfigBuilder::new()
        .enable_cold_storage(true)
        .cold_storage_path(PathBuf::from("/tmp/test"))
        .build_checked();
    assert!(result.is_ok());
}

#[test]
fn test_vector_config_zero_max_k() {
    let result = VectorIndexConfigBuilder::new().max_k(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_vector_config_max_k_too_large() {
    let result = VectorIndexConfigBuilder::new().max_k(200_000);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_vector_config_zero_max_layer() {
    let result = VectorIndexConfigBuilder::new().max_layer(0);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn test_vector_config_max_layer_too_large() {
    let result = VectorIndexConfigBuilder::new().max_layer(64);
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), ConfigError::InvalidValue(_)));
}

#[test]
fn queries_use_all_cores_unless_the_config_says_no() {
    let config = AletheiaDBConfig::default();
    assert_eq!(config.query_parallelism, QueryParallelism::Auto);
    let config = AletheiaDBConfig::builder()
        .query_parallelism(QueryParallelism::Off)
        .build();
    assert_eq!(config.query_parallelism, QueryParallelism::Off);

    #[cfg(feature = "config-toml")]
    {
        let text = config.to_toml_string().unwrap();
        assert!(text.contains("query_parallelism = \"off\""), "{text}");
        let parsed = AletheiaDBConfig::from_toml_str(&text).unwrap();
        assert_eq!(parsed.query_parallelism, QueryParallelism::Off);
        let older = text.replace("query_parallelism = \"off\"\n", "");
        let parsed = AletheiaDBConfig::from_toml_str(&older).unwrap();
        assert_eq!(parsed.query_parallelism, QueryParallelism::Auto);
    }
}

#[test]
fn cold_storage_in_a_data_dir_is_valid_and_flushes_in_the_background() {
    let mut config = HistoricalConfig::default();
    assert!(config.auto_flush);
    config.enable_cold_storage_in("data");
    let path = std::path::Path::new("data").join("cold.redb");
    assert_eq!(config.cold_storage_path, Some(path));
    config.validate().unwrap();
}

#[test]
fn a_flush_setting_that_cannot_work_is_refused() {
    let base = || {
        let mut config = HistoricalConfig::default();
        config.enable_cold_storage_in("data");
        config
    };
    let refused = |change: fn(&mut HistoricalConfig), names: &str| {
        let mut config = base();
        change(&mut config);
        let problem = config.validate().unwrap_err().to_string();
        assert!(problem.contains(names), "{problem}");
        config
    };
    let zero = std::time::Duration::ZERO;
    refused(|c| c.flush_batch_size = 0, "flush_batch_size");
    let mut no_interval = refused(
        |c| c.flush_interval = std::time::Duration::ZERO,
        "flush_interval",
    );
    let mut no_versions = refused(|c| c.max_hot_versions = 0, "max_hot_versions");
    refused(|c| c.cold_storage_path = None, "cold_storage_path");

    // The settings of the background flush do not matter without it.
    no_interval.auto_flush = false;
    no_versions.auto_flush = false;
    no_interval.validate().unwrap();
    no_versions.validate().unwrap();
    // Nor does any of them without cold storage.
    let off = HistoricalConfig {
        flush_batch_size: 0,
        flush_interval: zero,
        ..HistoricalConfig::default()
    };
    off.validate().unwrap();
}

#[test]
fn the_builder_sets_the_flush_options() {
    let second = std::time::Duration::from_secs(1);
    let config = HistoricalConfigBuilder::new()
        .enable_cold_storage(true)
        .cold_storage_path("cold.redb")
        .auto_flush(false)
        .flush_interval(second)
        .flush_batch_size(7)
        .max_hot_history_bytes(1 << 20)
        .build();
    assert!(!config.auto_flush);
    assert_eq!(config.flush_interval, second);
    assert_eq!(config.flush_batch_size, 7);
    assert_eq!(config.max_hot_history_bytes, Some(1 << 20));
}

#[cfg(feature = "config-toml")]
#[test]
fn a_toml_file_sets_the_history_flush() {
    let config = AletheiaDBConfig::from_toml_str(
        r#"
        [historical]
        enable_cold_storage = true
        cold_storage_path = "data/cold.redb"
        auto_flush = true
        flush_interval = { secs = 30, nanos = 0 }
        flush_batch_size = 500
        migration_age_threshold = { secs = 86400, nanos = 0 }
        max_hot_versions = 5
        max_hot_history_bytes = 268435456
        "#,
    )
    .unwrap();
    let historical = config.historical;
    historical.validate().unwrap();
    assert!(historical.auto_flush);
    assert_eq!(
        historical.flush_interval,
        std::time::Duration::from_secs(30)
    );
    assert_eq!(historical.flush_batch_size, 500);
    assert_eq!(
        historical.migration_age_threshold,
        std::time::Duration::from_hours(24)
    );
    assert_eq!(historical.max_hot_versions, 5);
    assert_eq!(historical.max_hot_history_bytes, Some(268_435_456));
}
