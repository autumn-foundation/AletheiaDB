use super::*;
use crate::AletheiaDB;
use crate::core::property::PropertyMapBuilder;
use crate::experimental::sybil::Sybil;

#[test]
fn test_wildfire_propagation() {
    let db = AletheiaDB::new().unwrap();

    // Setup: 3 nodes with opinions
    // A (1.0) -> B (0.0) -> C (0.0)
    let props_a = PropertyMapBuilder::new()
        .insert_vector("opinion", &[1.0])
        .build();
    let node_a = db.create_node("Person", props_a).unwrap();

    let props_b = PropertyMapBuilder::new()
        .insert_vector("opinion", &[0.0])
        .build();
    let node_b = db.create_node("Person", props_b).unwrap();

    let props_c = PropertyMapBuilder::new()
        .insert_vector("opinion", &[0.0])
        .build();
    let node_c = db.create_node("Person", props_c).unwrap();

    // Edges: A -> B, B -> C
    db.create_edge(node_a, node_b, "INFLUENCES", Default::default())
        .unwrap();
    db.create_edge(node_b, node_c, "INFLUENCES", Default::default())
        .unwrap();

    // Define temperatures:
    // Node B is very "hot" (high temp)
    // Node C is "cold" (low temp)
    let mut temps = HashMap::new();
    temps.insert(node_b, 10.0);
    temps.insert(node_c, 0.0);

    // Base alpha 0.0, multiplier 0.1.
    // B's alpha = 0.0 + (10.0 * 0.1) = 1.0 (Full Conformity)
    // C's alpha = 0.0 + (0.0 * 0.1)  = 0.0 (Full Inertia)
    let model = WildfirePropagation::new(temps, 0.0, 0.1);

    let sybil = Sybil::new(&db);
    let state = sybil.simulate("opinion", &model, 2).unwrap();

    let vec_b = state.get(&node_b).unwrap();
    let vec_c = state.get(&node_c).unwrap();

    // B completely adopted A's vector because it's hot
    assert_eq!(vec_b[0], 1.0);

    // C completely ignored B's vector because it's cold
    assert_eq!(vec_c[0], 0.0);
}
