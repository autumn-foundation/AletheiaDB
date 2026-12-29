//! `PersistenceConfig::incremental_saves`: a save writes what changed to a new
//! sorted file. `history_flush::incremental_saves_change_no_answer` compares
//! the answers with those of full saves. These tests look at the files.

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::core::id::NodeId;
use aletheiadb::encryption::{EncryptionConfig, KeyProviderConfig};
use aletheiadb::{AletheiaDB, Error, PropertyMap, PropertyMapBuilder, WriteOps};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn try_open(dir: &Path, incremental: bool) -> Result<AletheiaDB, Error> {
    let mut config = durable_config_for_data_dir(dir);
    config.persistence.incremental_saves = incremental;
    AletheiaDB::with_unified_config(config)
}

fn open(dir: &Path, incremental: bool) -> AletheiaDB {
    try_open(dir, incremental).unwrap()
}

fn text(text: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("text", text).build()
}

fn read(db: &AletheiaDB, node: NodeId) -> String {
    let node = db.get_node(node).unwrap();
    node.properties
        .get("text")
        .unwrap()
        .as_str()
        .unwrap()
        .into()
}

/// Every file under `dir`, by its path from there.
fn files(dir: &Path) -> BTreeSet<PathBuf> {
    fn walk(root: &Path, dir: &Path, found: &mut BTreeSet<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, found);
            } else {
                found.insert(path.strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }
    let mut found = BTreeSet::new();
    walk(dir, dir, &mut found);
    found
}

fn find(dir: &Path, name: &str) -> Option<PathBuf> {
    files(dir)
        .into_iter()
        .find(|file| file.ends_with(name))
        .map(|file| dir.join(file))
}

const FULL: [&str; 2] = ["graph/adjacency.idx", "temporal/versions.idx"];

fn full_files(dir: &Path) -> usize {
    FULL.iter().filter(|file| find(dir, file).is_some()).count()
}

fn sorted_dir(dir: &Path) -> Option<PathBuf> {
    find(dir, "sorted/MANIFEST").map(|manifest| manifest.parent().unwrap().to_path_buf())
}

fn copy_dir(from: &Path, to: &Path) {
    for file in files(from) {
        let target = to.join(&file);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(from.join(&file), target).unwrap();
    }
}

/// A database that was saved with full files and closed.
fn full_database() -> (TempDir, NodeId) {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), false);
    let node = db.create_node("File", text("one")).unwrap();
    db.create_edge(node, node, "CALLS", text("edge")).unwrap();
    drop(db);
    (dir, node)
}

fn check(dir: &Path, incremental: bool, node: NodeId, expected: &str) {
    let db = open(dir, incremental);
    assert_eq!(read(&db, node), expected);
    assert_eq!((db.node_count(), db.edge_count()), (1, 1));
    drop(db);
    assert_eq!(sorted_dir(dir).is_some(), incremental);
    assert_eq!(full_files(dir), if incremental { 0 } else { 2 });
}

#[test]
fn the_setting_switches_the_files_at_open_both_ways() {
    let (dir, node) = full_database();
    assert_eq!(full_files(dir.path()), 2);
    for incremental in [true, true, false, false, true] {
        check(dir.path(), incremental, node, "one");
    }
}

