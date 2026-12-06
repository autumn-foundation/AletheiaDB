use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_omen_head_on_collision() {
    let db = AletheiaDB::new().unwrap();
    // Enable index
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Euclidean))
        .unwrap();

    // Node A: Starts at [0, 0], moving Right (+X)
    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .build();
    let a = db.create_node("A", props_a).unwrap();

    // Node B: Starts at [10, 0], moving Left (-X)
    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[10.0, 0.0])
        .build();
    let b = db.create_node("B", props_b).unwrap();

    // Wait to establish initial state time
    std::thread::sleep(Duration::from_millis(10));
    let t_start = time::now();

    // Wait 100ms
    std::thread::sleep(Duration::from_millis(100));

    // Update A to [1, 0] (Vel = 1 unit/100ms = 10 units/s)
    db.write(|tx| {
        tx.update_node(
            a,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
    })
    .unwrap();

    // Update B to [9, 0] (Vel = -1 unit/100ms = -10 units/s)
    db.write(|tx| {
        tx.update_node(
            b,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[9.0, 0.0])
                .build(),
        )
    })
    .unwrap();

    let t_end = time::now();

    let omen = Omen::new(&db);
    let window = TimeRange::new(t_start, t_end).unwrap();

    // At T_end:
    // Pos A = [1, 0]
    // Pos B = [9, 0]
    // Vel A = +X
    // Vel B = -X
    // Rel Pos (B-A) = [8, 0]
    // Rel Vel (B-A) = (-X) - (+X) = -2X
    // They are closing distance.
    // Distance is 8. Closing speed is 2X (relative).
    // Time to impact = 8 / relative_speed.
    // Wait, velocity magnitude depends on exact duration.
    // Let Omen calculate it.

    let encounter = omen
        .predict_encounter(a, b, window, "vec")
        .unwrap()
        .unwrap();

    println!("Encounter: {:?}", encounter);

    assert!(!encounter.is_past, "Collision should be in future");
    assert!(
        encounter.predicted_distance < 0.01,
        "Should be a direct hit"
    );
    // Time should be positive
    assert!(encounter.time_to_encounter.as_secs_f32() > 0.0);
}

#[test]
fn test_omen_diverging() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Euclidean))
        .unwrap();

    // Start together at [0,0]
    let pa = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .build();
    let a = db.create_node("A", pa.clone()).unwrap();
    let b = db.create_node("B", pa.clone()).unwrap();

    std::thread::sleep(Duration::from_millis(10));
    let t_start = time::now();
    std::thread::sleep(Duration::from_millis(50));

    // Move apart
    // A -> [-1, 0]
    db.write(|tx| {
        tx.update_node(
            a,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[-1.0, 0.0])
                .build(),
        )
    })
    .unwrap();

    // B -> [1, 0]
    db.write(|tx| {
        tx.update_node(
            b,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
    })
    .unwrap();

    let t_end = time::now();
    let omen = Omen::new(&db);
    let window = TimeRange::new(t_start, t_end).unwrap();

    // At T_end, they are at [-1,0] and [1,0]. Moving apart.
    // Closest approach was in the past (at start).

    let encounter = omen
        .predict_encounter(a, b, window, "vec")
        .unwrap()
        .unwrap();

    assert!(encounter.is_past, "Encounter should be in the past");
    // Closest distance should be ~0 (when they were together)
    assert!(encounter.predicted_distance < 0.1);
}

#[test]
fn test_omen_static_target() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Euclidean))
        .unwrap();

    // Static Target T at [10, 0]
    let props_t = PropertyMapBuilder::new()
        .insert_vector("vec", &[10.0, 0.0])
        .build();
    let target = db.create_node("Target", props_t).unwrap();

    // Mover M at [0, 0]
    let props_m = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .build();
    let mover = db.create_node("Mover", props_m).unwrap();

    std::thread::sleep(Duration::from_millis(10));
    let t_start = time::now();
    std::thread::sleep(Duration::from_millis(50));

    // Mover -> [1, 0] (Towards target)
    db.write(|tx| {
        tx.update_node(
            mover,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
    })
    .unwrap();

    let t_end = time::now();
    let omen = Omen::new(&db);
    let window = TimeRange::new(t_start, t_end).unwrap();

    let encounter = omen
        .predict_encounter(mover, target, window, "vec")
        .unwrap()
        .unwrap();

    assert!(!encounter.is_past);
    assert!(encounter.predicted_distance < 0.01);
}

#[test]
fn test_omen_parallel() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index("vec", HnswConfig::new(2, DistanceMetric::Euclidean))
        .unwrap();

    // A: [0, 0] -> [1, 0]
    let a = db
        .create_node(
            "A",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 0.0])
                .build(),
        )
        .unwrap();
    // B: [0, 1] -> [1, 1] (Parallel, distance 1.0 constant)
    let b = db
        .create_node(
            "B",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 1.0])
                .build(),
        )
        .unwrap();

    std::thread::sleep(Duration::from_millis(10));
    let t_start = time::now();
    std::thread::sleep(Duration::from_millis(50));

    db.write(|tx| {
        tx.update_node(
            a,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
    })
    .unwrap();

    db.write(|tx| {
        tx.update_node(
            b,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 1.0])
                .build(),
        )
    })
    .unwrap();

    let t_end = time::now();
    let omen = Omen::new(&db);
    let window = TimeRange::new(t_start, t_end).unwrap();

    let encounter = omen
        .predict_encounter(a, b, window, "vec")
        .unwrap()
        .unwrap();

    // Relative velocity is 0.
    // Should report immediate encounter (t=0) with current distance.
    assert_eq!(encounter.time_to_encounter.as_secs(), 0);
    assert!((encounter.predicted_distance - 1.0).abs() < 0.01);
}
