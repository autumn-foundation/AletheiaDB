//! `AletheiaDB::with_wal_config` recovers the WAL directory it is given.
//!
//! It used to start empty on a directory that already held a WAL. The
//! reopened database handed out `NodeId(0)` again, the write was
//! acknowledged, and the next recovering open dropped it because the replay
//! saw a second create of an id it already had. Found by battle testing.

use aletheiadb::config::AletheiaDBConfig;
use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::core::version::AnchorConfig;
use aletheiadb::{AletheiaDB, WalConfig, WalConfigBuilder, WriteOps};
use std::path::Path;

fn wal_config(dir: &Path) -> WalConfig {
    WalConfigBuilder::new().wal_dir(dir.to_path_buf()).build()
}

fn n(db: &AletheiaDB, id: aletheiadb::core::id::NodeId) -> Option<i64> {
    db.get_node(id)
        .ok()
        .and_then(|node| node.properties.get("n").and_then(|v| v.as_int()))
}

#[test]
fn with_wal_config_reopen_recovers_state_and_ids() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = {
        let db = AletheiaDB::with_wal_config(wal_config(dir.path())).expect("open");
        db.create_node("A", PropertyMapBuilder::new().insert("n", 1).build())
            .expect("create first")
    };
    let (second, edge) = {
        let db = AletheiaDB::with_wal_config(wal_config(dir.path())).expect("reopen");
        assert_eq!(db.node_count(), 1, "reopen sees the first session's node");
        assert_eq!(n(&db, first), Some(1));
        let second = db
            .create_node("B", PropertyMapBuilder::new().insert("n", 2).build())
            .expect("create second");
        assert_ne!(second, first, "a reopened database must not reuse ids");
        let edge = db
            .write(|tx| tx.create_edge(first, second, "E", PropertyMapBuilder::new().build()))
            .expect("edge");
        (second, edge)
    };
    // A recovering open of the same WAL sees both sessions' writes.
    let db = AletheiaDB::with_unified_config(
        AletheiaDBConfig::builder()
            .wal(wal_config(dir.path()))
            .build(),
    )
    .expect("unified open");
    assert_eq!(db.node_count(), 2);
    assert_eq!(n(&db, first), Some(1));
    assert_eq!(n(&db, second), Some(2));
    assert_eq!(db.get_outgoing_edges(first), vec![edge]);
}

#[test]
fn with_config_is_ephemeral() {
    let anchor = AnchorConfig {
        anchor_interval: 3,
        max_delta_chain: 5,
    };
    {
        let db = AletheiaDB::with_config(anchor.clone()).expect("open");
        db.create_node("A", PropertyMapBuilder::new().build())
            .expect("create");
    }
    let db = AletheiaDB::with_config(anchor).expect("open again");
    assert_eq!(
        db.node_count(),
        0,
        "with_config must not share state through a working-directory WAL"
    );
}
