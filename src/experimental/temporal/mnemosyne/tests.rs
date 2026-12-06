use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_mnemosyne_drift_consolidation() {
    let db = AletheiaDB::new().unwrap();
    // Config vector index
    let config = HnswConfig::new(2, DistanceMetric::Euclidean);
    db.enable_vector_index("vec", config).unwrap();

    // 1. Initial: [0.0, 0.0]
    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .build();
    let node = db.create_node("Node", props).unwrap();

    // 2. Small Drift: [0.1, 0.0] (Dist 0.1)
    // Sleep to ensure distinct timestamps
    std::thread::sleep(std::time::Duration::from_millis(1));
    db.write(|tx| {
        tx.update_node(
            node,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.1, 0.0])
                .build(),
        )
    })
    .unwrap();

    // 3. Small Drift: [0.2, 0.0] (Dist from last kept [0.0] is 0.2)
    std::thread::sleep(std::time::Duration::from_millis(1));
    db.write(|tx| {
        tx.update_node(
            node,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.2, 0.0])
                .build(),
        )
    })
    .unwrap();

    // 4. Big Jump: [1.0, 0.0] (Dist from last kept [0.0] is 1.0)
    std::thread::sleep(std::time::Duration::from_millis(1));
    db.write(|tx| {
        tx.update_node(
            node,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
    })
    .unwrap();

    let mnemosyne = Mnemosyne::new(&db);

    // Threshold 0.5
    // Expect:
    // Frame 1: Initial [0.0, 0.0]
    // Frame 2: [0.1, 0.0] -> Dist 0.1 < 0.5 (Skip)
    // Frame 3: [0.2, 0.0] -> Dist 0.2 < 0.5 (Skip)
    // Frame 4: [1.0, 0.0] -> Dist 1.0 > 0.5 (Keep)
    let frames = mnemosyne.consolidate_memory(node, "vec", 0.5).unwrap();

    assert_eq!(frames.len(), 2, "Should consolidate to 2 frames");
    assert_eq!(frames[0].reason, "Initial State");
    assert!(frames[1].reason.contains("Vector Shift"));

    // Check properties of last frame
    let last_vec = frames[1]
        .properties
        .get("vec")
        .unwrap()
        .as_vector()
        .unwrap();
    assert_eq!(last_vec, &[1.0, 0.0]);
}

#[test]
fn test_mnemosyne_accumulation() {
    // Test that small drifts eventually trigger a frame if they accumulate
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Euclidean);
    db.enable_vector_index("vec", config).unwrap();

    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .build();
    let node = db.create_node("Node", props).unwrap();

    // Move 0.2 five times. Total 1.0. Threshold 0.5.
    // T1: 0.2 (Dist 0.2) -> Skip
    // T2: 0.4 (Dist 0.4) -> Skip
    // T3: 0.6 (Dist 0.6) -> Keep! (Reset base to 0.6)
    // T4: 0.8 (Dist from 0.6 is 0.2) -> Skip
    // T5: 1.0 (Dist from 0.6 is 0.4) -> Skip

    for i in 1..=5 {
        std::thread::sleep(std::time::Duration::from_millis(1));
        let val = i as f32 * 0.2;
        db.write(|tx| {
            tx.update_node(
                node,
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[val, 0.0])
                    .build(),
            )
        })
        .unwrap();
    }

    let mnemosyne = Mnemosyne::new(&db);
    let frames = mnemosyne.consolidate_memory(node, "vec", 0.5).unwrap();

    // Expected: Initial, T3 (0.6)
    // T5 (1.0) is distance 0.4 from T3, so it is skipped with threshold 0.5.
    // Total 2 frames.
    assert_eq!(frames.len(), 2);

    let vec_t3 = frames[1]
        .properties
        .get("vec")
        .unwrap()
        .as_vector()
        .unwrap();
    // Float comparison with epsilon
    assert!((vec_t3[0] - 0.6).abs() < 1e-5);
}

#[test]
fn test_mnemosyne_property_change() {
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Euclidean);
    db.enable_vector_index("vec", config).unwrap();

    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .insert("status", "ok")
        .build();
    let node = db.create_node("Node", props).unwrap();

    // Change property, keep vector same
    std::thread::sleep(std::time::Duration::from_millis(1));
    db.write(|tx| {
        tx.update_node(
            node,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 0.0])
                .insert("status", "error")
                .build(),
        )
    })
    .unwrap();

    let mnemosyne = Mnemosyne::new(&db);
    let frames = mnemosyne.consolidate_memory(node, "vec", 0.5).unwrap();

    assert_eq!(frames.len(), 2);
    assert_eq!(frames[1].reason, "Property Change");
    assert_eq!(
        frames[1].properties.get("status").unwrap().as_str(),
        Some("error")
    );
}
