//! The write-ahead log deletes an old segment only when a saved index snapshot
//! holds everything in it. Until then the segment is the only copy of
//! acknowledged commits.

#![cfg(not(target_arch = "wasm32"))]

use std::path::Path;
use std::time::{Duration, Instant};

use aletheiadb::config::{WalConfig, WalConfigBuilder, durable_config_for_data_dir};
use aletheiadb::encryption::config::KeyProviderConfig;
use aletheiadb::encryption::key_provider::FileKeyProvider;
use aletheiadb::{AletheiaDB, AletheiaDBConfig, PropertyMapBuilder};
use tempfile::TempDir;

/// Small segments, so that a few hundred nodes fill many of them.
const SEGMENT_SIZE: usize = 4 * 1024;
const RETAIN: usize = 2;

fn small_segments(mut wal: WalConfig) -> WalConfig {
    wal.segment_size = SEGMENT_SIZE;
    wal.segments_to_retain = RETAIN;
    wal
}

/// A durable config. The background worker does not save on its own within the
/// time that a test takes.
fn config(root: &Path) -> AletheiaDBConfig {
    let mut config = durable_config_for_data_dir(root);
    config.wal = small_segments(config.wal);
    let policies = &mut config.persistence.policies;
    policies.vector.mutation_threshold = u32::MAX;
    policies.graph.mutation_threshold = u32::MAX;
    policies.temporal.version_threshold = u32::MAX;
    policies.strings.new_strings_threshold = u32::MAX;
    config
}

fn open(root: &Path) -> AletheiaDB {
    AletheiaDB::with_unified_config(config(root)).expect("open")
}

fn add_items(db: &AletheiaDB, count: usize) {
    for n in 0..count {
        let properties = PropertyMapBuilder::new().insert("n", n as i64).build();
        db.create_node("Item", properties).expect("create node");
    }
}

fn add_person(db: &AletheiaDB, email: &str) -> aletheiadb::Result<aletheiadb::NodeId> {
    let properties = PropertyMapBuilder::new().insert("email", email).build();
    db.create_node("Person", properties)
}

fn segments(wal_dir: &Path) -> Vec<u64> {
    let mut ids: Vec<u64> = std::fs::read_dir(wal_dir)
        .expect("wal dir")
        .filter_map(|entry| {
            let path = entry.expect("entry").path();
            let is_log = path.extension().is_some_and(|ext| ext == "log");
            is_log.then(|| path.file_stem()?.to_str()?.parse().ok())?
        })
        .collect();
    ids.sort_unstable();
    ids
}

/// Fills segments and saves, until the first segments are due for deletion.
fn fill_and_save(db: &AletheiaDB) {
    add_items(db, 300);
    db.persist_indexes().expect("persist");
    add_items(db, 300);
}

#[test]
fn a_crash_before_the_first_save_loses_no_commit() {
    let dir = TempDir::new().expect("tempdir");
    let db = open(dir.path());
    add_items(&db, 500);
    db.simulate_crash();

    assert_eq!(open(dir.path()).node_count(), 500);
}

#[test]
fn a_crash_after_a_save_loses_no_later_commit() {
    let dir = TempDir::new().expect("tempdir");
    let db = open(dir.path());
    add_items(&db, 100);
    db.persist_indexes().expect("persist");
    add_items(&db, 500);
    db.simulate_crash();

    assert_eq!(open(dir.path()).node_count(), 600);
}

/// Without index files the log is the only copy, also after a clean close.
#[test]
fn a_database_with_only_a_log_keeps_the_whole_log() {
    let dir = TempDir::new().expect("tempdir");
    let wal = || {
        small_segments(
            WalConfigBuilder::new()
                .wal_dir(dir.path().to_path_buf())
                .build(),
        )
    };
    let db = AletheiaDB::with_wal_config(wal()).expect("open");
    add_items(&db, 500);
    drop(db);

    let db = AletheiaDB::with_wal_config(wal()).expect("reopen");
    assert_eq!(db.node_count(), 500);
}

#[test]
fn a_save_lets_the_log_delete_old_segments() {
    let dir = TempDir::new().expect("tempdir");
    let wal_dir = config(dir.path()).wal.wal_dir;
    let db = open(dir.path());
    add_items(&db, 300);
    let before = segments(&wal_dir);
    assert!(before.len() > 2 * RETAIN, "segments: {before:?}");
    db.persist_indexes().expect("persist");
    // Only the retained segments and the active one are left, with no more
    // writes.
    assert_eq!(segments(&wal_dir), before[before.len() - RETAIN - 1..]);
    add_items(&db, 100);
    db.simulate_crash();

    assert_eq!(open(dir.path()).node_count(), 400);
}

