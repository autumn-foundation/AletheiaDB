use super::*;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_luna_synthesize_core() {
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();

    // Node A: [1, 0]
    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Concept", props_a).unwrap();

    // Node B: [0, 1]
    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let b = db.create_node("Concept", props_b).unwrap();

    let luna = Luna::new(&db);
    let core_id = luna.synthesize_core(&[a, b], "vec", "CoreConcept").unwrap();

    // Check that the new node was created and has the correct label
    let core_node = db.get_node(core_id).unwrap();
    let label_str = crate::core::GLOBAL_INTERNER
        .resolve_with(core_node.label, |s| s.to_string())
        .unwrap();
    assert_eq!(label_str, "CoreConcept");

    // Check the synthesized vector (Normalized [0.5, 0.5] -> [0.707, 0.707])
    let vec_val = core_node.properties.get("vec").unwrap();
    let vec = vec_val.as_vector().unwrap();
    assert!((vec[0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.01);
    assert!((vec[1] - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.01);

    // Verify the structural materialization: Edges from Core -> Seeds
    let out_edges = db.get_outgoing_edges(core_id);
    assert_eq!(out_edges.len(), 2, "Core node should have 2 outgoing edges");

    let mut targets = std::collections::HashSet::new();
    for edge_id in out_edges {
        let edge = db.get_edge(edge_id).unwrap();
        let edge_label_str = crate::core::GLOBAL_INTERNER
            .resolve_with(edge.label, |s| s.to_string())
            .unwrap();
        assert_eq!(edge_label_str, "CORE_OF");
        targets.insert(edge.target);
    }

    assert!(targets.contains(&a));
    assert!(targets.contains(&b));
}
