//! Provenance hash chain: stored state the chain never sealed must not pass
//! `verify_chain`.
//!
//! Threat model: an attacker who can write the database's data directory at
//! rest (a storage admin, a backup custodian, a compromised volume; the party
//! the tamper-evident chain exists to catch) changes what the database
//! answers, and `aletheia verify` / `verify_chain` still reports PASS. No
//! operator did anything the provenance chain guide told them not to do.
//!
//! `tests/warden_chain_interval_tamper.rs` edits versions the chain sealed.
//! These tests change state that no sealed leaf covers: a forged version dated
//! before the head, a carry-forward version an update wrote, and the
//! current-state copy of an entity.
//!
//! Each test drives the public API only: write through `AletheiaDB`, close it,
//! rewrite the persisted index files with the public index-persistence
//! load/save functions (which recompute the CRC, as any attacker can), reopen
//! through the normal recovery path, then read and call `verify_chain`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::hlc::HybridTimestamp;
use aletheiadb::core::id::{NodeId, STRUCTURAL_VERSION_TAG};
use aletheiadb::core::temporal::time;
use aletheiadb::provenance_chain::{ChainConfig, ChainFsyncMode, EntityKind};
use aletheiadb::storage::index_persistence::graph::{load_graph_index, save_graph_index};
use aletheiadb::storage::index_persistence::temporal::{load_temporal_index, save_temporal_index};
use aletheiadb::storage::index_persistence::{GraphIndexData, TemporalIndexData};
use aletheiadb::{
    AletheiaDB, DurabilityMode, PersistenceConfig, PropertyMap, PropertyMapBuilder, PropertyValue,
};

const DAY_MICROS: i64 = 86_400_000_000;

fn chain_config(dir: &Path) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.join("wal"))
                .durability_mode(DurabilityMode::Synchronous)
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: dir.join("indexes"),
            load_on_startup: true,
            ..Default::default()
        })
        .chain(ChainConfig {
            enabled: true,
            fsync: ChainFsyncMode::PerTransaction,
            dir: None,
        })
        .build()
}

fn open(dir: &Path) -> AletheiaDB {
    AletheiaDB::with_unified_config(chain_config(dir)).expect("open chain-enabled database")
}

