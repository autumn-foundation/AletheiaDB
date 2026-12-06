use super::*;
use crate::AletheiaDB;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_voyager_chooses_lowest_similarity() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();

    // Node A: [1.0, 0.0] (Start)
    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    // Node B: [0.9, 0.1] (High similarity to A, ~0.99)
    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.9, 0.1])
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    // Node C: [0.0, 1.0] (Low similarity to A, 0.0)
    let props_c = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let c = db.create_node("Node", props_c).unwrap();

    // Node D: [-1.0, 0.0] (Lowest similarity to C, -1.0 relative to C? No, C is [0,1], D is [-1,0]. Sim is 0.0)
    // Wait, C is [0.0, 1.0]. D is [-1.0, 0.0]. Cosine sim(C, D) = 0.0.
    // Let's make D perfectly opposite to C: [0.0, -1.0]. Sim = -1.0.
    let props_d = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, -1.0])
        .build();
    let d = db.create_node("Node", props_d).unwrap();

    // Edges from A -> B and A -> C
    db.create_edge(a, b, "LINK", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(a, c, "LINK", PropertyMapBuilder::new().build())
        .unwrap();

    // Edges from C -> B and C -> D
    db.create_edge(c, b, "LINK", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(c, d, "LINK", PropertyMapBuilder::new().build())
        .unwrap();

    let voyager = Voyager::new(&db);

    // Start at A. Max steps = 2.
    // Step 1: A has neighbors B (sim ~0.99) and C (sim 0.0). Voyager chooses C.
    // Step 2: C has neighbors B (sim ~0.1) and D (sim -1.0). Voyager chooses D.
    let path = voyager.traverse(a, "vec", 2).unwrap();

    assert_eq!(path.len(), 3); // Start + 2 steps
    assert_eq!(path[0], a);
    assert_eq!(path[1], c);
    assert_eq!(path[2], d);
}

#[test]
fn test_voyager_avoids_cycles() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();

    // Node A: [1.0, 0.0]
    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    // Node B: [0.0, 1.0] (Opposite/orthogonal to A)
    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    // Connect A <-> B to form a cycle
    db.create_edge(a, b, "LINK", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(b, a, "LINK", PropertyMapBuilder::new().build())
        .unwrap();

    let voyager = Voyager::new(&db);

    // Even with max_steps = 10, it should stop after A -> B because A is already visited.
    let path = voyager.traverse(a, "vec", 10).unwrap();

    assert_eq!(path.len(), 2);
    assert_eq!(path[0], a);
    assert_eq!(path[1], b);
}
