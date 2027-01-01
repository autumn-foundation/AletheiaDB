use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_telepathy_semantic_gate() {
    let db = AletheiaDB::new().unwrap();
    // Config: 2D vectors
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();

    // Node A: Source [1.0, 0.0]
    // Node B: Twin   [1.0, 0.0] (Sim = 1.0)
    // Node C: Stranger [0.0, 1.0] (Sim = 0.0)

    // Graph: A -> B, A -> C

    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props_a).unwrap();

    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let b = db.create_node("Node", props_b).unwrap();

    let props_c = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let c = db.create_node("Node", props_c).unwrap();

    db.create_edge(a, b, "LINK", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(a, c, "LINK", PropertyMapBuilder::new().build())
        .unwrap();

    let engine = TelepathyEngine::new(&db).with_config(TelepathyConfig {
        vector_property: "vec".to_string(),
        decay: 1.0, // No decay for distance, purely semantic test
        threshold: 0.0,
        max_steps: 1,
        missing_vector_weight: 0.0,
    });

    let mut seeds = HashMap::new();
    seeds.insert(a, 1.0);

    let results = engine.propagate(&seeds).unwrap();
    let results_map: HashMap<NodeId, f32> = results.into_iter().collect();

    // B should be activated (1.0 * 1.0 * 1.0 = 1.0)
    // C should not be activated (1.0 * 0.0 * 1.0 = 0.0)

    assert!(results_map[&b] > 0.9, "Twin should be activated");
    assert!(
        *results_map.get(&c).unwrap_or(&0.0) < 0.1,
        "Stranger should be blocked"
    );
}

#[test]
fn test_telepathy_decay_chain() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();

    // Chain: A -> B -> C
    // All vectors identical (Perfect semantic conductivity)
    // Only decay stops it.

    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let a = db.create_node("Node", props.clone()).unwrap();
    let b = db.create_node("Node", props.clone()).unwrap();
    let c = db.create_node("Node", props).unwrap();

    db.create_edge(a, b, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();
    db.create_edge(b, c, "NEXT", PropertyMapBuilder::new().build())
        .unwrap();

    let decay = 0.5;
    let engine = TelepathyEngine::new(&db).with_config(TelepathyConfig {
        vector_property: "vec".to_string(),
        decay,
        threshold: 0.0,
        max_steps: 2,
        missing_vector_weight: 0.0,
    });

    let mut seeds = HashMap::new();
    seeds.insert(a, 1.0);

    let results = engine.propagate(&seeds).unwrap();
    let results_map: HashMap<NodeId, f32> = results.into_iter().collect();

    // A = 1.0
    // B = 1.0 * 1.0 * 0.5 = 0.5
    // C = 0.5 * 1.0 * 0.5 = 0.25

    assert!((results_map[&b] - 0.5).abs() < 0.01, "B should be 0.5");
    assert!((results_map[&c] - 0.25).abs() < 0.01, "C should be 0.25");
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
fn activation_skips_a_deleted_node() {
    let db = AletheiaDB::new().unwrap();
    let [start, around, end] = diamond_with_a_deleted_node(&db);
    let engine = TelepathyEngine::new(&db).with_config(TelepathyConfig {
        vector_property: "vec".to_string(),
        decay: 1.0,
        threshold: 0.0,
        max_steps: 2,
        missing_vector_weight: 1.0,
    });
    let mut reached: Vec<NodeId> = engine
        .propagate(&HashMap::from([(start, 1.0)]))
        .unwrap()
        .into_iter()
        .map(|(node, _)| node)
        .collect();
    reached.sort_unstable();
    assert_eq!(reached, vec![start, around, end]);
}