fn wait_sealed(db: &AletheiaDB, seq: u64) {
    for _ in 0..500 {
        if db.export_chain_head().expect("chain enabled").seq >= seq {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("chain head never reached seq {seq}");
}

fn at(base: HybridTimestamp, offset_micros: i64) -> HybridTimestamp {
    HybridTimestamp::new(base.wallclock() + offset_micros, 0).expect("valid timestamp")
}

fn index_file(dir: &Path, parts: [&str; 2]) -> PathBuf {
    dir.join("indexes")
        .join("indexes")
        .join(parts[0])
        .join(parts[1])
}

/// Rewrite the persisted history, as an attacker with write access to the data
/// directory would (the file's CRC is recomputed).
fn tamper_history(dir: &Path, edit: impl FnOnce(&mut TemporalIndexData)) {
    let path = index_file(dir, ["temporal", "versions.idx"]);
    let mut data = load_temporal_index(&path).expect("load persisted temporal index");
    edit(&mut data);
    save_temporal_index(&data, &path).expect("rewrite persisted temporal index");
}

/// Rewrite the persisted current-state graph (the file's CRC is recomputed).
fn tamper_current(dir: &Path, edit: impl FnOnce(&mut GraphIndexData)) {
    let path = index_file(dir, ["graph", "adjacency.idx"]);
    let mut data = load_graph_index(&path).expect("load persisted graph index");
    edit(&mut data);
    save_graph_index(&data, &path).expect("rewrite persisted graph index");
}

fn person(name: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("name", name).build()
}

fn name_of(props: &PropertyMap) -> String {
    match props.get("name") {
        Some(PropertyValue::String(s)) => s.to_string(),
        other => panic!("no name property: {other:?}"),
    }
}

/// The attacker inserts a whole fact that was never written, dated before the
/// chain head: "Mallory has been an admin since the beginning".
#[test]
fn a_backdated_forged_node_on_disk_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (alice, forged_at) = {
        let db = open(dir.path());
        let alice = db.create_node("Admin", person("alice")).expect("create");
        std::thread::sleep(Duration::from_millis(1500));
        db.create_node("Person", person("bob")).expect("create");
        wait_sealed(&db, 2);
        assert!(db.verify_chain().expect("verify").passed, "clean chain");
        db.persist_indexes().expect("persist");
        let created = db.get_node_history(alice).expect("history").versions[0]
            .temporal
            .transaction_time()
            .start();
        (alice, created)
    };

    let forged_id = 77;
    tamper_history(dir.path(), |data| {
        let mut forged = data
            .node_versions
            .iter()
            .find(|v| v.node_id == alice.as_u64())
            .expect("alice's version")
            .clone();
        forged.node_id = forged_id;
        forged.version_id = 7_777;
        forged.tx_time += 1;
        data.node_versions.push(forged);
    });

    let db = open(dir.path());
    let forged = NodeId::new(forged_id).expect("id");
    assert!(
        db.get_node_at_time(forged, at(forged_at, 1_000), at(forged_at, 1_000))
            .is_ok(),
        "precondition: history now answers with the forged fact"
    );
    let verdict = db.verify_chain().expect("verify");
    assert!(
        !verdict.passed,
        "a forged, backdated version must fail verification: {verdict:?}"
    );
    let entity = db
        .verify_entity_chain(EntityKind::Node, forged_id)
        .expect("verify entity");
    assert!(
        !entity.passed,
        "a forged entity must fail entity verification: {entity:?}"
    );
}

/// An update keeps the old value for the valid time before it in a
/// carry-forward version. The attacker edits that version, so "what was true
/// last week?" gives an answer nobody wrote.
#[test]
fn editing_a_carry_forward_node_version_on_disk_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (node, last_week) = {
        let db = open(dir.path());
        let now = time::now();
        let node = db
            .create_node_with_valid_time("Person", person("alice"), Some(at(now, -10 * DAY_MICROS)))
            .expect("create");
        db.update_node_with_valid_time(node, person("alice-2"), None)
            .expect("update");
        wait_sealed(&db, 2);
        assert!(db.verify_chain().expect("verify").passed, "clean chain");
        let last_week = at(now, -7 * DAY_MICROS);
        let seen = db.get_node_at_valid_time(node, last_week).expect("read");
        assert_eq!(name_of(&seen.properties), "alice", "control");
        db.persist_indexes().expect("persist");
        (node, last_week)
    };

    tamper_history(dir.path(), |data| {
        // Take the properties of a real version, so the edit is a plain copy.
        let newest = data
            .node_versions
            .iter()
            .filter(|v| v.version_id & STRUCTURAL_VERSION_TAG == 0)
            .max_by_key(|v| v.tx_time)
            .expect("the update's version")
            .clone();
        let carry = data
            .node_versions
            .iter_mut()
            .find(|v| v.version_id & STRUCTURAL_VERSION_TAG != 0)
            .expect("the update wrote a carry-forward version");
        carry.version_type = newest.version_type;
        carry.properties = newest.properties;
    });

    let db = open(dir.path());
    let seen = db.get_node_at_valid_time(node, last_week).expect("read");
    assert_ne!(
        name_of(&seen.properties),
        "alice",
        "precondition: the on-disk edit changed what history answers"
    );
    let verdict = db.verify_chain().expect("verify");
    assert!(
        !verdict.passed,
        "an edited carry-forward version must fail verification: {verdict:?}"
    );
    let entity = db
        .verify_entity_chain(EntityKind::Node, node.as_u64())
        .expect("verify entity");
    assert!(
        !entity.passed,
        "an edited carry-forward version must fail entity verification: {entity:?}"
    );
}

/// `get_node`, listings, traversals and queries read the current-state copy of
/// a node, not its history. The attacker edits only that copy.
#[test]
fn editing_a_current_node_on_disk_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (alice, bob) = {
        let db = open(dir.path());
        let alice = db.create_node("Person", person("alice")).expect("create");
        let bob = db.create_node("Person", person("bob")).expect("create");
        wait_sealed(&db, 2);
        assert!(db.verify_chain().expect("verify").passed, "clean chain");
        db.persist_indexes().expect("persist");
        (alice, bob)
    };

    tamper_current(dir.path(), |data| {
        let bobs = data
            .nodes
            .iter()
            .find(|n| n.id == bob.as_u64())
            .expect("bob")
            .properties
            .clone();
        data.nodes
            .iter_mut()
            .find(|n| n.id == alice.as_u64())
            .expect("alice")
            .properties = bobs;
    });

    let db = open(dir.path());
    let seen = db.get_node(alice).expect("read");
    assert_eq!(
        name_of(&seen.properties),
        "bob",
        "precondition: the on-disk edit changed what get_node answers"
    );
    let verdict = db.verify_chain().expect("verify");
    assert!(
        !verdict.passed,
        "an edited current-state node must fail verification: {verdict:?}"
    );
}
