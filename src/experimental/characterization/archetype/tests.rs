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

/// Creates one node per vector and analyzes them all.
fn analyze_vectors(vectors: &[&[f32]]) -> (Vec<NodeId>, Result<ArchetypeResult>) {
    let db = AletheiaDB::new().unwrap();
    let nodes = db
        .write(|tx| {
            vectors
                .iter()
                .map(|v| {
                    tx.create_node(
                        "Node",
                        PropertyMapBuilder::new()
                            .insert_vector("embedding", v)
                            .build(),
                    )
                })
                .collect::<Result<Vec<_>>>()
        })
        .unwrap();
    let result = Archetype::new(&db).analyze(&nodes, "embedding");
    (nodes, result)
}

#[test]
fn test_non_finite_vector_is_an_error_that_names_the_node() {
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let (nodes, result) = analyze_vectors(&[&[1.0, 0.0], &[bad, 1.0], &[0.0, 1.0]]);

        let err = result.expect_err("a non-finite vector must fail the analysis");
        assert!(
            matches!(err, Error::Vector(VectorError::InvalidVector { .. })),
            "{bad}: unexpected error {err:?}"
        );
        let message = err.to_string();
        assert!(message.contains(&nodes[1].to_string()), "{message}");
        assert!(message.contains("embedding"), "{message}");
    }
}

#[test]
fn test_centroid_overflow_is_an_error() {
    // Each vector is finite, but their sum is not.
    let (_, result) = analyze_vectors(&[&[f32::MAX, 0.0], &[f32::MAX, 0.0]]);

    assert!(matches!(
        result,
        Err(Error::Vector(VectorError::InvalidVector { .. }))
    ));
}
