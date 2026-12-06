use super::*;

fn metrics(temporal: f64) -> RunMetrics {
    RunMetrics {
        precision_at_k: 1.0,
        recall_at_k: 1.0,
        grounding_precision: 1.0,
        temporal_accuracy: temporal,
        citation_validity: 1.0,
        num_questions: 4,
        num_temporal_questions: 4,
    }
}

#[test]
fn deltas_computed() {
    let d = MetricDeltas::compute(&metrics(1.0), &metrics(0.25));
    assert!((d.temporal_accuracy - 0.75).abs() < 1e-12);
}

#[test]
fn gate_passes_when_delta_meets_threshold() {
    let gates = Gates {
        min_temporal_accuracy_delta: Some(0.25),
        ..Default::default()
    };
    let deltas = MetricDeltas::compute(&metrics(1.0), &metrics(0.0));
    let results = evaluate_gates(&gates, &metrics(1.0), &deltas);
    assert_eq!(results.len(), 1);
    assert!(results[0].passed);
}

#[test]
fn gate_fails_when_delta_below_threshold() {
    let gates = Gates {
        min_temporal_accuracy_delta: Some(0.25),
        ..Default::default()
    };
    // full 0.3, baseline 0.2 → delta 0.1 < 0.25.
    let deltas = MetricDeltas::compute(&metrics(0.3), &metrics(0.2));
    let results = evaluate_gates(&gates, &metrics(0.3), &deltas);
    assert!(!results[0].passed);
}
