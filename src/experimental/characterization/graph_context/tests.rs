use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_graph_context_generation() {
    let db = AletheiaDB::new().unwrap();

    // 1. Create Node A (Center)
    let props1 = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert("role", "Engineer")
        .build();
    let node_a = db.create_node("Person", props1).unwrap();

    // 2. Update Node A (History)
    db.write(|tx| {
        let props2 = PropertyMapBuilder::new()
            .insert("name", "Alice")
            .insert("role", "Senior Engineer")
            .build();
        tx.update_node(node_a, props2)
    })
    .unwrap();

    // 3. Create Node B (Neighbor)
    let props_b = PropertyMapBuilder::new()
        .insert("name", "Gallifrey Inc")
        .build();
    let node_b = db.create_node("Company", props_b).unwrap();

    // 4. Create Edge A -> B
    let props_edge = PropertyMapBuilder::new().insert("since", 2020i64).build();
    db.create_edge(node_a, node_b, "WORKS_AT", props_edge)
        .unwrap();

    // 5. Build Context
    let context = GraphContextBuilder::new(&db, node_a)
        .with_history_limit(5)
        .build()
        .unwrap();

    println!("{}", context);

    // 6. Assertions
    assert!(context.contains("# Node Context:"));
    assert!(context.contains("Person"));

    // Check Properties
    assert!(context.contains("name: \"Alice\""));
    assert!(context.contains("role: \"Senior Engineer\""));

    // Check Evolution
    assert!(context.contains("## Evolution"));
    assert!(context.contains("updated properties")); // Description
    assert!(
        context.contains("Modified property 'role' from '\"Engineer\"' to '\"Senior Engineer\"'")
    );

    // Check Neighborhood
    assert!(context.contains("## Neighborhood"));
    assert!(context.contains("WORKS_AT -> Company"));
    assert!(context.contains("since: 2020"));
}
