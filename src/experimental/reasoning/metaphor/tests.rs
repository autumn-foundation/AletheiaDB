use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_metaphor_pure_semantic() {
    let db = AletheiaDB::new().unwrap();
    // Enable vector index
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();

    // Source: A [1, 0]
    // Target: X [1, 0], Y [0, 1]
    // Alignment should map A -> X

    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Source", props_a).unwrap();

    let props_x = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let x = db.create_node("Target", props_x).unwrap();

    let props_y = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let y = db.create_node("Target", props_y).unwrap();

    let metaphor = Metaphor::new(&db);
    let alignment = metaphor.align(&[a], &[x, y], "vec", 0.5).unwrap();

    assert_eq!(alignment.mappings.len(), 1);
    assert_eq!(alignment.mappings[0].source, a);
    assert_eq!(alignment.mappings[0].target, x);
    assert!(alignment.mappings[0].score > 0.9);
}

#[test]
fn test_metaphor_exact_opposite_score() {
    // Regression test for issue where best_score was initialized to -1.0,
    // causing valid mappings with score -1.0 to be ignored.
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();

    // Source: A [1, 0]
    // Target: X [-1, 0] (Opposite, score -1.0)
    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Source", props_a).unwrap();

    let props_x = PropertyMapBuilder::new()
        .insert_vector("vec", &[-1.0, 0.0])
        .build();
    let x = db.create_node("Target", props_x).unwrap();

    let metaphor = Metaphor::new(&db);
    let alignment = metaphor.align(&[a], &[x], "vec", 0.0).unwrap();

    assert_eq!(alignment.mappings.len(), 1);
    assert_eq!(alignment.mappings[0].source, a);
    assert_eq!(alignment.mappings[0].target, x);
    // Score should be exactly -1.0 (clamped)
    assert!((alignment.mappings[0].score - -1.0).abs() < 1e-6);
}

#[test]
fn test_metaphor_structural_disambiguation() {
    let db = AletheiaDB::new().unwrap();
    // Enable vector index
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();

    // Scenario: Two nodes in Source (A, B) and two in Target (X, Y).
    // A and B have identical vectors. X and Y have identical vectors.
    // A and X are semantically identical (1.0).
    // BUT:
    // A -> C (Anchor)
    // X -> Z (Anchor)
    // B -> (Nothing)
    // Y -> (Nothing)
    //
    // If we anchor C to Z first (based on unique vector),
    // then A should map to X because they are connected to the anchor.
    // B should map to Y (remaining).

    // Anchor C and Z (Unique vector [0, 1])
    let props_c = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let c = db.create_node("Anchor", props_c).unwrap();

    let props_z = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let z = db.create_node("Anchor", props_z).unwrap();

    // Ambiguous nodes A, B, X, Y (Vector [1, 0])
    let props_ambiguous = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();

    let a = db.create_node("Node", props_ambiguous.clone()).unwrap();
    let b = db.create_node("Node", props_ambiguous.clone()).unwrap();

    let x = db.create_node("Node", props_ambiguous.clone()).unwrap();
    let y = db.create_node("Node", props_ambiguous.clone()).unwrap();

    // Structure: A -> C, X -> Z
    db.create_edge(a, c, "LINK", Default::default()).unwrap();
    db.create_edge(x, z, "LINK", Default::default()).unwrap();

    let metaphor = Metaphor::new(&db);
    let alignment = metaphor
        .align(
            &[c, a, b],
            &[z, x, y],
            "vec",
            0.5, // Structural weight
        )
        .unwrap();

    // Check C -> Z (Base semantic match)
    let map_c = alignment.mappings.iter().find(|m| m.source == c).unwrap();
    assert_eq!(map_c.target, z);

    // Check A -> X (Structurally boosted by C->Z)
    let map_a = alignment.mappings.iter().find(|m| m.source == a).unwrap();
    assert_eq!(map_a.target, x);
    assert!(map_a.score > 1.0); // 1.0 (Semantic) + 0.5 (Structure)

    // Check B -> Y (Leftover)
    let map_b = alignment.mappings.iter().find(|m| m.source == b).unwrap();
    assert_eq!(map_b.target, y);
}
