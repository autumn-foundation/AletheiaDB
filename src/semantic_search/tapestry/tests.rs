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
fn test_tapestry_weave() {
    let (db, _dir) = create_test_db();

    // Topology:
    // A -> B -> C -> D -> E
    //
    // Waypoints: Weave from A to E through C.

    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0]) // Vectors don't matter much here, just need them for A*
        .build();

    let a = db.create_node("Node", props.clone()).unwrap();
    let b = db.create_node("Node", props.clone()).unwrap();
    let c = db.create_node("Node", props.clone()).unwrap();
    let d = db.create_node("Node", props.clone()).unwrap();
    let e = db.create_node("Node", props.clone()).unwrap();

    db.create_edge(a, b, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(b, c, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(c, d, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(d, e, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    let tapestry = TapestryEngine::new(&db);
    let path = tapestry.weave(a, &[c], e, "vec").unwrap();

    assert_eq!(path, vec![a, b, c, d, e]);
}
