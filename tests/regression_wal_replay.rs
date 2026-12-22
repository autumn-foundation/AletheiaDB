use aletheiadb::config::AletheiaDBConfig;
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::{AletheiaDB, PropertyMapBuilder, WriteOps};
use tempfile::TempDir;

#[test]
fn test_repro_data_loss_missing_wal_replay() {
    let temp_dir = TempDir::new().unwrap();
    let data_dir = temp_dir.path().join("data");
    let wal_dir = temp_dir.path().join("wal");

    let config = AletheiaDBConfig::builder()
        .wal(
            aletheiadb::config::WalConfigBuilder::new()
                .wal_dir(wal_dir.clone())
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: data_dir.clone(),
            load_on_startup: true,
            ..Default::default()
        })
        .build();

    // 1. Create DB and write data (persisted to WAL)
    {
        let db = AletheiaDB::with_unified_config(config.clone()).unwrap();

        for i in 0..10 {
            db.create_node(
                "Person",
                PropertyMapBuilder::new().insert("id", i as i64).build(),
            )
            .unwrap();
        }

        // Graceful shutdown (flushes WAL)
    }

    // 2. SIMULATE INDEX CORRUPTION / LOSS
    // Remove the 'indexes' directory but KEEP the 'wal' directory.
    // This simulates a scenario where we want to recover from WAL because indexes are gone or stale.
    // Or simply the first start after enabling persistence on an existing WAL-only DB.
    let indexes_path = data_dir.join("indexes");
    if indexes_path.exists() {
        std::fs::remove_dir_all(&indexes_path).unwrap();
    }

    // 3. Reopen DB
    // Since indexes are missing, it should fallback to full WAL replay.
    // If WAL replay is missing, we get 0 nodes.
    {
        let db = AletheiaDB::with_unified_config(config).unwrap();

        let count = db.node_count();
        println!("Node count after recovery: {}", count);

        assert_eq!(
            count, 10,
            "Data loss detected! Expected 10 nodes (from WAL), found {}",
            count
        );
    }
}

/// Reopens a database from its WAL alone and returns it with its directory.
fn wal_only_config(dir: &TempDir) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .wal(
            aletheiadb::config::WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: false,
            data_dir: dir.path().join("data"),
            ..Default::default()
        })
        .build()
}

/// A transaction takes the version id of an update when it buffers the
/// update. A create that commits before it has a larger id, but the WAL does
/// not log a create's id. Replay must not give the create the id that the
/// later update logged: the update would then be lost from history.
#[test]
fn replay_keeps_an_update_that_took_its_version_id_before_another_commit() {
    let dir = TempDir::new().unwrap();
    let props = |k: i64| PropertyMapBuilder::new().insert("k", k).build();
    let a = {
        let db = AletheiaDB::with_unified_config(wal_only_config(&dir)).unwrap();
        let a = db.create_node("Doc", props(1)).unwrap();
        let mut early = db.write_transaction().unwrap();
        early.update_node(a, props(2)).unwrap();
        db.create_node("Doc", props(10)).unwrap();
        early.commit().unwrap();
        assert_eq!(db.get_node_history(a).unwrap().versions.len(), 2);
        a
    };
    let db = AletheiaDB::with_unified_config(wal_only_config(&dir)).unwrap();
    assert_eq!(db.node_count(), 2);
    assert_eq!(db.get_node(a).unwrap().properties, props(2));
    assert_eq!(db.get_node_history(a).unwrap().versions.len(), 2);
}
