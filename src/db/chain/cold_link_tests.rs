//! An attacker who can write the data directory edits the links of the cold tier
//! (ADR-0089, ADR-0094). An open fills the temporal indexes from them, so an edit
//! changes what an `AS OF` read answers. `verify_chain` must report it, or the
//! open must refuse the store.
//!
//! The files have no public writer, so these tests are in the crate. The other
//! tests of this threat model are in
//! `tests/integration/warden_chain_derived_indexes.rs`.

use std::path::Path;
use std::time::Duration;

use crate::config::durable_config_for_data_dir;
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::temporal::{BiTemporalInterval, TimeRange};
use crate::core::version::{EdgeVersion, NodeVersion};
use crate::provenance_chain::{ChainConfig, ChainFsyncMode, EntityKind};
use crate::storage::cold_store::open::sorted_dir;
use crate::storage::redb_cold_storage::ColdRecord;
use crate::storage::sorted_files::disk::RealDisk;
use crate::storage::sorted_files::record::{Batch, Key};
use crate::storage::sorted_files::store::SortedStore;
use crate::{
    AletheiaDB, AletheiaDBConfig, GLOBAL_INTERNER, PropertyMap, PropertyMapBuilder, Timestamp,
    WriteOps, time,
};

fn config(dir: &Path) -> AletheiaDBConfig {
    let mut config = durable_config_for_data_dir(dir);
    config.chain = ChainConfig {
        enabled: true,
        fsync: ChainFsyncMode::PerTransaction,
        dir: None,
    };
    config.historical.enable_cold_storage_in(dir);
    config.historical.auto_flush = false;
    config
}

fn open(dir: &Path) -> AletheiaDB {
    AletheiaDB::with_unified_config(config(dir)).expect("open chain-enabled database")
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

/// Write to the files of the cold tier, as an attacker with write access to the
/// data directory can.
fn edit_files(dir: &Path, edit: impl FnOnce(&SortedStore, &mut Batch)) {
    let disk = RealDisk::new(sorted_dir(&dir.join("cold.redb"))).expect("open the directory");
    let store = SortedStore::open(Box::new(disk), None).expect("open the cold tier");
    let mut batch = Batch::default();
    edit(&store, &mut batch);
    store.save(batch, 0).expect("save");
}

fn link_of<V: ColdRecord>(store: &SortedStore, version: VersionId) -> V {
    let key = Key::current(V::LINK_KIND, version.as_u64());
    let link = store.view().get(key).expect("get").expect("link");
    V::decode(&link).expect("decode")
}

fn edit_link<V: ColdRecord>(dir: &Path, version: VersionId, edit: impl FnOnce(&mut V)) {
    edit_files(dir, |store, batch| {
        let mut link = link_of::<V>(store, version);
        edit(&mut link);
        batch.put(Key::current(V::LINK_KIND, version.as_u64()), link.encode());
    });
}

fn hide(link: &mut NodeVersion) {
    let start = link.temporal.valid_time().start();
    let empty = TimeRange::new(start, start).expect("range");
    link.temporal = BiTemporalInterval::new(empty, link.temporal.transaction_time());
}

/// A node that was `admin`, then `auditor`, then `guest`, with the first two
/// versions on disk. Gives the node, a time in each of the first two states,
/// and the ids of their versions.
fn mallory(dir: &Path) -> (NodeId, [Timestamp; 2], [VersionId; 2]) {
    let db = open(dir);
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
        let db = open(dir.path());
        assert_eq!(role_at(&db, node, as_admin).as_deref(), Some("admin"));
        assert!(db.verify_chain().expect("verify").passed, "clean reopen");
    }

    edit_link::<NodeVersion>(dir.path(), first, hide);

    let db = open(dir.path());
    assert_eq!(role_at(&db, node, as_admin), None, "the edit took effect");
    assert_reported(&db, EntityKind::Node, node.as_u64());
}

/// The attacker ends the chain of links early, which hides all versions before
/// that point.
#[test]
fn a_cold_link_that_ends_the_chain_early_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (node, [as_admin, as_auditor], [_, second]) = mallory(dir.path());

    edit_link::<NodeVersion>(dir.path(), second, |link| link.prev_version = None);

    let db = open(dir.path());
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

fn approval(dir: &Path) -> Approval {
    let db = open(dir);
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
    assert!(db.flush_history().expect("flush").bytes_moved > 0);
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
    let a = approval(dir.path());

    edit_link::<EdgeVersion>(dir.path(), a.first, |link| link.source = a.bob);

    let db = open(dir.path());
    let outgoing = |node| db.get_outgoing_edges_at_time(node, a.then, a.then);
    assert_eq!(outgoing(a.bob), [a.edge], "the edit took effect");
    assert!(outgoing(a.alice).is_empty(), "the edit took effect");
    assert_reported(&db, EntityKind::Edge, a.edge.as_u64());
}

/// Only the type of the old edge version changes, so every id and time is
/// still right.
#[test]
fn a_cold_link_with_another_label_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = approval(dir.path());

    let forged = GLOBAL_INTERNER.intern("REJECTED").expect("intern");
    edit_link::<EdgeVersion>(dir.path(), a.first, |link| link.label = forged);

    let db = open(dir.path());
    assert_reported(&db, EntityKind::Edge, a.edge.as_u64());
}

#[test]
fn a_removed_cold_link_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (node, [as_admin, _], [first, _]) = mallory(dir.path());
    edit_files(dir.path(), |_, batch| {
        batch.delete(Key::current(NodeVersion::LINK_KIND, first.as_u64()));
    });

    let db = open(dir.path());
    assert_eq!(role_at(&db, node, as_admin), None, "the edit took effect");
    assert_reported(&db, EntityKind::Node, node.as_u64());
}

/// The attacker keeps the honest link and adds a second one for the same version
/// under another key. An open reads the links in key order, so the last one would
/// win. It refuses the store.
#[test]
fn a_second_link_for_a_version_is_refused() {
    for same_id in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let (_, _, [first, _]) = mallory(dir.path());
        edit_files(dir.path(), |store, batch| {
            let mut link = link_of::<NodeVersion>(store, first);
            hide(&mut link);
            let key = Key {
                kind: NodeVersion::LINK_KIND,
                entity: if same_id { first.as_u64() } else { 999_999 },
                version: u64::from(same_id),
            };
            batch.put(key, link.encode());
        });

        let error = AletheiaDB::with_unified_config(config(dir.path()))
            .map(drop)
            .expect_err("the open must refuse the link");
        assert!(error.to_string().contains("under the key"), "{error}");
    }
}
