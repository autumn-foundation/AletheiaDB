use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_ariadne_weaving() {
    let db = AletheiaDB::new().unwrap();

    // Setup vector index
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("embedding", config).unwrap();

    // Story: A -> B -> (Jump) -> C -> D
    // Times: 10 -> 20 -> (Jump) -> 30 -> 40

    // Event A: Start (Time 10)
    let props_a = PropertyMapBuilder::new()
        .insert("time", 10i64)
        .insert("name", "A")
        .insert_vector("embedding", &[1.0, 0.0])
        .build();
    let a = db.create_node("Event", props_a).unwrap();

    // Event B: Connected to A (Time 20)
    // Vector is close to A but distinct enough that Edge is cheaper than Jump to C
    let props_b = PropertyMapBuilder::new()
        .insert("time", 20i64)
        .insert("name", "B")
        .insert_vector("embedding", &[0.9, 0.4]) // Sim to A: 0.9 (approx)
        .build();
    let b = db.create_node("Event", props_b).unwrap();
    db.create_edge(a, b, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    // Event C: Disconnected but semantically close to B (Time 30)
    // Vector is far from A, close to B
    let props_c = PropertyMapBuilder::new()
        .insert("time", 30i64)
        .insert("name", "C")
        .insert_vector("embedding", &[0.5, 0.8])
        .build();
    let c = db.create_node("Event", props_c).unwrap();

    // Event D: Connected to C (Time 40)
    let props_d = PropertyMapBuilder::new()
        .insert("time", 40i64)
        .insert("name", "D")
        .insert_vector("embedding", &[0.0, 1.0])
        .build();
    let d = db.create_node("Event", props_d).unwrap();
    db.create_edge(c, d, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    // Event E: Past event (Time 5), semantically close to B. Should NOT be picked.
    let props_e = PropertyMapBuilder::new()
        .insert("time", 5i64)
        .insert("name", "E")
        .insert_vector("embedding", &[0.9, 0.4])
        .build();
    let _e = db.create_node("Event", props_e).unwrap();

    let ariadne = Ariadne::new(&db);

    // Weave from A to D
    let path = ariadne
        .weave(
            a,
            Some(d),
            "time",
            "embedding",
            10,
            100, // High beam width to ensure we find candidates
        )
        .unwrap();

    // Expected Path: A -> (Edge) -> B -> (Jump) -> C -> (Edge) -> D
    if path.len() != 4 {
        println!(
            "Path found: {:?}",
            path.iter().map(|s| s.node_id).collect::<Vec<_>>()
        );
    }

    assert_eq!(path.len(), 4);
    assert_eq!(path[0].node_id, a);
    assert_eq!(path[1].node_id, b);
    assert_eq!(path[2].node_id, c);
    assert_eq!(path[3].node_id, d);

    // Verify connection types
    assert!(matches!(
        path[1].connection_type,
        ConnectionType::Edge { .. }
    ));
    assert!(matches!(
        path[2].connection_type,
        ConnectionType::SemanticJump { .. }
    ));
    assert!(matches!(
        path[3].connection_type,
        ConnectionType::Edge { .. }
    ));
}
