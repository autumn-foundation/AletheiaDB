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

/// Magic plus version, the whole header of `chain.log` before any record.
const CHAIN_LOG_HEADER_LEN: usize = 12;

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

/// The same edit to an edge's carry-forward version.
#[test]
fn editing_a_carry_forward_edge_version_on_disk_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (edge, last_week) = {
        let db = open(dir.path());
        let ago = |days: i64| Some(at(time::now(), -days * DAY_MICROS));
        let a = db
            .create_node_with_valid_time("Person", person("a"), ago(20))
            .expect("a");
        let b = db
            .create_node_with_valid_time("Person", person("b"), ago(20))
            .expect("b");
        let edge = db
            .create_edge_with_valid_time(a, b, "OWES", person("ten"), ago(10))
            .expect("edge");
        db.update_edge_with_valid_time(edge, person("twenty"), None)
            .expect("update");
        wait_sealed(&db, 4);
        let last_week = at(time::now(), -7 * DAY_MICROS);
        let seen = db.get_edge_at_valid_time(edge, last_week).expect("read");
        assert_eq!(name_of(&seen.properties), "ten", "control");
        db.persist_indexes().expect("persist");
        (edge, last_week)
    };

    tamper_history(dir.path(), |data| {
        let is_copy = |id: u64| id & STRUCTURAL_VERSION_TAG != 0;
        let newest = data
            .edge_versions
            .iter()
            .filter(|v| !is_copy(v.version_id))
            .max_by_key(|v| v.tx_time)
            .expect("the update's version")
            .clone();
        let carry = data
            .edge_versions
            .iter_mut()
            .find(|v| is_copy(v.version_id))
            .expect("carry-forward version");
        carry.version_type = newest.version_type;
        carry.properties = newest.properties;
    });

    let db = open(dir.path());
    let seen = db.get_edge_at_valid_time(edge, last_week).expect("read");
    assert_ne!(name_of(&seen.properties), "ten", "precondition");
    assert_fails(&db, "an edited carry-forward edge version");
}

fn assert_fails(db: &AletheiaDB, what: &str) {
    let verdict = db.verify_chain().expect("verify");
    assert!(
        !verdict.passed,
        "{what} must fail verification: {verdict:?}"
    );
    assert!(
        verdict.earliest_broken_seq.is_some() && verdict.reason.is_some(),
        "the failure is located and explained: {verdict:?}"
    );
}

/// Three people and two edges, one update and one deletion, persisted.
fn seeded(dir: &Path) {
    let db = open(dir);
    let ids: Vec<NodeId> = ["alice", "bob", "carol", "dave"]
        .iter()
        .map(|n| db.create_node("Person", person(n)).expect("create"))
        .collect();
    let none = || PropertyMapBuilder::new().build();
    db.create_edge(ids[0], ids[1], "KNOWS", none()).expect("ab");
    db.create_edge(ids[0], ids[2], "KNOWS", none()).expect("ac");
    db.update_node_with_valid_time(ids[1], person("bobby"), None)
        .expect("update");
    db.write(|tx| {
        use aletheiadb::WriteOps;
        tx.delete_node(ids[3])
    })
    .expect("delete");
    wait_sealed(&db, 8);
    let verdict = db.verify_chain().expect("verify");
    assert!(verdict.passed, "clean chain: {verdict:?}");
    db.persist_indexes().expect("persist");
}

