//! Provenance hash chain: the on-disk copies that point-in-time reads use must
//! match the sealed history.
//!
//! Threat model: an attacker who can write the database's data directory at
//! rest (a storage admin, a backup custodian, a compromised volume; the party
//! the tamper-evident chain exists to catch) changes what an `AS OF` read
//! answers, and `aletheia verify` / `verify_chain` still reports PASS. No
//! operator did anything the provenance chain guide told them not to do.
//!
//! Two files hold such a copy:
//!
//! - the links of the cold tier (ADR-0089), which the open reads in place of the
//!   version records to fill the temporal indexes. The tests that edit them are in
//!   `src/db/chain/cold_link_tests.rs`, because the files have no public writer;
//! - `temporal_adjacency/adjacency.idx`, which answers `AS OF` traversals.
//!
//! The tests here use the public API only: write, close, edit the file with the
//! same functions that write it, reopen, then read and call `verify_chain`.

use std::path::Path;
use std::time::Duration;

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::core::id::{EdgeId, NodeId};
use aletheiadb::provenance_chain::{ChainConfig, ChainFsyncMode};
use aletheiadb::storage::index_persistence::temporal_adjacency::{
    load_temporal_adjacency_index, save_temporal_adjacency_index,
};
use aletheiadb::{
    AletheiaDB, AletheiaDBConfig, GLOBAL_INTERNER, PropertyMap, PropertyMapBuilder, Timestamp,
    WriteOps, time,
};

fn config(dir: &Path, cold: bool) -> AletheiaDBConfig {
    let mut config = durable_config_for_data_dir(dir);
    config.chain = ChainConfig {
        enabled: true,
        fsync: ChainFsyncMode::PerTransaction,
        dir: None,
    };
    if cold {
        config.historical.enable_cold_storage_in(dir);
        config.historical.auto_flush = false;
    }
    config
}

fn open(dir: &Path, cold: bool) -> AletheiaDB {
    AletheiaDB::with_unified_config(config(dir, cold)).expect("open chain-enabled database")
}

/// Wait until the chain has sealed `seq` transactions.
fn wait_sealed(db: &AletheiaDB, seq: u64) {
    for _ in 0..500 {
        if db.export_chain_head().expect("chain enabled").seq >= seq {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("chain head never reached seq {seq}");
}

fn role(role: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("role", role).build()
}

/// The current time, with a later time for the next write.
fn mark() -> Timestamp {
    std::thread::sleep(Duration::from_millis(2));
    let now = time::now();
    std::thread::sleep(Duration::from_millis(2));
    now
}

/// `alice -APPROVED-> payment`, with an old version, next to an innocent `bob`.
struct Approval {
    alice: NodeId,
    bob: NodeId,
    edge: EdgeId,
    then: Timestamp,
}

fn approval(dir: &Path) -> Approval {
    let db = open(dir, false);
    let alice = db.create_node("Person", role("clerk")).expect("create");
    let bob = db.create_node("Person", role("clerk")).expect("create");
    let payment = db.create_node("Payment", role("none")).expect("create");
    let edge = db
        .create_edge(alice, payment, "APPROVED", role("first"))
        .expect("edge");
    let then = mark();
    db.write(|tx| tx.update_edge(edge, role("second")))
        .expect("update");
    wait_sealed(&db, 5);
    assert!(db.verify_chain().expect("verify").passed, "clean chain");
    Approval {
        alice,
        bob,
        edge,
        then,
    }
}

/// "Bob approved the payment": a forged entry in the persisted
/// temporal adjacency index.
#[test]
fn a_forged_temporal_adjacency_entry_is_not_used() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = approval(dir.path());
    let base = dir.path().join("indexes");
    let index = load_temporal_adjacency_index(&base).expect("load the persisted index");
    let long_ago = Timestamp::from(a.then.wallclock() - 1_000_000_000);
    index
        .insert_edge(
            a.edge,
            a.bob,
            a.alice,
            GLOBAL_INTERNER.intern("APPROVED").expect("intern"),
            long_ago,
            aletheiadb::core::temporal::TIMESTAMP_MAX,
            long_ago,
            aletheiadb::core::temporal::TIMESTAMP_MAX,
        )
        .expect("forge an entry");
    save_temporal_adjacency_index(&index, &base).expect("save");

    let db = open(dir.path(), false);
    assert!(db.verify_chain().expect("verify").passed);
    let outgoing = |node| db.get_outgoing_edges_at_time(node, a.then, a.then);
    assert!(
        outgoing(a.bob).is_empty(),
        "an AS OF read answers with a forged edge, and verify_chain passes"
    );
    assert_eq!(outgoing(a.alice), [a.edge]);
}

/// Control: every kind of write, flushes, reopens and crashes on an unedited
/// database pass, and `AS OF` traversals keep their answers.
#[test]
fn an_unedited_history_passes_across_flushes_and_reopens() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut db = open(dir.path(), true);
    let hub = db.create_node("Person", role("hub")).expect("create");
    let born = mark();
    let mut answers = Vec::new();
    for round in 0..6i64 {
        let node = db.create_node("Person", role("new")).expect("create");
        let edge = db
            .create_edge(hub, node, "KNOWS", role("new"))
            .expect("edge");
        let created = mark();
        let back = Timestamp::from(born.wallclock() + 100 * (6 - round));
        db.write(|tx| tx.update_edge(edge, role("later")))
            .expect("update");
        db.update_node_with_valid_time(hub, role("backfill"), Some(back))
            .expect("backfill");
        db.write(|tx| tx.update_node(node, role("later")))
            .expect("update");
        if round % 2 == 0 {
            db.write(|tx| tx.delete_edge(edge)).expect("delete edge");
            db.write(|tx| tx.delete_node(node)).expect("delete node");
        }
        let now = mark();
        for at in [created, now] {
            answers.push((at, db.get_outgoing_edges_at_time(hub, at, at)));
        }
        match round % 3 {
            0 => drop(db.flush_history().expect("flush")),
            1 => db.persist_indexes().expect("persist"),
            _ => {}
        }
        if round % 2 == 0 {
            drop(db);
        } else {
            db.simulate_crash();
        }
        db = open(dir.path(), true);
        let verdict = db.verify_chain().expect("verify");
        assert!(verdict.passed, "round {round}: {:?}", verdict.reason);
        for (at, edges) in &answers {
            let now = db.get_outgoing_edges_at_time(hub, *at, *at);
            assert_eq!(&now, edges, "round {round}, at {at:?}");
        }
    }
}
