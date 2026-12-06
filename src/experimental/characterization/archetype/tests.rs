use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_archetype_centroid_calculation() {
    let db = AletheiaDB::new().unwrap();

    let mut n1 = NodeId::new(0).unwrap();
    let mut n2 = NodeId::new(0).unwrap();

    db.write(|tx| {
        n1 = tx
            .create_node(
                "Node",
                PropertyMapBuilder::new()
                    .insert_vector("embedding", &[1.0, 0.0])
                    .build(),
            )
            .unwrap();

        n2 = tx
            .create_node(
                "Node",
                PropertyMapBuilder::new()
                    .insert_vector("embedding", &[0.0, 1.0])
                    .build(),
            )
            .unwrap();
        Ok::<(), Error>(())
    })
    .unwrap();

    let archetype = Archetype::new(&db);
    let result = archetype.analyze(&[n1, n2], "embedding").unwrap();

    // The centroid of [1.0, 0.0] and [0.0, 1.0] should be [0.5, 0.5] before normalization
    // After normalization, it should be approximately [0.707, 0.707]
    let expected_val = 0.5_f32.sqrt(); // 1 / sqrt(2)

    assert!((result.centroid[0] - expected_val).abs() < 0.001);
    assert!((result.centroid[1] - expected_val).abs() < 0.001);
}

#[test]
fn test_node_purity_score() {
    let db = AletheiaDB::new().unwrap();

    let mut center = NodeId::new(0).unwrap();
    let mut similar1 = NodeId::new(0).unwrap();
    let mut outlier = NodeId::new(0).unwrap();

    db.write(|tx| {
        // These two form the core idea
        center = tx
            .create_node(
                "Node",
                PropertyMapBuilder::new()
                    .insert_vector("embedding", &[1.0, 0.0])
                    .build(),
            )
            .unwrap();

        similar1 = tx
            .create_node(
                "Node",
                PropertyMapBuilder::new()
                    .insert_vector("embedding", &[0.9, 0.1])
                    .build(),
            )
            .unwrap();

        // This one is completely different
        outlier = tx
            .create_node(
                "Node",
                PropertyMapBuilder::new()
                    .insert_vector("embedding", &[-1.0, 0.0])
                    .build(),
            )
            .unwrap();
        Ok::<(), Error>(())
    })
    .unwrap();

    let archetype = Archetype::new(&db);
    let result = archetype
        .analyze(&[center, similar1, outlier], "embedding")
        .unwrap();

    assert_eq!(result.nodes.len(), 3);

    // Find the scores
    let score_center = result
        .nodes
        .iter()
        .find(|n| n.node_id == center)
        .unwrap()
        .purity_score;
    let score_similar = result
        .nodes
        .iter()
        .find(|n| n.node_id == similar1)
        .unwrap()
        .purity_score;
    let score_outlier = result
        .nodes
        .iter()
        .find(|n| n.node_id == outlier)
        .unwrap()
        .purity_score;

    // Center and similar should have high purity
    assert!(score_center > 0.8);
    assert!(score_similar > 0.8);

    // Outlier should have very low purity
    assert!(score_outlier < 0.2);

    // Nodes should be sorted by purity (highest first)
    assert_eq!(result.nodes[2].node_id, outlier);
}
