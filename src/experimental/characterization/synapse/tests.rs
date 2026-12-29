use super::*;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_synapse_hebbian_learning() {
    let db = AletheiaDB::new().unwrap();
    // A -> B -> D (Path 1)
    // A -> C -> D (Path 2)
    // All vectors identical (Semantic cost 0).
    // Initially, pathfinding should be ambiguous or pick based on ID order.
    // Then we strengthen Path 1.

    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props.clone()).unwrap();
    let b = db.create_node("Node", props.clone()).unwrap();
    let c = db.create_node("Node", props.clone()).unwrap();
    let d = db.create_node("Node", props).unwrap();

    let e_ab = db
        .create_edge(a, b, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    let e_bd = db
        .create_edge(b, d, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    let _e_ac = db
        .create_edge(a, c, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    let _e_cd = db
        .create_edge(c, d, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    let context = SynapseContext::new();
    let synapse = Synapse::new(&db, &context);

    // Train Path 1 (A->B->D)
    for _ in 0..10 {
        synapse.observe(e_ab);
        synapse.observe(e_bd);
    }

    // Find path. Should prefer A->B->D because of low cost.
    let path = synapse.adaptive_semantic_path(a, d, "vec").unwrap();

    assert_eq!(path, vec![a, b, d]);
}

#[test]
fn test_synapse_semantic_vs_popularity_tradeoff() {
    let db = AletheiaDB::new().unwrap();
    // A -> B -> Target (Short, but semantically bad)
    // A -> C -> Target (Longer/Equal length, but semantically perfect)

    // A: [1, 0]
    // B: [0, 1] (Opposite/Orthogonal) -> Sim 0.0 -> Cost 1.0
    // C: [0.8, 0.6] -> Sim 0.8 -> Cost 0.2
    // Target: [1, 0]

    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    let props_c = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.8, 0.6]) // Sim 0.8 -> Cost 0.2
        .build();
    let c = db.create_node("Node", props_c).unwrap();

    let props_target = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let target = db.create_node("Node", props_target).unwrap();

    let e_ab = db
        .create_edge(a, b, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    let e_bt = db
        .create_edge(b, target, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    let _e_ac = db
        .create_edge(a, c, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    let _e_ct = db
        .create_edge(c, target, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    let context = SynapseContext::new();
    let synapse = Synapse::new(&db, &context);

    // Initially, A->C->Target should be preferred (better semantics).
    let initial_path = synapse.adaptive_semantic_path(a, target, "vec").unwrap();
    assert_eq!(
        initial_path,
        vec![a, c, target],
        "Should prefer semantic match initially"
    );

    // Boost Path B massively
    // Usage 10,000 ensures boost factor ~0.07.
    // Cost(B) = 1.0 * 0.07 = 0.07.
    // Cost(C) = 0.2.
    // B wins comfortably.

    for _ in 0..10_000 {
        synapse.observe(e_ab);
        synapse.observe(e_bt);
    }

    let adapted_path = synapse.adaptive_semantic_path(a, target, "vec").unwrap();
    assert_eq!(
        adapted_path,
        vec![a, b, target],
        "Should prefer popular path after training"
    );
}

#[test]
fn test_synapse_decay() {
    let context = SynapseContext::new();
    let edge = EdgeId::new(1).unwrap();

    context.observe(edge);
    context.observe(edge);
    // Usage = 2

    assert_eq!(context.get_usage(edge), 2);

    context.decay(0.5);
    // 2 * 0.5 = 1
    assert_eq!(context.get_usage(edge), 1);

    context.decay(0.5);
    // 1 * 0.5 = 0.5 -> 0 (integer truncation)
    assert_eq!(context.get_usage(edge), 0);
}

/// `start` leads to `end` through `gone`, which is deleted, and `around`.
fn diamond_with_a_deleted_node(db: &AletheiaDB) -> [NodeId; 3] {
    use crate::api::transaction::WriteOps;
    let node = |x: f32| {
        let props = PropertyMapBuilder::new()
            .insert_vector("vec", &[x, 1.0 - x])
            .build();
        db.create_node("N", props).unwrap()
    };
    let (start, gone, around, end) = (node(1.0), node(1.0), node(0.5), node(1.0));
    for (source, target) in [(start, gone), (gone, end), (start, around), (around, end)] {
        db.create_edge(source, target, "K", PropertyMapBuilder::new().build())
            .unwrap();
    }
    db.write(|tx| tx.delete_node(gone)).unwrap();
    [start, around, end]
}

/// Issue #4263: a plain delete keeps the edges of the node.
#[test]
fn path_goes_around_a_deleted_node() {
    let db = AletheiaDB::new().unwrap();
    let [start, around, end] = diamond_with_a_deleted_node(&db);
    let context = SynapseContext::new();
    let path = Synapse::new(&db, &context)
        .adaptive_semantic_path(start, end, "vec")
        .unwrap();
    assert_eq!(path, vec![start, around, end]);
}
