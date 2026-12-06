use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;

#[test]
fn test_ripple_exact_match_zero_lag() {
    let db = AletheiaDB::new().unwrap();
    let t0 = time::now();
    let bin_size = 1_000; // 1ms

    // Create Source
    let props_a = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .build();
    let a = db.create_node("Source", props_a).unwrap();

    // Create Target
    let props_b = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0, 0.0])
        .build();
    let b = db.create_node("Target", props_b).unwrap();

    // Update both at T+10ms
    std::thread::sleep(std::time::Duration::from_millis(10)); // Ensure distinct time from creation
    let _t1 = time::now(); // Approx creation time? No, now is T1.

    // Actually, creating history with precise timestamps is hard with `create_node`.
    // We'll use `update_node_with_valid_time` if available, or just sleep.
    // Sleeping is flaky.
    // Let's use `update_node` and rely on system clock, but with small sleeps.

    // Update A and B in the same transaction to ensure identical timestamps
    db.write(|tx| {
        tx.update_node(
            a,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )?;
        tx.update_node(
            b,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[1.0, 0.0])
                .build(),
        )
    })
    .unwrap();

    let t_end = time::now();
    let detector = RippleDetector::new(&db);
    let config = RippleConfig {
        window: TimeRange::new(t0, t_end).unwrap(),
        bin_size_us: bin_size, // 1s bins might be too large if updates are instant
        // Let's make bins small
        max_lag_bins: 5,
        min_correlation: 0.9,
    };

    // If updates happened in same bin, lag is 0.
    // Correlation should be 1.0 (both spiked).
    // Wait, if flux is [0, 0, 1, 0...] for both.
    // Correlation is 1.0.

    let ripple = detector
        .detect_causality(a, b, &config, "vec")
        .unwrap()
        .unwrap();

    assert_eq!(ripple.lag_bins, 0);
    assert!(ripple.correlation > 0.9);
}

#[test]
fn test_ripple_lagged() {
    // We need to simulate lag.
    // Since we can't easily force timestamps in the public API without `update_node_with_valid_time`
    // (which is available on `WriteTransaction` but maybe not exposed conveniently in `AletheiaDB` wrapper?
    // Let's check `AletheiaDB::write_transaction`.

    let db = AletheiaDB::new().unwrap();
    let t_base = time::now().wallclock();
    let bin = 1_000_000; // 1s

    let props = PropertyMapBuilder::new()
        .insert_vector("vec", &[0.0])
        .build();

    // Helper to update at specific offset
    let update_at = |id: NodeId, offset_us: i64, val: f32| {
        let ts = crate::core::temporal::Timestamp::new(t_base + offset_us, 0).unwrap();
        let mut tx = db.write_transaction().unwrap();
        tx.update_node_with_valid_time(
            id,
            PropertyMapBuilder::new()
                .insert_vector("vec", &[val])
                .build(),
            Some(ts),
        )
        .unwrap();
        tx.commit().unwrap();
    };

    // Create nodes
    let a = db.create_node("S", props.clone()).unwrap();
    let b = db.create_node("T", props.clone()).unwrap();

    // Pattern: Spike at T=2s for A, T=5s for B (Lag 3s)
    update_at(a, 2 * bin, 1.0); // Flux 1.0 at bin 2
    update_at(a, 3 * bin, 1.0); // Flux 0.0 at bin 3

    update_at(b, 5 * bin, 1.0); // Flux 1.0 at bin 5 (Lag 3)
    update_at(b, 6 * bin, 1.0); // Flux 0.0

    let detector = RippleDetector::new(&db);
    let config = RippleConfig {
        window: TimeRange::new((t_base).into(), (t_base + 10 * bin).into()).unwrap(),
        bin_size_us: bin,
        max_lag_bins: 5,
        min_correlation: 0.8,
    };

    // Flux A: [0, 0, 1, 0, 0, 0, 0...]
    // Flux B: [0, 0, 0, 0, 0, 1, 0...]
    // Lag should be 5 - 2 = 3.

    let ripple = detector.detect_causality(a, b, &config, "vec").unwrap();

    assert!(ripple.is_some(), "Should detect ripple");
    let r = ripple.unwrap();
    assert_eq!(r.lag_bins, 3);
    assert!(r.correlation > 0.9);
}
