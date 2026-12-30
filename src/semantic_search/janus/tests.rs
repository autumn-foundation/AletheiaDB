use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_janus_dumbbell_bridge() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("emb", HnswConfig::new(2, DistanceMetric::Euclidean))
        .unwrap();

    // Cluster A (near 0,0)
    let a1 = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("emb", &[0.0, 0.0])
                .build(),
        )
        .unwrap();
    let a2 = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("emb", &[0.1, 0.0])
                .build(),
        )
        .unwrap();
    let a3 = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("emb", &[0.0, 0.1])
                .build(),
        )
        .unwrap();

    // Cluster B (near 10,10)
    let b1 = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("emb", &[10.0, 10.0])
                .build(),
        )
        .unwrap();
    let b2 = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("emb", &[10.1, 10.0])
                .build(),
        )
        .unwrap();
    let b3 = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("emb", &[10.0, 10.1])
                .build(),
        )
        .unwrap();

    // The Bridge (connected to all)
    // Its vector doesn't matter for the score, only neighbors matter.
    let bridge = db
        .create_node(
            "Bridge",
            PropertyMapBuilder::new()
                .insert_vector("emb", &[5.0, 5.0])
                .build(),
        )
        .unwrap();

    // Connect Bridge to Cluster A
    for n in [a1, a2, a3] {
        db.create_edge(bridge, n, "LINKS", Default::default())
            .unwrap();
    }
    // Connect Bridge to Cluster B
    for n in [b1, b2, b3] {
        db.create_edge(bridge, n, "LINKS", Default::default())
            .unwrap();
    }

    let janus = JanusDetector::new(&db);
    let score = janus.analyze_node(bridge, "emb").unwrap();

    println!("Bridge Score: {score:?}");

    // Inter-cluster distance should be approx sqrt(10^2 + 10^2) = 14.14
    // Intra-cluster spread should be small (< 0.2)
    // Score should be high (> 10)
    assert!(
        score.total_score > 5.0,
        "Bridge node should have high score"
    );
    assert!(score.inter_cluster_distance > 10.0);
    assert!(score.is_bridge());
}

#[test]
fn test_janus_homogeneous_cluster() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("emb", HnswConfig::new(2, DistanceMetric::Euclidean))
        .unwrap();

    // One big cluster around 0,0
    let center = db.create_node("Center", Default::default()).unwrap();

    for i in 0..6 {
        let v = [i as f32 * 0.1, 0.0];
        let n = db
            .create_node(
                "Node",
                PropertyMapBuilder::new().insert_vector("emb", &v).build(),
            )
            .unwrap();
        db.create_edge(center, n, "LINKS", Default::default())
            .unwrap();
    }

    let janus = JanusDetector::new(&db);
    let score = janus.analyze_node(center, "emb").unwrap();

    println!("Homogeneous Score: {score:?}");

    // K-Means will still split it into 2 (left and right halves), but separation will be small compared to spread.
    // Inter-cluster dist approx 0.3. Spread approx 0.15. Score approx 2.0?
    // Wait, if spread is 0.15 and dist is 0.3, score is 2.0.
    // But for dumbbell, dist was 14, spread 0.1. Score 140.

    // So threshold > 1.2 might be too low if data is very clean?
    // But relative to Dumbbell, this should be much lower.

    assert!(
        score.total_score < 5.0,
        "Homogeneous node should have low score compared to bridge"
    );
}

/// Issue #4263: a plain delete keeps the edges of the node.
#[test]
fn a_deleted_neighbor_is_not_counted() {
    use crate::api::transaction::WriteOps;
    let db = AletheiaDB::new().unwrap();
    let node = |x: f32| {
        let props = PropertyMapBuilder::new()
            .insert_vector("emb", &[x, 0.0])
            .build();
        db.create_node("N", props).unwrap()
    };
    let (hub, gone, left, right) = (node(5.0), node(1.0), node(0.0), node(10.0));
    for target in [gone, left, right] {
        db.create_edge(hub, target, "K", PropertyMapBuilder::new().build())
            .unwrap();
    }
    db.write(|tx| tx.delete_node(gone)).unwrap();
    let score = JanusDetector::new(&db).analyze_node(hub, "emb").unwrap();
    assert_eq!(score.neighbor_count, 2);
}
