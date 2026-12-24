//! What a reopened store holds in memory, and that the smaller startup read
//! still recovers all data.

use crate::config::{WalConfigBuilder, durable_config_for_data_dir};
use crate::core::property::{PropertyMap, PropertyMapBuilder, PropertyValue};
use crate::core::version::VersionData;
use crate::storage::wal::{DurabilityMode, LSN};
use crate::{AletheiaDB, WriteOps};
use std::path::Path;
use tempfile::TempDir;

fn open(dir: &Path) -> AletheiaDB {
    let mut config = durable_config_for_data_dir(dir);
    config.wal = WalConfigBuilder::new()
        .wal_dir(config.wal.wal_dir.clone())
        .durability_mode(DurabilityMode::Synchronous)
        .build();
    config.persistence.persist_on_shutdown = false;
    AletheiaDB::with_unified_config(config).expect("open")
}

fn person(name: &str) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert("name", name)
        .insert("score", 7)
        .build()
}

fn anchor(data: &VersionData) -> &PropertyMap {
    match data {
        VersionData::Anchor { properties, .. } => properties,
        VersionData::Delta { .. } => panic!("expected an anchor"),
    }
}

#[test]
fn reopened_entity_shares_its_properties_with_its_current_version() {
    let tmp = TempDir::new().expect("tempdir");
    let (node, edge) = {
        let db = open(tmp.path());
        let node = db.create_node("Person", person("a")).expect("node");
        let edge = db
            .create_edge(node, node, "KNOWS", person("e"))
            .expect("edge");
        db.persist_indexes().expect("persist");
        (node, edge)
    };

    let db = open(tmp.path());
    let history = db.historical.read();
    let current = db.get_node(node).expect("node");
    let version = history.get_node_version(current.current_version).unwrap();
    assert!(anchor(&version.data).shares_storage_with(&current.properties));
    let current = db.get_edge(edge).expect("edge");
    let version = history.get_edge_version(current.current_version).unwrap();
    assert!(anchor(&version.data).shares_storage_with(&current.properties));
}

#[test]
fn write_after_reopen_leaves_the_shared_version_unchanged() {
    let tmp = TempDir::new().expect("tempdir");
    let node = {
        let db = open(tmp.path());
        let node = db.create_node("Person", person("before")).expect("node");
        db.persist_indexes().expect("persist");
        node
    };

    let db = open(tmp.path());
    let old = db.get_node(node).expect("node").current_version;
    db.write(|tx| tx.update_node(node, person("after")))
        .expect("update");
    let name = |map: &PropertyMap| {
        map.get("name")
            .and_then(PropertyValue::as_str)
            .map(str::to_owned)
    };
    assert_eq!(
        name(&db.get_node(node).expect("node").properties).as_deref(),
        Some("after")
    );
    let history = db.historical.read();
    let version = history.get_node_version(old).unwrap();
    assert_eq!(name(anchor(&version.data)).as_deref(), Some("before"));
}

/// The entries below the snapshot are released at startup. The tail, the LSN
/// allocator and a constraint declared below the snapshot must not notice.
#[test]
fn reopen_keeps_tail_constraint_and_lsn_order() {
    let tmp = TempDir::new().expect("tempdir");
    let last_lsn = {
        let db = open(tmp.path());
        db.unique_constraint("Person", "name")
            .enable()
            .expect("constraint");
        db.create_node("Person", person("base")).expect("node");
        db.persist_indexes().expect("persist");
        db.create_node("Person", person("tail")).expect("node");
        let last = db.wal.current_lsn();
        db.simulate_crash();
        last
    };

    let db = open(tmp.path());
    assert_eq!(db.node_count(), 2);
    assert!(db.wal.current_lsn() >= last_lsn, "no LSN is used twice");
    for taken in ["base", "tail"] {
        assert!(
            db.create_node("Person", person(taken)).is_err(),
            "the constraint must still hold for {taken}"
        );
    }
}

/// With every entry below the snapshot, no entry is left to give the max LSN.
#[test]
fn reopen_with_no_tail_does_not_reuse_an_lsn() {
    let tmp = TempDir::new().expect("tempdir");
    let next = {
        let db = open(tmp.path());
        for n in 0..5 {
            db.create_node("Person", person(&n.to_string()))
                .expect("node");
        }
        db.persist_indexes().expect("persist");
        let next = db.wal.current_lsn();
        db.simulate_crash();
        next
    };
    let db = open(tmp.path());
    assert!(next > LSN::initial());
    assert!(db.wal.current_lsn() >= next);
    assert_eq!(db.node_count(), 5);
}

/// A readable manifest promises a snapshot. If the snapshot then does not
/// load, the entries that the first read released come from the log again.
#[test]
fn reopen_reads_the_whole_log_when_the_snapshot_does_not_load() {
    let tmp = TempDir::new().expect("tempdir");
    let interner = {
        let db = open(tmp.path());
        db.create_node("Person", person("base")).expect("node");
        db.persist_indexes().expect("persist");
        let manager = db.persistence_manager.as_ref().expect("manager");
        assert!(manager.manifest_lsn_on_disk().is_some());
        let (graph, history) = (
            manager.graph_path().join("adjacency.idx"),
            manager.temporal_path().join("versions.idx"),
        );
        let interner = manager.interner_path();
        db.simulate_crash();
        std::fs::remove_file(graph).expect("remove graph index");
        std::fs::remove_file(history).expect("remove history index");
        interner
    };
    std::fs::write(&interner, b"not an interner file").expect("corrupt interner");

    let db = open(tmp.path());
    assert_eq!(db.node_count(), 1);
}
