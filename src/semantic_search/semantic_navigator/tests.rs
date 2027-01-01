use super::*;
use crate::config::AletheiaDBConfig;
use crate::config::WalConfigBuilder;
use crate::core::property::PropertyMapBuilder;
use tempfile::tempdir;

fn create_test_db() -> (AletheiaDB, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let wal_path = dir.path().join("wal");
    let data_path = dir.path().join("data");
    std::fs::create_dir_all(&wal_path).unwrap();
    std::fs::create_dir_all(&data_path).unwrap();

    let persistence_config = crate::storage::index_persistence::PersistenceConfig {
        data_dir: data_path,
        enabled: false,
        ..Default::default()
    };

    let config = AletheiaDBConfig::builder()
        .wal(WalConfigBuilder::new().wal_dir(wal_path).build())
        .persistence(persistence_config)
        .build();
    let db = AletheiaDB::with_unified_config(config).unwrap();
    (db, dir)
}

#[test]
fn test_semantic_path_linear() {
    let (db, _dir) = create_test_db();

    // A -> B -> C
    // Vectors:
    // A: [1.0, 0.0]
    // B: [0.707, 0.707] (45 degrees, "Halfway" semantically)
    // C: [0.0, 1.0] (90 degrees)

    // Graph Topology:
    // A -> B -> C
    // A -> D -> C (Alternative path)
    // D: [0.0, -1.0] (Opposite direction, semantically distant from C)

    // Semantic Navigator should prefer A -> B -> C because B is semantically closer to C than D is.

    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.707, 0.707])
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    let props_c = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let c = db.create_node("Node", props_c).unwrap();

    let props_d = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, -1.0])
        .build();
    let d = db.create_node("Node", props_d).unwrap();

    db.create_edge(a, b, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(b, c, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    db.create_edge(a, d, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(d, c, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    let nav = SemanticNavigator::new(&db);
    let path = nav.find_path(a, c, "vec").unwrap();

    assert_eq!(
        path,
        vec![a, b, c],
        "Should choose the semantically closer path via B"
    );
}

#[test]
fn test_missing_vector_fail() {
    let (db, _dir) = create_test_db();
    let a = db
        .create_node("Node", PropertyMapBuilder::new().build())
        .unwrap();
    let b = db
        .create_node("Node", PropertyMapBuilder::new().build())
        .unwrap();

    let nav = SemanticNavigator::new(&db);
    let result = nav.find_path(a, b, "vec");
    assert!(
        result.is_err(),
        "Should fail if start/end nodes lack vectors"
    );
}

#[test]
fn bounded_no_path_reports_no_path_outcome() {
    let (db, _dir) = create_test_db();
    // Two disconnected nodes, both with vectors, no edge between them.
    let a = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
        .unwrap();
    let b = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 1.0])
                .build(),
        )
        .unwrap();

    let nav = SemanticNavigator::new(&db);
    let outcome = nav.find_path_bounded(a, b, "vec", 1000).unwrap();
    assert_eq!(
        outcome,
        PathSearchOutcome::NoPath,
        "disconnected pair must report NoPath, not a hard error"
    );

    // The unbounded convenience wrapper preserves its historical contract:
    // NoPath is surfaced as an Err.
    assert!(nav.find_path(a, b, "vec").is_err());
}

#[test]
fn bounded_budget_exhausted_reports_budget_outcome() {
    let (db, _dir) = create_test_db();
    // Build a long chain A -> B -> C -> ... so a tiny budget is exhausted
    // before the far end is reached.
    let mut ids = Vec::new();
    for i in 0..50u64 {
        let x = (i as f32) / 50.0;
        let id = db
            .create_node(
                "Node",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[1.0 - x, x])
                    .build(),
            )
            .unwrap();
        ids.push(id);
    }
    for w in ids.windows(2) {
        db.create_edge(w[0], w[1], "NEXT", PropertyMapBuilder::new().build())
            .unwrap();
    }

    let nav = SemanticNavigator::new(&db);
    let outcome = nav
        .find_path_bounded(ids[0], ids[ids.len() - 1], "vec", 2)
        .unwrap();
    assert_eq!(
        outcome,
        PathSearchOutcome::BudgetExhausted { max_expansions: 2 },
        "a tiny budget on a long chain must report BudgetExhausted"
    );

    // A generous budget still finds the path.
    let found = nav
        .find_path_bounded(ids[0], ids[ids.len() - 1], "vec", usize::MAX)
        .unwrap();
    assert!(matches!(found, PathSearchOutcome::Found(_)));
}

/// `start` leads to `end` through `gone`, which is deleted, and `around`.
fn diamond_with_a_deleted_node(db: &AletheiaDB) -> [NodeId; 3] {
    use crate::api::transaction::WriteOps;
    let node = |x: f32| {
        let props = PropertyMapBuilder::new()
            .insert_vector("vec", &[x, 1.0 - x])
            .build();
        db.create_node("N", props).unwrap()
    };
    let (start, gone, around, end) = (node(1.0), node(1.0), node(0.5), node(1.0));
    for (source, target) in [(start, gone), (gone, end), (start, around), (around, end)] {
        db.create_edge(source, target, "K", PropertyMapBuilder::new().build())
            .unwrap();
    }
    db.write(|tx| tx.delete_node(gone)).unwrap();
    [start, around, end]
}

/// Issue #4263: a plain delete keeps the edges of the node.
#[test]
fn path_goes_around_a_deleted_node() {
    let (db, _dir) = create_test_db();
    let [start, around, end] = diamond_with_a_deleted_node(&db);
    let path = SemanticNavigator::new(&db)
        .find_path(start, end, "vec")
        .unwrap();
    assert_eq!(path, vec![start, around, end]);
}