/// The background worker saves too, and so does a close.
#[test]
fn each_kind_of_save_shrinks_the_log() {
    let dir = TempDir::new().expect("tempdir");
    let mut config = config(dir.path());
    let wal_dir = config.wal.wal_dir.clone();
    config.persistence.policies.graph.mutation_threshold = 300;
    config.persistence.policies.temporal.version_threshold = 300;
    config.persistence.policies.strings.new_strings_threshold = 1;
    let db = AletheiaDB::with_unified_config(config).expect("open");
    add_items(&db, 300);
    let before = segments(&wal_dir);
    let deadline = Instant::now() + Duration::from_secs(60);
    while segments(&wal_dir).len() > RETAIN + 1 {
        assert!(Instant::now() < deadline, "the worker deleted nothing");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(before.len() > 2 * RETAIN, "segments: {before:?}");

    add_items(&db, 200);
    assert!(segments(&wal_dir).len() > RETAIN + 1);
    drop(db);
    assert_eq!(segments(&wal_dir).len(), RETAIN + 1);
    assert_eq!(open(dir.path()).node_count(), 500);
}

/// Saves delete segments while other threads commit. A crash then loses no
/// acknowledged commit.
#[test]
fn saves_and_commits_at_the_same_time_lose_nothing() {
    let dir = TempDir::new().expect("tempdir");
    let db = open(dir.path());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| add_items(&db, 200));
        }
        for _ in 0..20 {
            db.persist_indexes().expect("persist");
        }
    });
    db.simulate_crash();

    assert_eq!(open(dir.path()).node_count(), 800);
}

/// The last segment of a process gets no metadata file. A later process must
/// still be able to delete it.
#[test]
fn segments_of_earlier_processes_are_deleted_too() {
    let dir = TempDir::new().expect("tempdir");
    let wal_dir = config(dir.path()).wal.wal_dir;
    for _ in 0..4 {
        let db = open(dir.path());
        add_items(&db, 3);
        db.simulate_crash();
    }
    let old = segments(&wal_dir);
    let db = open(dir.path());
    fill_and_save(&db);

    let left = segments(&wal_dir);
    assert!(
        old.iter().all(|id| !left.contains(id)),
        "{old:?} still in {left:?}"
    );
}

/// An index snapshot does not hold the unique constraints. Only the log does.
#[test]
fn a_unique_constraint_outlives_the_segments_around_it() {
    let dir = TempDir::new().expect("tempdir");
    let wal_dir = config(dir.path()).wal.wal_dir;
    let db = open(dir.path());
    db.unique_constraint("Person", "email")
        .enable()
        .expect("enable");
    add_person(&db, "a@example.com").expect("first");
    // Two rounds, one in each process: the second one finds the record on disk.
    fill_and_save(&db);
    db.simulate_crash();
    let db = open(dir.path());
    fill_and_save(&db);
    let left = segments(&wal_dir);
    assert!(
        left.windows(2).any(|pair| pair[1] > pair[0] + 1),
        "no segment was deleted: {left:?}"
    );
    drop(db);

    let db = open(dir.path());
    assert_eq!(
        db.list_unique_constraints(),
        [("Person".to_string(), "email".to_string())]
    );
    add_person(&db, "a@example.com").expect_err("a duplicate");
}

#[test]
fn a_dropped_unique_constraint_stays_dropped() {
    let dir = TempDir::new().expect("tempdir");
    let db = open(dir.path());
    db.unique_constraint("Person", "email")
        .enable()
        .expect("enable");
    add_items(&db, 300);
    db.disable_unique_constraint("Person", "email")
        .expect("disable");
    fill_and_save(&db);
    drop(db);

    let db = open(dir.path());
    assert!(db.list_unique_constraints().is_empty());
}

/// A key change deletes every segment of the old key, and with them the
/// constraint records.
#[test]
fn unique_constraints_outlive_each_key_change() {
    let dir = TempDir::new().expect("tempdir");
    let key = |name: &str| {
        let path = dir.path().join(name);
        FileKeyProvider::generate_key_file(&path).expect("key file");
        KeyProviderConfig::File { path }
    };
    let root = dir.path().join("db");
    let expected = [("Person".to_string(), "email".to_string())];

    let mut db = open(&root);
    db.unique_constraint("Person", "email")
        .enable()
        .expect("enable");
    db.unique_constraint("Person", "phone")
        .enable()
        .expect("enable");
    db.disable_unique_constraint("Person", "phone")
        .expect("disable");
    add_person(&db, "a@example.com").expect("first");
    db.enable_encryption(key("first")).expect("encrypt");
    drop(db);

    let db = open(&root);
    assert_eq!(db.list_unique_constraints(), expected, "after the enable");
    db.rotate_index_keys(key("second")).expect("rotate");
    drop(db);

    let mut db = open(&root);
    assert_eq!(db.list_unique_constraints(), expected, "after the rotation");
    db.disable_encryption().expect("decrypt");
    drop(db);

    let db = open(&root);
    assert_eq!(db.list_unique_constraints(), expected, "after the disable");
    add_person(&db, "a@example.com").expect_err("a duplicate");
}
