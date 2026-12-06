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
fn test_detect_duplicates() {
    let (db, _dir) = create_test_db();

    // Enable vector index
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("embedding", config).unwrap();

    // 1. Create Target Node: "John Smith" [1.0, 0.0]
    let props1 = PropertyMapBuilder::new()
        .insert("name", "John Smith")
        .insert_vector("embedding", &[1.0, 0.0])
        .build();
    let target = db.create_node("Person", props1).unwrap();

    // 2. Create Duplicate: "J. Smith" [0.99, 0.01] (Very similar)
    let props2 = PropertyMapBuilder::new()
        .insert("name", "J. Smith")
        .insert_vector("embedding", &[0.99, 0.01])
        .build();
    let duplicate = db.create_node("Person", props2).unwrap();

    // 3. Create Distinct: "Alice" [0.0, 1.0] (Orthogonal)
    let props3 = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert_vector("embedding", &[0.0, 1.0])
        .build();
    let distinct = db.create_node("Person", props3).unwrap();

    let detector = HighlanderDetector::new(&db);
    let duplicates = detector.find_duplicates(target, 0.9, 5).unwrap();

    // Should find "J. Smith"
    assert!(!duplicates.is_empty(), "Should find at least one duplicate");
    assert_eq!(duplicates[0].0, duplicate);
    assert!(duplicates[0].1 > 0.9);

    // Should NOT find "Alice"
    assert!(
        !duplicates.iter().any(|(id, _)| *id == distinct),
        "Should not find orthogonal vector"
    );
}

#[test]
fn test_merge_entities() {
    let (db, _dir) = create_test_db();

    // 1. Create Survivor: "Survivor"
    let props1 = PropertyMapBuilder::new()
        .insert("name", "Survivor")
        .insert("age", 30)
        .build();
    let survivor = db.create_node("Person", props1).unwrap();

    // 2. Create Victim: "Victim"
    let props2 = PropertyMapBuilder::new()
        .insert("name", "Victim") // Should be overwritten? Or ignored? Strategy dependent.
        .insert("city", "London") // Should be added to Survivor
        .build();
    let victim = db.create_node("Person", props2).unwrap();

    // 3. Create Edge to Victim: Friend -> Victim
    let friend = db
        .create_node("Person", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(
        friend,
        victim,
        "KNOWS",
        PropertyMapBuilder::new().insert("since", 2020).build(),
    )
    .unwrap();

    // 4. Create Edge from Victim: Victim -> Place
    let place = db
        .create_node("Place", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(victim, place, "LIVES_IN", PropertyMapBuilder::new().build())
        .unwrap();

    let merger = EntityMerger::new(&db);
    merger.merge(survivor, victim).unwrap();

    // Verify Victim is deleted
    assert!(
        db.get_node(victim).is_err(),
        "Victim node should be deleted"
    );

    // Verify Edges Moved
    // Friend -> Survivor
    let outgoing_friend = db.get_outgoing_edges_with_label(friend, "KNOWS");
    assert_eq!(outgoing_friend.len(), 1);
    let edge_id = outgoing_friend[0];
    let edge = db
        .get_edge(edge_id)
        .unwrap_or_else(|_| panic!("Failed to get friend edge {:?}", edge_id));
    assert_eq!(edge.target, survivor, "Edge should point to Survivor");
    assert_eq!(
        edge.properties.get("since").unwrap().as_int(),
        Some(2020),
        "Edge properties should be preserved"
    );

    // Survivor -> Place
    let outgoing_survivor = db.get_outgoing_edges_with_label(survivor, "LIVES_IN");
    assert_eq!(outgoing_survivor.len(), 1);
    let edge_id = outgoing_survivor[0];
    let edge = db
        .get_edge(edge_id)
        .unwrap_or_else(|_| panic!("Failed to get edge {:?}", edge_id));
    assert_eq!(edge.target, place, "Edge should start from Survivor");

    // Verify Properties Merged
    let survivor_node = db.get_node(survivor).unwrap();
    assert_eq!(
        survivor_node.properties.get("name").unwrap().as_str(),
        Some("Survivor"),
        "Survivor name should be preserved"
    );
    assert_eq!(
        survivor_node.properties.get("city").unwrap().as_str(),
        Some("London"),
        "City should be copied from Victim"
    );
}

#[test]
fn test_merge_self_error() {
    let (db, _dir) = create_test_db();
    let node = db
        .create_node("Person", PropertyMapBuilder::new().build())
        .unwrap();
    let merger = EntityMerger::new(&db);
    let result = merger.merge(node, node);
    assert!(result.is_err());
    assert!(format!("{}", result.unwrap_err()).contains("Cannot merge a node into itself"));
}

#[test]
fn test_merge_self_loops() {
    let (db, _dir) = create_test_db();
    let survivor = db
        .create_node("Survivor", PropertyMapBuilder::new().build())
        .unwrap();
    let victim = db
        .create_node("Victim", PropertyMapBuilder::new().build())
        .unwrap();

    // Create self-loop on victim: Victim -> Victim
    let _old_edge = db
        .create_edge(victim, victim, "SELF", PropertyMapBuilder::new().build())
        .unwrap();

    let merger = EntityMerger::new(&db);
    merger.merge(survivor, victim).unwrap();

    // Should become Survivor -> Survivor
    let outgoing = db.get_outgoing_edges_with_label(survivor, "SELF");
    assert_eq!(outgoing.len(), 1);
    let edge = db.get_edge(outgoing[0]).unwrap();
    assert_eq!(edge.source, survivor);
    assert_eq!(edge.target, survivor);
}

#[test]
fn test_merge_connected_nodes() {
    let (db, _dir) = create_test_db();
    let survivor = db
        .create_node("Survivor", PropertyMapBuilder::new().build())
        .unwrap();
    let victim = db
        .create_node("Victim", PropertyMapBuilder::new().build())
        .unwrap();

    // Edge: Survivor -> Victim
    db.create_edge(survivor, victim, "LINK", PropertyMapBuilder::new().build())
        .unwrap();

    // Edge: Victim -> Survivor
    db.create_edge(victim, survivor, "BACK", PropertyMapBuilder::new().build())
        .unwrap();

    let merger = EntityMerger::new(&db);
    merger.merge(survivor, victim).unwrap();

    // Survivor -> Victim should become Survivor -> Survivor (Self loop)
    let outgoing_link = db.get_outgoing_edges_with_label(survivor, "LINK");
    assert_eq!(outgoing_link.len(), 1);
    let edge_link = db.get_edge(outgoing_link[0]).unwrap();
    assert_eq!(edge_link.source, survivor);
    assert_eq!(edge_link.target, survivor);

    // Victim -> Survivor should become Survivor -> Survivor (Self loop)
    let outgoing_back = db.get_outgoing_edges_with_label(survivor, "BACK");
    assert_eq!(outgoing_back.len(), 1);
    let edge_back = db.get_edge(outgoing_back[0]).unwrap();
    assert_eq!(edge_back.source, survivor);
    assert_eq!(edge_back.target, survivor);
}
