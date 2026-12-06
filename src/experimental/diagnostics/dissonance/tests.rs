use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_dissonance_high() {
    let db = AletheiaDB::new().unwrap();
    // Enable vector index
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();

    // Node A: [1.0, 0.0] (Type X)
    // Node B: [0.0, 1.0] (Type Y) - Orthogonal/Dissimilar
    // Connect A -> B.
    // A's KNN should be other Type X nodes (sim ~1.0).
    // A's Graph neighbor is B (sim 0.0).
    // Dissonance should be high (~1.0).

    let a = db
        .create_node(
            "X",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
        .unwrap();

    let b = db
        .create_node(
            "Y",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 1.0])
                .build(),
        )
        .unwrap();

    // Add some "Type X" distractors for KNN to find
    for _ in 0..5 {
        db.create_node(
            "X",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.99, 0.01])
                .build(),
        )
        .unwrap();
    }

    // Connect A to B (Dissimilar)
    db.create_edge(a, b, "CONNECTED_TO", PropertyMapBuilder::new().build())
        .unwrap();

    let engine = DissonanceEngine::new(&db);
    let dissonance = engine.calculate_dissonance(a, "vec").unwrap();

    println!("High Dissonance Score: {}", dissonance);
    assert!(
        dissonance > 0.5,
        "Expected high dissonance for orthogonal connection"
    );
}

#[test]
fn test_dissonance_low() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();

    // Node A: [1.0, 0.0]
    // Node B: [0.99, 0.01] - Very Similar
    // Connect A -> B.
    // A's KNN sim ~1.0.
    // A's Graph sim ~1.0.
    // Dissonance ~0.0.

    let a = db
        .create_node(
            "X",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
        .unwrap();

    let b = db
        .create_node(
            "X",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.99, 0.01])
                .build(),
        )
        .unwrap();

    // Add distractors
    for _ in 0..5 {
        db.create_node(
            "X",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.98, 0.02])
                .build(),
        )
        .unwrap();
    }

    db.create_edge(a, b, "CONNECTED_TO", PropertyMapBuilder::new().build())
        .unwrap();

    let engine = DissonanceEngine::new(&db);
    let dissonance = engine.calculate_dissonance(a, "vec").unwrap();

    println!("Low Dissonance Score: {}", dissonance);
    assert!(
        dissonance < 0.1,
        "Expected low dissonance for similar connection"
    );
}
