use super::*;
use crate::HnswConfig;
use crate::PropertyMapBuilder;
use crate::index::vector::DistanceMetric;

#[test]
fn test_fishing_workflow() {
    let db = AletheiaDB::new().unwrap();

    // Enable vector index
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("embedding", config).unwrap();

    // Create nodes
    // Node 1: "The Bait" (we'll use its vector)
    let props1 = PropertyMapBuilder::new()
        .insert("name", "Fish A")
        .insert_vector("embedding", &[1.0, 0.0])
        .build();
    let _n1 = db.create_node("Fish", props1).unwrap();

    // Node 2: "The Catch" (Similar vector)
    let props2 = PropertyMapBuilder::new()
        .insert("name", "Fish B")
        .insert_vector("embedding", &[0.9, 0.1])
        .build();
    let n2 = db.create_node("Fish", props2).unwrap();

    // Node 3: "The Neighbor" (Linked from Fish B)
    let props3 = PropertyMapBuilder::new().insert("name", "Coral").build(); // No vector needed for graph traversal catch
    let n3 = db.create_node("Coral", props3).unwrap();

    // Link N2 -> N3
    db.create_edge(n2, n3, "HIDES_IN", PropertyMapBuilder::new().build())
        .unwrap();

    // Go fishing!
    let rod = FishingRod::new(&db);

    // Fish with a vector similar to N1/N2
    let bait = Bait::Vector {
        vector: vec![1.0, 0.0],
        property: Some("embedding".to_string()),
    };
    let trip = FishingTrip {
        limit: 5,
        depth: 1,
        vector_weight: 1.0,
        graph_weight: 0.5,
        freshness_weight: 0.0, // Ignore time for this deterministic test
        edge_labels: None,
    };

    let catches = rod.cast(bait, trip).unwrap();

    // We expect:
    // 1. N1 (Perfect match or close)
    // 2. N2 (Close match)
    // 3. N3 (Linked from N2)

    assert!(catches.len() >= 2);

    let n2_catch = catches.iter().find(|c| c.node_id == n2);
    assert!(n2_catch.is_some(), "Should catch Fish B via vector");

    let n3_catch = catches.iter().find(|c| c.node_id == n3);
    assert!(n3_catch.is_some(), "Should catch Coral via graph link");

    if let Some(c) = n3_catch {
        assert!(c.provenance.contains("Linked from Node"));
    }
}

#[test]
fn test_fishing_with_edge_label_filter() {
    let db = AletheiaDB::new().unwrap();

    // Enable vector index
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("embedding", config).unwrap();

    // Node 1: "The Bait"
    let props1 = PropertyMapBuilder::new()
        .insert("name", "Bait")
        .insert_vector("embedding", &[1.0, 0.0])
        .build();
    let n1 = db.create_node("Node", props1).unwrap();

    // Node 2: "The School" (Similar to Bait)
    let props2 = PropertyMapBuilder::new()
        .insert("name", "Similar")
        .insert_vector("embedding", &[0.99, 0.01])
        .build();
    let n2 = db.create_node("Node", props2).unwrap();

    // Node 3: Connected to School via "KNOWS"
    let n3 = db
        .create_node("Node", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(n2, n3, "KNOWS", PropertyMapBuilder::new().build())
        .unwrap();

    // Node 4: Connected to School via "HATES"
    let n4 = db
        .create_node("Node", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(n2, n4, "HATES", PropertyMapBuilder::new().build())
        .unwrap();

    let rod = FishingRod::new(&db);

    // Use Node 1 as bait.
    // It will find Node 2 (similar).
    // Then from Node 2, it will expand to neighbors.
    let bait = Bait::Node {
        id: n1,
        property: None,
    };

    // Filter only for "KNOWS" edges
    let trip = FishingTrip {
        limit: 10,
        depth: 1,
        vector_weight: 1.0,
        graph_weight: 1.0,
        freshness_weight: 0.0,
        edge_labels: Some(vec!["KNOWS".to_string()]),
    };

    let catches = rod.cast(bait, trip).unwrap();

    // Expectation:
    // - N2 is caught (Vector similarity)
    // - N3 is caught (Graph neighbor via KNOWS)
    // - N4 is NOT caught (Graph neighbor via HATES)
    // - N1 is NOT caught (Self is excluded from find_similar)

    assert!(
        catches.iter().any(|c| c.node_id == n2),
        "Should catch N2 (School)"
    );
    assert!(
        catches.iter().any(|c| c.node_id == n3),
        "Should catch N3 (KNOWS neighbor)"
    );
    assert!(
        !catches.iter().any(|c| c.node_id == n4),
        "Should NOT catch N4 (HATES neighbor)"
    );
}

#[test]
fn test_fishing_no_vector_index_error() {
    let db = AletheiaDB::new().unwrap();
    // Do NOT enable vector index

    let rod = FishingRod::new(&db);
    let bait = Bait::Vector {
        vector: vec![1.0, 0.0],
        property: None,
    };
    let trip = FishingTrip::default();

    let result = rod.cast(bait, trip);
    assert!(result.is_err());

    if let Err(crate::core::error::Error::Vector(crate::core::error::VectorError::IndexError(
        msg,
    ))) = result
    {
        assert!(msg.contains("No vector indexes configured"));
    } else {
        panic!("Expected IndexError when no vector index exists");
    }
}

#[test]
fn test_fishing_freshness_weight() {
    // This test mostly verifies the code path runs without error.
    // Deterministic testing of time decay is tricky without mocking time,
    // but we can ensure it doesn't crash or behave illogically.
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("embedding", config).unwrap();

    let props = PropertyMapBuilder::new()
        .insert_vector("embedding", &[1.0, 0.0])
        .build();
    let _n1 = db.create_node("Node", props).unwrap();

    let rod = FishingRod::new(&db);
    let bait = Bait::Vector {
        vector: vec![1.0, 0.0],
        property: None,
    };
    let trip = FishingTrip {
        freshness_weight: 0.5,
        ..Default::default()
    };

    let result = rod.cast(bait, trip);
    assert!(result.is_ok());
}
