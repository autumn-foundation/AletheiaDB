use super::*;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_polygraph_detects_lies() {
    let db = AletheiaDB::new().unwrap();

    // Node A: [1.0, 0.0]
    let a = db
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
        .unwrap();

    // Node B: [0.9, 0.1] (Very similar to A)
    let b = db
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.9, 0.1])
                .build(),
        )
        .unwrap();

    // Node C: [-1.0, 0.0] (Opposite to A)
    let c = db
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[-1.0, 0.0])
                .build(),
        )
        .unwrap();

    // Create edges
    // True: A and B are similar, labeled FRIEND.
    db.create_edge(a, b, "FRIEND", Default::default()).unwrap();
    // Lie: A and C are opposites, but labeled FRIEND!
    let lie_edge = db.create_edge(a, c, "FRIEND", Default::default()).unwrap();
    // Lie: A and B are similar, but labeled ENEMY!
    let lie_edge_2 = db.create_edge(a, b, "ENEMY", Default::default()).unwrap();
    // True: A and C are opposites, labeled ENEMY.
    db.create_edge(a, c, "ENEMY", Default::default()).unwrap();

    let mut polygraph = Polygraph::new(&db);
    polygraph.add_rule("FRIEND", PolygraphRule::RequiresHighSimilarity(0.8));
    polygraph.add_rule("ENEMY", PolygraphRule::RequiresLowSimilarity(0.2));

    let contradictions = polygraph.investigate("vec").unwrap();

    assert_eq!(contradictions.len(), 2);

    let has_friend_lie = contradictions
        .iter()
        .any(|c| c.edge_id == lie_edge && c.label == "FRIEND");
    let has_enemy_lie = contradictions
        .iter()
        .any(|c| c.edge_id == lie_edge_2 && c.label == "ENEMY");

    assert!(has_friend_lie);
    assert!(has_enemy_lie);
}
