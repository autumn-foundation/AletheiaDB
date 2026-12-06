use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_entanglement_high_correlation_synchronous() {
    let db = AletheiaDB::new().unwrap();

    let mut n1 = NodeId::new(0).unwrap();
    let mut n2 = NodeId::new(0).unwrap();
    let mut n3 = NodeId::new(0).unwrap();

    // Create initial nodes
    db.write(|tx| {
        n1 = tx
            .create_node(
                "Node",
                PropertyMapBuilder::new()
                    .insert_vector("embedding", &[0.0, 0.0])
                    .build(),
            )
            .unwrap();

        n2 = tx
            .create_node(
                "Node",
                PropertyMapBuilder::new()
                    .insert_vector("embedding", &[1.0, 1.0])
                    .build(),
            )
            .unwrap();

        n3 = tx
            .create_node(
                "Node",
                PropertyMapBuilder::new()
                    .insert_vector("embedding", &[0.0, 0.0])
                    .build(),
            )
            .unwrap();

        Ok::<(), Error>(())
    })
    .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));

    // Update step 1: n1 and n2 move synchronously (+1.0, 0.0)
    // n3 moves synchronously but in a different direction (0.0, +1.0)
    db.write(|tx| {
        tx.update_node(
            n1,
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[1.0, 0.0])
                .build(),
        )
        .unwrap();

        tx.update_node(
            n2,
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[2.0, 1.0])
                .build(),
        )
        .unwrap();

        tx.update_node(
            n3,
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[0.0, 1.0])
                .build(),
        )
        .unwrap();
        Ok::<(), Error>(())
    })
    .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));

    // Update step 2: n1 and n2 move synchronously (0.0, +1.0)
    // n3 moves synchronously but in a different direction (-1.0, 0.0)
    db.write(|tx| {
        tx.update_node(
            n1,
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[1.0, 1.0])
                .build(),
        )
        .unwrap();

        tx.update_node(
            n2,
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[2.0, 2.0])
                .build(),
        )
        .unwrap();

        tx.update_node(
            n3,
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[-1.0, 1.0])
                .build(),
        )
        .unwrap();
        Ok::<(), Error>(())
    })
    .unwrap();

    let detector = EntanglementDetector::new(&db);
    let nodes = vec![n1, n2, n3];
    let pairs = detector.detect_entanglement(&nodes, "embedding").unwrap();

    // n1 and n2 should be highly entangled
    let n1_n2_pair = pairs
        .iter()
        .find(|p| (p.node_a == n1 && p.node_b == n2) || (p.node_a == n2 && p.node_b == n1))
        .unwrap();
    assert!(n1_n2_pair.score > 0.99);

    // n1 and n3 should have low or negative entanglement
    let n1_n3_pair = pairs
        .iter()
        .find(|p| (p.node_a == n1 && p.node_b == n3) || (p.node_a == n3 && p.node_b == n1))
        .unwrap();
    assert!(n1_n3_pair.score < 0.1);
}

#[test]
fn test_entanglement_asynchronous_updates_ignored() {
    let db = AletheiaDB::new().unwrap();

    let mut n1 = NodeId::new(0).unwrap();
    let mut n2 = NodeId::new(0).unwrap();

    db.write(|tx| {
        n1 = tx
            .create_node(
                "Node",
                PropertyMapBuilder::new()
                    .insert_vector("embedding", &[0.0, 0.0])
                    .build(),
            )
            .unwrap();

        n2 = tx
            .create_node(
                "Node",
                PropertyMapBuilder::new()
                    .insert_vector("embedding", &[1.0, 1.0])
                    .build(),
            )
            .unwrap();
        Ok::<(), Error>(())
    })
    .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));

    // Node 1 updates alone
    db.write(|tx| {
        tx.update_node(
            n1,
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[1.0, 0.0])
                .build(),
        )
        .unwrap();
        Ok::<(), Error>(())
    })
    .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));

    // Node 2 updates alone, but with the exact same delta (+1.0, 0.0)
    db.write(|tx| {
        tx.update_node(
            n2,
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[2.0, 1.0])
                .build(),
        )
        .unwrap();
        Ok::<(), Error>(())
    })
    .unwrap();

    let detector = EntanglementDetector::new(&db);
    let nodes = vec![n1, n2];
    let pairs = detector.detect_entanglement(&nodes, "embedding").unwrap();

    // There should be NO entanglement score because their updates were entirely asynchronous
    assert!(pairs.is_empty());
}
