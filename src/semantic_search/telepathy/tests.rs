use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_telepathy_semantic_gate() {
    let db = AletheiaDB::new().unwrap();
    // Config: 2D vectors
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();

    // Node A: Source [1.0, 0.0]
    // Node B: Twin   [1.0, 0.0] (Sim = 1.0)
    // Node C: Stranger [0.0, 1.0] (Sim = 0.0)

    // Graph: A -> B, A -> C

    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    let props_c = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let c = db.create_node("Node", props_c).unwrap();

    db.create_edge(a, b, "LINK", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(a, c, "LINK", PropertyMapBuilder::new().build())
        .unwrap();

    let engine = TelepathyEngine::new(&db).with_config(TelepathyConfig {
        vector_property: "vec".to_string(),
        decay: 1.0, // No decay for distance, purely semantic test
        threshold: 0.0,
        max_steps: 1,
        missing_vector_weight: 0.0,
    });

    let mut seeds = HashMap::new();
    seeds.insert(a, 1.0);

    let results = engine.propagate(&seeds).unwrap();
    let results_map: HashMap<NodeId, f32> = results.into_iter().collect();

    // B should be activated (1.0 * 1.0 * 1.0 = 1.0)
    // C should not be activated (1.0 * 0.0 * 1.0 = 0.0)

    assert!(results_map[&b] > 0.9, "Twin should be activated");
    assert!(
        *results_map.get(&c).unwrap_or(&0.0) < 0.1,
        "Stranger should be blocked"
    );
}

#[test]
fn test_telepathy_decay_chain() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();

    // Chain: A -> B -> C
    // All vectors identical (Perfect semantic conductivity)
    // Only decay stops it.

    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props.clone()).unwrap();
    let b = db.create_node("Node", props.clone()).unwrap();
    let c = db.create_node("Node", props.clone()).unwrap();

    db.create_edge(a, b, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(b, c, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    let decay = 0.5;
    let engine = TelepathyEngine::new(&db).with_config(TelepathyConfig {
        vector_property: "vec".to_string(),
        decay,
        threshold: 0.0,
        max_steps: 2,
        missing_vector_weight: 0.0,
    });

    let mut seeds = HashMap::new();
    seeds.insert(a, 1.0);

    let results = engine.propagate(&seeds).unwrap();
    let results_map: HashMap<NodeId, f32> = results.into_iter().collect();

    // A = 1.0
    // B = 1.0 * 1.0 * 0.5 = 0.5
    // C = 0.5 * 1.0 * 0.5 = 0.25

    assert!((results_map[&b] - 0.5).abs() < 0.01, "B should be 0.5");
    assert!((results_map[&c] - 0.25).abs() < 0.01, "C should be 0.25");
}
