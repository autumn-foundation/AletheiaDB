//! Issue #3798 review round: both stall bounds must be reachable from an
//! `AletheiaDB` configuration.
//!
//! The bounds ship with a documented `0 = restore the legacy unbounded
//! behavior` escape hatch. An escape hatch no `AletheiaDB::open` /
//! `with_unified_config` / TOML user can reach is not an escape hatch, so
//! these tests pin the whole path: `WalConfig` -> `ConcurrentWalSystemConfig`
//! -> the live WAL system and its group-commit coordinator.

use super::*;
use crate::config::WalConfigBuilder;

#[test]
fn wal_config_carries_both_stall_bounds_into_the_wal_system_config() {
    let wal = WalConfigBuilder::new()
        .max_append_block_ms(1_234)
        .acquire_timeout_ms(5_678)
        .build();

    let system_config = wal_system_config_from(wal, None, None);

    assert_eq!(
        system_config.max_append_block_ms, 1_234,
        "the append bound must survive the translation into the WAL system config"
    );
    assert_eq!(
        system_config.acquire_timeout_ms, 5_678,
        "the acquisition bound must survive the translation into the WAL system config"
    );
}

#[test]
fn zero_is_preserved_as_the_documented_unbounded_escape_hatch() {
    let wal = WalConfigBuilder::new()
        .max_append_block_ms(0)
        .acquire_timeout_ms(0)
        .build();

    let system_config = wal_system_config_from(wal, None, None);

    assert_eq!(system_config.max_append_block_ms, 0);
    assert_eq!(system_config.acquire_timeout_ms, 0);
}

/// End to end: the values a user sets must be the values the running WAL
/// and its coordinator actually enforce.
#[test]
fn configured_bounds_reach_the_live_wal_and_coordinator() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .durability_mode(DurabilityMode::GroupCommit {
                    max_batch_size: 8,
                    max_delay_ms: 5,
                })
                .max_append_block_ms(4_321)
                .acquire_timeout_ms(9_876)
                .build(),
        )
        .build();

    let db = AletheiaDB::with_unified_config(config).expect("database construction");

    assert_eq!(
        db.wal.max_append_block_ms(),
        4_321,
        "the configured append bound never reached the WAL"
    );
    let coordinator = db
        .wal
        .group_commit_coordinator()
        .expect("GroupCommit mode builds a coordinator");
    assert_eq!(
        coordinator.acquire_timeout_ms(),
        9_876,
        "the configured acquisition bound never reached the group-commit coordinator \
             (it was discarded by `GroupCommitCoordinator::new`)"
    );
}
