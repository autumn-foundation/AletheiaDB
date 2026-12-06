use super::*;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_serendipity_route() {
    let db = AletheiaDB::new().unwrap();

    // Let's build a graph where A -> B -> C is the shortest path (and semantically smooth)
    // But A -> X -> Y -> C is a longer, highly divergent path.

    // Vectors:
    // A: [1.0, 0.0]
    // B: [0.9, 0.1] (Similar to A)
    // C: [0.8, 0.2] (Similar to B)
    // X: [0.0, 1.0] (Orthogonal to A -> High serendipity!)
    // Y: [-1.0, 0.0] (Opposite to X -> High serendipity!)

    let a = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
        .unwrap();
    let b = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.9, 0.1])
                .build(),
        )
        .unwrap();
    let c = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.8, 0.2])
                .build(),
        )
        .unwrap();

    let x = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 1.0])
                .build(),
        )
        .unwrap();
    let y = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[-1.0, 0.0])
                .build(),
        )
        .unwrap();

    // Smooth Path: A -> B -> C
    db.create_edge(a, b, "LINK", Default::default()).unwrap();
    db.create_edge(b, c, "LINK", Default::default()).unwrap();

    // Scenic Path: A -> X -> Y -> C
    db.create_edge(a, x, "LINK", Default::default()).unwrap();
    db.create_edge(x, y, "LINK", Default::default()).unwrap();
    db.create_edge(y, c, "LINK", Default::default()).unwrap();

    let engine = SerendipityEngine::new(&db);

    // Let's find the route!
    let result = engine.find_scenic_route(a, c, "vec", 4).unwrap().unwrap();

    // The scenic path A->X->Y->C should have a much higher score than A->B->C
    assert_eq!(result.path, vec![a, x, y, c]);

    // A to X: Cosine([1,0], [0,1]) = 0.0 -> Distance = 1.0
    // X to Y: Cosine([0,1], [-1,0]) = 0.0 -> Distance = 1.0
    // Y to C: Cosine([-1,0], [0.8, 0.2]) = -0.8 -> Distance = 1.8
    // Total expected score: ~3.8
    assert!(result.serendipity_score > 3.0);
}

#[test]
fn test_serendipity_no_path() {
    let db = AletheiaDB::new().unwrap();
    let a = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0])
                .build(),
        )
        .unwrap();
    let b = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0])
                .build(),
        )
        .unwrap();

    let engine = SerendipityEngine::new(&db);
    let result = engine.find_scenic_route(a, b, "vec", 3).unwrap();

    assert!(result.is_none());
}
