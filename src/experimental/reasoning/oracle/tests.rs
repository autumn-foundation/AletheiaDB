use super::*;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_oracle_ppr_sink() {
    let db = AletheiaDB::new().unwrap();
    let props = PropertyMapBuilder::new().build();

    // A -> B (Sink)
    let a = db.create_node("Node", props.clone()).unwrap();
    let b = db.create_node("Node", props.clone()).unwrap();
    db.create_edge(a, b, "NEXT", props.clone()).unwrap();

    let oracle = Oracle::new(&db);

    // Run PPR from A
    // Alpha = 0.5 (50% chance to stop at each step)
    // Expected: A is visited (start), then 50% chance to visit B.
    // Normalized: A should be higher than B because A is always visited at start.
    // Visits: A (N times), B (N * 0.5 times).
    // Total: 1.5 N.
    // P(A) = 1 / 1.5 = 0.66
    // P(B) = 0.5 / 1.5 = 0.33

    let ppr = oracle.personalized_page_rank(a, 0.5, 1000, 10).unwrap();

    let score_a = *ppr.get(&a).unwrap();
    let score_b = *ppr.get(&b).unwrap();

    assert!(
        score_a > score_b,
        "Start node should have higher probability in sink graph"
    );
    assert!(
        score_a > 0.6 && score_a < 0.75,
        "P(A) should be around 0.66 (got {})",
        score_a
    );
}

#[test]
fn test_oracle_reachability() {
    let db = AletheiaDB::new().unwrap();
    let props = PropertyMapBuilder::new().build();

    // A -> B -> C
    let a = db.create_node("Node", props.clone()).unwrap();
    let b = db.create_node("Node", props.clone()).unwrap();
    let c = db.create_node("Node", props.clone()).unwrap();

    db.create_edge(a, b, "NEXT", props.clone()).unwrap();
    db.create_edge(b, c, "NEXT", props.clone()).unwrap();

    let oracle = Oracle::new(&db);

    // Reach C from A in 2 steps
    // Deterministic path, so probability should be 1.0 (approximated)
    let prob = oracle.reachability_probability(a, c, 5, 100).unwrap();
    assert!(prob > 0.95, "Should reach C with high probability");

    // Reach C from A in 1 step (Impossible)
    let prob_short = oracle.reachability_probability(a, c, 1, 100).unwrap();
    assert!(prob_short < 0.01, "Should not reach C in 1 step");
}

#[test]
fn test_oracle_cycle() {
    let db = AletheiaDB::new().unwrap();
    let props = PropertyMapBuilder::new().build();

    // A <-> B
    let a = db.create_node("Node", props.clone()).unwrap();
    let b = db.create_node("Node", props.clone()).unwrap();

    db.create_edge(a, b, "NEXT", props.clone()).unwrap();
    db.create_edge(b, a, "NEXT", props.clone()).unwrap();

    let oracle = Oracle::new(&db);

    // PPR from A with low alpha (long walks)
    // Should converge to 0.5 / 0.5 distribution
    let ppr = oracle.personalized_page_rank(a, 0.1, 2000, 100).unwrap();

    let score_a = *ppr.get(&a).unwrap();
    let score_b = *ppr.get(&b).unwrap();

    assert!(
        (score_a - score_b).abs() < 0.1,
        "Scores should be roughly equal in symmetric cycle (A: {}, B: {})",
        score_a,
        score_b
    );
}
