use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;
use std::time::Duration;

#[test]
fn test_fossil_detection() {
    let db = AletheiaDB::new().unwrap();

    // 1. Setup initial state at T0
    let mut fossil_node = NodeId::new(0).unwrap();
    let mut neighbor_a = NodeId::new(0).unwrap();
    let mut neighbor_b = NodeId::new(0).unwrap();

    db.write(|tx| {
        fossil_node = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[0.0, 0.0])
                    .build(),
            )
            .unwrap();

        neighbor_a = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[1.0, 0.0])
                    .build(),
            )
            .unwrap();

        neighbor_b = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[-1.0, 0.0])
                    .build(),
            )
            .unwrap();

        tx.create_edge(fossil_node, neighbor_a, "LINK", Default::default())
            .unwrap();
        tx.create_edge(fossil_node, neighbor_b, "LINK", Default::default())
            .unwrap();

        Ok::<(), crate::core::error::Error>(())
    })
    .unwrap();

    std::thread::sleep(Duration::from_millis(10));
    let time_start = time::now();
    std::thread::sleep(Duration::from_millis(50));

    // 2. Setup final state at T1
    db.write(|tx| {
        // Fossil stays the same (we update a non-vector property just to make a new version, or don't even update it)
        // Wait, if it's a true fossil, it might not be updated at all.
        // But let's say it's updated with no vector change just to be safe, or just leave it.

        // Neighbors move significantly
        tx.update_node(
            neighbor_a,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[10.0, 0.0]) // Moved 9 units
                .build(),
        )
        .unwrap();

        tx.update_node(
            neighbor_b,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[-10.0, 0.0]) // Moved 9 units
                .build(),
        )
        .unwrap();

        Ok::<(), crate::core::error::Error>(())
    })
    .unwrap();

    let time_end = time::now();
    let window = TimeRange::new(time_start, time_end).unwrap();

    let detector = FossilDetector::new(&db);
    let result = detector.detect_fossil(fossil_node, window, "vec").unwrap();

    // The neighbors moved ~9 units each. Context displacement should be ~9.
    // Fossil moved 0 units. Node displacement should be 0.
    // Fossil index should be 9 / (0 + eps) = very large.

    assert!(
        result.node_displacement < 0.1,
        "Node displacement should be ~0"
    );
    assert!(
        result.context_displacement > 8.0,
        "Context displacement should be ~9"
    );
    assert!(result.fossil_index > 1.0, "Fossil index should be high");
}
