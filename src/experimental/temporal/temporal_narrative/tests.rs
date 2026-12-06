use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::{PropertyMapBuilder, PropertyValue};

#[test]
fn test_node_narrative_generation() {
    let db = AletheiaDB::new().unwrap();

    // 1. Create Node
    let props1 = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert("age", 30i64)
        .build();
    let node_id = db.create_node("Person", props1).unwrap();

    // 2. Update Node
    db.write(|tx| {
        let props2 = PropertyMapBuilder::new()
            .insert("name", "Alice")
            .insert("age", 31i64)
            .insert("city", "London")
            .build();
        tx.update_node(node_id, props2)
    })
    .unwrap();

    // 3. Generate Narrative
    let generator = NarrativeGenerator::new(&db);
    let narrative = generator.generate_node_narrative(node_id).unwrap();

    assert_eq!(narrative.len(), 2);

    // Verify First Event (Creation)
    let event1 = &narrative[0];
    assert_eq!(event1.version_number, 1);
    assert!(event1.description.contains("Node created"));
    // PropertyValue::String display format is "Alice" (quoted)
    assert!(
        event1
            .changes
            .iter()
            .any(|s| s.contains("Initial property 'name': '\"Alice\"'"))
    );
    assert!(
        event1
            .changes
            .iter()
            .any(|s| s.contains("Initial property 'age': '30'"))
    );

    // Verify Second Event (Update)
    let event2 = &narrative[1];
    assert_eq!(event2.version_number, 2);
    assert!(event2.description.contains("updated properties"));

    // age changed
    assert!(
        event2
            .changes
            .iter()
            .any(|s| s.contains("Modified property 'age' from '30' to '31'"))
    );
    // city added
    assert!(
        event2
            .changes
            .iter()
            .any(|s| s.contains("Added property 'city' with value '\"London\"'"))
    );
}

#[test]
fn test_property_removal_narrative() {
    let db = AletheiaDB::new().unwrap();

    // 1. Create Node with properties
    let props1 = PropertyMapBuilder::new()
        .insert("name", "Bob")
        .insert("temp_data", "delete_me")
        .build();
    let node_id = db.create_node("Person", props1).unwrap();

    // 2. Remove property by setting to Null (Simulated removal)
    db.write(|tx| {
        let props2 = PropertyMapBuilder::new()
            .insert("temp_data", PropertyValue::Null)
            .build();
        tx.update_node(node_id, props2)
    })
    .unwrap();

    // 3. Generate Narrative
    let generator = NarrativeGenerator::new(&db);
    let narrative = generator.generate_node_narrative(node_id).unwrap();

    assert_eq!(narrative.len(), 2);

    let event2 = &narrative[1];
    assert!(
        event2
            .changes
            .iter()
            .any(|s| s.contains("Removed property 'temp_data'")),
        "Expected removal message for temp_data, found: {:?}",
        event2.changes
    );
    assert!(
        event2
            .changes
            .iter()
            .any(|s| s.contains("was '\"delete_me\"'")),
        "Expected original value in removal message"
    );
}
