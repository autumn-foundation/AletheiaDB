use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_tremor_shift_detection() {
    let db = AletheiaDB::new().unwrap();

    // Ensure some initial time passes so tx time is distinctly after db creation
    std::thread::sleep(std::time::Duration::from_millis(10));

    // Time A: Nodes are clustered around [0, 0]
    let mut n1 = crate::core::id::NodeId::new(0).unwrap();
    let mut n2 = crate::core::id::NodeId::new(0).unwrap();

    db.write(|tx| {
        n1 = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[-0.1, 0.0])
                    .build(),
            )
            .unwrap();

        n2 = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[0.1, 0.0])
                    .build(),
            )
            .unwrap();
        Ok::<(), Error>(())
    })
    .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));
    let time_a = crate::core::temporal::time::now();
    std::thread::sleep(std::time::Duration::from_millis(50));

    // Time B: Nodes drift significantly to [10, 10]
    db.write(|tx| {
        tx.update_node(
            n1,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[9.9, 10.0])
                .build(),
        )
        .unwrap();

        tx.update_node(
            n2,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[10.1, 10.0])
                .build(),
        )
        .unwrap();
        Ok::<(), Error>(())
    })
    .unwrap();

    let time_b = crate::core::temporal::time::now();

    let engine = TremorEngine::new(&db);
    let score = engine.detect_shift(time_a, time_b, "vec").unwrap();

    // Centroid A should be near [0, 0]
    assert!((score.centroid_a[0] - 0.0).abs() < 0.1);
    assert!((score.centroid_a[1] - 0.0).abs() < 0.1);

    // Centroid B should be near [10, 10]
    assert!((score.centroid_b[0] - 10.0).abs() < 0.1);
    assert!((score.centroid_b[1] - 10.0).abs() < 0.1);

    // Magnitude should be sqrt(10^2 + 10^2) = ~14.14
    assert!((score.shift_magnitude - 14.14).abs() < 0.1);

    assert_eq!(score.nodes_analyzed_a, 2);
    assert_eq!(score.nodes_analyzed_b, 2);
}

#[test]
fn test_tremor_no_shift() {
    let db = AletheiaDB::new().unwrap();

    // Ensure some initial time passes so tx time is distinctly after db creation
    std::thread::sleep(std::time::Duration::from_millis(10));

    // Time A: Nodes are clustered around [5, 5]
    let mut n1 = crate::core::id::NodeId::new(0).unwrap();

    db.write(|tx| {
        n1 = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[5.0, 5.0])
                    .build(),
            )
            .unwrap();
        Ok::<(), Error>(())
    })
    .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));
    let time_a = crate::core::temporal::time::now();
    std::thread::sleep(std::time::Duration::from_millis(50));

    // Time B: Node stays at [5, 5] (we update a non-vector property to create a version)
    db.write(|tx| {
        tx.update_node(
            n1,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[5.0, 5.0])
                .insert("status", "unchanged")
                .build(),
        )
        .unwrap();
        Ok::<(), Error>(())
    })
    .unwrap();

    let time_b = crate::core::temporal::time::now();

    let engine = TremorEngine::new(&db);
    let score = engine.detect_shift(time_a, time_b, "vec").unwrap();

    // Magnitude should be 0
    assert!(score.shift_magnitude < 0.01);
}
