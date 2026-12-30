//! A build refuses a directory with index files that it cannot read (ADR-0095).
//!
//! The log deletes what an index save holds. So a build that ignores a newer
//! index file opens with a part of the data, and its next save makes that final.
//! 0.6.0 does so. It refuses a newer version of the log, so this build writes one
//! before it changes an index file.

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::storage::index_persistence::formats::IndexManifest;
use aletheiadb::storage::index_persistence::manifest::{load_manifest, save_manifest};
use aletheiadb::{AletheiaDB, AletheiaDBConfig, NodeId, PropertyMapBuilder};
use std::path::{Path, PathBuf};

/// The newest version of the log that 0.6.0 reads.
const NEWEST_LOG_OF_0_6: u8 = 18;

fn config(dir: &Path) -> AletheiaDBConfig {
    durable_config_for_data_dir(dir)
}

fn segments(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir.join("wal"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
        .collect();
    paths.sort();
    paths
}

/// Whether 0.6.0 refuses the log: it reads every segment at open.
fn refused_by_0_6(dir: &Path) -> bool {
    segments(dir)
        .iter()
        .any(|path| std::fs::read(path).unwrap()[4] > NEWEST_LOG_OF_0_6)
}

/// A directory as 0.6.0 leaves it: a log of version 17 and no newer segment.
/// The entries of versions 17 and 19 are the same.
fn directory_of_0_6(dir: &Path) {
    let mut config = config(dir);
    config.persistence.enabled = false;
    let db = AletheiaDB::with_unified_config(config).unwrap();
    db.create_node("N", PropertyMapBuilder::new().insert("v", 1i64).build())
        .unwrap();
    drop(db);
    for path in segments(dir) {
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[4] = 17;
        std::fs::write(&path, bytes).unwrap();
    }
    assert!(!refused_by_0_6(dir));
}

#[test]
fn an_open_without_a_write_marks_the_log_one_time() {
    let dir = tempfile::tempdir().unwrap();
    directory_of_0_6(dir.path());

    // The close saves the replayed entries to index files of the new format.
    drop(AletheiaDB::with_unified_config(config(dir.path())).unwrap());
    assert!(refused_by_0_6(dir.path()));
    let marked = segments(dir.path());

    let db = AletheiaDB::with_unified_config(config(dir.path())).unwrap();
    assert_eq!(db.node_count(), 1);
    drop(db);
    assert_eq!(
        segments(dir.path()),
        marked,
        "a second open adds no segment"
    );
}

#[test]
fn the_mark_is_there_before_the_first_save() {
    let dir = tempfile::tempdir().unwrap();
    directory_of_0_6(dir.path());
    for load_on_startup in [false, true] {
        let mut config = config(dir.path());
        config.persistence.load_on_startup = load_on_startup;
        let db = AletheiaDB::with_unified_config(config).unwrap();
        assert!(refused_by_0_6(dir.path()), "load: {load_on_startup}");
        db.simulate_crash();
    }
}

#[test]
fn a_new_database_starts_with_the_mark() {
    let dir = tempfile::tempdir().unwrap();
    let db = AletheiaDB::with_unified_config(config(dir.path())).unwrap();
    assert!(segments(dir.path()).is_empty(), "nothing to protect yet");
    db.create_node("N", PropertyMapBuilder::new().build())
        .unwrap();
    assert!(refused_by_0_6(dir.path()));
}

#[test]
fn a_manifest_of_a_newer_version_stops_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = AletheiaDB::with_unified_config(config(dir.path())).unwrap();
    db.create_node("N", PropertyMapBuilder::new().insert("v", 1i64).build())
        .unwrap();
    db.persist_indexes().unwrap();
    drop(db);

    let path = dir.path().join("indexes/indexes/manifest.idx");
    let good = load_manifest(&path).unwrap();
    let newer = IndexManifest {
        version: 999,
        ..good.clone()
    };
    save_manifest(&newer, &path).unwrap();
    let before = std::fs::read(&path).unwrap();

    let Err(error) = AletheiaDB::with_unified_config(config(dir.path())) else {
        panic!("an open that ignores the index files loses data");
    };
    let error = error.to_string();
    assert!(error.contains("newer version of AletheiaDB"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), before, "nothing was written");

    save_manifest(&good, &path).unwrap();
    let db = AletheiaDB::with_unified_config(config(dir.path())).unwrap();
    db.get_node(NodeId::new(0).unwrap()).unwrap();
}
