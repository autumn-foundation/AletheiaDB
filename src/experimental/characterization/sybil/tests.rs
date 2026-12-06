use super::*;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_linear_propagation_consensus() {
    let db = AletheiaDB::new().unwrap();

    // Setup: 2 nodes with different opinions connected A -> B
    let props_a = PropertyMapBuilder::new()
        .insert_vector("opinion", &[0.0, 0.0])
        .build();
    let node_a = db.create_node("Person", props_a).unwrap();

    let props_b = PropertyMapBuilder::new()
        .insert_vector("opinion", &[1.0, 1.0])
        .build();
    let node_b = db.create_node("Person", props_b).unwrap();

    // Edge A -> B (A influences B)
    db.create_edge(
        node_a,
        node_b,
        "INFLUENCES",
        PropertyMapBuilder::new().build(),
    )
    .unwrap();

    // Edge B -> A (B influences A) - make it mutual for consensus
    db.create_edge(
        node_b,
        node_a,
        "INFLUENCES",
        PropertyMapBuilder::new().build(),
    )
    .unwrap();

    let sybil = Sybil::new(&db);
    // Alpha 0.5: Take halfway between self and neighbor
    let model = LinearPropagation::new(0.5);

    // Step 1:
    // A sees B (1,1). Self (0,0). Avg(Neighbor)= (1,1). New A = 0.5*(0,0) + 0.5*(1,1) = (0.5, 0.5)
    // B sees A (0,0). Self (1,1). Avg(Neighbor)= (0,0). New B = 0.5*(1,1) + 0.5*(0,0) = (0.5, 0.5)

    let state = sybil.simulate("opinion", &model, 1).unwrap();

    let vec_a = state.get(&node_a).unwrap();
    let vec_b = state.get(&node_b).unwrap();

    assert_eq!(vec_a, &[0.5, 0.5]);
    assert_eq!(vec_b, &[0.5, 0.5]);
}

#[test]
fn test_propagation_chain() {
    // A (1.0) -> B (0.0) -> C (0.0)
    // B should get value from A. C should eventually get value from B.
    let db = AletheiaDB::new().unwrap();

    let node_a = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("val", &[1.0])
                .build(),
        )
        .unwrap();

    let node_b = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("val", &[0.0])
                .build(),
        )
        .unwrap();

    let node_c = db
        .create_node(
            "Node",
            PropertyMapBuilder::new()
                .insert_vector("val", &[0.0])
                .build(),
        )
        .unwrap();

    db.create_edge(node_a, node_b, "LINK", Default::default())
        .unwrap();
    db.create_edge(node_b, node_c, "LINK", Default::default())
        .unwrap();

    let sybil = Sybil::new(&db);
    // Alpha 1.0 = Total Copy
    let model = LinearPropagation::new(1.0);

    // 1 Step: B sees A(1.0). B becomes 1.0. C sees B(0.0) (old state). C stays 0.0.
    let state_1 = sybil.simulate("val", &model, 1).unwrap();
    assert_eq!(state_1.get(&node_b).unwrap(), &[1.0]);
    assert_eq!(state_1.get(&node_c).unwrap(), &[0.0]); // C hasn't seen it yet

    // 2 Steps: C sees B(1.0) (from step 1). C becomes 1.0.
    // Wait, `simulate` re-runs from scratch?
    // No, `simulate` runs N steps.
    // In Step 2 of the loop:
    // Update B: sees A(1.0). stays 1.0.
    // Update C: sees B(1.0) (from prev step). becomes 1.0.
    let state_2 = sybil.simulate("val", &model, 2).unwrap();
    assert_eq!(state_2.get(&node_c).unwrap(), &[1.0]);
}
