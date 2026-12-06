use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

fn create_db() -> AletheiaDB {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Cosine))
        .unwrap();
    db
}

#[test]
fn test_spectre_focus() {
    let db = create_db();
    // Node: [1, 0]
    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let node = db.create_node("Node", props).unwrap();

    let spectre = Spectre::new(&db);

    // Lens X: [1, 0] -> Focus 1.0
    let lens_x = Lens::new(&[1.0, 0.0]);
    let focus_x = spectre.focus(node, &lens_x, "vec").unwrap();
    assert!((focus_x - 1.0).abs() < 1e-5);

    // Lens Y: [0, 1] -> Focus 0.0
    let lens_y = Lens::new(&[0.0, 1.0]);
    let focus_y = spectre.focus(node, &lens_y, "vec").unwrap();
    assert!((focus_y - 0.0).abs() < 1e-5);
}

#[test]
fn test_spectre_subjective_traversal() {
    let db = create_db();

    // Topology:
    // Start -> HighRoad -> End
    // Start -> LowRoad -> End

    // HighRoad: [0, 1] (Aligned with Y)
    // LowRoad:  [1, 0] (Aligned with X)

    let p_start = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .build();
    let start = db.create_node("Start", p_start).unwrap();

    let p_end = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .build();
    let end = db.create_node("End", p_end).unwrap();

    let p_high = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let high = db.create_node("HighRoad", p_high).unwrap();

    let p_low = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let low = db.create_node("LowRoad", p_low).unwrap();

    // Edges
    db.create_edge(start, high, "path", Default::default())
        .unwrap();
    db.create_edge(high, end, "path", Default::default())
        .unwrap();

    db.create_edge(start, low, "path", Default::default())
        .unwrap();
    db.create_edge(low, end, "path", Default::default())
        .unwrap();

    let spectre = Spectre::new(&db);

    // 1. Perspective Y (Favor HighRoad)
    let lens_y = Lens::new(&[0.0, 1.0]);
    let path_y = spectre.traverse(start, end, &lens_y, "vec").unwrap();
    assert_eq!(
        path_y,
        vec![start, high, end],
        "Should take HighRoad with Y lens"
    );

    // 2. Perspective X (Favor LowRoad)
    let lens_x = Lens::new(&[1.0, 0.0]);
    let path_x = spectre.traverse(start, end, &lens_x, "vec").unwrap();
    assert_eq!(
        path_x,
        vec![start, low, end],
        "Should take LowRoad with X lens"
    );
}
