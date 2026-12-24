use aletheiadb::config::AletheiaDBConfig;
use aletheiadb::core::id::{EdgeId, NodeId, VersionId};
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
                .wal_dir(wal_dir)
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
        println!("Node count after recovery: {count}");

        assert_eq!(
            count, 10,
            "Data loss detected! Expected 10 nodes (from WAL), found {count}"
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

/// The version ids of the current node and edge states, in entity order.
fn current_version_ids(db: &AletheiaDB, nodes: &[NodeId], edges: &[EdgeId]) -> Vec<VersionId> {
    let nodes = nodes
        .iter()
        .map(|id| db.get_node(*id).unwrap().current_version);
    let edges = edges
        .iter()
        .map(|id| db.get_edge(*id).unwrap().current_version);
    nodes.chain(edges).collect()
}

/// Every history version id, in entity order.
fn history_version_ids(db: &AletheiaDB, nodes: &[NodeId], edges: &[EdgeId]) -> Vec<VersionId> {
    let mut ids = Vec::new();
    for id in nodes {
        let history = db.get_node_history(*id).unwrap();
        ids.extend(history.versions.iter().map(|v| v.version_id));
    }
    for id in edges {
        let history = db.get_edge_history(*id).unwrap();
        ids.extend(history.versions.iter().map(|v| v.version_id));
    }
    ids
}

/// A refused write uses up a version id, and transactions can commit in
/// another order than they took their ids. Replay must still give each create
/// the id that the live database gave it (Issue #4143).
#[test]
fn replay_keeps_the_version_id_of_each_create() {
    let dir = TempDir::new().unwrap();
    let props = |k: i64| PropertyMapBuilder::new().insert("k", k).build();
    let missing = NodeId::new(998).unwrap();

    let (nodes, edges, current, history) = {
        let db = AletheiaDB::with_unified_config(wal_only_config(&dir)).unwrap();
        db.create_edge(missing, missing, "CITES", props(0))
            .unwrap_err();
        let first = db.create_node("Doc", props(1)).unwrap();

        // `early` takes its ids first and commits last.
        let mut early = db.write_transaction().unwrap();
        let second = early.create_node("Doc", props(2)).unwrap();
        let early_edge = early.create_edge(first, second, "CITES", props(3)).unwrap();
        let third = db.create_node("Doc", props(4)).unwrap();
        let late_edge = db.create_edge(third, first, "CITES", props(5)).unwrap();
        early.commit().unwrap();

        db.write(|tx| tx.update_node(third, props(6))).unwrap();
        let nodes = vec![first, second, third];
        let edges = vec![early_edge, late_edge];
        let current = current_version_ids(&db, &nodes, &edges);
        let history = history_version_ids(&db, &nodes, &edges);
        db.simulate_crash();
        (nodes, edges, current, history)
    };

    // Two reopens: the second replays the same log again.
    for _ in 0..2 {
        let db = AletheiaDB::with_unified_config(wal_only_config(&dir)).unwrap();
        assert_eq!(current_version_ids(&db, &nodes, &edges), current);
        assert_eq!(history_version_ids(&db, &nodes, &edges), history);
        db.simulate_crash();
    }
}

/// Concurrent writers take version ids in one order and commit in another.
/// After a crash, each fact must have the ids that its writer saw, and so must
/// the history (Issue #4143).
#[test]
fn replay_keeps_version_ids_of_concurrent_creates_and_updates() {
    let dir = TempDir::new().unwrap();
    let props = |k: i64| PropertyMapBuilder::new().insert("k", k).build();
    let db = AletheiaDB::with_unified_config(wal_only_config(&dir)).unwrap();
    let nodes: Vec<NodeId> = std::thread::scope(|scope| {
        let writers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let write = |k| {
                        let id = db.create_node("Doc", props(k)).unwrap();
                        db.write(|tx| tx.update_node(id, props(-k))).unwrap();
                        id
                    };
                    (1..=100).map(write).collect::<Vec<_>>()
                })
            })
            .collect();
        writers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    });
    let expected = history_version_ids(&db, &nodes, &[]);
    assert_eq!(expected.len(), 800);
    db.simulate_crash();

    let db = AletheiaDB::with_unified_config(wal_only_config(&dir)).unwrap();
    assert_eq!(history_version_ids(&db, &nodes, &[]), expected);
}
