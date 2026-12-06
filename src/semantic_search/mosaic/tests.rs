use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_mosaic_composition() {
    let db = AletheiaDB::new().unwrap();
    // Enable index so search works
    db.enable_vector_index("vec", HnswConfig::new(3, DistanceMetric::Cosine))
        .unwrap();

    // Let's create orthogonal basis vectors as our "concepts"
    // Concept X
    let px = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0, 0.0])
        .build();
    let nx = db.create_node("Concept", px).unwrap();

    // Concept Y
    let py = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0, 0.0])
        .build();
    let ny = db.create_node("Concept", py).unwrap();

    // Concept Z
    let pz = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0, 1.0])
        .build();
    let nz = db.create_node("Concept", pz).unwrap();

    let mosaic = Mosaic::new(&db);

    // Target: We want a concept that is a mix of X and Y, but no Z.
    // E.g., target = [1.0, 1.0, 0.0]
    let target = vec![1.0, 1.0, 0.0];

    let result = mosaic.compose(&target, "vec", 5, 0.01).unwrap();

    // It should pick exactly X and Y (in either order depending on float math / index ties)
    // and the residual should drop to near zero.
    assert_eq!(result.pieces.len(), 2);

    let found_ids: std::collections::HashSet<_> = result.pieces.iter().map(|p| p.node_id).collect();
    assert!(found_ids.contains(&nx));
    assert!(found_ids.contains(&ny));
    assert!(!found_ids.contains(&nz));

    // The final residual should be effectively 0
    assert!(result.final_residual_magnitude < 0.01);
}
