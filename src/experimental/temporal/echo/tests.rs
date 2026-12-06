use super::*;
use crate::api::transaction::WriteOps;
use crate::core::hlc::HybridTimestamp;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::{Timestamp, time};

#[test]
fn test_temporal_fingerprint_similarity() {
    let fp1 = TemporalFingerprint {
        bins: vec![1.0, 0.0], // Unit vector
        resolution_us: 1000,
    };
    let fp2 = TemporalFingerprint {
        bins: vec![0.0, 1.0], // Orthogonal
        resolution_us: 1000,
    };
    let fp3 = TemporalFingerprint {
        bins: vec![
            std::f32::consts::FRAC_1_SQRT_2,
            std::f32::consts::FRAC_1_SQRT_2,
        ], // ~45 degrees
        resolution_us: 1000,
    };

    assert!(fp1.similarity(&fp1) > 0.99); // Identity
    assert!(fp1.similarity(&fp2) < 0.01); // Orthogonal
    assert!(fp1.similarity(&fp3) > 0.6 && fp1.similarity(&fp3) < 0.8); // 45 deg
}

#[test]
fn test_echo_chamber_integration() {
    let db = AletheiaDB::new().unwrap();

    // Define a "Now" for our test universe
    let now_wallclock = time::now().wallclock();
    // Window: Last 100 seconds
    let window = 100 * 1_000_000;

    // Create 3 nodes with specific histories

    // Node A (Target): Updates at T-80s, T-50s
    // Node B (Resonant): Updates at T-80s, T-50s (Identical pattern)
    // Node C (Noise): Updates at T-20s (Different pattern)

    let t_minus_80 = HybridTimestamp::new(now_wallclock - 80 * 1_000_000, 0).unwrap();
    let t_minus_50 = HybridTimestamp::new(now_wallclock - 50 * 1_000_000, 0).unwrap();
    let t_minus_20 = HybridTimestamp::new(now_wallclock - 20 * 1_000_000, 0).unwrap();

    let props = PropertyMapBuilder::new().insert("val", 0).build();

    // Helper to populate history
    let create_node_with_history = |timestamps: Vec<Timestamp>| -> NodeId {
        assert!(
            !timestamps.is_empty(),
            "history requires at least one timestamp"
        );

        // Create and commit the base version first.
        let id = {
            let mut tx = db.write_transaction().unwrap();
            let id = tx
                .create_node_with_valid_time("Node", props.clone(), Some(timestamps[0]))
                .unwrap();
            tx.commit().unwrap();
            id
        };

        // Apply subsequent versions as committed updates.
        for &ts in &timestamps[1..] {
            let mut tx = db.write_transaction().unwrap();
            tx.update_node_with_valid_time(id, props.clone(), Some(ts))
                .unwrap();
            tx.commit().unwrap();
        }

        id
    };

    let node_a = create_node_with_history(vec![t_minus_80, t_minus_50]);
    let node_b = create_node_with_history(vec![t_minus_80, t_minus_50]);
    let node_c = create_node_with_history(vec![t_minus_20]);

    // Configure Resonator: 100s window, 10 bins (10s per bin)
    let resonator = ActivityDensityResonator {
        window_size_us: window,
        num_bins: 10,
    };

    let chamber = EchoChamber::new(&db).with_resonator(resonator);

    // Find echoes for Node A among B and C
    let echoes = chamber.find_echoes(node_a, &[node_b, node_c]).unwrap();

    // Expectation:
    // Node B should be ~1.0 (Identical)
    // Node C should be ~0.0 (Different bins)

    assert_eq!(echoes.len(), 1, "Should only return non-zero similarity"); // C might be 0.0

    let (id, score) = echoes[0];
    assert_eq!(id, node_b);
    assert!(
        score > 0.9,
        "Node B should resonate strongly (score: {})",
        score
    );

    // Verify C is not in results or very low
    let c_score = echoes.iter().find(|(id, _)| *id == node_c);
    if let Some((_, score)) = c_score {
        assert!(
            *score < 0.1,
            "Node C should not resonate (score: {})",
            score
        );
    }
}
