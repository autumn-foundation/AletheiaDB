use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

// Helper to create a test DB with vector index enabled
fn setup_db() -> AletheiaDB {
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("embedding", config).unwrap();
    db
}

#[test]
fn test_concept_addition() {
    let db = setup_db();

    // Node A: [1.0, 0.0] (Right)
    let props_a = PropertyMapBuilder::new()
        .insert("name", "A")
        .insert_vector("embedding", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    // Node B: [0.0, 1.0] (Up)
    let props_b = PropertyMapBuilder::new()
        .insert("name", "B")
        .insert_vector("embedding", &[0.0, 1.0])
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    // Node C: [1.0, 1.0] (Diagonal) - The expected result of A + B
    let props_c = PropertyMapBuilder::new()
        .insert("name", "C")
        .insert_vector("embedding", &[1.0, 1.0])
        .build();
    let c = db.create_node("Node", props_c).unwrap();

    let algebra = ConceptAlgebra::new(&db).with_property("embedding");

    // A + B should be closest to C
    let results = algebra.add(a, b, 1).unwrap();
    assert!(!results.is_empty());
    assert_eq!(results[0].0, c);
}

#[test]
fn test_concept_analogy() {
    // King - Man + Woman = Queen
    // Let's use simple 2D vectors for intuition
    // Man = [1, 0]
    // Woman = [2, 0]
    // King = [1, 1]
    // Queen = [2, 1] (Expected: King - Man + Woman = [1,1] - [1,0] + [2,0] = [2,1])

    let db = setup_db();

    let man = db
        .create_node(
            "Concept",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[1.0, 0.0])
                .build(),
        )
        .unwrap();
    let woman = db
        .create_node(
            "Concept",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[2.0, 0.0])
                .build(),
        )
        .unwrap();
    let king = db
        .create_node(
            "Concept",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[1.0, 1.0])
                .build(),
        )
        .unwrap();
    let queen = db
        .create_node(
            "Concept",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[2.0, 1.0])
                .build(),
        )
        .unwrap();

    let algebra = ConceptAlgebra::new(&db); // Should auto-detect "embedding" since it's the only index

    let results = algebra.analogy(king, man, woman, 1).unwrap();
    assert!(!results.is_empty());
    assert_eq!(results[0].0, queen);
}

#[test]
fn test_concept_mean() {
    let db = setup_db();

    // Use vectors with distinct directions to avoid Cosine ambiguity with magnitude changes
    // A = [1, 0]
    // B = [0, 1]
    // Mean = [0.5, 0.5] -> Direction [0.707, 0.707]
    // Target C = [1, 1] -> Direction [0.707, 0.707]

    let n1 = db
        .create_node(
            "P",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[1.0, 0.0])
                .build(),
        )
        .unwrap();
    let n2 = db
        .create_node(
            "P",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[0.0, 1.0])
                .build(),
        )
        .unwrap();
    let n3 = db
        .create_node(
            "P",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[1.0, 1.0])
                .build(),
        )
        .unwrap();

    // Target node (n3) matches the direction of the mean of n1 and n2
    let target = n3;

    let algebra = ConceptAlgebra::new(&db);
    let results = algebra.mean(&[n1, n2], 1).unwrap();

    assert!(!results.is_empty());
    assert_eq!(results[0].0, target);
}

#[test]
fn test_error_handling() {
    let db = AletheiaDB::new().unwrap();
    // No index enabled yet

    let algebra = ConceptAlgebra::new(&db);
    let n1 = db
        .create_node("N", PropertyMapBuilder::new().build())
        .unwrap();
    let n2 = db
        .create_node("N", PropertyMapBuilder::new().build())
        .unwrap();

    // Should fail auto-detection
    let res = algebra.add(n1, n2, 1);
    assert!(res.is_err());

    // Enable index
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("embedding", config).unwrap();

    // Create nodes without vectors
    let n3 = db
        .create_node("N", PropertyMapBuilder::new().build())
        .unwrap();

    // Should fail getting vector
    let res = algebra.add(n3, n3, 1);
    assert!(res.is_err());
    if let Err(Error::Vector(VectorError::IndexError(msg))) = res {
        assert!(msg.contains("does not have vector property"));
    } else {
        panic!("Expected IndexError");
    }
}
