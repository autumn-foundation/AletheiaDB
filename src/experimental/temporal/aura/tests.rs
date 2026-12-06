use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_aura_stable() {
    let db = AletheiaDB::new().unwrap();

    // Give some initial buffer time so tx time clearly separated from epoch 0
    std::thread::sleep(std::time::Duration::from_millis(10));

    let mut n1 = crate::core::id::NodeId::new(0).unwrap();

    // State 1: A stable node staying near [1.0, 0.0]
    db.write(|tx| {
        n1 = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[1.0, 0.0])
                    .build(),
            )
            .unwrap();
        Ok::<(), crate::core::error::Error>(())
    })
    .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(20));

    // State 2: Still near [1.0, 0.0]
    db.write(|tx| {
        tx.update_node(
            n1,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.99, 0.01])
                .build(),
        )
        .unwrap();
        Ok::<(), crate::core::error::Error>(())
    })
    .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(20));

    let engine = AuraEngine::new(&db);
    // Half-life doesn't matter much here since states are very similar
    let result = engine.calculate_aura(n1, "vec", 1_000_000).unwrap();

    // It should have a vector
    assert!(result.aura_vector.is_some());

    // Divergence should be very low since the current state matches the historical aura
    assert!(result.divergence_score < 0.05);
}

#[test]
fn test_aura_dimension_mismatch() {
    let db = AletheiaDB::new().unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));

    let mut n1 = crate::core::id::NodeId::new(0).unwrap();

    // State 1: Established Aura at [1.0, 0.0]
    db.write(|tx| {
        n1 = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[1.0, 0.0])
                    .build(),
            )
            .unwrap();
        Ok::<(), crate::core::error::Error>(())
    })
    .unwrap();

    std::thread::sleep(std::time::Duration::from_millis(100));

    // State 2: Sudden shift to a different dimension
    db.write(|tx| {
        tx.update_node(
            n1,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 1.0, 0.5])
                .build(),
        )
        .unwrap();
        Ok::<(), crate::core::error::Error>(())
    })
    .unwrap();

    let engine = AuraEngine::new(&db);

    let result = engine.calculate_aura(n1, "vec", 1_000_000).unwrap();

    assert_eq!(
        result.divergence_score, 1.0,
        "Expected a total divergence of 1.0 on dimension mismatch"
    );
}

#[test]
fn test_aura_divergent() {
    let db = AletheiaDB::new().unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));

    let mut n1 = crate::core::id::NodeId::new(0).unwrap();

    // State 1: Established Aura at [1.0, 0.0]
    db.write(|tx| {
        n1 = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[1.0, 0.0])
                    .build(),
            )
            .unwrap();
        Ok::<(), crate::core::error::Error>(())
    })
    .unwrap();

    // Let some time pass so the first state gets decent weight
    std::thread::sleep(std::time::Duration::from_millis(100));

    // State 2: Sudden shift to [0.0, 1.0]
    db.write(|tx| {
        tx.update_node(
            n1,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[0.0, 1.0])
                .build(),
        )
        .unwrap();
        Ok::<(), crate::core::error::Error>(())
    })
    .unwrap();

    let engine = AuraEngine::new(&db);

    // Use a long half life so the historical [1.0, 0.0] state still exerts heavy influence
    let result = engine.calculate_aura(n1, "vec", 1_000_000).unwrap();

    // The Aura vector should be somewhere between [1.0, 0.0] and [0.0, 1.0].
    // But the *current* vector is purely [0.0, 1.0].
    // This means there should be significant divergence!
    assert!(
        result.divergence_score > 0.1,
        "Expected significant divergence, got {}",
        result.divergence_score
    );
}
