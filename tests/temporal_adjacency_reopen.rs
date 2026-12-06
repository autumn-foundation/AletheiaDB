//! AS OF adjacency survives a restart.
//!
//! Startup replaced the temporal adjacency index with an empty one after it
//! had loaded the index file and replayed the WAL, so every
//! `get_outgoing_edges_at_time` / `get_incoming_edges_at_time` (and the AS OF
//! traversals built on them) returned nothing for edges written before the
//! restart. Found by `tests/battle_model_based.rs`.

use aletheiadb::config::AletheiaDBConfig;
use aletheiadb::core::id::{EdgeId, NodeId};
use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::{AletheiaDB, Timestamp, WalConfigBuilder, WriteOps, time};

fn far() -> Timestamp {
    time::from_secs(4_000_000_000)
}

fn empty() -> aletheiadb::core::property::PropertyMap {
    PropertyMapBuilder::new().build()
}

struct Written {
    a: NodeId,
    b: NodeId,
    loop_edge: EdgeId,
    ab: EdgeId,
    /// Commit time of the write that created both edges.
    created: Timestamp,
    /// Commit time of the delete of `ab`.
    deleted: Timestamp,
}

fn write_graph(db: &AletheiaDB) -> Written {
    let mut tx = db.write_transaction().expect("begin");
    let a = tx.create_node("N", empty()).expect("a");
    let b = tx.create_node("N", empty()).expect("b");
    let loop_edge = tx.create_edge(a, a, "SELF", empty()).expect("loop");
    let ab = tx.create_edge(a, b, "AB", empty()).expect("ab");
    let created = tx.commit_with_timestamp().expect("commit create");

    let mut tx = db.write_transaction().expect("begin");
    tx.update_edge(ab, PropertyMapBuilder::new().insert("w", 1).build())
        .expect("update ab");
    tx.commit().expect("commit update");

    let mut tx = db.write_transaction().expect("begin");
    tx.delete_edge(ab).expect("delete ab");
    let deleted = tx.commit_with_timestamp().expect("commit delete");
    Written {
        a,
        b,
        loop_edge,
        ab,
        created,
        deleted,
    }
}

fn sorted(mut v: Vec<EdgeId>) -> Vec<EdgeId> {
    v.sort();
    v
}

fn assert_as_of(db: &AletheiaDB, w: &Written, ctx: &str) {
    let mut both = vec![w.loop_edge, w.ab];
    both.sort();
    assert_eq!(
        sorted(db.get_outgoing_edges_at_time(w.a, far(), w.created)),
        both,
        "{ctx}: outgoing of a as of creation"
    );
    assert_eq!(
        db.get_incoming_edges_at_time(w.b, far(), w.created),
        vec![w.ab],
        "{ctx}: incoming of b as of creation"
    );
    assert_eq!(
        db.get_incoming_edges_at_time(w.a, far(), w.created),
        vec![w.loop_edge],
        "{ctx}: self-loop is incoming too"
    );
    assert_eq!(
        db.get_outgoing_edges_at_time(w.a, far(), w.deleted),
        vec![w.loop_edge],
        "{ctx}: deleted edge is gone as of the delete"
    );
    assert!(
        db.get_incoming_edges_at_time(w.b, far(), w.deleted)
            .is_empty(),
        "{ctx}: no incoming for b after the delete"
    );
    let now = time::now();
    assert_eq!(
        db.get_outgoing_edges_at_time(w.a, now, now),
        vec![w.loop_edge],
        "{ctx}: current AS OF view"
    );
}

#[test]
fn as_of_adjacency_survives_reopen_with_index_persistence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let w = {
        let db = AletheiaDB::open(dir.path()).expect("open");
        let w = write_graph(&db);
        assert_as_of(&db, &w, "before reopen");
        w
    };
    {
        let db = AletheiaDB::open(dir.path()).expect("reopen");
        assert_as_of(&db, &w, "after first reopen");
    }
    // The second reopen loads the index file the first reopen persisted,
    // then rebuilds from versions on top of it: no duplicate entries.
    let db = AletheiaDB::open(dir.path()).expect("reopen again");
    assert_as_of(&db, &w, "after second reopen");
}

#[test]
fn as_of_adjacency_survives_reopen_wal_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = || {
        AletheiaDBConfig::builder()
            .wal(
                WalConfigBuilder::new()
                    .wal_dir(dir.path().to_path_buf())
                    .build(),
            )
            .build()
    };
    let w = {
        let db = AletheiaDB::with_unified_config(config()).expect("open");
        let w = write_graph(&db);
        assert_as_of(&db, &w, "before reopen");
        w
    };
    let db = AletheiaDB::with_unified_config(config()).expect("reopen");
    assert_eq!(db.edge_count(), 1, "WAL replay restored the live edge");
    assert_as_of(&db, &w, "after WAL-only reopen");
}

#[test]
fn edges_written_after_reopen_join_restored_ones() {
    let dir = tempfile::tempdir().expect("tempdir");
    let w = {
        let db = AletheiaDB::open(dir.path()).expect("open");
        write_graph(&db)
    };
    let db = AletheiaDB::open(dir.path()).expect("reopen");
    let mut tx = db.write_transaction().expect("begin");
    let ba = tx.create_edge(w.b, w.a, "BA", empty()).expect("ba");
    let after = tx.commit_with_timestamp().expect("commit");
    assert_eq!(
        sorted(db.get_incoming_edges_at_time(w.a, far(), after)),
        sorted(vec![w.loop_edge, ba]),
    );
    assert_eq!(
        db.get_outgoing_edges_at_time(w.a, far(), after),
        vec![w.loop_edge],
    );
}

/// An edge created and updated in one transaction leaves superseded
/// versions with an empty transaction interval and the same coordinates as
/// the live one. The rebuild must index the live version, not one of those.
#[test]
fn edge_updated_in_its_creating_transaction_survives_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (a, e, ts) = {
        let db = AletheiaDB::open(dir.path()).expect("open");
        let mut tx = db.write_transaction().expect("begin");
        let a = tx.create_node("N", empty()).expect("a");
        let e = tx
            .create_edge(
                a,
                a,
                "SELF",
                PropertyMapBuilder::new().insert("k", 0).build(),
            )
            .expect("edge");
        tx.update_edge(e, empty()).expect("update 1");
        tx.update_edge(e, PropertyMapBuilder::new().insert("j", 1).build())
            .expect("update 2");
        let ts = tx.commit_with_timestamp().expect("commit");
        assert_eq!(db.get_outgoing_edges_at_time(a, far(), ts), vec![e]);
        (a, e, ts)
    };
    for round in 0..2 {
        let db = AletheiaDB::open(dir.path()).expect("reopen");
        assert_eq!(
            db.get_outgoing_edges_at_time(a, far(), ts),
            vec![e],
            "reopen {round}"
        );
        assert_eq!(db.get_incoming_edges_at_time(a, far(), ts), vec![e]);
    }
}
