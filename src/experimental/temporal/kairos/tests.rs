use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_kairos_noise_filtering() {
    let db = AletheiaDB::new().unwrap();
    // Enable index
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();

    // 1. Create Node [1.0, 0.0]
    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let node = db.create_node("Test", props).unwrap();

    // 2. Small Drift (Distance ~0.01) - Should be ignored (Threshold 0.1)
    // [0.999, 0.045] -> Cosine ~0.999 -> Dist 0.001
    db.write(|tx| {
        tx.update_node(
            node,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.999, 0.045])
                .build(),
        )
    })
    .unwrap();

    // 3. Another Small Drift
    db.write(|tx| {
        tx.update_node(
            node,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.995, 0.1])
                .build(),
        )
    })
    .unwrap();

    // 4. BIG JUMP (Distance > 0.1)
    // [0.0, 1.0] -> Cosine 0 with original -> Dist 1.0
    // Cosine 0 with previous ([0.995, 0.1]) -> Dist ~0.9
    db.write(|tx| {
        tx.update_node(
            node,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 1.0])
                .build(),
        )
    })
    .unwrap();

    let kairos = Kairos::new(&db);
    let timeline = kairos.extract_timeline(node, "vec", 0.1).unwrap();

    // Should have:
    // 1. Creation
    // 2. Big Jump
    // Should NOT have the small drifts.

    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0].event_type, EventType::Created);

    match &timeline[1].event_type {
        EventType::SemanticJump { distance } => {
            assert!(*distance > 0.1, "Distance should be significant");
        }
        _ => panic!("Expected SemanticJump"),
    }
}

#[test]
fn test_kairos_property_changes() {
    let db = AletheiaDB::new().unwrap();
    let props = PropertyMapBuilder::new().insert("name", "Alice").build();
    let node = db.create_node("Person", props).unwrap();

    // Update name (Property Change)
    db.write(|tx| {
        tx.update_node(
            node,
            PropertyMapBuilder::new().insert("name", "Bob").build(),
        )
    })
    .unwrap();

    let kairos = Kairos::new(&db);
    // High threshold for vector (none exists anyway)
    let timeline = kairos.extract_timeline(node, "vec", 1.0).unwrap();

    assert_eq!(timeline.len(), 2);
    assert_eq!(
        timeline[1].description,
        "Properties changed: Modified 'name'"
    );
}
