//! Provenance hash chain: an at-rest edit to a version's interval **end** must
//! fail `verify_chain`.
//!
//! Threat model: an attacker who can write the database's data directory at
//! rest (a storage admin, a backup custodian, a compromised volume; the party
//! the tamper-evident chain exists to catch) edits the persisted temporal
//! index so that history answers differently, and `aletheia verify` /
//! `verify_chain` still reports PASS. No operator did anything the provenance
//! chain guide told them not to do: the chain is enabled, the data is the
//! default unencrypted layout, and verification runs after a normal reopen.
//!
//! Each test drives the public API only: write through `AletheiaDB`, close it,
//! rewrite `indexes/temporal/versions.idx` with the public index-persistence
//! load/save functions (which recompute the CRC, as any attacker can), reopen
//! through the normal recovery path, then call `verify_chain` and a temporal
//! read.

use std::path::Path;
use std::time::Duration;

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::hlc::HybridTimestamp;
use aletheiadb::core::temporal::time;
use aletheiadb::provenance_chain::{ChainConfig, ChainFsyncMode};
use aletheiadb::storage::index_persistence::temporal::{load_temporal_index, save_temporal_index};
use aletheiadb::{AletheiaDB, DurabilityMode, PersistenceConfig, PropertyMapBuilder};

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

fn versions_idx(dir: &Path) -> std::path::PathBuf {
    dir.join("indexes")
        .join("indexes")
        .join("temporal")
        .join("versions.idx")
}

/// Rewrite the persisted temporal index with `edit`, as an attacker with
/// write access to the data directory would (the file's CRC is recomputed).
fn tamper(
    dir: &Path,
    edit: impl FnOnce(&mut aletheiadb::storage::index_persistence::TemporalIndexData),
) {
    let path = versions_idx(dir);
    let mut data = load_temporal_index(&path).expect("load persisted temporal index");
    edit(&mut data);
    save_temporal_index(&data, &path).expect("rewrite persisted temporal index");
}

fn person(name: &str) -> aletheiadb::PropertyMap {
    PropertyMapBuilder::new().insert("name", name).build()
}

/// A retraction dated in the future ("Mallory's access ends in 30 days") is
/// erased on disk. Before the fix `verify_chain` passed and the node read as
/// valid after the retraction date.
#[test]
fn undoing_a_future_dated_node_retraction_on_disk_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (node, now) = {
        let db = open(dir.path());
        let node = db.create_node("Grant", person("mallory")).expect("create");
        let now = time::now();
        db.retract_node(node, at(now, 30 * DAY_MICROS))
            .expect("future-dated retraction");
        wait_sealed(&db, 2);
        assert!(db.verify_chain().expect("verify").passed, "clean chain");
        assert!(
            db.get_node_at_valid_time(node, at(now, 60 * DAY_MICROS))
                .is_err(),
            "control: the grant has ended 60 days out"
        );
        db.persist_indexes().expect("persist");
        (node, now)
    };

    tamper(dir.path(), |data| {
        for v in &mut data.node_versions {
            if v.node_id == node.as_u64() && v.valid_to.is_some() {
                v.valid_to = None;
                v.valid_to_logical = None;
            }
        }
    });

    let db = open(dir.path());
    assert!(
        db.get_node_at_valid_time(node, at(now, 60 * DAY_MICROS))
            .is_ok(),
        "precondition: the on-disk edit did change what history answers"
    );
    let verdict = db.verify_chain().expect("verify");
    assert!(
        !verdict.passed,
        "erasing a future-dated retraction must fail verification: {verdict:?}"
    );
}

/// A live fact is silently ended on disk by giving its current version a
/// valid-time end just after it was recorded.
#[test]
fn ending_a_live_node_on_disk_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let node = {
        let db = open(dir.path());
        let node = db.create_node("Person", person("alice")).expect("create");
        wait_sealed(&db, 1);
        assert!(db.verify_chain().expect("verify").passed, "clean chain");
        db.persist_indexes().expect("persist");
        node
    };

    tamper(dir.path(), |data| {
        for v in &mut data.node_versions {
            if v.node_id == node.as_u64() {
                v.valid_to = Some(v.tx_time + 1);
                v.valid_to_logical = Some(0);
            }
        }
    });

    let db = open(dir.path());
    assert!(
        db.get_node_at_valid_time(node, at(time::now(), DAY_MICROS))
            .is_err(),
        "precondition: the on-disk edit ended the fact"
    );
    let verdict = db.verify_chain().expect("verify");
    assert!(
        !verdict.passed,
        "ending a live fact on disk must fail verification: {verdict:?}"
    );
}

