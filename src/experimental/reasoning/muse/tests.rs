use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_muse_finds_void() {
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();

    // Node A: [1, 0]
    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    // Node B: [0, 1]
    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    // Centroid should be [0.707, 0.707] (Normalized [0.5, 0.5])

    let muse = Muse::new(&db);
    let inspiration = muse.inspire(&[a, b], None, 5).unwrap().unwrap();

    // Check Centroid
    let c = &inspiration.centroid;
    assert!((c[0] - 0.707).abs() < 0.01);
    assert!((c[1] - 0.707).abs() < 0.01);

    // Check Novelty
    // No other nodes exist, so nearest neighbors (A and B) have sim ~0.707
    // Novelty should be around 1.0 - 0.707 = 0.293
    assert!(inspiration.novelty_score > 0.2);
    assert!(inspiration.novelty_score < 0.4);

    // Check Coherence
    // Sim(Centroid, A) = 0.707
    // Sim(Centroid, B) = 0.707
    // Avg = 0.707
    assert!((inspiration.coherence_score - 0.707).abs() < 0.01);
}

#[test]
fn test_muse_finds_crowded_space() {
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();

    // Node A: [1, 0]
    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    // Node B: [0, 1]
    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    // Node C: [0.707, 0.707] (Already exists in the gap)
    let props_c = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.707, 0.707])
        .build();
    let _c = db.create_node("Node", props_c).unwrap();

    let muse = Muse::new(&db);
    // Inspire from A and B
    let inspiration = muse.inspire(&[a, b], None, 5).unwrap().unwrap();

    // Centroid matches C
    // Nearest neighbor is C (sim = 1.0)
    // Novelty should be 0.0
    assert!(inspiration.novelty_score < 0.01);
}
