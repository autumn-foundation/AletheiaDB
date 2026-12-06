use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::{DistanceMetric, HnswConfig};

#[test]
fn test_thermos_basic_movement() {
    let db = AletheiaDB::new().unwrap();
    // Enable vector index for the property (optional for Thermos but good practice)
    let config = HnswConfig::new(2, DistanceMetric::Euclidean);
    db.enable_vector_index("vec", config).unwrap();

    let t0 = time::now();
    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .build();
    let node = db.create_node("Point", props).unwrap();

    // 1. Move to [3, 0] (Dist 3)
    // Sleep to ensure measurable time duration
    std::thread::sleep(std::time::Duration::from_millis(10));
    db.write(|tx| {
        tx.update_node(
            node,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[3.0, 0.0])
                .build(),
        )
    })
    .unwrap();

    // 2. Move to [3, 4] (Dist 4)
    std::thread::sleep(std::time::Duration::from_millis(10));
    db.write(|tx| {
        tx.update_node(
            node,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[3.0, 4.0])
                .build(),
        )
    })
    .unwrap();

    let t_end = time::now();

    let thermos = Thermos::new(&db);
    let window = TimeRange::new(t0, t_end).unwrap();

    let reading = thermos.measure_node(node, window, "vec").unwrap();

    // Path: (0,0) -> (3,0) [dist 3] -> (3,4) [dist 4]
    // Total distance = 7.0
    assert!(
        (reading.volatility - 7.0).abs() < 1e-5,
        "Volatility should be 7.0, got {}",
        reading.volatility
    );

    assert!(reading.temperature > 0.0);
    assert_eq!(reading.updates, 3);
}

#[test]
fn test_thermos_static_node() {
    let db = AletheiaDB::new().unwrap();
    let t0 = time::now();
    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[1.0, 1.0])
        .build();
    let node = db.create_node("Point", props).unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));
    let t_end = time::now();

    let thermos = Thermos::new(&db);
    let window = TimeRange::new(t0, t_end).unwrap();

    let reading = thermos.measure_node(node, window, "vec").unwrap();

    assert_eq!(reading.volatility, 0.0);
    assert_eq!(reading.temperature, 0.0);
    assert_eq!(reading.updates, 1); // Only initial creation
}

#[test]
fn test_thermos_no_vector_property() {
    let db = AletheiaDB::new().unwrap();
    let t0 = time::now();
    let props = PropertyMapBuilder::new().insert("name", "Bob").build();
    let node = db.create_node("Person", props).unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));
    let t_end = time::now();

    let thermos = Thermos::new(&db);
    let window = TimeRange::new(t0, t_end).unwrap();

    // Property "embedding" doesn't exist
    let reading = thermos.measure_node(node, window, "embedding").unwrap();

    assert_eq!(reading.volatility, 0.0);
    assert_eq!(reading.updates, 0);
}