/// Every other at-rest edit to the current-state file that changes an answer.
#[test]
fn editing_the_current_graph_on_disk_fails_verification() {
    type Edit = fn(&mut GraphIndexData);
    let edits: [(&str, Edit); 6] = [
        ("a node removed from current state", |g| {
            g.nodes.retain(|n| n.id != 2);
            g.node_count = g.nodes.len() as u64;
        }),
        ("a deleted node put back in current state", |g| {
            let mut dave = g.nodes[0].clone();
            dave.id = 3;
            g.nodes.push(dave);
            g.node_count = g.nodes.len() as u64;
        }),
        ("a node nobody wrote", |g| {
            let mut forged = g.nodes[0].clone();
            forged.id = 50;
            g.nodes.push(forged);
            g.node_count = g.nodes.len() as u64;
        }),
        ("a rewired current edge", |g| g.edges[0].target_id = 2),
        ("an edge removed from current state", |g| {
            g.edges.pop();
            g.edge_count = g.edges.len() as u64;
        }),
        ("an edge listed under a node it does not leave", |g| {
            // `alice -> bob` becomes the only edge that leaves `carol`.
            let edge = g.edges[0].id;
            (g.outgoing_node_ids, g.incoming_node_ids) = (vec![2], vec![1]);
            (g.outgoing_offsets, g.incoming_offsets) = (vec![0, 1], vec![0, 1]);
            (g.outgoing_neighbors, g.incoming_neighbors) = (vec![edge], vec![edge]);
        }),
    ];
    for (what, edit) in edits {
        let dir = tempfile::tempdir().expect("tempdir");
        seeded(dir.path());
        tamper_current(dir.path(), edit);
        assert_fails(&open(dir.path()), what);
    }
}

/// Edits to the interval or the links of a carry-forward version.
#[test]
fn moving_a_carry_forward_version_on_disk_fails_verification() {
    type Edit = fn(&mut aletheiadb::storage::index_persistence::NodeVersionEntry);
    let edits: [(&str, Edit); 5] = [
        ("a shortened carry-forward", |v| {
            v.valid_to = v.valid_to.map(|t| t - 1);
        }),
        ("a carry-forward that starts later", |v| v.valid_from += 1),
        ("a carry-forward closed by no write", |v| {
            v.tx_end = Some(v.tx_time + 1);
            v.tx_end_logical = Some(0);
        }),
        ("a carry-forward recorded earlier", |v| v.tx_time -= 1),
        ("a carry-forward with no predecessor", |v| {
            v.prev_version = None;
        }),
    ];
    for (what, edit) in edits {
        let dir = tempfile::tempdir().expect("tempdir");
        seeded(dir.path());
        tamper_history(dir.path(), |data| {
            let carry = data
                .node_versions
                .iter_mut()
                .find(|v| v.version_id & STRUCTURAL_VERSION_TAG != 0)
                .expect("carry-forward version");
            edit(carry);
        });
        assert_fails(&open(dir.path()), what);
    }
}

/// A forged version that carries the structural mark is not excused by it.
#[test]
fn a_forged_structural_version_on_disk_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    tamper_history(dir.path(), |data| {
        let mut forged = data.node_versions[0].clone();
        forged.version_id = STRUCTURAL_VERSION_TAG | 9_999;
        forged.prev_version = None;
        forged.next_version = None;
        forged.tx_time += 1;
        data.node_versions.push(forged);
    });
    assert_fails(&open(dir.path()), "a forged structural version");
}

/// A transaction committed with `WriteTransaction::commit`, not through
/// `AletheiaDB::write`, is sealed too. Otherwise the stricter check would call
/// it forged after the next open.
#[test]
fn a_manually_committed_transaction_is_sealed() {
    use aletheiadb::WriteOps;

    let dir = tempfile::tempdir().expect("tempdir");
    {
        let db = open(dir.path());
        let mut tx = db.write_transaction().expect("begin");
        tx.create_node("Person", person("manual")).expect("create");
        tx.commit().expect("commit");
        wait_sealed(&db, 1);
        std::thread::sleep(Duration::from_millis(1200));
        db.create_node("Person", person("later")).expect("create");
        wait_sealed(&db, 2);
        db.persist_indexes().expect("persist");
    }
    let verdict = open(dir.path()).verify_chain().expect("verify");
    assert!(verdict.passed, "{verdict:?}");
}

