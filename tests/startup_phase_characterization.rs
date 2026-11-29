//! Characterization tests for startup branches (Issue #3885).
//!
//! These tests record the current startup behavior so that the split of
//! `with_unified_config` into phases does not change it.

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use tempfile::tempdir;

fn config(dir: &std::path::Path, persistence: bool, load_on_startup: bool) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .wal(WalConfigBuilder::new().wal_dir(dir.join("wal")).build())
        .persistence(PersistenceConfig {
            enabled: persistence,
            data_dir: dir.join("indexes"),
            load_on_startup,
            ..Default::default()
        })
        .build()
}

fn person(name: &str) -> aletheiadb::core::property::PropertyMap {
    PropertyMapBuilder::new().insert("name", name).build()
}

/// Persistence on and `load_on_startup` off: open does not load or replay.
#[test]
fn persistence_without_load_on_startup_does_not_replay() {
    let dir = tempdir().unwrap();
    {
        let db = AletheiaDB::with_unified_config(config(dir.path(), true, false)).unwrap();
        db.create_node("Person", person("Alice")).unwrap();
        assert_eq!(db.node_count(), 1);
    }
    let db = AletheiaDB::with_unified_config(config(dir.path(), true, false)).unwrap();
    assert_eq!(db.node_count(), 0);
}

/// WAL only: open replays the full WAL, and new ids come after replayed ids.
#[test]
fn wal_only_reopen_replays_and_advances_ids() {
    let dir = tempdir().unwrap();
    let first = {
        let db = AletheiaDB::with_unified_config(config(dir.path(), false, false)).unwrap();
        let a = db.create_node("Person", person("Alice")).unwrap();
        let b = db.create_node("Person", person("Bob")).unwrap();
        db.create_edge(a, b, "KNOWS", PropertyMapBuilder::new().build())
            .unwrap();
        b
    };
    let db = AletheiaDB::with_unified_config(config(dir.path(), false, false)).unwrap();
    assert_eq!(db.node_count(), 2);
    assert_eq!(db.edge_count(), 1);
    let c = db.create_node("Person", person("Carol")).unwrap();
    assert!(c.as_u64() > first.as_u64());
}

/// Persistence on and `load_on_startup` on: open restores the snapshot and
/// the writes after it. The background worker can also persist Bob, so this
/// test checks the result, not which path restored Bob.
#[test]
fn persistence_reopen_replays_tail_after_snapshot() {
    let dir = tempdir().unwrap();
    {
        let db = AletheiaDB::with_unified_config(config(dir.path(), true, true)).unwrap();
        db.create_node("Person", person("Alice")).unwrap();
        db.persist_indexes().unwrap();
        db.create_node("Person", person("Bob")).unwrap();
    }
    let db = AletheiaDB::with_unified_config(config(dir.path(), true, true)).unwrap();
    assert_eq!(db.node_count(), 2);
}

/// A replication address with no token makes open fail. There is no
/// anonymous fallback.
#[test]
fn replication_without_token_fails_fast() {
    let dir = tempdir().unwrap();
    let mut cfg = config(dir.path(), true, true);
    cfg.replication = aletheiadb::config::ReplicationConfigBuilder::new()
        .listen_addr("127.0.0.1:0")
        .build();
    let err = AletheiaDB::with_unified_config(cfg).unwrap_err();
    assert!(
        err.to_string().contains("replication config error"),
        "unexpected error: {err}"
    );
}
