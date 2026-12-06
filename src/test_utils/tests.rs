use super::*;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_create_test_db_cleanup() {
    let temp_dir_path;
    {
        let (_temp_dir, db) = create_test_db().unwrap();
        temp_dir_path = _temp_dir.path().to_path_buf();

        // Directory should exist while in scope
        assert!(temp_dir_path.exists());

        // Should be able to use the database
        let node_id = db
            .create_node("Person", PropertyMapBuilder::new().build())
            .unwrap();
        assert_eq!(db.node_count(), 1);
        let node = db.get_node(node_id).unwrap();
        assert_eq!(node.id, node_id);
    }

    // Directory should be cleaned up after TempDir is dropped
    assert!(!temp_dir_path.exists());
}

#[test]
fn test_create_test_db_with_config_cleanup() {
    let config = AletheiaDBConfig::builder()
        .wal(WalConfigBuilder::new().num_stripes(8).unwrap().build())
        .build();

    let temp_dir_path;
    {
        let (_temp_dir, db) = create_test_db_with_config(config).unwrap();
        temp_dir_path = _temp_dir.path().to_path_buf();

        assert!(temp_dir_path.exists());

        let _node_id = db
            .create_node("Person", PropertyMapBuilder::new().build())
            .unwrap();
        assert_eq!(db.node_count(), 1);
    }

    assert!(!temp_dir_path.exists());
}

/// T1: `unique_wal_dir()` returns DISTINCT paths across two calls, each an
/// existing empty directory.
#[test]
fn test_unique_wal_dir_returns_distinct_existing_dirs() {
    let a = unique_wal_dir();
    let b = unique_wal_dir();

    assert!(a.path().exists(), "first unique_wal_dir should exist");
    assert!(b.path().exists(), "second unique_wal_dir should exist");
    assert_ne!(
        a.path(),
        b.path(),
        "two unique_wal_dir() calls must return distinct paths"
    );

    // Each is a fresh, empty directory.
    assert_eq!(
        std::fs::read_dir(a.path()).unwrap().count(),
        0,
        "first unique_wal_dir should start empty"
    );
    assert_eq!(
        std::fs::read_dir(b.path()).unwrap().count(),
        0,
        "second unique_wal_dir should start empty"
    );

    // `unique_data_dir()` behaves the same and is distinct from the wal dirs.
    let d = unique_data_dir();
    assert!(d.path().exists());
    assert_ne!(d.path(), a.path());
    assert_ne!(d.path(), b.path());
}

/// T2: two databases built with `unique_wal_dir()` do NOT cross-pollute.
///
/// DB A writes into its own isolated WAL dir and drops; DB B writes into a
/// DIFFERENT isolated WAL dir, drops, and is reopened via WAL replay. B must
/// see only its own data and must NOT hard-error decoding A's segments
/// (the `CorruptedData("Unknown WAL operation type")` cross-pollution
/// symptom from Issue #3500).
#[test]
fn test_unique_wal_dir_prevents_cross_pollution() {
    fn durable_config(home: &std::path::Path) -> AletheiaDBConfig {
        AletheiaDBConfig::builder()
            .wal(WalConfigBuilder::new().wal_dir(home.join("wal")).build())
            .persistence(PersistenceConfig {
                enabled: true,
                data_dir: home.join("data"),
                load_on_startup: true,
                ..Default::default()
            })
            .build()
    }

    // DB A: write 3 nodes into its own isolated WAL dir, then drop.
    let home_a = unique_wal_dir();
    {
        let db = AletheiaDB::with_unified_config(durable_config(home_a.path())).unwrap();
        for _ in 0..3 {
            db.create_node("A", PropertyMapBuilder::new().build())
                .unwrap();
        }
    }

    // DB B: write 5 nodes into a DIFFERENT isolated WAL dir, then drop.
    let home_b = unique_wal_dir();
    {
        let db = AletheiaDB::with_unified_config(durable_config(home_b.path())).unwrap();
        for _ in 0..5 {
            db.create_node("B", PropertyMapBuilder::new().build())
                .unwrap();
        }
    }

    // Force B to reconstruct from its WAL by removing its persisted indexes,
    // then reopen. With isolated dirs this decodes ONLY B's segments.
    std::fs::remove_dir_all(home_b.path().join("data").join("indexes")).ok();
    let db_b = AletheiaDB::with_unified_config(durable_config(home_b.path()))
        .expect("reopening B must not decode A's segments (no CorruptedData)");

    assert_eq!(
        db_b.node_count(),
        5,
        "DB B must see only its own 5 nodes, never A's segments"
    );
}
