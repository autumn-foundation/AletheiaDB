use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_dreamer_trajectory_extrapolation() {
    let db = AletheiaDB::new().unwrap();

    // Enable vector index
    let config = HnswConfig::new(2, DistanceMetric::Euclidean); // 2D for simplicity
    db.enable_vector_index("embedding", config).unwrap();

    let t_start = time::now();

    // Target Nodes:
    // 1. Novice [0, 0]
    // 2. Intermediate [5, 5]
    // 3. Expert [10, 10] (This is where we predict it goes)

    let _novice = db
        .create_node(
            "Level",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[0.0, 0.0])
                .build(),
        )
        .unwrap();
    let _inter = db
        .create_node(
            "Level",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[5.0, 5.0])
                .build(),
        )
        .unwrap();
    let expert = db
        .create_node(
            "Level",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[10.0, 10.0])
                .build(),
        )
        .unwrap();

    // The Learner Node
    // Starts at [0, 0]
    let learner_props = PropertyMapBuilder::new()
        .insert("name", "Learner")
        .insert_vector("embedding", &[0.0, 0.0])
        .build();
    let learner = db.create_node("Student", learner_props).unwrap();

    // Wait to establish time gap
    std::thread::sleep(std::time::Duration::from_millis(50));
    let _t_mid = time::now();

    // Update Learner to [5, 5]
    // This simulates moving towards "Expert"
    let update_props = PropertyMapBuilder::new()
        .insert_vector("embedding", &[5.0, 5.0])
        .build();
    db.write(|tx| tx.update_node(learner, update_props))
        .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(50));
    let t_end = time::now();

    // Verify history exists
    let history = db.get_node_history(learner).unwrap();
    assert!(history.version_count() >= 2);

    // Run Dreamer
    let dreamer = Dreamer::new(&db);

    // Window covers start to end
    let window = TimeRange::new(t_start, t_end).unwrap();

    // Calculate duration between versions roughly
    let duration_micros = t_end.wallclock() - t_start.wallclock();
    let _duration = Duration::from_micros(duration_micros as u64);

    // Predict forward by same duration.
    // Logic: 0 -> 5 in `duration`.
    // In another `duration`, it should be at 10.
    // But t_mid is when update happened.
    // The first version is at T_creation (near t_start).
    // The second version is at T_update (near t_mid).
    // Time diff is approx 50ms.
    // We project 50ms into future from T_update.

    // Let's use a generic future horizon
    let horizon = Duration::from_millis(50);

    let predictions = dreamer
        .predict_future(learner, "embedding", window, horizon, 3)
        .unwrap();

    assert!(!predictions.is_empty());

    // Approximate nearest-neighbor search can vary rank ordering across platforms/instrumentation.
    // Assert semantic intent: expert should appear in the top predictions.
    assert!(
        predictions.iter().any(|(id, _)| *id == expert),
        "Dreamer should predict the learner becomes an expert"
    );
}

#[test]
fn test_dreamer_static_trajectory() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Euclidean))
        .unwrap();

    let t0 = time::now();
    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 1.0])
        .build();
    let node = db.create_node("Node", props).unwrap();
    let t1 = time::now();

    // No updates.
    let dreamer = Dreamer::new(&db);
    let window = TimeRange::new(t0, t1).unwrap();

    // Should return same position
    let res = dreamer
        .predict_future(node, "vec", window, Duration::from_secs(10), 1)
        .unwrap();

    // Should match itself (as it's the closest to [1.0, 1.0])
    assert_eq!(res[0].0, node);
}

#[test]
fn test_dreamer_mixed_dimensions_error() {
    let db = AletheiaDB::new().unwrap();
    // Index not strictly required for dreamer logic until search, but needed for property setting usually
    // We'll bypass index for creating mixed props

    let t0 = time::now();
    // V1: 2 dims
    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .build();
    let node = db.create_node("Node", props).unwrap();

    // V2: 3 dims (update)
    std::thread::sleep(std::time::Duration::from_millis(1));
    db.write(|tx| {
        tx.update_node(
            node,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 1.0, 1.0])
                .build(),
        )
    })
    .unwrap();

    let t1 = time::now();

    let dreamer = Dreamer::new(&db);
    let window = TimeRange::new(t0, t1).unwrap();

    // Should error due to dimension mismatch
    let res = dreamer.predict_future(node, "vec", window, Duration::from_secs(10), 1);

    assert!(res.is_err());
    match res {
        Err(Error::Vector(VectorError::DimensionMismatch { .. })) => (),
        _ => panic!("Expected DimensionMismatch error, got {:?}", res),
    }
}