/// A chain rebuilt from history after a crash reproduces the head an update
/// sealed live, so an anchor exported before the crash still verifies.
#[test]
fn a_chain_rebuilt_after_an_update_matches_the_exported_anchor() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    let log = dir.path().join("chain").join("chain.log");
    let anchor = {
        let db = open(dir.path());
        db.export_chain_head().expect("head")
    };
    // Lose every record but keep the genesis, as a crash before the first
    // flush of the log does.
    let bytes = std::fs::read(&log).expect("chain log");
    std::fs::write(&log, &bytes[..CHAIN_LOG_HEADER_LEN]).expect("truncate");

    let db = open(dir.path());
    let verdict = db.verify_chain_against(&anchor).expect("verify");
    assert!(verdict.passed, "{verdict:?}");
    let verdict = db.verify_chain().expect("verify");
    assert!(verdict.passed, "{verdict:?}");
}

/// Verification while other threads commit: a transaction that waits for the
/// sealer is not a fault.
#[test]
fn verification_passes_while_writers_commit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let nodes: Vec<NodeId> = (0..4)
        .map(|i| {
            db.create_node("Person", person(&format!("n{i}")))
                .expect("create")
        })
        .collect();
    let base = time::now();
    std::thread::scope(|scope| {
        let writers: Vec<_> = nodes
            .iter()
            .map(|&n| {
                let db = &db;
                scope.spawn(move || {
                    for i in 0..60i64 {
                        // Every third update is a backfill.
                        let when = (i % 3 == 2).then(|| at(base, i));
                        db.update_node_with_valid_time(n, person(&format!("v{i}")), when)
                            .expect("update");
                        db.create_edge(n, n, "SELF", PropertyMapBuilder::new().build())
                            .expect("edge");
                    }
                })
            })
            .collect();
        while !writers.iter().all(|w| w.is_finished()) {
            let verdict = db.verify_chain().expect("verify");
            assert!(verdict.passed, "{verdict:?}");
        }
    });
    wait_sealed(&db, 4 + 2 * 60 * 4);
    drop(db);
    let verdict = open(dir.path()).verify_chain().expect("verify");
    assert!(verdict.passed, "{verdict:?}");
}

/// A backfill leaves its own version open when a later update supersedes only
/// the head. That is not an overlap in transaction time.
#[test]
fn an_update_after_a_backfill_is_not_a_fault() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let now = time::now();
    let ago = |days: i64| Some(at(now, -days * DAY_MICROS));
    let node = db
        .create_node_with_valid_time("Person", person("one"), ago(20))
        .expect("create");
    for (name, days) in [("two", 5), ("backfill", 10), ("three", 5)] {
        db.update_node_with_valid_time(node, person(name), ago(days))
            .expect("update");
    }
    wait_sealed(&db, 4);
    let verdict = db.verify_chain().expect("verify");
    assert!(verdict.passed, "{verdict:?}");
}

/// Versions a replica applied are sealed when it is promoted, before the first
/// local commit moves the head past them.
#[test]
fn a_promoted_replica_verifies() {
    use aletheiadb::{InProcessSource, ReplicationOptions};

    let (from, to) = (
        tempfile::tempdir().expect("tempdir"),
        tempfile::tempdir().expect("tempdir"),
    );
    let primary = std::sync::Arc::new(open(from.path()));
    let node = primary
        .create_node("Person", person("alice"))
        .expect("create");
    primary
        .update_node_with_valid_time(node, person("alicia"), None)
        .expect("update");

    let replica = open(to.path());
    replica
        .start_replication(
            Box::new(InProcessSource::new(std::sync::Arc::clone(&primary))),
            ReplicationOptions {
                poll_interval: Duration::from_millis(15),
                ..Default::default()
            },
        )
        .expect("start replication");
    let caught_up = (0..500).any(|_| {
        std::thread::sleep(Duration::from_millis(10));
        replica
            .get_node(node)
            .is_ok_and(|n| name_of(&n.properties) == "alicia")
    });
    assert!(caught_up, "the replica applied both writes");
    // More than the late-seal window, so that only promotion can seal them.
    std::thread::sleep(Duration::from_millis(1200));
    replica.promote_to_primary().expect("promote");
    replica
        .create_node("Person", person("local"))
        .expect("create");
    wait_sealed(&replica, 3);
    let verdict = replica.verify_chain().expect("verify");
    assert!(verdict.passed, "{verdict:?}");
    replica.persist_indexes().expect("persist");
    drop(replica);
    let verdict = open(to.path()).verify_chain().expect("verify");
    assert!(verdict.passed, "{verdict:?}");
}

