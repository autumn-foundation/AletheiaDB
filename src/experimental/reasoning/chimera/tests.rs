use super::*;
use crate::index::vector::{DistanceMetric, HnswConfig};
use tempfile::tempdir;

fn create_test_db() -> (AletheiaDB, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let wal_path = dir.path().join("wal");
    let data_path = dir.path().join("data");
    std::fs::create_dir_all(&wal_path).unwrap();
    std::fs::create_dir_all(&data_path).unwrap();

    let wal_config = crate::config::WalConfigBuilder::new()
        .wal_dir(wal_path)
        .build();

    let persistence_config = crate::storage::index_persistence::PersistenceConfig {
        data_dir: data_path,
        enabled: false,
        ..Default::default()
    };

    let config = crate::AletheiaDBConfig::builder()
        .wal(wal_config)
        .persistence(persistence_config)
        .build();

    (AletheiaDB::with_unified_config(config).unwrap(), dir)
}

#[test]
fn test_chimera_vector_blend() {
    let (db, _dir) = create_test_db();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();

    // Node A: [0.0, 0.0]
    let a = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 0.0])
                .build(),
        )
        .unwrap();
    // Node B: [10.0, 10.0]
    let b = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[10.0, 10.0])
                .build(),
        )
        .unwrap();

    let engine = ChimeraEngine::new(&db);
    let config = SynthesisConfig {
        alpha: 0.5,
        default_strategy: PropertyMergeStrategy::Lerp,
        ..Default::default()
    };

    let chimera = engine.synthesize(a, b, config).unwrap();
    let node = db.get_node(chimera).unwrap();
    let vec = node.get_property("vec").unwrap().as_vector().unwrap();

    // Expect mean: [5.0, 5.0]
    assert_eq!(vec, &[5.0, 5.0]);
}

#[test]
fn test_chimera_property_merge() {
    let (db, _dir) = create_test_db();

    let a = db
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert("age", 20)
                .insert("name", "Alice")
                .insert("skill", "Rust")
                .build(),
        )
        .unwrap();

    let b = db
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert("age", 40)
                .insert("name", "Bob")
                .insert("city", "London")
                .build(),
        )
        .unwrap();

    let mut strategies = HashMap::new();
    strategies.insert("age".to_string(), PropertyMergeStrategy::Mean);
    strategies.insert("name".to_string(), PropertyMergeStrategy::Concatenate);
    strategies.insert("skill".to_string(), PropertyMergeStrategy::KeepA);
    strategies.insert("city".to_string(), PropertyMergeStrategy::KeepB);

    let config = SynthesisConfig {
        alpha: 0.5,
        default_strategy: PropertyMergeStrategy::KeepA,
        property_strategies: strategies,
        string_separator: "&".to_string(),
        new_label: Some("Hybrid".to_string()),
    };

    let engine = ChimeraEngine::new(&db);
    let chimera = engine.synthesize(a, b, config).unwrap();
    let node = db.get_node(chimera).unwrap();

    assert!(node.has_label_str("Hybrid"));
    assert_eq!(node.get_property("age").unwrap().as_float(), Some(30.0));
    assert_eq!(
        node.get_property("name").unwrap().as_str(),
        Some("Alice&Bob")
    );
    assert_eq!(node.get_property("skill").unwrap().as_str(), Some("Rust"));
    assert_eq!(node.get_property("city").unwrap().as_str(), Some("London"));
}

#[test]
fn test_chimera_edge_inheritance() {
    let (db, _dir) = create_test_db();

    let a = db.create_node("A", Default::default()).unwrap();
    let b = db.create_node("B", Default::default()).unwrap();
    let target = db.create_node("Target", Default::default()).unwrap();
    let source = db.create_node("Source", Default::default()).unwrap();

    // A -> Target
    db.create_edge(a, target, "OUT", Default::default())
        .unwrap();
    // Source -> B
    db.create_edge(source, b, "IN", Default::default()).unwrap();

    let engine = ChimeraEngine::new(&db);
    let chimera = engine.synthesize(a, b, Default::default()).unwrap();

    // Check Outgoing: Chimera -> Target
    let out_edges = db.get_outgoing_edges(chimera);
    assert_eq!(out_edges.len(), 1);
    let edge = db.get_edge(out_edges[0]).unwrap();
    assert_eq!(edge.target, target);

    // Check Incoming: Source -> Chimera
    let in_edges = db.get_incoming_edges(chimera);
    assert_eq!(in_edges.len(), 1);
    let edge = db.get_edge(in_edges[0]).unwrap();
    assert_eq!(edge.source, source);
}
