use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

fn create_test_db() -> AletheiaDB {
    let db = AletheiaDB::new().unwrap();
    // Enable vector index
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();
    db
}

#[test]
#[allow(clippy::collapsible_if)]
fn test_crystallize_wormholes_creates_edges() {
    let db = create_test_db();
    let alchemist = Alchemist::new(&db);

    // 1. Create similar nodes A and B (disconnected)
    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.99, 0.1]) // High similarity
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    // 2. Run Crystallize
    let candidates = vec![a, b];
    let count = alchemist
        .crystallize_wormholes(&candidates, 0.9, 2, "RELATED")
        .unwrap();

    assert!(
        count >= 1,
        "Should create at least one edge (may be bidirectional)"
    );

    // 3. Verify Edge Exists
    let found = db
        .read(|tx| {
            let outgoing = tx.get_outgoing_edges(a)?;
            let mut found_edge = false;
            for eid in outgoing {
                #[allow(clippy::collapsible_if)]
                if let Ok(edge) = tx.get_edge(eid) {
                    if edge.target == b && edge.has_label_str("RELATED") {
                        found_edge = true;
                        // Verify metadata
                        if let Some(sim) = edge.properties.get("similarity") {
                            assert!(sim.as_float().unwrap() > 0.9);
                        }
                    }
                }
            }
            Ok::<_, crate::core::error::Error>(found_edge)
        })
        .unwrap();

    assert!(found, "Edge A->B with label RELATED should exist");
}

#[test]
#[allow(clippy::collapsible_if)]
fn test_fuse_synonyms_merges_nodes() {
    let db = create_test_db();
    let alchemist = Alchemist::new(&db);

    // 1. Create Synonym Nodes (Survivor A, Victim B)
    // IDs are sequential, so first created has lower ID (usually)
    let props_a = PropertyMapBuilder::new()
        .insert("name", "Survivor")
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    let props_b = PropertyMapBuilder::new()
        .insert("name", "Victim")
        .insert_vector("vec", &[0.99, 0.01]) // Very similar
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    // 2. Create Connections
    let c = db
        .create_node("Other", PropertyMapBuilder::new().build())
        .unwrap();
    let d = db
        .create_node("Other", PropertyMapBuilder::new().build())
        .unwrap();

    // C -> A (should stay C -> A)
    db.create_edge(c, a, "LINKS", Default::default()).unwrap();

    // C -> B (should become C -> A)
    db.create_edge(c, b, "LINKS_TO_B", Default::default())
        .unwrap();

    // B -> D (should become A -> D)
    db.create_edge(b, d, "LINKS_FROM_B", Default::default())
        .unwrap();

    // 3. Run Fuse
    let candidates = vec![a, b];
    let merged = alchemist.fuse_synonyms(&candidates, 0.95).unwrap();

    assert_eq!(merged, 1, "Should merge 1 pair (delete 1 node)");

    // 4. Verify B is deleted
    assert!(db.get_node(b).is_err(), "Node B should be deleted");

    // 5. Verify A has inherited edges
    // Check Outgoing: A -> D should exist (inherited from B -> D)
    let has_a_to_d = db
        .read(|tx| {
            let edges = tx.get_outgoing_edges(a)?;
            let mut found = false;
            for eid in edges {
                #[allow(clippy::collapsible_if)]
                if let Ok(edge) = tx.get_edge(eid) {
                    if edge.target == d && edge.has_label_str("LINKS_FROM_B") {
                        found = true;
                    }
                }
            }
            Ok::<_, crate::core::error::Error>(found)
        })
        .unwrap();
    assert!(has_a_to_d, "Survivor A should inherit outgoing edge to D");

    // Check Incoming: C -> A should exist twice (original + inherited)
    // One with label LINKS, one with label LINKS_TO_B
    let has_c_to_a_inherited = db
        .read(|tx| {
            let edges = tx.get_outgoing_edges(c)?;
            let mut found = false;
            for eid in edges {
                #[allow(clippy::collapsible_if)]
                if let Ok(edge) = tx.get_edge(eid) {
                    if edge.target == a && edge.has_label_str("LINKS_TO_B") {
                        found = true;
                    }
                }
            }
            Ok::<_, crate::core::error::Error>(found)
        })
        .unwrap();
    assert!(
        has_c_to_a_inherited,
        "Survivor A should inherit incoming edge from C"
    );
}
