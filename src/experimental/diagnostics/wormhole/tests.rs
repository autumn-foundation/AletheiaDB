use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_wormhole_detection() {
    let db = AletheiaDB::new().unwrap();

    // 1. Setup Vector Index
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();

    // 2. Create Nodes
    // A: [1.0, 0.0]
    // B: [0.0, 1.0] (Orthogonal to A)
    // C: [0.9, 0.1] (Close to A)

    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    let props_c = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.9, 0.1])
        .build();
    let c = db.create_node("Node", props_c).unwrap();

    // 3. Create Edges
    // A -> B -> C
    // Path A -> C exists (dist 2), but no direct edge A -> C.
    db.create_edge(a, b, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(b, c, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    let detector = WormholeDetector::new(&db);

    // Case 1: Max Hops = 1
    // BFS checks distance <= 1.
    // A -> C distance is 2.
    // So BFS returns None.
    // A and C are semantically close.
    // Expect Wormhole A -> C.
    let wormholes = detector.find_wormholes(&[a], 10, 1).unwrap();

    // Should find A -> C
    let ac = wormholes.iter().find(|w| w.target == c);
    assert!(ac.is_some(), "Should find wormhole A -> C with max_hops=1");
    let w = ac.unwrap();
    assert_eq!(w.source, a);
    assert_eq!(w.target, c);
    assert!(w.structural_distance.is_none());
    assert!(w.similarity > 0.8); // High similarity

    // Case 2: Max Hops = 2
    // BFS checks distance <= 2.
    // A -> C distance is 2.
    // So BFS returns Some(2).
    // Since distance found, it is NOT a wormhole (structurally connected enough).
    let wormholes_2 = detector.find_wormholes(&[a], 10, 2).unwrap();
    let ac_2 = wormholes_2.iter().find(|w| w.target == c);
    assert!(
        ac_2.is_none(),
        "Should NOT find wormhole A -> C with max_hops=2 (path exists)"
    );
}

#[test]
fn test_wormhole_disconnected() {
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();

    // A and D are disconnected but similar
    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    let props_d = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.95, 0.0])
        .build();
    let d = db.create_node("Node", props_d).unwrap();

    let detector = WormholeDetector::new(&db);
    let wormholes = detector.find_wormholes(&[a], 10, 5).unwrap();

    assert!(!wormholes.is_empty());
    assert_eq!(wormholes[0].target, d);
    assert!(wormholes[0].structural_distance.is_none());
}
