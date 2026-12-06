use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_prism_analysis() {
    let db = AletheiaDB::new().unwrap();
    // Enable vector index to ensure vector logic works (though Prism works on raw props too)
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("embedding", config).unwrap();

    let mut prism = Prism::new(&db);

    // Axis 1: X-axis (e.g., "Logic")
    prism.add_axis("Logic", vec![1.0, 0.0]);
    // Axis 2: Y-axis (e.g., "Emotion")
    prism.add_axis("Emotion", vec![0.0, 1.0]);

    // Target: [1.0, 1.0] (Logic + Emotion)
    let target = vec![1.0, 1.0];
    let spectrum = prism.analyze(&target).unwrap();

    assert!((spectrum.get("Logic").unwrap() - 1.0).abs() < 1e-5);
    assert!((spectrum.get("Emotion").unwrap() - 1.0).abs() < 1e-5);
}

#[test]
fn test_prism_orthogonalization() {
    let db = AletheiaDB::new().unwrap();
    let mut prism = Prism::new(&db);

    // Axis 1: [1.0, 0.0]
    prism.add_axis("X", vec![1.0, 0.0]);
    // Axis 2: [1.0, 1.0] (Not orthogonal to X)
    prism.add_axis("Diag", vec![1.0, 1.0]);

    // Orthogonalize
    prism.orthogonalize();

    // Check axes
    // X should remain [1.0, 0.0]
    let x_axis = prism.axes.iter().find(|a| a.name == "X").unwrap();
    assert!((x_axis.vector[0] - 1.0).abs() < 1e-5);
    assert!((x_axis.vector[1] - 0.0).abs() < 1e-5);

    // Diag should become [0.0, 1.0] (Y-axis)
    // Original Diag was [0.707, 0.707] (normalized).
    // Wait, add_axis normalizes input!
    // Input: [1.0, 1.0] -> Normalized: [0.707, 0.707]
    // Proj_X(Diag) = (Diag . X) * X = 0.707 * [1, 0] = [0.707, 0.0]
    // Remainder = [0.707, 0.707] - [0.707, 0.0] = [0.0, 0.707]
    // Normalized Remainder = [0.0, 1.0]
    let diag_axis = prism.axes.iter().find(|a| a.name == "Diag").unwrap();
    assert!((diag_axis.vector[0] - 0.0).abs() < 1e-5);
    assert!((diag_axis.vector[1] - 1.0).abs() < 1e-5);
}

#[test]
fn test_prism_residual() {
    let db = AletheiaDB::new().unwrap();
    let mut prism = Prism::new(&db);

    // Basis: Just X axis
    prism.add_axis("X", vec![1.0, 0.0]);

    // Target: [1.0, 1.0]
    // Explained: [1.0, 0.0]
    // Unexplained: [0.0, 1.0]
    // Residual Magnitude: 1.0

    let res = prism.residual(&[1.0, 1.0]).unwrap();
    assert!((res - 1.0).abs() < 1e-5);
}

#[test]
fn test_prism_from_node() {
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();

    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let node = db.create_node("Basis", props).unwrap();

    let mut prism = Prism::new(&db);
    prism.add_axis_from_node("BasisNode", node).unwrap();

    let spectrum = prism.analyze(&[1.0, 0.0]).unwrap();
    assert!((spectrum.get("BasisNode").unwrap() - 1.0).abs() < 1e-5);
}

#[test]
fn test_prism_rejects_ambiguous_vector_selection() {
    let db = AletheiaDB::new().unwrap();
    let props = PropertyMapBuilder::new()
        .insert_vector("text_vec", &[1.0, 0.0])
        .insert_vector("image_vec", &[0.0, 1.0])
        .build();
    let node = db.create_node("Doc", props).unwrap();

    let mut prism = Prism::new(&db);
    let err = prism.add_axis_from_node("DocAxis", node).unwrap_err();
    let err_msg = format!("{err}");
    assert!(err_msg.contains("multiple vector properties"));
    assert!(err_msg.contains("image_vec"));
    assert!(err_msg.contains("text_vec"));
}

#[test]
fn test_prism_explicit_property_selection_is_deterministic() {
    let db = AletheiaDB::new().unwrap();
    let axis_props = PropertyMapBuilder::new()
        .insert_vector("text_vec", &[1.0, 0.0])
        .insert_vector("image_vec", &[0.0, 1.0])
        .build();
    let axis_node = db.create_node("Axis", axis_props).unwrap();

    let target_props = PropertyMapBuilder::new()
        .insert_vector("text_vec", &[1.0, 0.0])
        .insert_vector("image_vec", &[0.0, 1.0])
        .build();
    let target_node = db.create_node("Target", target_props).unwrap();

    let mut prism = Prism::new(&db).with_vector_property("text_vec");
    prism.add_axis_from_node("TextAxis", axis_node).unwrap();

    let spectrum = prism.analyze_node(target_node).unwrap();
    assert!((spectrum.get("TextAxis").unwrap() - 1.0).abs() < 1e-5);

    let mut by_property = Prism::new(&db);
    by_property
        .add_axis_from_node_with_property("ImageAxis", axis_node, "image_vec")
        .unwrap();
    let image_spectrum = by_property
        .analyze_node_with_property(target_node, "image_vec")
        .unwrap();
    assert!((image_spectrum.get("ImageAxis").unwrap() - 1.0).abs() < 1e-5);
}

#[test]
fn test_prism_analyze_evolution() {
    use crate::api::transaction::WriteOps;
    use crate::core::temporal::{TimeRange, time};

    let db = AletheiaDB::new().unwrap();
    // Enable vector index so vectors are allowed
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_vector_index("vec", config).unwrap();

    let t1 = time::from_millis(1000);
    let t2 = time::from_millis(2000);

    // 1. Create Node at T1: [1.0, 0.0] (Pure Logic)
    let props1 = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let node_id = db
        .write(|tx| tx.create_node_with_valid_time("Concept", props1, Some(t1)))
        .unwrap();

    // 2. Update Node at T2: [0.0, 1.0] (Pure Emotion)
    let props2 = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    db.write(|tx| tx.update_node_with_valid_time(node_id, props2, Some(t2)))
        .unwrap();

    // 3. Setup Prism
    let mut prism = Prism::new(&db).with_vector_property("vec");
    prism.add_axis("Logic", vec![1.0, 0.0]);
    prism.add_axis("Emotion", vec![0.0, 1.0]);

    // 4. Analyze
    let range = TimeRange::new(time::from_millis(0), time::from_millis(3000)).unwrap();
    let points = prism.analyze_evolution(node_id, range).unwrap();

    // 5. Verify
    assert_eq!(points.len(), 2);

    // Point 1: T1, Logic=1, Emotion=0
    let p1 = &points[0];
    assert_eq!(p1.timestamp, t1);
    assert!((p1.scores.get("Logic").unwrap() - 1.0).abs() < 1e-5);
    assert!((p1.scores.get("Emotion").unwrap() - 0.0).abs() < 1e-5);

    // Point 2: T2, Logic=0, Emotion=1
    let p2 = &points[1];
    assert_eq!(p2.timestamp, t2);
    assert!((p2.scores.get("Logic").unwrap() - 0.0).abs() < 1e-5);
    assert!((p2.scores.get("Emotion").unwrap() - 1.0).abs() < 1e-5);
}