/// A database restored from a backup starts a chain that verifies.
#[test]
fn a_restored_backup_verifies() {
    let (from, to) = (
        tempfile::tempdir().expect("tempdir"),
        tempfile::tempdir().expect("tempdir"),
    );
    seeded(from.path());
    let artifact = from.path().join("db.albk");
    open(from.path()).backup(&artifact).expect("backup");
    drop(AletheiaDB::restore_to_data_dir(&artifact, to.path()).expect("restore"));
    let db = open(to.path());
    assert!(db.get_node(NodeId::new(1).expect("id")).is_ok(), "restored");
    let verdict = db.verify_chain().expect("verify");
    assert!(verdict.passed, "{verdict:?}");
}

mod no_false_alarm {
    //! Whatever a writer does, and however the process ends, an untampered
    //! database verifies.

    use super::*;
    use aletheiadb::core::id::EdgeId;
    use aletheiadb::{Result, WriteOps};
    use proptest::prelude::*;

    #[derive(Debug, Clone)]
    enum Op {
        CreateNode(i64),
        CreateEdge(usize, usize, i64),
        UpdateNode(usize, i64),
        UpdateEdge(usize, i64),
        /// Several updates of one node in one transaction.
        UpdateTwice(usize, i64, i64),
        RetractNode(usize, i64),
        RetractEdge(usize, i64),
        DeleteNode(usize),
        CascadeNode(usize),
        DeleteEdge(usize),
        Persist,
        Reopen,
        /// Open a copy of the files taken while the database runs, so the open
        /// replays the log. The copy leaves out the chain: the log does not
        /// record structural version ids, and a write's leaf binds the id of
        /// the version before it, so replay can change a sealed leaf.
        Crash,
    }

    /// Hours before now. Updates pick from the same range, so many are
    /// backfills and some land exactly on an earlier start.
    fn hours() -> impl Strategy<Value = i64> {
        0i64..12
    }

    fn op() -> impl Strategy<Value = Op> {
        let slot = 0usize..6;
        prop_oneof![
            3 => hours().prop_map(Op::CreateNode),
            3 => (slot.clone(), slot.clone(), hours()).prop_map(|(a, b, h)| Op::CreateEdge(a, b, h)),
            6 => (slot.clone(), hours()).prop_map(|(n, h)| Op::UpdateNode(n, h)),
            4 => (slot.clone(), hours()).prop_map(|(e, h)| Op::UpdateEdge(e, h)),
            3 => (slot.clone(), hours(), hours()).prop_map(|(n, a, b)| Op::UpdateTwice(n, a, b)),
            1 => (slot.clone(), -12i64..12).prop_map(|(n, h)| Op::RetractNode(n, h)),
            1 => (slot.clone(), -12i64..12).prop_map(|(e, h)| Op::RetractEdge(e, h)),
            1 => slot.clone().prop_map(Op::DeleteNode),
            1 => slot.clone().prop_map(Op::CascadeNode),
            1 => slot.prop_map(Op::DeleteEdge),
            2 => Just(Op::Persist),
            2 => Just(Op::Reopen),
            2 => Just(Op::Crash),
        ]
    }

