use super::*;
use crate::index::vector::DistanceMetric;
use crate::index::vector::hnsw::HnswConfig;

#[test]
fn test_kmeans_simple() {
    let kmeans = KMeans::new(2);
    let n1 = NodeId::new(1).unwrap();
    let n2 = NodeId::new(2).unwrap();
    let n3 = NodeId::new(3).unwrap();
    let n4 = NodeId::new(4).unwrap();

    // Cluster 1 around (0,0)
    let v1 = vec![0.0, 0.0];
    let v2 = vec![0.1, 0.1];

    // Cluster 2 around (10,10)
    let v3 = vec![10.0, 10.0];
    let v4 = vec![10.1, 10.1];

    let data = vec![(n1, v1), (n2, v2), (n3, v3), (n4, v4)];

    let result = kmeans.train(&data);

    assert_eq!(result.centroids.len(), 2);

    // n1 and n2 should be in same cluster
    let c1 = result.assignments.get(&n1).unwrap();
    let c2 = result.assignments.get(&n2).unwrap();
    assert_eq!(c1, c2, "n1 and n2 should be in the same cluster");

    // n3 and n4 should be in same cluster
    let c3 = result.assignments.get(&n3).unwrap();
    let c4 = result.assignments.get(&n4).unwrap();
    assert_eq!(c3, c4, "n3 and n4 should be in the same cluster");

    // n1 and n3 should be in different clusters
    assert_ne!(c1, c3, "n1 and n3 should be in different clusters");
}

#[test]
fn test_cartographer_workflow() {
    // Need to set up persistence config to avoid writing to disk
    let db = AletheiaDB::new().unwrap();

    // Setup vector index
    let config = HnswConfig::new(2, DistanceMetric::Euclidean);
    db.enable_vector_index("embedding", config).unwrap();

    // Create nodes with vectors
    // Cluster 1
    let n1 = db
        .create_node(
            "Point",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[0.0, 0.0])
                .build(),
        )
        .unwrap();
    let n2 = db
        .create_node(
            "Point",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[0.1, 0.1])
                .build(),
        )
        .unwrap();

    // Cluster 2
    let n3 = db
        .create_node(
            "Point",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[10.0, 10.0])
                .build(),
        )
        .unwrap();
    let n4 = db
        .create_node(
            "Point",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[10.1, 10.1])
                .build(),
        )
        .unwrap();

    let cartographer = Cartographer::new(&db);

    // Analyze
    let result = cartographer.analyze("embedding", 2).unwrap();
    assert_eq!(result.centroids.len(), 2);

    // Reify
    let region_ids = cartographer.reify(&result).unwrap();
    assert_eq!(region_ids.len(), 2);

    // Verify graph structure
    let r1 = region_ids[0];
    let r1_node = db.get_node(r1).unwrap();
    assert!(r1_node.has_label_str("Region"));

    // Check centroid property exists
    assert!(r1_node.get_property("centroid").is_some());

    // Verify edges exist
    // Note: We don't know exactly which region is which (ordering depends on K-Means init),
    // but we can check that edges were created.
    let edges1 = db.get_outgoing_edges_with_label(n1, "LOCATED_IN");
    assert_eq!(edges1.len(), 1);

    let edges3 = db.get_outgoing_edges_with_label(n3, "LOCATED_IN");
    assert_eq!(edges3.len(), 1);

    // Verify n1 and n2 share the same region
    let region1 = db.get_edge_target(edges1[0]).unwrap();
    let edges2 = db.get_outgoing_edges_with_label(n2, "LOCATED_IN");
    let region2 = db.get_edge_target(edges2[0]).unwrap();
    assert_eq!(region1, region2);

    // Verify n3 and n4 share the same region
    let region3 = db.get_edge_target(edges3[0]).unwrap();
    let edges4 = db.get_outgoing_edges_with_label(n4, "LOCATED_IN");
    let region4 = db.get_edge_target(edges4[0]).unwrap();
    assert_eq!(region3, region4);
}
