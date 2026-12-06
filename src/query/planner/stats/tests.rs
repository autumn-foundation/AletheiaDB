use super::*;

#[test]
fn test_statistics_defaults() {
    let stats = Statistics::new();

    assert!(!stats.is_initialized());
    assert_eq!(stats.node_count(), 0);
    assert_eq!(stats.edge_count(), 0);
    assert_eq!(stats.vector_count(), 0);

    // Should return default estimates
    assert!(stats.average_out_degree() > 0.0);
    assert!(stats.average_delta_chain_length() > 0.0);
}

#[test]
fn test_statistics_refresh() {
    let stats = Statistics::new();

    let labels: Vec<(InternedString, usize)> = vec![];
    stats.refresh(100, 500, 50, labels, 4.5);

    assert!(stats.is_initialized());
    assert_eq!(stats.node_count(), 100);
    assert_eq!(stats.edge_count(), 500);
    assert_eq!(stats.vector_count(), 50);
    assert!((stats.average_out_degree() - 5.0).abs() < 0.01);
    assert!((stats.average_delta_chain_length() - 4.5).abs() < 0.01);
}

#[test]
fn test_selectivity_estimation() {
    let stats = Statistics::new();

    // Default selectivity
    let sel = stats.estimate_selectivity("name", "Alice");
    assert!((sel - 0.1).abs() < 0.01);

    // Update with distinct count
    stats.update_property_stats("name", 100);
    let sel = stats.estimate_selectivity("name", "Alice");
    assert!((sel - 0.01).abs() < 0.001);
}

#[test]
fn test_invalidation() {
    let stats = Statistics::new();

    let labels: Vec<(InternedString, usize)> = vec![];
    stats.refresh(100, 500, 50, labels, 4.5);
    assert!(stats.is_initialized());

    stats.invalidate();
    assert!(!stats.is_initialized());
}

#[test]
fn test_atomic_f64() {
    let af = AtomicF64::new(1.23);
    assert!((af.load(Ordering::Relaxed) - 1.23).abs() < 0.001);

    af.store(4.56, Ordering::Relaxed);
    assert!((af.load(Ordering::Relaxed) - 4.56).abs() < 0.001);
}
