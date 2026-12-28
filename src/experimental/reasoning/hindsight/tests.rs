use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;
use crate::index::vector::temporal::TemporalVectorConfig;
use crate::index::vector::{DistanceMetric, HnswConfig};
use std::thread;
use std::time::Duration;

#[test]
fn test_hindsight_temporal_get() {
    let db = AletheiaDB::new().unwrap();

    // 1. Create Node at T0
    let props_v1 = PropertyMapBuilder::new().insert("version", 1).build();
    let id = db.create_node("Node", props_v1).unwrap();

    // Sleep to ensure distinct timestamps
    thread::sleep(Duration::from_millis(10));
    let t1 = time::now();
    thread::sleep(Duration::from_millis(10));

    // 2. Update Node at T2
    let props_v2 = PropertyMapBuilder::new().insert("version", 2).build();
    db.write(|tx| tx.update_node(id, props_v2)).unwrap();

    thread::sleep(Duration::from_millis(10));
    let t2 = time::now();

    // 3. Test Hindsight at T1 (Should see v1)
    let hs_t1 = Hindsight::new(&db).at(t1, t1);
    let node_t1 = hs_t1.get_node(id).unwrap();
    assert_eq!(
        node_t1.get_property("version").unwrap().as_int().unwrap(),
        1
    );

    // 4. Test Hindsight at T2 (Should see v2)
    let hs_t2 = Hindsight::new(&db).at(t2, t2);
    let node_t2 = hs_t2.get_node(id).unwrap();
    assert_eq!(
        node_t2.get_property("version").unwrap().as_int().unwrap(),
        2
    );
}

#[test]
fn test_hindsight_diff() {
    let db = AletheiaDB::new().unwrap();

    // Setup DB state
    let props = PropertyMapBuilder::new().build();
    let b = db.create_node("Node", props.clone()).unwrap();
    let c = db.create_node("Node", props.clone()).unwrap();
    let d = db.create_node("Node", props.clone()).unwrap();

    let mut hs = Hindsight::new(&db);

    // 1. Add Node A
    let a = hs.add_node("Node", props.clone()).unwrap();

    // 2. Remove Node B
    hs.remove_node(b);

    // 3. Modify Node C
    let props_mod = PropertyMapBuilder::new().insert("mod", true).build();
    hs.update_node(c, props_mod).unwrap();

    // 4. Modify Node D then Remove D
    hs.update_node(d, props).unwrap();
    hs.remove_node(d);

    // Verify Diff
    let diff = hs.diff().unwrap();

    // Added
    assert!(diff.added_nodes.contains_key(&a));
    assert_eq!(diff.added_nodes.len(), 1);

    // Removed (B and D)
    assert!(diff.removed_nodes.contains(&b));
    assert!(diff.removed_nodes.contains(&d));
    assert_eq!(diff.removed_nodes.len(), 2);

    // Modified (C only, D excluded because removed)
    assert!(diff.modified_nodes.contains_key(&c));
    assert!(!diff.modified_nodes.contains_key(&d));
    assert_eq!(diff.modified_nodes.len(), 1);
}

#[test]
fn test_hindsight_temporal_vector_search() {
    let db = AletheiaDB::new().unwrap();

    // Enable temporal vector index
    let hnsw_config = HnswConfig::new(2, DistanceMetric::Cosine);
    let temporal_config = TemporalVectorConfig::default_with_hnsw(hnsw_config);
    db.enable_temporal_vector_index("vec", temporal_config)
        .unwrap();

    // 1. Create Node at T0 with vec [1.0, 0.0]
    let props_v1 = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let id = db.create_node("Node", props_v1).unwrap();

    thread::sleep(Duration::from_millis(50));
    let t1 = time::now();
    thread::sleep(Duration::from_millis(50));

    // 2. Update Node at T2 with vec [0.0, 1.0]
    let props_v2 = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    db.write(|tx| tx.update_node(id, props_v2)).unwrap();

    // Force manual snapshot to ensure T2 is indexed (since anchors might not trigger on every update)
    if let Some(idx) = db.current.get_temporal_vector_index_for("vec") {
        idx.create_manual_snapshot().unwrap();
    }

    thread::sleep(Duration::from_millis(50));
    let t2 = time::now();

    // 3. Search at T1 for [1.0, 0.0] -> Should find perfect match
    let hs_t1 = Hindsight::new(&db).at(t1, t1);
    let results_t1 = hs_t1.find_similar("vec", &[1.0, 0.0], 1).unwrap();
    assert!(!results_t1.is_empty());
    assert_eq!(results_t1[0].0, id);
    assert!((results_t1[0].1 - 1.0).abs() < 0.001); // Cosine(A, A) = 1.0

    // 4. Search at T2 for [1.0, 0.0] -> Should find orthogonal (0.0)
    let hs_t2 = Hindsight::new(&db).at(t2, t2);
    let results_t2 = hs_t2.find_similar("vec", &[1.0, 0.0], 1).unwrap();
    assert!(!results_t2.is_empty());
    assert_eq!(results_t2[0].0, id);
    assert!(results_t2[0].1 < 0.001); // Cosine([1,0], [0,1]) = 0.0
}

