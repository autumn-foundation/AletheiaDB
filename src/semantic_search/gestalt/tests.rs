use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_gestalt_simple_match() {
    let db = AletheiaDB::new().unwrap();
    // Enable vector index
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();

    // Graph:
    // A(Person, [1,0]) -> WORKS_FOR -> B(Company, [0,1])
    // C(Person, [1,0]) -> WORKS_FOR -> D(Company, [0,1])
    // E(Person, [0,1]) -> WORKS_FOR -> F(Company, [1,0]) (Mismatch)

    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Person", props_a).unwrap();

    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let b = db.create_node("Company", props_b).unwrap();
    db.create_edge(a, b, "WORKS_FOR", Default::default())
        .unwrap();

    let props_c = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let c = db.create_node("Person", props_c).unwrap();

    let props_d = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let d = db.create_node("Company", props_d).unwrap();
    db.create_edge(c, d, "WORKS_FOR", Default::default())
        .unwrap();

    let props_e = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0]) // Mismatch
        .build();
    let e = db.create_node("Person", props_e).unwrap();

    let props_f = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0]) // Mismatch
        .build();
    let f = db.create_node("Company", props_f).unwrap();
    db.create_edge(e, f, "WORKS_FOR", Default::default())
        .unwrap();

    // Pattern:
    // Node 0: [1, 0] (Sim > 0.9)
    // Node 1: [0, 1] (Sim > 0.9)
    // Edge 0 -> 1 (WORKS_FOR)

    let mut pattern = Pattern::new();
    let p0 = pattern.add_semantic_node(
        Some("Person".to_string()),
        "vec".to_string(),
        vec![1.0, 0.0],
        0.9,
    );
    let p1 = pattern.add_semantic_node(
        Some("Company".to_string()),
        "vec".to_string(),
        vec![0.0, 1.0],
        0.9,
    );
    pattern.add_edge(p0, p1, Some("WORKS_FOR".to_string()));

    let matcher = GestaltMatcher::new(&db);
    let matches = matcher.find_matches(&pattern, 10).unwrap();

    // Expect 2 matches (A->B, C->D)
    assert_eq!(matches.len(), 2);

    // A limit at the top of the range finds the same matches.
    let unlimited = matcher.find_matches(&pattern, usize::MAX).unwrap();
    assert_eq!(unlimited.len(), 2);

    // Verify content
    let found_pairs: Vec<(NodeId, NodeId)> =
        matches.iter().map(|m| (m.nodes[&0], m.nodes[&1])).collect();

    assert!(found_pairs.contains(&(a, b)));
    assert!(found_pairs.contains(&(c, d)));
    assert!(!found_pairs.contains(&(e, f)));
}

/// Issue #4263: a plain delete keeps the edges of the node.
#[test]
fn a_deleted_node_matches_no_pattern_node() {
    use crate::api::transaction::WriteOps;
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();
    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let person = db.create_node("Person", props).unwrap();
    let gone = db.create_node("Company", Default::default()).unwrap();
    let live = db.create_node("Company", Default::default()).unwrap();
    for company in [gone, live] {
        db.create_edge(person, company, "WORKS_FOR", Default::default())
            .unwrap();
    }
    db.write(|tx| tx.delete_node(gone)).unwrap();

    for label in [Some("Company".to_string()), None] {
        let mut pattern = Pattern::new();
        let anchor = pattern.add_semantic_node(None, "vec".to_string(), vec![1.0, 0.0], 0.9);
        let company = pattern.add_node(label);
        pattern.add_edge(anchor, company, Some("WORKS_FOR".to_string()));
        let matches = GestaltMatcher::new(&db).find_matches(&pattern, 10).unwrap();
        let found: Vec<NodeId> = matches.iter().map(|m| m.nodes[&company]).collect();
        assert_eq!(found, vec![live]);
    }
}
