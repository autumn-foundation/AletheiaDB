use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_chameleon_clustering() {
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Euclidean);
    db.enable_vector_index("vec", config).unwrap();

    // Create Central Node
    let center = db
        .create_node("Center", PropertyMapBuilder::new().build())
        .unwrap();

    // Create Neighbors: 2 Clusters
    // Cluster A: [0, 0], [0.1, 0.1]
    // Cluster B: [10, 10], [10.1, 10.1]

    let n1 = db
        .create_node(
            "A",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 0.0])
                .build(),
        )
        .unwrap();
    let n2 = db
        .create_node(
            "A",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.1, 0.1])
                .build(),
        )
        .unwrap();
    let n3 = db
        .create_node(
            "B",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[10.0, 10.0])
                .build(),
        )
        .unwrap();
    let n4 = db
        .create_node(
            "B",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[10.1, 10.1])
                .build(),
        )
        .unwrap();

    // Connect
    for n in [n1, n2, n3, n4] {
        db.create_edge(center, n, "LINK", PropertyMapBuilder::new().build())
            .unwrap();
    }

    let chameleon = Chameleon::new(&db);
    let aspects = chameleon.analyze_context(center, "vec", 2).unwrap();

    assert_eq!(aspects.len(), 2);
}

#[test]
fn test_chameleon_clustering_orthogonal() {
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Euclidean);
    db.enable_vector_index("vec", config).unwrap();

    let center = db
        .create_node("Center", PropertyMapBuilder::new().build())
        .unwrap();

    // Cluster A: Around X-axis [1, 0]
    let n1 = db
        .create_node(
            "A",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
        .unwrap();
    let n2 = db
        .create_node(
            "A",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.9, 0.1])
                .build(),
        )
        .unwrap();

    // Cluster B: Around Y-axis [0, 1]
    let n3 = db
        .create_node(
            "B",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 1.0])
                .build(),
        )
        .unwrap();
    let n4 = db
        .create_node(
            "B",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.1, 0.9])
                .build(),
        )
        .unwrap();

    for n in [n1, n2, n3, n4] {
        db.create_edge(center, n, "LINK", PropertyMapBuilder::new().build())
            .unwrap();
    }

    let chameleon = Chameleon::new(&db);
    let aspects = chameleon.analyze_context(center, "vec", 2).unwrap();

    assert_eq!(aspects.len(), 2);

    // Verify weights (should be 0.5 each)
    assert!((aspects[0].weight - 0.5).abs() < 0.1);
    assert!((aspects[1].weight - 0.5).abs() < 0.1);

    // Verify centroids
    // Aspect 0 centroid should be close to either [1,0] or [0,1]
    let c0 = &aspects[0].centroid;
    let is_x = (c0[0] - 1.0).abs() < 0.2;
    let is_y = (c0[1] - 1.0).abs() < 0.2;

    assert!(
        is_x || is_y,
        "Centroid 0 {:?} should be near X or Y axis",
        c0
    );
}

#[test]
fn test_chameleon_mixed_dimensions_safe() {
    let db = AletheiaDB::new().unwrap();

    let center_props = PropertyMapBuilder::new().build();
    let center = db.create_node("Center", center_props).unwrap();

    // Node 1: 2 dims
    let p1 = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let n1 = db.create_node("A", p1).unwrap();

    // Node 2: 3 dims (Should be filtered out)
    let p2 = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0, 0.0])
        .build();
    let n2 = db.create_node("B", p2).unwrap();

    let edge_props = PropertyMapBuilder::new().build();
    db.create_edge(center, n1, "LINK", edge_props.clone())
        .unwrap();
    db.create_edge(center, n2, "LINK", edge_props).unwrap();

    let chameleon = Chameleon::new(&db);

    // This used to panic because MiniKMeans::cluster assumes uniform dimensions.
    // Now it should filter out the 3D vector and succeed with the 2D vector.
    let aspects = chameleon.analyze_context(center, "vec", 2).unwrap();

    // Should return 1 aspect (from n1) or maybe clamped k
    // We requested k=2, but only 1 valid vector.
    // effective_k = min(2, 1) = 1.
    assert_eq!(aspects.len(), 1);
    assert_eq!(aspects[0].exemplars[0], n1);
}
