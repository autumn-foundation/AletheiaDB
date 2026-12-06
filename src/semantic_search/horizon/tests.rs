use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_horizon_mapping() {
    let db = AletheiaDB::new().unwrap();

    let mut a = NodeId::new(0).unwrap();
    let mut b = NodeId::new(0).unwrap();
    let mut c = NodeId::new(0).unwrap();
    let mut d = NodeId::new(0).unwrap();
    let mut e = NodeId::new(0).unwrap();

    db.write(|tx| {
        // A (seed): Core Concept
        a = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[1.0, 0.0, 0.0])
                    .build(),
            )
            .unwrap();

        // B: Very similar to A (cosine sim = 0.9)
        // dot product = 0.9, norm = 1.0 * 1.0
        // x * 1.0 = 0.9 => x = 0.9
        // y^2 + z^2 = 1 - 0.9^2 = 1 - 0.81 = 0.19
        // let y = sqrt(0.19) ~ 0.4358
        b = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[0.9, 0.435889, 0.0])
                    .build(),
            )
            .unwrap();

        // C: Somewhat similar to A (cosine sim = 0.6)
        // dot product = 0.6 => x = 0.6
        // y = sqrt(1 - 0.36) = 0.8
        c = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[0.6, 0.8, 0.0])
                    .build(),
            )
            .unwrap();

        // D: Different from A (cosine sim = 0.2)
        // x = 0.2
        // y = sqrt(1 - 0.04) = 0.9797
        d = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[0.2, 0.979795, 0.0])
                    .build(),
            )
            .unwrap();

        // E: Completely different (cosine sim = 0.0)
        e = tx
            .create_node(
                "Concept",
                PropertyMapBuilder::new()
                    .insert_vector("vec", &[0.0, 1.0, 0.0])
                    .build(),
            )
            .unwrap();

        // Graph structure: A -> B -> C -> D -> E
        tx.create_edge(a, b, "LINK", Default::default()).unwrap();
        tx.create_edge(b, c, "LINK", Default::default()).unwrap();
        tx.create_edge(c, d, "LINK", Default::default()).unwrap();
        tx.create_edge(d, e, "LINK", Default::default()).unwrap();

        Ok::<(), Error>(())
    })
    .unwrap();

    let engine = HorizonEngine::new(&db);

    // Threshold = 0.5.
    // A=1.0, B=0.9, C=0.6 are inside.
    // D=0.2 is the boundary (horizon). E is never reached because traversal stops at D.
    let result = engine.map_horizon(a, "vec", 0.5, 10).unwrap();

    assert!(result.interior.contains(&a));
    assert!(result.interior.contains(&b));
    assert!(result.interior.contains(&c));
    assert!(!result.interior.contains(&d));
    assert!(!result.interior.contains(&e));

    assert!(result.horizon.contains(&d));
    assert!(!result.horizon.contains(&e)); // Not reached

    // Threshold = 0.8
    // A=1.0, B=0.9 are inside.
    // C=0.6 is the boundary. D and E are not reached.
    let result2 = engine.map_horizon(a, "vec", 0.8, 10).unwrap();
    assert!(result2.interior.contains(&a));
    assert!(result2.interior.contains(&b));
    assert!(result2.horizon.contains(&c));
    assert!(!result2.horizon.contains(&d));
}
