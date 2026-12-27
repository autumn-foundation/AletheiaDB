//! A saved version that names itself as the version before it.
//!
//! Before 0.5.0, WAL replay could write one version id two times
//! (Issue #4072) and leave such a link. The restore then counted the chain
//! for good, so the open never returned.

use aletheiadb::core::id::NodeId;
use aletheiadb::storage::index_persistence::temporal::{load_temporal_index, save_temporal_index};
use aletheiadb::{AletheiaDB, Error, PropertyMapBuilder, WriteOps};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

/// Opens `dir` on a thread, so a restore that hangs fails the test.
fn open(dir: &Path) -> AletheiaDB {
    let (send, receive) = mpsc::channel();
    let dir = dir.to_path_buf();
    std::thread::spawn(move || {
        let _ = send.send(AletheiaDB::open(&dir));
    });
    receive
        .recv_timeout(Duration::from_secs(60))
        .expect("the open returns")
        .unwrap()
}

fn text(db: &AletheiaDB, node: NodeId) -> String {
    let node = db.get_node(node).unwrap();
    format!(
        "{:?} {:?}",
        node.properties.get("text"),
        node.properties.get("keep")
    )
}

fn update(db: &AletheiaDB, node: NodeId, text: &str) {
    db.write(|tx| {
        tx.update_node(node, PropertyMapBuilder::new().insert("text", text).build())?;
        Ok::<_, Error>(())
    })
    .unwrap();
}

#[test]
fn a_looped_history_opens_with_its_current_state() {
    let dir = tempfile::tempdir().unwrap();
    let (node, before) = {
        let db = open(dir.path());
        let first = PropertyMapBuilder::new()
            .insert("text", "old")
            .insert("keep", "yes")
            .build();
        let node = db.create_node("Fact", first).unwrap();
        update(&db, node, "new");
        db.persist_indexes().unwrap();
        (node, text(&db, node))
    };

    let file = dir.path().join("indexes/indexes/temporal/versions.idx");
    let mut data = load_temporal_index(&file).unwrap();
    let mut looped = 0;
    for version in &mut data.node_versions {
        if version.prev_version.is_some() {
            version.prev_version = Some(version.version_id);
            looped += 1;
        }
    }
    assert!(looped > 0, "the update made a version with a link");
    save_temporal_index(&data, &file).unwrap();

    let db = open(dir.path());
    assert_eq!(text(&db, node), before);
    assert!(db.get_node_history(node).unwrap().versions.len() >= 2);

    // The mended chain takes a write, and a save and an open keep it.
    update(&db, node, "newer");
    let after = text(&db, node);
    db.persist_indexes().unwrap();
    drop(db);
    let db = open(dir.path());
    assert_eq!(text(&db, node), after);
    assert!(after.contains("newer") && after.contains("yes"), "{after}");
}