    /// `false` when a file went away during the copy (background persistence
    /// renames its temporary files into place).
    fn copy_files(from: &Path, to: &Path) -> bool {
        std::fs::create_dir_all(to).expect("create");
        std::fs::read_dir(from).expect("read dir").all(|entry| {
            let entry = entry.expect("entry");
            let target = to.join(entry.file_name());
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => copy_files(&entry.path(), &target),
                Ok(_) => std::fs::copy(entry.path(), &target).is_ok(),
                Err(_) => false,
            }
        })
    }

    fn verify(db: &AletheiaDB, when: &str) {
        let verdict = db.verify_chain().expect("verify");
        assert!(verdict.passed, "{when}: {verdict:?}");
        for id in 0..8 {
            for kind in [EntityKind::Node, EntityKind::Edge] {
                let verdict = db.verify_entity_chain(kind, id).expect("verify entity");
                assert!(verdict.passed, "{when}: {kind:?} {id}: {verdict:?}");
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

        #[test]
        fn untampered_history_always_verifies(ops in prop::collection::vec(op(), 1..40)) {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut db = open(dir.path());
            let base = time::now();
            let ago = |h: i64| Some(at(base, -h * 3_600_000_000));
            let (mut nodes, mut edges): (Vec<NodeId>, Vec<EdgeId>) = (vec![], vec![]);
            for (i, op) in ops.into_iter().enumerate() {
                let name = person(&format!("v{i}"));
                let pick = |n: usize, len: usize| (len > 0).then(|| n % len.max(1));
                let node = |n| pick(n, nodes.len()).map(|n| nodes[n]);
                let edge = |e| pick(e, edges.len()).map(|e| edges[e]);
                // A refused write (a deleted entity, a retraction before the
                // start) is fine: it must leave nothing behind.
                match op {
                    Op::CreateNode(h) => {
                        let id = db.create_node_with_valid_time("Person", name, ago(h));
                        nodes.push(id.expect("create"));
                    }
                    Op::CreateEdge(a, b, h) => {
                        if let (Some(a), Some(b)) = (node(a), node(b))
                            && let Ok(e) = db.create_edge_with_valid_time(a, b, "KNOWS", name, ago(h))
                        {
                            edges.push(e);
                        }
                    }
                    Op::UpdateNode(n, h) => {
                        if let Some(n) = node(n) {
                            let _ = db.update_node_with_valid_time(n, name, ago(h));
                        }
                    }
                    Op::UpdateEdge(e, h) => {
                        if let Some(e) = edge(e) {
                            let _ = db.update_edge_with_valid_time(e, name, ago(h));
                        }
                    }
                    Op::UpdateTwice(n, a, b) => {
                        if let Some(n) = node(n) {
                            let _ = db.write(|tx| -> Result<()> {
                                tx.update_node_with_valid_time(n, name.clone(), ago(a))?;
                                tx.update_node_with_valid_time(n, person("twice"), ago(b))?;
                                Ok(())
                            });
                        }
                    }
                    Op::RetractNode(n, h) => {
                        if let Some(n) = node(n) {
                            let _ = db.retract_node(n, at(base, h * 3_600_000_000));
                        }
                    }
                    Op::RetractEdge(e, h) => {
                        if let Some(e) = edge(e) {
                            let _ = db.retract_edge(e, at(base, h * 3_600_000_000));
                        }
                    }
                    Op::DeleteNode(n) => {
                        if let Some(n) = node(n) {
                            let _ = db.write(|tx| tx.delete_node(n));
                        }
                    }
                    Op::CascadeNode(n) => {
                        if let Some(n) = node(n) {
                            let _ = db.write(|tx| tx.delete_node_cascade(n));
                        }
                    }
                    Op::DeleteEdge(e) => {
                        if let Some(e) = edge(e) {
                            let _ = db.write(|tx| tx.delete_edge(e));
                        }
                    }
                    Op::Persist => db.persist_indexes().expect("persist"),
                    Op::Reopen => {
                        drop(db);
                        db = open(dir.path());
                        verify(&db, "after a reopen");
                    }
                    Op::Crash => {
                        let mut crashed = tempfile::tempdir().expect("tempdir");
                        while !copy_files(dir.path(), crashed.path()) {
                            crashed = tempfile::tempdir().expect("tempdir");
                        }
                        std::fs::remove_dir_all(crashed.path().join("chain")).expect("remove");
                        verify(&open(crashed.path()), "after a crash");
                    }
                }
            }
            verify(&db, "at the end");
            drop(db);
            verify(&open(dir.path()), "after the last reopen");
        }
    }
}
