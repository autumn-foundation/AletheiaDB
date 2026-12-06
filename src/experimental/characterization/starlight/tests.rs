use super::*;
use crate::PropertyMapBuilder;
use crate::WriteOps;

#[test]
fn test_starlight_json_export() {
    let db = AletheiaDB::new().unwrap();

    let mut node_a = NodeId::new(1).unwrap();
    let mut node_b = NodeId::new(2).unwrap();

    db.write(|tx| {
        // Node A: Alice
        let props_a = PropertyMapBuilder::new().insert("name", "Alice").build();
        node_a = tx.create_node("Person", props_a).unwrap();

        // Node B: Bob
        let props_b = PropertyMapBuilder::new().insert("name", "Bob").build();
        node_b = tx.create_node("Person", props_b).unwrap();

        // Edge A -> B
        tx.create_edge(node_a, node_b, "KNOWS", Default::default())
            .unwrap();
        Ok::<(), crate::core::error::Error>(())
    })
    .unwrap();

    let starlight = Starlight::new(&db);
    let json_str = starlight.export_ego_graph(node_a, 1, None).unwrap();

    let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();

    assert!(parsed.get("nodes").is_some());
    assert!(parsed.get("links").is_some());

    let nodes = parsed["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2);

    let links = parsed["links"].as_array().unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0]["source"], node_a.as_u64());
    assert_eq!(links[0]["target"], node_b.as_u64());
}
