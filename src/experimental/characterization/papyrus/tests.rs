use super::*;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_papyrus_mermaid_export() {
    let db = AletheiaDB::new().unwrap();

    // Node A: Alice
    let props_a = PropertyMapBuilder::new().insert("name", "Alice").build();
    let node_a = db.create_node("Person", props_a).unwrap();

    // Node B: Bob
    let props_b = PropertyMapBuilder::new().insert("name", "Bob").build();
    let node_b = db.create_node("Person", props_b).unwrap();

    // Edge A -> B
    db.create_edge(node_a, node_b, "KNOWS", Default::default())
        .unwrap();

    let papyrus = Papyrus::new(&db);
    let chart = papyrus.export_ego_graph(node_a, 1, None).unwrap();

    assert!(chart.contains("graph TD"));
    assert!(chart.contains(&format!("N{}[\"Person: 'Alice'\"]", node_a.as_u64())));
    assert!(chart.contains(&format!("N{}[\"Person: 'Bob'\"]", node_b.as_u64())));
    assert!(chart.contains(&format!(
        "N{} -->|\"KNOWS\"| N{}",
        node_a.as_u64(),
        node_b.as_u64()
    )));
}

#[test]
fn test_papyrus_max_depth() {
    let db = AletheiaDB::new().unwrap();

    let a = db
        .create_node(
            "Node",
            PropertyMapBuilder::new().insert("name", "A").build(),
        )
        .unwrap();
    let b = db
        .create_node(
            "Node",
            PropertyMapBuilder::new().insert("name", "B").build(),
        )
        .unwrap();
    let c = db
        .create_node(
            "Node",
            PropertyMapBuilder::new().insert("name", "C").build(),
        )
        .unwrap();

    db.create_edge(a, b, "L1", Default::default()).unwrap();
    db.create_edge(b, c, "L2", Default::default()).unwrap();

    let papyrus = Papyrus::new(&db);

    // Depth 1: should only see A and B
    let chart1 = papyrus.export_ego_graph(a, 1, None).unwrap();
    assert!(chart1.contains("A"));
    assert!(chart1.contains("B"));
    assert!(!chart1.contains("C"), "Depth 1 should not include node C");

    // Depth 2: should see all
    let chart2 = papyrus.export_ego_graph(a, 2, None).unwrap();
    assert!(chart2.contains("C"));
}

#[test]
fn test_papyrus_max_nodes() {
    let db = AletheiaDB::new().unwrap();

    let a = db
        .create_node(
            "Node",
            PropertyMapBuilder::new().insert("name", "A").build(),
        )
        .unwrap();
    let b = db
        .create_node(
            "Node",
            PropertyMapBuilder::new().insert("name", "B").build(),
        )
        .unwrap();
    let c = db
        .create_node(
            "Node",
            PropertyMapBuilder::new().insert("name", "C").build(),
        )
        .unwrap();

    db.create_edge(a, b, "L1", Default::default()).unwrap();
    db.create_edge(b, c, "L2", Default::default()).unwrap();

    let papyrus = Papyrus::new(&db);

    // max_nodes = 1: only the start node should appear
    let chart = papyrus.export_ego_graph(a, 2, Some(1)).unwrap();
    assert!(chart.contains("A"));
    assert!(!chart.contains("B"), "max_nodes=1 should stop before B");
    assert!(!chart.contains("C"), "max_nodes=1 should stop before C");
}

#[test]
fn test_papyrus_escape_mermaid_newline() {
    let db = AletheiaDB::new().unwrap();
    let props = PropertyMapBuilder::new()
        .insert("name", "Line1\nLine2")
        .build();
    let node = db.create_node("Item", props).unwrap();
    let papyrus = Papyrus::new(&db);
    let chart = papyrus.export_ego_graph(node, 0, None).unwrap();
    assert!(
        chart.contains("<br/>"),
        "Newlines in labels must be escaped as <br/>"
    );
}