#[test]
fn a_save_writes_only_what_changed() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), true);
    let nodes: Vec<_> = (0..20_000)
        .map(|i| (i, format!("text {i} {}", i * 7919)))
        .collect();
    let ids = db
        .write(|tx| {
            nodes
                .iter()
                .map(|(_, t)| tx.create_node("File", text(t)))
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap();
    db.persist_indexes().unwrap();
    let sorted = sorted_dir(dir.path()).unwrap();
    let size = || -> u64 {
        files(&sorted)
            .iter()
            .map(|file| std::fs::metadata(sorted.join(file)).unwrap().len())
            .sum()
    };
    let before = size();
    db.write(|tx| tx.update_node(ids[7], text("new"))).unwrap();
    db.persist_indexes().unwrap();
    let written = size() - before;
    assert!(written * 50 < before, "{written} bytes after {before}");
    // Nothing is new, so nothing is written.
    let files_before = files(&sorted);
    db.persist_indexes().unwrap();
    assert_eq!(files(&sorted), files_before);
}

#[test]
fn a_failed_save_is_made_up_for_by_the_next_one() {
    let (dir, node) = full_database();
    let db = open(dir.path(), true);
    let sorted = sorted_dir(dir.path()).unwrap();
    // A directory where the save writes a file. A rename of the whole store
    // would also fail the save, but Windows refuses it while files are open.
    let in_the_way = sorted.join("MANIFEST.tmp");
    db.write(|tx| tx.update_node(node, text("two"))).unwrap();
    let label = db.create_node("New label", text("three")).unwrap();
    std::fs::create_dir(&in_the_way).unwrap();
    assert!(db.persist_indexes().is_err());
    std::fs::remove_dir(&in_the_way).unwrap();
    db.persist_indexes().unwrap();
    // Replay starts after the save, so only the files have the writes.
    db.simulate_crash();
    let db = open(dir.path(), true);
    assert_eq!(read(&db, node), "two");
    assert_eq!(read(&db, label), "three");
    assert_eq!(db.get_node_history(node).unwrap().versions.len(), 2);
}

#[test]
fn a_switch_that_a_crash_cut_short_is_finished_at_the_next_open() {
    for incremental in [true, false] {
        // To sorted files: the store is there, but empty.
        let (dir, node) = full_database();
        let empty = tempfile::tempdir().unwrap();
        open(empty.path(), true).simulate_crash();
        let from = sorted_dir(empty.path());
        let index = find(dir.path(), FULL[0]).unwrap();
        let sorted = index.parent().unwrap().with_file_name("sorted");
        std::fs::create_dir_all(&sorted).unwrap();
        if let Some(from) = from {
            copy_dir(&from, &sorted);
        }
        check(dir.path(), incremental, node, "one");

        // To sorted files: complete, but the old full files are still there.
        let (dir, node) = full_database();
        let old = tempfile::tempdir().unwrap();
        copy_dir(dir.path(), old.path());
        let db = open(dir.path(), true);
        db.write(|tx| tx.update_node(node, text("two"))).unwrap();
        drop(db);
        for file in FULL {
            let file = find(old.path(), file).unwrap();
            let to = dir.path().join(file.strip_prefix(old.path()).unwrap());
            std::fs::copy(file, to).unwrap();
        }
        check(dir.path(), incremental, node, "two");

        // To full files: they are complete, and the store has lost its list.
        let (dir, node) = full_database();
        let sorted = find(dir.path(), FULL[0])
            .unwrap()
            .parent()
            .unwrap()
            .with_file_name("sorted");
        std::fs::create_dir_all(&sorted).unwrap();
        std::fs::write(sorted.join("left-over"), b"x").unwrap();
        let db = open(dir.path(), incremental);
        assert_eq!(read(&db, node), "one");
    }
}

#[test]
fn a_damaged_sorted_file_stops_the_open() {
    let (dir, node) = full_database();
    check(dir.path(), true, node, "one");
    let sorted = sorted_dir(dir.path()).unwrap();
    let healthy = tempfile::tempdir().unwrap();
    copy_dir(&sorted, healthy.path());
    for file in files(&sorted) {
        let path = sorted.join(&file);
        let mut bytes = std::fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        std::fs::write(&path, bytes).unwrap();
        for incremental in [true, false] {
            assert!(try_open(dir.path(), incremental).is_err(), "{file:?}");
        }
        copy_dir(healthy.path(), &sorted);
    }
    check(dir.path(), true, node, "one");
}

/// Bytes that compression leaves as they are, so that a search for them in a
/// file finds them.
fn noise(seed: u32) -> Vec<u8> {
    let mut state = 0x9E37_79B9 ^ seed.wrapping_mul(0x85EB_CA6B);
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (state >> 11) as u8
    };
    (0..2000).map(|_| next()).collect()
}

