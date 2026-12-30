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
//! - the link tables of the cold tier (ADR-0089), which the open reads in place
//!   of the version records to fill the temporal indexes;
//! - `temporal_adjacency/adjacency.idx`, which answers `AS OF` traversals.
//!
//! Each test uses the public API only: write, close, edit the file with the
//! same functions that write it, reopen, then read and call `verify_chain`.

use std::path::Path;
use std::time::Duration;

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::core::id::{EdgeId, NodeId, VersionId};
use aletheiadb::core::temporal::{BiTemporalInterval, TimeRange};
use aletheiadb::core::version::{EdgeVersion, NodeVersion};
use aletheiadb::provenance_chain::{ChainConfig, ChainFsyncMode, EntityKind};
use aletheiadb::storage::index_persistence::temporal_adjacency::{
    load_temporal_adjacency_index, save_temporal_adjacency_index,
};
use aletheiadb::storage::redb_cold_storage::{
    decode_edge_version, decode_node_version, encode_edge_version, encode_node_version,
};
use aletheiadb::{
    AletheiaDB, GLOBAL_INTERNER, PropertyMap, PropertyMapBuilder, Timestamp, WriteOps, time,
};
use redb::{ReadableDatabase, TableDefinition};

const NODE_LINKS: TableDefinition<'static, u64, &'static [u8]> =
    TableDefinition::new("node_version_links");
const EDGE_LINKS: TableDefinition<'static, u64, &'static [u8]> =
    TableDefinition::new("edge_version_links");

fn open(dir: &Path, cold: bool) -> AletheiaDB {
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
    AletheiaDB::with_unified_config(config).expect("open chain-enabled database")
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

fn role_at(db: &AletheiaDB, node: NodeId, at: Timestamp) -> Option<String> {
    let node = db.get_node_at_time(node, at, at).ok()?;
    node.properties
        .get("role")
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Rewrite one cold link, as an attacker with write access to the data
/// directory can.
fn edit_link(
    dir: &Path,
    table: TableDefinition<'static, u64, &'static [u8]>,
    version: VersionId,
    edit: impl FnOnce(&[u8]) -> Vec<u8>,
) {
    let db = redb::Database::open(dir.join("cold.redb")).expect("open the cold tier");
    let stored = {
        let read = db.begin_read().expect("read");
        let links = read.open_table(table).expect("link table");
        let link = links.get(version.as_u64()).expect("get").expect("link");
        link.value().to_vec()
    };
    let write = db.begin_write().expect("write");
    write
        .open_table(table)
        .expect("link table")
        .insert(version.as_u64(), edit(&stored).as_slice())
        .expect("rewrite the link");
    write.commit().expect("commit");
}

fn edit_node_link(dir: &Path, version: VersionId, edit: impl FnOnce(&mut NodeVersion)) {
    edit_link(dir, NODE_LINKS, version, |bytes| {
        let mut link = decode_node_version(bytes).expect("decode");
        edit(&mut link);
        encode_node_version(&link)
    });
}

fn edit_edge_link(dir: &Path, version: VersionId, edit: impl FnOnce(&mut EdgeVersion)) {
    edit_link(dir, EDGE_LINKS, version, |bytes| {
        let mut link = decode_edge_version(bytes).expect("decode");
        edit(&mut link);
        encode_edge_version(&link)
    });
}

/// A node that was `admin`, then `auditor`, then `guest`, with the first two
/// versions on disk. Gives the node, a time in each of the first two states,
/// and the ids of their versions.
fn mallory(dir: &Path) -> (NodeId, [Timestamp; 2], [VersionId; 2]) {
    let db = open(dir, true);
    let node = db.create_node("Person", role("admin")).expect("create");
    let as_admin = mark();
    db.write(|tx| tx.update_node(node, role("auditor")))
        .expect("update");
    let as_auditor = mark();
    db.write(|tx| tx.update_node(node, role("guest")))
        .expect("update");
    wait_sealed(&db, 3);
    let versions = db.get_node_history(node).expect("history").versions;
    assert!(db.flush_history().expect("flush").bytes_moved > 0);
    assert!(db.verify_chain().expect("verify").passed, "clean chain");
    let ids = [versions[0].version_id, versions[1].version_id];
    (node, [as_admin, as_auditor], ids)
}

/// The edited database must fail the full check and the check of the entity.
fn assert_reported(db: &AletheiaDB, kind: EntityKind, id: u64) {
    let full = db.verify_chain().expect("verify");
    assert!(!full.passed, "verify_chain passes on an edited database");
    let entity = db.verify_entity_chain(kind, id).expect("verify");
    assert!(
        !entity.passed,
        "the entity check passes on an edited entity"
    );
}

/// "Mallory was never an admin": the attacker shortens the link of the first
/// version, and the past value is gone from every `AS OF` read.
#[test]
fn a_cold_link_with_other_times_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (node, [as_admin, _], [first, _]) = mallory(dir.path());
    {
        let db = open(dir.path(), true);
        assert_eq!(role_at(&db, node, as_admin).as_deref(), Some("admin"));
        assert!(db.verify_chain().expect("verify").passed, "clean reopen");
    }

    edit_node_link(dir.path(), first, |link| {
        let start = link.temporal.valid_time().start();
        let empty = TimeRange::new(start, start).expect("range");
        link.temporal = BiTemporalInterval::new(empty, link.temporal.transaction_time());
    });

    let db = open(dir.path(), true);
    assert_eq!(role_at(&db, node, as_admin), None, "the edit took effect");
    assert_reported(&db, EntityKind::Node, node.as_u64());
}

/// The attacker ends the chain of links early, which hides all versions before
/// that point.
#[test]
fn a_cold_link_that_ends_the_chain_early_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (node, [as_admin, as_auditor], [_, second]) = mallory(dir.path());

    edit_node_link(dir.path(), second, |link| link.prev_version = None);

    let db = open(dir.path(), true);
    assert_eq!(role_at(&db, node, as_auditor).as_deref(), Some("auditor"));
    assert_eq!(role_at(&db, node, as_admin), None, "the edit took effect");
    assert_reported(&db, EntityKind::Node, node.as_u64());
}

/// `alice -APPROVED-> payment`, with an old version, next to an innocent `bob`.
struct Approval {
    alice: NodeId,
    bob: NodeId,
    edge: EdgeId,
    first: VersionId,
    then: Timestamp,
}

fn approval(dir: &Path, cold: bool) -> Approval {
    let db = open(dir, cold);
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
    let first = db.get_edge_history(edge).expect("history").versions[0].version_id;
    if cold {
        assert!(db.flush_history().expect("flush").bytes_moved > 0);
    }
    assert!(db.verify_chain().expect("verify").passed, "clean chain");
    Approval {
        alice,
        bob,
        edge,
        first,
        then,
    }
}

/// "Bob approved the payment": the attacker gives the old version of the edge
/// another source.
#[test]
fn a_cold_link_with_another_endpoint_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = approval(dir.path(), true);

    edit_edge_link(dir.path(), a.first, |link| link.source = a.bob);

    let db = open(dir.path(), true);
    let outgoing = |node| db.get_outgoing_edges_at_time(node, a.then, a.then);
    assert_eq!(outgoing(a.bob), [a.edge], "the edit took effect");
    assert!(outgoing(a.alice).is_empty(), "the edit took effect");
    assert_reported(&db, EntityKind::Edge, a.edge.as_u64());
}

/// The same claim without a cold tier: a forged entry in the persisted
/// temporal adjacency index.
#[test]
fn a_forged_temporal_adjacency_entry_is_not_used() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = approval(dir.path(), false);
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
