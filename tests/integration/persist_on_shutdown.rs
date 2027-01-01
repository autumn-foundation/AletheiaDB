//! `PersistenceConfig::persist_on_shutdown`: a handle can close without
//! rewriting the index files, and closing that way never loses a commit.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::{AletheiaDB, PropertyMapBuilder};

fn open(root: &Path, persist_on_shutdown: bool) -> AletheiaDB {
    let mut config = durable_config_for_data_dir(root);
    config.persistence.persist_on_shutdown = persist_on_shutdown;
    AletheiaDB::with_unified_config(config).expect("open")
}

fn add_people(db: &AletheiaDB, count: usize) {
    for n in 0..count {
        let properties = PropertyMapBuilder::new()
            .insert("name", format!("person-{n}"))
            .build();
        db.create_node("Person", properties).expect("create node");
    }
}

/// Every index file under `root`'s index directory. `writer.lock` is not one:
/// every open writes its pid there.
fn index_paths(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.join("indexes")];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.file_name().is_some_and(|name| name != "writer.lock") {
                files.push(path);
            }
        }
    }
    files
}

/// The modification time of every index file under `root`.
fn index_times(root: &Path) -> BTreeMap<PathBuf, SystemTime> {
    index_paths(root)
        .into_iter()
        .map(|path| {
            let modified = path.metadata().and_then(|m| m.modified()).expect("mtime");
            (path, modified)
        })
        .collect()
}

/// Dates every index file an hour back and returns the resulting times, so a
/// later rewrite shows even within one tick of the filesystem clock.
fn age_index_files(root: &Path) -> BTreeMap<PathBuf, SystemTime> {
    let past = SystemTime::now() - Duration::from_secs(3600);
    for path in index_paths(root) {
        let file = std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("open index file");
        file.set_modified(past).expect("set mtime");
    }
    let times = index_times(root);
    assert!(!times.is_empty(), "no index files under {}", root.display());
    times
}

#[test]
fn a_default_close_writes_the_index_files_only_when_something_is_new() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path(), true);
    add_people(&db, 3);
    drop(db);
    let before = age_index_files(dir.path());

    let db = open(dir.path(), true);
    assert_eq!(db.node_count(), 3);
    drop(db);
    assert_eq!(index_times(dir.path()), before);

    let db = open(dir.path(), true);
    add_people(&db, 1);
    drop(db);
    let after = index_times(dir.path());
    assert!(before.iter().all(|(path, time)| after[path] > *time));
    assert_eq!(open(dir.path(), false).node_count(), 4);
}

#[test]
fn a_read_with_shutdown_persist_off_leaves_the_index_files_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path(), true);
    add_people(&db, 3);
    drop(db);
    let before = age_index_files(dir.path());

    let db = open(dir.path(), false);
    assert_eq!(db.node_count(), 3);
    drop(db);

    assert_eq!(index_times(dir.path()), before);
}

#[test]
fn commits_survive_a_close_with_shutdown_persist_off() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path(), true);
    add_people(&db, 3);
    drop(db);

    // These commits reach only the WAL: the next open replays them on top of
    // the older index snapshot.
    let db = open(dir.path(), false);
    add_people(&db, 4);
    drop(db);

    assert_eq!(open(dir.path(), true).node_count(), 7);
}

#[test]
fn an_explicit_persist_still_writes_with_shutdown_persist_off() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path(), false);
    add_people(&db, 3);
    db.persist_indexes().expect("persist");
    let persisted = age_index_files(dir.path());
    drop(db);

    assert_eq!(index_times(dir.path()), persisted);
    assert_eq!(open(dir.path(), false).node_count(), 3);
}
