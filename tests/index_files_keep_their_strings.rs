//! Index files keep their strings across processes (Issue #4021).
//!
//! Each index file stores interner ids, and one interner file resolves them.
//! The background worker saves each file on its own schedule. A later process
//! has another live interner order (Issue #3490). Before the fix, that process
//! saved the interner file in its own order while the graph and temporal files
//! from the earlier process stayed on disk. After a kill, the next open
//! resolved their ids to other strings: a property came back with the value
//! of another string, or under another key.
//!
//! A test simulates a process restart with `GLOBAL_INTERNER.clear()` and a
//! kill with `std::mem::forget(db)`, so no shutdown persist runs.

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::GLOBAL_INTERNER;
use aletheiadb::core::id::NodeId;
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::storage::index_persistence::formats::{
    GraphPersistencePolicy, PersistencePolicies, StringPersistencePolicy,
    TemporalPersistencePolicy, VectorPersistencePolicy,
};
use aletheiadb::storage::wal::DurabilityMode;
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use tempfile::tempdir;

/// The tests clear the process-global interner, so they run one at a time.
static TEST_MUTEX: Mutex<()> = Mutex::new(());

const OLD_BLOCKS: &str = r#"[{"label":"persona","value":"old"}]"#;
const NEW_BLOCKS: &str = r#"[{"label":"persona","value":"new"}]"#;

/// Policies where only the string interner saves on its own, every second
/// when `strings_every` is 0.
fn policies(strings_every: u32) -> PersistencePolicies {
    PersistencePolicies {
        vector: VectorPersistencePolicy {
            mutation_threshold: u32::MAX,
            time_interval_secs: u32::MAX,
        },
        graph: GraphPersistencePolicy {
            on_adjacency_rebuild: false,
            mutation_threshold: u32::MAX,
            time_interval_secs: u32::MAX,
        },
        temporal: TemporalPersistencePolicy {
            version_threshold: u32::MAX,
            anchor_threshold: u32::MAX,
            time_interval_secs: u32::MAX,
        },
        strings: StringPersistencePolicy {
            new_strings_threshold: u32::MAX,
            time_interval_secs: strings_every,
        },
    }
}

fn open(db_path: &Path, strings_every: u32) -> AletheiaDB {
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(db_path.join("wal"))
                .durability_mode(DurabilityMode::Synchronous)
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: db_path.join("indexes"),
            load_on_startup: true,
            policies: policies(strings_every),
            use_mmap: false,
            ..Default::default()
        })
        .build();
    AletheiaDB::with_unified_config(config).expect("open the database")
}

/// A new process: an empty interner, then the common strings.
fn new_process() {
    GLOBAL_INTERNER.clear();
    GLOBAL_INTERNER.warm_common_strings();
}

/// Strings that a new process interns before it opens the directory, as
/// another store in the process or the WAL bootstrap does.
fn intern_other_strings(prefix: &str) {
    for n in 0..5 {
        GLOBAL_INTERNER
            .intern(format!("{prefix} {n}"))
            .expect("intern another string");
    }
}

/// A scope node with two versions of `blocks`, all indexes saved, then a kill.
fn first_process(path: &Path) -> NodeId {
    new_process();
    let db = open(path, u32::MAX);
    let id = db
        .create_node(
            "MemoryScope",
            PropertyMapBuilder::new()
                .insert("kind", "MemoryScope")
                .insert("blocks", OLD_BLOCKS)
                .build(),
        )
        .expect("create the scope");
    db.update_node_with_valid_time(
        id,
        PropertyMapBuilder::new()
            .insert("blocks", NEW_BLOCKS)
            .build(),
        None,
    )
    .expect("update the scope");
    db.persist_indexes().expect("persist every index");
    std::mem::forget(db);
    id
}

/// Opens the directory in a new process where other strings came first,
/// lets the worker save only the interner, then kills the process.
fn process_that_saves_only_the_interner(path: &Path, prefix: &str) {
    new_process();
    intern_other_strings(prefix);
    let db = open(path, 0);
    db.create_node(
        "Note",
        PropertyMapBuilder::new()
            .insert(&format!("{prefix} key"), format!("{prefix} value"))
            .build(),
    )
    .expect("write a node with new strings");
    std::thread::sleep(Duration::from_millis(2500));
    std::mem::forget(db);
}

fn blocks(db: &AletheiaDB, id: NodeId) -> Option<String> {
    db.get_node(id)
        .expect("the scope node")
        .properties
        .get("blocks")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

#[test]
fn a_property_keeps_its_string_after_a_later_process_saves_only_the_interner() {
    let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempdir().expect("tempdir");
    let path = dir.path();
    let id = first_process(path);
    process_that_saves_only_the_interner(path, "second");

    new_process();
    let db = open(path, u32::MAX);
    assert_eq!(blocks(&db, id).as_deref(), Some(NEW_BLOCKS));
}

#[test]
fn history_keeps_its_strings_after_two_later_processes_save_only_the_interner() {
    let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempdir().expect("tempdir");
    let path = dir.path();
    let id = first_process(path);
    process_that_saves_only_the_interner(path, "second");
    process_that_saves_only_the_interner(path, "third");

    new_process();
    let db = open(path, u32::MAX);
    assert_eq!(blocks(&db, id).as_deref(), Some(NEW_BLOCKS));
    let first = db
        .get_node_at_version(id, 1)
        .expect("the first version of the scope");
    assert_eq!(
        first.properties.get("blocks").and_then(|v| v.as_str()),
        Some(OLD_BLOCKS)
    );
}