/// Same as the node case, for an edge: a future-dated edge retraction is
/// erased on disk.
#[test]
fn undoing_a_future_dated_edge_retraction_on_disk_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (edge, now) = {
        let db = open(dir.path());
        let a = db.create_node("Person", person("alice")).expect("a");
        let b = db.create_node("Vault", person("vault")).expect("b");
        let edge = db
            .create_edge(a, b, "CAN_OPEN", PropertyMapBuilder::new().build())
            .expect("edge");
        let now = time::now();
        db.retract_edge(edge, at(now, 30 * DAY_MICROS))
            .expect("future-dated edge retraction");
        wait_sealed(&db, 4);
        assert!(db.verify_chain().expect("verify").passed, "clean chain");
        assert!(
            db.get_edge_at_valid_time(edge, at(now, 60 * DAY_MICROS))
                .is_err(),
            "control: the edge has ended 60 days out"
        );
        db.persist_indexes().expect("persist");
        (edge, now)
    };

    tamper(dir.path(), |data| {
        for v in &mut data.edge_versions {
            if v.edge_id == edge.as_u64() && v.valid_to.is_some() {
                v.valid_to = None;
                v.valid_to_logical = None;
            }
        }
    });

    let db = open(dir.path());
    assert!(
        db.get_edge_at_valid_time(edge, at(now, 60 * DAY_MICROS))
            .is_ok(),
        "precondition: the on-disk edit did change what history answers"
    );
    let verdict = db.verify_chain().expect("verify");
    assert!(
        !verdict.passed,
        "erasing a future-dated edge retraction must fail verification: {verdict:?}"
    );
}

/// An interior version's transaction-time end is moved earlier, opening a gap
/// in which an `AS OF` read finds no version of the node at all.
#[test]
fn opening_a_transaction_time_gap_on_disk_fails_verification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (node, probe) = {
        let db = open(dir.path());
        let node = db.create_node("Person", person("alice")).expect("create");
        std::thread::sleep(Duration::from_millis(20));
        let probe = time::now();
        std::thread::sleep(Duration::from_millis(20));
        db.update_node_with_valid_time(node, person("alice-2"), None)
            .expect("update");
        wait_sealed(&db, 2);
        assert!(db.verify_chain().expect("verify").passed, "clean chain");
        assert!(
            db.get_node_at_time(node, probe, probe).is_ok(),
            "control: the first version is visible as of the probe"
        );
        db.persist_indexes().expect("persist");
        (node, probe)
    };

    tamper(dir.path(), |data| {
        for v in &mut data.node_versions {
            if v.node_id == node.as_u64() && v.tx_end.is_some() {
                v.tx_end = Some(v.tx_time + 1);
                v.tx_end_logical = Some(0);
            }
        }
    });

    let db = open(dir.path());
    assert!(
        db.get_node_at_time(node, probe, probe).is_err(),
        "precondition: the on-disk edit hid the first version as of the probe"
    );
    let verdict = db.verify_chain().expect("verify");
    assert!(
        !verdict.passed,
        "a transaction-time gap must fail verification: {verdict:?}"
    );
}

/// Regression gate for the stricter timeline check: an untampered history with
/// every kind of write (updates, a backdated update, a valid-time-dated create,
/// a future-dated and a "now" retraction, deletes, a cascade, edge updates and
/// several writes in one transaction) verifies before and after a reopen.
#[test]
fn untampered_mixed_history_still_verifies_after_reopen() {
    use aletheiadb::WriteOps;

    let dir = tempfile::tempdir().expect("tempdir");
    {
        let db = open(dir.path());
        let now = time::now();
        let a = db.create_node("Person", person("a")).expect("a");
        let b = db
            .create_node_with_valid_time("Person", person("b"), Some(at(now, -10 * DAY_MICROS)))
            .expect("b");
        let c = db.create_node("Person", person("c")).expect("c");
        let ab = db
            .create_edge(a, b, "KNOWS", PropertyMapBuilder::new().build())
            .expect("ab");
        let bc = db
            .create_edge(b, c, "KNOWS", PropertyMapBuilder::new().build())
            .expect("bc");
        db.update_node_with_valid_time(a, person("a2"), None)
            .expect("update a");
        db.update_node_with_valid_time(b, person("b1"), Some(at(now, -5 * DAY_MICROS)))
            .expect("backdated update b");
        db.update_edge_with_valid_time(ab, person("weight"), None)
            .expect("update ab");
        db.write(|tx| -> aletheiadb::Result<()> {
            tx.update_node(b, person("b2"))?;
            tx.update_node(b, person("b3"))?;
            Ok(())
        })
        .expect("two updates in one transaction");
        db.retract_edge(bc, at(now, 7 * DAY_MICROS))
            .expect("future edge retraction");
        db.retract_node(c, time::now()).expect("now retraction");
        let d = db.create_node("Person", person("d")).expect("d");
        db.write(|tx| tx.delete_node(d)).expect("delete d");
        let e = db.create_node("Person", person("e")).expect("e");
        let f = db.create_node("Person", person("f")).expect("f");
        db.create_edge(e, f, "KNOWS", PropertyMapBuilder::new().build())
            .expect("ef");
        db.write(|tx| tx.delete_node_cascade(e)).expect("cascade e");
        db.write(|tx| tx.delete_edge(ab)).expect("delete ab");
        db.update_node_with_valid_time(a, person("a4"), None)
            .expect("update a again");

        // Sealing runs in the background, so the head can still be empty here.
        wait_sealed(&db, 1);
        std::thread::sleep(Duration::from_millis(50));
        let verdict = db.verify_chain().expect("verify");
        assert!(verdict.passed, "untampered history verifies: {verdict:?}");
        db.persist_indexes().expect("persist");
    }
    let db = open(dir.path());
    let verdict = db.verify_chain().expect("verify");
    assert!(
        verdict.passed,
        "untampered history verifies after reopen: {verdict:?}"
    );
}
