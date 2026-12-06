use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_gravity_attraction() {
    let db = AletheiaDB::new().unwrap();

    // 1. Setup Center Node (The Sun) at [1.0, 0.0]
    let center_props = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 0.0])
        .build();
    let center = db.create_node("Sun", center_props).unwrap();

    // 2. Setup Neighbor (The Planet) at [0.0, 1.0] (Orthogonal, dist = 1.0)
    let neighbor_props = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 1.0])
        .build();
    let neighbor = db.create_node("Planet", neighbor_props).unwrap();

    // Connect them
    db.create_edge(
        center,
        neighbor,
        "ORBITS",
        PropertyMapBuilder::new().build(),
    )
    .unwrap();

    // Ensure start time is strictly after creation
    std::thread::sleep(std::time::Duration::from_millis(10));
    let t_start = time::now();

    // Wait a bit to establish duration
    std::thread::sleep(std::time::Duration::from_millis(50));

    // 3. Move Neighbor closer to [1.0, 0.0] -> [0.7, 0.7] (approx 45 deg)
    let update_props = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.707, 0.707])
        .build();

    db.write(|tx| tx.update_node(neighbor, update_props))
        .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(50));
    let t_end = time::now();

    // 4. Analyze Orbit
    let gravity = GravityWell::new(&db);
    let window = TimeRange::new(t_start, t_end).unwrap();

    let metrics = gravity.analyze_orbit(center, "vec", window).unwrap();

    assert_eq!(metrics.len(), 1);
    let m = &metrics[0];

    assert!(m.start_distance.is_some(), "Start distance is None");
    assert!(m.end_distance.is_some(), "End distance is None");

    // Start dist (orthogonal) ~= 1.0
    // End dist (45 deg) ~= 1.0 - 0.707 = 0.293
    assert!(
        m.start_distance.unwrap() > 0.9,
        "Start distance should be high"
    );
    assert!(
        m.end_distance.unwrap() < 0.4,
        "End distance should be lower"
    );

    // Velocity should be negative (attraction)
    assert!(
        m.velocity.unwrap() < 0.0,
        "Velocity should be negative (attraction)"
    );
}

#[test]
fn test_gravity_simulator() {
    let db = AletheiaDB::new().unwrap();

    // Center: [1.0, 0.0]
    let center = db
        .create_node(
            "Sun",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
        .unwrap();

    // Neighbor: [0.0, 1.0] (Orthogonal)
    let neighbor = db
        .create_node(
            "Planet",
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 1.0])
                .build(),
        )
        .unwrap();

    // Connect
    db.create_edge(
        center,
        neighbor,
        "ORBITS",
        PropertyMapBuilder::new().build(),
    )
    .unwrap();

    let sim = GravitySimulator::new(&db);

    // Simulate
    // Mass = 10.0, Step = 0.1
    // Force will be significant.
    // Diff = [1, -1]
    // Dist = sqrt(2) = 1.414
    // Force = 10 / (2 + 0.1) = 4.76
    // Scale = 4.76 * 0.1 / 1.414 = 0.33
    // NewVec = [0, 1] + [1, -1] * 0.33 = [0.33, 0.67]
    // Normalize([0.33, 0.67]) -> [0.44, 0.89] approx
    // It moved towards [1, 0] (x increased from 0)

    let updates = sim.simulate_pull(center, "vec", 10.0, 0.1).unwrap();

    assert_eq!(updates.len(), 1);
    let (id, new_vec) = &updates[0];
    assert_eq!(*id, neighbor);

    // Check X component increased (moved towards 1.0)
    assert!(
        new_vec[0] > 0.1,
        "X component should increase (got {})",
        new_vec[0]
    );
    // Check Y component decreased (moved away from 1.0)
    assert!(
        new_vec[1] < 0.95,
        "Y component should decrease (got {})",
        new_vec[1]
    );

    // Verify normalization
    let mag = new_vec.iter().map(|x| x * x).sum::<f32>().sqrt();
    assert!((mag - 1.0).abs() < 1e-5, "Vector should be normalized");
}