#[test]
fn test_hindsight_basic_crud() {
    let db = AletheiaDB::new().unwrap();
    let mut hindsight = Hindsight::new(&db);

    // Add Node
    let props = PropertyMapBuilder::new().insert("name", "Ghost").build();
    let id = hindsight.add_node("Spirit", props).unwrap();

    assert!(id.as_u64() > MAX_VALID_ID);

    // Get Node
    let node = hindsight.get_node(id).unwrap();
    assert!(node.has_label_str("Spirit"));
    assert_eq!(
        node.get_property("name").unwrap().as_str().unwrap(),
        "Ghost"
    );

    // Update Node
    let update_props = PropertyMapBuilder::new().insert("age", 100).build();
    hindsight.update_node(id, update_props).unwrap();

    let node_updated = hindsight.get_node(id).unwrap();
    assert_eq!(
        node_updated.get_property("age").unwrap().as_int().unwrap(),
        100
    );
    assert_eq!(
        node_updated.get_property("name").unwrap().as_str().unwrap(),
        "Ghost"
    );

    // Remove Node
    hindsight.remove_node(id);
    assert!(hindsight.get_node(id).is_err());
}

#[test]
fn test_hindsight_pathfinding() {
    let db = AletheiaDB::new().unwrap();

    // Create DB state: A --(NEXT)--> B   D
    let props = PropertyMapBuilder::new().build();
    let a = db.create_node("Node", props.clone()).unwrap();
    let b = db.create_node("Node", props.clone()).unwrap();
    let d = db.create_node("Node", props.clone()).unwrap();

    db.create_edge(a, b, "NEXT", props.clone()).unwrap();

    let mut hindsight = Hindsight::new(&db);

    // Verify path A->B exists
    let path = hindsight.find_path_bfs(a, b).unwrap();
    assert_eq!(path.len(), 1);

    // Verify path B->D does NOT exist
    assert!(hindsight.find_path_bfs(b, d).is_none());

    // Add virtual edge B->D
    let _e_bd = hindsight.add_edge(b, d, "NEXT", props).unwrap();

    // Verify path A->D exists now (A->B->D)
    let path_new = hindsight.find_path_bfs(a, d).unwrap();
    assert_eq!(path_new.len(), 2);

    // Remove edge A->B virtually
    // Need to find the edge ID.
    let edges = hindsight.get_outgoing_edges(a);
    let e_ab = edges[0];
    hindsight.remove_edge(e_ab);

    // Verify path A->D broken
    assert!(hindsight.find_path_bfs(a, d).is_none());
}

#[test]
fn test_hindsight_vector_search() {
    let db = AletheiaDB::new().unwrap();

    // Enable vector index
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();

    // DB: Node 1 at [1.0, 0.0]
    let props1 = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let n1 = db.create_node("Node", props1).unwrap();

    // DB: Node 2 at [0.0, 1.0]
    let props2 = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let n2 = db.create_node("Node", props2).unwrap();

    let mut hindsight = Hindsight::new(&db);

    // Virtual: Node 3 at [0.9, 0.1] (Close to N1)
    let props3 = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.9, 0.1])
        .build();
    let n3 = hindsight.add_node("Node", props3).unwrap();

    // Remove Node 2 virtually
    hindsight.remove_node(n2);

    // Search for [1.0, 0.0]
    // Should find N1 (DB) and N3 (Virtual). Should NOT find N2.
    let results = hindsight.find_similar("vec", &[1.0, 0.0], 5).unwrap();

    assert_eq!(results.len(), 2);

    // N1 (1.0) and N3 (~0.99) should be top results.
    let ids: Vec<NodeId> = results.iter().map(|(id, _)| *id).collect();
    assert!(ids.contains(&n1));
    assert!(ids.contains(&n3));
    assert!(!ids.contains(&n2));
}

#[test]
fn test_hindsight_find_similar_excludes_removed_modified_nodes() {
    let db = AletheiaDB::new().unwrap();
    let mut hindsight = Hindsight::new(&db);

    // 1. Create a node in the DB
    let props = PropertyMapBuilder::new()
        .insert("name", "Zombie")
        .insert_vector("vec", &[1.0, 0.0])
        .build();

    let id = db.create_node("Node", props).unwrap();

    // 2. Modify the node's vector in the scenario
    // This puts it into `modified_nodes` with the vector property
    let update_props = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.9, 0.1])
        .build();
    hindsight.update_node(id, update_props).unwrap();

    // 3. Remove the node in the scenario
    // This adds it to `removed_nodes`, but currently leaves it in `modified_nodes`
    hindsight.remove_node(id);

    // 4. Search for it
    let results = hindsight.find_similar("vec", &[1.0, 0.0], 10).unwrap();

    // 5. Verify
    let found = results.iter().any(|(n_id, _)| *n_id == id);
    assert!(
        !found,
        "Removed node should not be found in similarity search, but it was found as a zombie candidate from modified_nodes"
    );
}

/// The as-of search adds the excluded nodes to `k`, which must not overflow.
#[test]
fn test_hindsight_temporal_search_accepts_max_k() {
    let db = AletheiaDB::new().unwrap();
    let config =
        TemporalVectorConfig::default_with_hnsw(HnswConfig::new(2, DistanceMetric::Cosine));
    db.enable_temporal_vector_index("vec", config).unwrap();
    let ids: Vec<_> = [[1.0f32, 0.0], [0.9, 0.1]]
        .iter()
        .map(|v| {
            let props = PropertyMapBuilder::new().insert_vector("vec", v).build();
            db.create_node("Node", props).unwrap()
        })
        .collect();
    let now = time::now();

    let mut hindsight = Hindsight::new(&db).at(now, now);
    hindsight.remove_node(ids[0]);

    let hits = hindsight
        .find_similar("vec", &[1.0, 0.0], usize::MAX)
        .unwrap();
    let found: Vec<_> = hits.iter().map(|(id, _)| *id).collect();
    assert_eq!(found, vec![ids[1]]);
}