#[test]
fn key_changes_work_with_incremental_saves() {
    let (dir, node) = full_database();
    let keys = tempfile::tempdir().unwrap();
    let key = |name: &str, byte: u8| {
        let path = keys.path().join(name);
        std::fs::write(&path, [byte; 32]).unwrap();
        KeyProviderConfig::File { path }
    };
    let open_with = |key: Option<&KeyProviderConfig>| {
        let mut config = durable_config_for_data_dir(dir.path());
        config.persistence.incremental_saves = true;
        if let Some(key) = key {
            config.encryption = EncryptionConfig {
                enabled: true,
                key_provider: key.clone(),
                ..EncryptionConfig::default()
            };
        }
        AletheiaDB::with_unified_config(config).unwrap()
    };
    let has = |n: u32| {
        let needle = &noise(n)[..16];
        let sorted = sorted_dir(dir.path()).unwrap();
        files(&sorted).iter().any(|file| {
            let bytes = std::fs::read(sorted.join(file)).unwrap();
            bytes.windows(needle.len()).any(|w| w == needle)
        })
    };
    let set = |db: &AletheiaDB, n: u32| {
        let bytes = PropertyMapBuilder::new().insert("bytes", noise(n)).build();
        db.write(|tx| tx.update_node(node, bytes)).unwrap();
        db.persist_indexes().unwrap();
    };
    let bytes = |db: &AletheiaDB| {
        let node = db.get_node(node).unwrap();
        node.properties
            .get("bytes")
            .unwrap()
            .as_bytes()
            .unwrap()
            .to_vec()
    };
    let (first, second) = (key("first", 1), key("second", 2));

    let mut db = open_with(None);
    set(&db, 0);
    assert!(has(0));
    db.enable_encryption(first.clone()).unwrap();
    set(&db, 1);
    drop(db);

    let db = open_with(Some(&first));
    assert_eq!(bytes(&db), noise(1));
    assert!(sorted_dir(dir.path()).is_some());
    set(&db, 2);
    assert!(!(0..=2).any(&has));
    let status = db.index_rotation_status().unwrap();
    assert!(status.is_fully_rotated(), "{status:?}");
    // The manifest, the string table, the list of sorted files, and those.
    assert!(status.at_current >= 4, "{status:?}");
    let report = db.verify_index_decryptable().unwrap();
    assert_eq!((report.plaintext, report.decrypted_ok), (0, report.probed));
    db.rotate_index_keys(second.clone()).unwrap();
    set(&db, 3);
    drop(db);

    let mut db = open_with(Some(&second));
    assert_eq!(bytes(&db), noise(3));
    set(&db, 4);
    assert!(!(0..=4).any(&has));
    db.disable_encryption().unwrap();
    drop(db);

    let db = open_with(None);
    assert_eq!(bytes(&db), noise(4));
    assert!(has(4));
    assert_eq!(db.get_node_history(node).unwrap().versions.len(), 6);
}

#[test]
fn lost_sorted_files_stop_the_open() {
    let (dir, node) = full_database();
    check(dir.path(), true, node, "one");
    let sorted = sorted_dir(dir.path()).unwrap();
    std::fs::remove_file(sorted.join("MANIFEST")).unwrap();
    assert!(try_open(dir.path(), true).is_err());
    std::fs::remove_dir_all(&sorted).unwrap();
    assert!(try_open(dir.path(), true).is_err());
    assert!(try_open(dir.path(), false).is_err());
}

#[test]
fn a_save_of_an_open_that_loaded_nothing_replaces_the_sorted_files() {
    for (incremental, at_close) in [(true, true), (true, false), (false, true), (false, false)] {
        let (dir, node) = full_database();
        check(dir.path(), true, node, "one");
        let mut config = durable_config_for_data_dir(dir.path());
        config.persistence.incremental_saves = incremental;
        config.persistence.load_on_startup = false;
        let db = AletheiaDB::with_unified_config(config).unwrap();
        assert_eq!(db.node_count(), 0);
        if at_close {
            drop(db);
        } else {
            db.persist_indexes().unwrap();
            db.simulate_crash();
        }
        assert!(sorted_dir(dir.path()).is_none());
        assert_eq!(full_files(dir.path()), 2);
        assert_eq!(open(dir.path(), incremental).node_count(), 0);
    }
}

#[test]
fn a_save_by_an_older_version_next_to_sorted_files_stops_the_open() {
    let (dir, node) = full_database();
    let older = tempfile::tempdir().unwrap();
    copy_dir(dir.path(), older.path());
    check(dir.path(), true, node, "one");
    let db = open(older.path(), false);
    db.write(|tx| tx.update_node(node, text("two"))).unwrap();
    drop(db);
    for file in FULL.into_iter().chain(["indexes/manifest.idx"]) {
        let file = find(older.path(), file).unwrap();
        let to = dir.path().join(file.strip_prefix(older.path()).unwrap());
        std::fs::copy(file, to).unwrap();
    }
    for incremental in [true, false] {
        let error = try_open(dir.path(), incremental).unwrap_err().to_string();
        assert!(error.contains("older version"), "{error}");
    }
    std::fs::remove_dir_all(sorted_dir(dir.path()).unwrap()).unwrap();
    assert_eq!(read(&open(dir.path(), true), node), "two");
}
