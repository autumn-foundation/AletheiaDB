//! Issue #3967: a reopen must not reuse a version id.
//!
//! A structural version id has bit 62 set. The startup seed of the version id
//! generator must compare sequence numbers, not raw ids. If not, the seed goes
//! back to the sequence of the structural id and the next write overwrites an
//! old version.

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::id::{EdgeId, NodeId, VersionId};
use aletheiadb::core::temporal::time;
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::{AletheiaDB, PropertyMapBuilder, WriteOps};
use std::collections::BTreeSet;
use tempfile::TempDir;

fn config(dir: &TempDir) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: dir.path().join("data"),
            load_on_startup: true,
            ..Default::default()
        })
        .build()
}

/// The reopen must load the persisted indexes. WAL replay alone does not
/// show the defect.
fn assert_indexes_persisted(dir: &TempDir) {
    let temporal = dir.path().join("data").join("indexes").join("temporal");
    let files = std::fs::read_dir(&temporal).map_or(0, Iterator::count);
    assert!(files > 0, "no temporal index in {}", temporal.display());
}

/// All version ids in the history of each node and edge.
fn history_ids(db: &AletheiaDB, nodes: &[NodeId], edges: &[EdgeId]) -> BTreeSet<VersionId> {
    let mut ids = BTreeSet::new();
    for &n in nodes {
        ids.extend(
            db.get_node_history(n)
                .unwrap()
                .versions
                .iter()
                .map(|v| v.version_id),
        );
    }
    for &e in edges {
        ids.extend(
            db.get_edge_history(e)
                .unwrap()
                .versions
                .iter()
                .map(|v| v.version_id),
        );
    }
    ids
}

/// The data of the issue: an update (structural version), then an edge
/// retraction (an ordinary version that is not current).
struct Seeded {
    nodes: Vec<NodeId>,
    retracted: EdgeId,
    ids: BTreeSet<VersionId>,
    retracted_versions: usize,
}

fn seed(dir: &TempDir) -> Seeded {
    let db = AletheiaDB::with_unified_config(config(dir)).unwrap();
    let empty = || PropertyMapBuilder::new().build();
    let a = db.create_node("N", empty()).unwrap();
    let b = db.create_node("N", empty()).unwrap();
    let n = db.create_node("N", empty()).unwrap();
    let e = db.create_edge(a, b, "L", empty()).unwrap();
    db.write(|tx| tx.update_node(n, PropertyMapBuilder::new().insert("x", 1i64).build()))
        .unwrap();
    db.retract_edge(e, time::now()).unwrap();
    let nodes = vec![a, b, n];
    Seeded {
        ids: history_ids(&db, &nodes, &[e]),
        retracted_versions: db.get_edge_history(e).unwrap().versions.len(),
        nodes,
        retracted: e,
    }
}

#[test]
fn a_reopen_does_not_reuse_a_version_id() {
    let dir = TempDir::new().unwrap();
    let s = seed(&dir);
    let (a, b) = (s.nodes[0], s.nodes[1]);

    assert_indexes_persisted(&dir);
    let db = AletheiaDB::with_unified_config(config(&dir)).unwrap();
    let f = db
        .create_edge(a, b, "L", PropertyMapBuilder::new().build())
        .unwrap();

    let new_id = db.get_edge(f).unwrap().current_version;
    assert!(
        !s.ids.contains(&new_id),
        "new version id {new_id} reuses an id from before the reopen: {:?}",
        s.ids
    );
    // If a write overwrites a version, a debug build panics here.
    let _ = db.stats();
    assert_eq!(
        db.get_edge_history(s.retracted).unwrap().versions.len(),
        s.retracted_versions,
        "the retraction of the old edge must stay in its history"
    );
    assert_eq!(
        history_ids(&db, &s.nodes, &[s.retracted]),
        s.ids,
        "the old history must not change"
    );
}

#[test]
fn a_second_reopen_keeps_every_version() {
    let dir = TempDir::new().unwrap();
    let s = seed(&dir);
    let (a, b) = (s.nodes[0], s.nodes[1]);

    let f = {
        let db = AletheiaDB::with_unified_config(config(&dir)).unwrap();
        db.create_edge(a, b, "L", PropertyMapBuilder::new().build())
            .unwrap()
    };

    let db = AletheiaDB::with_unified_config(config(&dir)).unwrap();
    let _ = db.stats();
    let f_ids = history_ids(&db, &[], &[f]);
    assert!(
        f_ids.is_disjoint(&s.ids),
        "the new edge {f_ids:?} shares a version id with the old history {:?}",
        s.ids
    );
    assert_eq!(history_ids(&db, &s.nodes, &[s.retracted]), s.ids);
}
