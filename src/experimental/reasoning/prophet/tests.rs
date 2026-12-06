use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_prophet_diamond_prediction() {
    // Create a diamond-like structure where A and D share common neighbors B and C.
    // A -> B, A -> C
    // B -> D, C -> D
    // Prophet should predict A -> D.

    let db = AletheiaDB::new().unwrap();
    let props = PropertyMapBuilder::new().build();

    let a = db.create_node("Node", props.clone()).unwrap();
    let b = db.create_node("Node", props.clone()).unwrap();
    let c = db.create_node("Node", props.clone()).unwrap();
    let d = db.create_node("Node", props.clone()).unwrap();

    db.create_edge(a, b, "KNOWS", props.clone()).unwrap();
    db.create_edge(a, c, "KNOWS", props.clone()).unwrap();
    db.create_edge(b, d, "KNOWS", props.clone()).unwrap();
    db.create_edge(c, d, "KNOWS", props.clone()).unwrap();

    let prophet = Prophet::new(&db);
    let predictions = prophet.predict_links(a, 5).unwrap();

    // Should find D
    assert!(!predictions.is_empty());
    assert_eq!(predictions[0].0, d);
    assert!(predictions[0].1 > 0.0);
}

#[test]
fn test_prophet_vector_boost() {
    // A -> B, A -> C
    // B -> D, C -> D (D is a topological candidate)
    // B -> E, C -> E (E is also a topological candidate, same score as D)
    //
    // But A and D have similar vectors, A and E do not.
    // D should score higher than E.

    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("embedding", config).unwrap();

    // A: [1, 0]
    let p_a = PropertyMapBuilder::new()
        .insert_vector("embedding", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", p_a).unwrap();

    // B, C (Connectors)
    let p_x = PropertyMapBuilder::new().build();
    let b = db.create_node("Node", p_x.clone()).unwrap();
    let c = db.create_node("Node", p_x.clone()).unwrap();

    // D: [1, 0] (Similar to A)
    let p_d = PropertyMapBuilder::new()
        .insert_vector("embedding", &[1.0, 0.0])
        .build();
    let d = db.create_node("Node", p_d).unwrap();

    // E: [0, 1] (Orthogonal to A)
    let p_e = PropertyMapBuilder::new()
        .insert_vector("embedding", &[0.0, 1.0])
        .build();
    let e = db.create_node("Node", p_e).unwrap();

    // Edges
    db.create_edge(a, b, "KNOWS", p_x.clone()).unwrap();
    db.create_edge(a, c, "KNOWS", p_x.clone()).unwrap();

    db.create_edge(b, d, "KNOWS", p_x.clone()).unwrap();
    db.create_edge(c, d, "KNOWS", p_x.clone()).unwrap();

    db.create_edge(b, e, "KNOWS", p_x.clone()).unwrap();
    db.create_edge(c, e, "KNOWS", p_x.clone()).unwrap();

    let prophet = Prophet::new(&db);
    let predictions = prophet.predict_links(a, 5).unwrap();

    assert!(predictions.len() >= 2);

    let d_score = predictions
        .iter()
        .find(|(id, _)| *id == d)
        .map(|(_, s)| *s)
        .unwrap();
    let e_score = predictions
        .iter()
        .find(|(id, _)| *id == e)
        .map(|(_, s)| *s)
        .unwrap();

    assert!(
        d_score > e_score,
        "D should rank higher than E due to vector similarity (D: {}, E: {})",
        d_score,
        e_score
    );
}
