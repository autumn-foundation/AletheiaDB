use super::*;
use crate::core::NodeId;
use std::sync::Arc;

fn test_stats() -> Statistics {
    Statistics::default()
}

#[test]
fn test_cost_arithmetic() {
    let a = Cost {
        cpu: 1.0,
        io: 2.0,
        memory: 100,
        network: 0.0,
    };
    let b = Cost {
        cpu: 0.5,
        io: 1.0,
        memory: 50,
        network: 0.0,
    };

    let sum = a.add(&b);
    assert_eq!(sum.cpu, 1.5);
    assert_eq!(sum.io, 3.0);
    assert_eq!(sum.memory, 150);

    let scaled = a.scale(2.0);
    assert_eq!(scaled.cpu, 2.0);
    assert_eq!(scaled.io, 4.0);
    assert_eq!(scaled.memory, 200);
}

#[test]
fn test_cost_total() {
    let cost = Cost {
        cpu: 10.0,
        io: 5.0,
        memory: 1000,
        network: 0.0,
    };
    let weights = CostWeights::default();

    let total = cost.total(&weights);
    // cpu * 1.0 + io * 10.0 + memory * 0.001 + network * 100.0
    // = 10.0 + 50.0 + 1.0 + 0.0 = 61.0
    assert!((total - 61.0).abs() < 0.01);
}

#[test]
fn test_node_lookup_cost() {
    let model = CostModel::default();
    let stats = test_stats();

    let op = PhysicalOp::NodeLookup {
        node_ids: vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()],
    };

    let cost = model.estimate(&op, &stats);
    assert!(cost.cpu > 0.0);
    assert_eq!(cost.io, 0.0); // In-memory
}

#[test]
fn test_hnsw_search_cost() {
    let model = CostModel::default();
    let stats = test_stats();

    let op = PhysicalOp::HnswSearch {
        embedding: Arc::from([0.1f32; 4].as_slice()),
        k: 10,
        label_filter: None,
        property_key: None,
    };

    let cost = model.estimate(&op, &stats);
    assert!(cost.cpu > 0.0);
}

#[test]
fn test_traversal_cost() {
    let model = CostModel::default();
    let stats = test_stats();

    let op = PhysicalOp::IndexedTraversal {
        input: Box::new(PhysicalOp::NodeLookup {
            node_ids: vec![NodeId::new(1).unwrap()],
        }),
        direction: crate::query::ir::Direction::Outgoing,
        labels: vec![],
        min_depth: 2,
        depth: 2,
        temporal_context: None,
    };

    let cost = model.estimate(&op, &stats);
    assert!(cost.cpu > 0.0);
}

/// Regression: a large declared traversal depth (caller-controlled query text,
/// e.g. `MATCH (a)-[:R*1..1000000]->(b)`) makes `average_out_degree.powi(depth)`
/// overflow to `+inf`. The cost model must clamp the estimate rather than let
/// `inf as usize == usize::MAX` reach `usize::MAX * size_of::<u64>()`, which
/// panics under overflow-checks. Estimating (and estimating a Sort over it,
/// the second overflow site) must not panic, and the memory estimate must stay
/// bounded.
#[test]
fn traversal_cost_does_not_overflow_at_extreme_depth() {
    let model = CostModel::default();
    let stats = test_stats();

    let traversal = PhysicalOp::IndexedTraversal {
        input: Box::new(PhysicalOp::NodeLookup {
            node_ids: vec![NodeId::new(1).unwrap()],
        }),
        direction: crate::query::ir::Direction::Outgoing,
        labels: vec![],
        min_depth: 1,
        depth: 1_000_000,
        temporal_context: None,
    };

    // The fan-out estimate is clamped, not saturated to usize::MAX.
    let card = model.estimate_cardinality(&traversal, &stats);
    assert!(
        card <= MAX_CARDINALITY_ESTIMATE,
        "cardinality not clamped: {card}"
    );

    // Estimating the traversal, and a Sort reading its clamped cardinality,
    // must not panic and must stay finite/bounded.
    let traversal_cost = model.estimate(&traversal, &stats);
    assert!(traversal_cost.memory < usize::MAX);

    let sorted = PhysicalOp::Sort {
        input: Box::new(traversal),
        keys: vec![],
    };
    let sort_cost = model.estimate(&sorted, &stats);
    assert!(sort_cost.memory < usize::MAX);
}

/// The clamp maps non-finite and out-of-range inputs into `[0, cap]`.
#[test]
fn clamp_cardinality_is_bounded_and_total() {
    assert_eq!(clamp_cardinality(f64::NAN), 0);
    assert_eq!(clamp_cardinality(-1.0), 0);
    assert_eq!(clamp_cardinality(0.0), 0);
    assert_eq!(clamp_cardinality(f64::INFINITY), MAX_CARDINALITY_ESTIMATE);
    assert_eq!(clamp_cardinality(42.9), 42);
    assert_eq!(
        clamp_cardinality((MAX_CARDINALITY_ESTIMATE as f64) * 2.0),
        MAX_CARDINALITY_ESTIMATE
    );
}

// ── Mutation-kill tests ───────────────────────────────────────────────────────
// cargo-mutants flagged the `*` operators in the cardinality estimates and the
// per-row memory terms (and the bodies of `estimate_sort` /
// `estimate_vector_rerank`) as surviving mutants. These pin exact values so a
// swap of `*` for `+`/`/`, or a stubbed `Default::default()` body, is caught.

#[test]
fn indexed_traversal_cardinality_multiplies_fanout() {
    // input_card = 3 (NodeLookup), avg_out_degree default = 10, depth = 1 →
    // clamp(3 * 10^1) = 30. `+` would give clamp(13) = 13, `/` clamp(0.3) = 0.
    let model = CostModel::default();
    let stats = test_stats();
    let op = PhysicalOp::IndexedTraversal {
        input: Box::new(PhysicalOp::NodeLookup {
            node_ids: vec![
                NodeId::new(1).unwrap(),
                NodeId::new(2).unwrap(),
                NodeId::new(3).unwrap(),
            ],
        }),
        direction: crate::query::ir::Direction::Outgoing,
        labels: vec![],
        min_depth: 1,
        depth: 1,
        temporal_context: None,
    };
    assert_eq!(model.estimate_cardinality(&op, &stats), 30);
}

#[test]
fn filter_cardinality_applies_default_selectivity() {
    // input_card = 1000 (EdgeScan) * 0.1 = 100. `+` → 1000, `/` → 10000.
    let model = CostModel::default();
    let stats = test_stats();
    let op = PhysicalOp::Filter {
        input: Box::new(PhysicalOp::EdgeScan {
            edge_type: None,
            estimated_rows: 1000,
        }),
        predicate: crate::query::ir::Predicate::Eq {
            key: "k".to_string(),
            value: crate::query::ir::PredicateValue::Int(1),
        },
    };
    assert_eq!(model.estimate_cardinality(&op, &stats), 100);
}

#[test]
fn distinct_cardinality_applies_default_ratio() {
    // input_card = 1000 (EdgeScan) * 0.5 = 500. `+` → 1000, `/` → 2000.
    let model = CostModel::default();
    let stats = test_stats();
    let op = PhysicalOp::Distinct {
        input: Box::new(PhysicalOp::EdgeScan {
            edge_type: None,
            estimated_rows: 1000,
        }),
    };
    assert_eq!(model.estimate_cardinality(&op, &stats), 500);
}

#[test]
fn estimate_traversal_memory_scales_with_fanout() {
    // input_card = 3, avg_degree default = 10, depth = 1 → clamp(3 * 10) = 30
    // rows, each sized `size_of::<u64>()`. `+` → 13 rows, `/` → 0 rows.
    let model = CostModel::default();
    let stats = test_stats();
    let cost = model.estimate_traversal(Cost::default(), 3, 1, &stats);
    assert_eq!(cost.memory, 30 * std::mem::size_of::<u64>());
}

#[test]
fn estimate_vector_rerank_sizes_retained_rows() {
    // retained = min(k = 3, input_card = 5) = 3 rows, each `size_of::<(u64,
    // f32)>()`. A stubbed `Default::default()` body gives memory 0 and cpu 0.
    let model = CostModel::default();
    let cost = model.estimate_vector_rerank(Cost::default(), 5, 3);
    assert_eq!(cost.memory, 3 * std::mem::size_of::<(u64, f32)>());
    assert!(cost.cpu > 0.0);
}

#[test]
fn estimate_sort_sizes_input_rows_and_costs_cpu() {
    // memory = input_card * size_of::<u64>(); cpu > 0 (n·log n). A stubbed
    // `Default::default()` body gives both 0.
    let model = CostModel::default();
    let cost = model.estimate_sort(Cost::default(), 4);
    assert_eq!(cost.memory, 4 * std::mem::size_of::<u64>());
    assert!(cost.cpu > 0.0);
}

#[test]
fn estimate_hash_join_sums_child_io() {
    // io = left.io + right.io = 8. `-` → -2, `*` → 15.
    let model = CostModel::default();
    let left = Cost {
        cpu: 0.0,
        io: 3.0,
        memory: 0,
        network: 0.0,
    };
    let right = Cost {
        cpu: 0.0,
        io: 5.0,
        memory: 0,
        network: 0.0,
    };
    let cost = model.estimate_hash_join(left, right, 2, 4);
    assert_eq!(cost.io, 8.0);
}

#[test]
fn test_cardinality_estimation() {
    let model = CostModel::default();
    let stats = test_stats();

    let lookup = PhysicalOp::NodeLookup {
        node_ids: vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()],
    };
    assert_eq!(model.estimate_cardinality(&lookup, &stats), 2);

    let search = PhysicalOp::HnswSearch {
        embedding: Arc::from([0.1f32; 4].as_slice()),
        k: 10,
        label_filter: None,
        property_key: None,
    };
    assert_eq!(model.estimate_cardinality(&search, &stats), 10);

    let limit = PhysicalOp::Limit {
        input: Box::new(search),
        count: 5,
        offset: 0,
    };
    assert_eq!(model.estimate_cardinality(&limit, &stats), 5);
}

#[test]
fn test_edge_scan_cost() {
    let model = CostModel::default();
    let stats = test_stats();

    let op = PhysicalOp::EdgeScan {
        edge_type: Some("KNOWS".to_string()),
        estimated_rows: 500,
    };

    let cost = model.estimate(&op, &stats);
    assert!(cost.cpu > 0.0, "EdgeScan should have positive CPU cost");
    assert!(cost.io > 0.0, "EdgeScan should have positive I/O cost");
    assert!(cost.memory > 0, "EdgeScan should have positive memory cost");
}

#[test]
fn test_edge_scan_cardinality() {
    let model = CostModel::default();
    let stats = test_stats();

    let op = PhysicalOp::EdgeScan {
        edge_type: None,
        estimated_rows: 750,
    };
    assert_eq!(model.estimate_cardinality(&op, &stats), 750);
}

#[test]
fn test_edge_scan_cost_matches_node_scan_for_now() {
    // The edge scan cost model currently mirrors node scan.
    // This test documents that contract so we notice when they diverge.
    let model = CostModel::default();
    let stats = test_stats();
    let rows = 200;

    let node_cost = model.estimate(
        &PhysicalOp::NodeScan {
            label: None,
            estimated_rows: rows,
        },
        &stats,
    );
    let edge_cost = model.estimate(
        &PhysicalOp::EdgeScan {
            edge_type: None,
            estimated_rows: rows,
        },
        &stats,
    );

    assert_eq!(node_cost.cpu, edge_cost.cpu);
    assert_eq!(node_cost.io, edge_cost.io);
    assert_eq!(node_cost.memory, edge_cost.memory);
}

// ==================== OptionalApply Cost Tests ====================

#[test]
fn test_optional_apply_cost_adds_to_input() {
    let model = CostModel::default();
    let stats = test_stats();

    let input = PhysicalOp::NodeLookup {
        node_ids: vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()],
    };
    let input_cost = model.estimate(&input, &stats);

    let op = PhysicalOp::OptionalApply {
        input: Box::new(input),
        steps: vec![],
    };
    let cost = model.estimate(&op, &stats);

    // The per-row optional sub-pipeline (approximated as a single-hop
    // traversal) adds CPU cost on top of the input.
    assert!(
        cost.cpu > input_cost.cpu,
        "OptionalApply must cost more than its input: {} vs {}",
        cost.cpu,
        input_cost.cpu
    );
}

#[test]
fn test_optional_apply_cost_empty_input_clamps_cardinality() {
    let model = CostModel::default();
    let stats = test_stats();

    // Empty input has cardinality 0; the estimate clamps to 1 row so the
    // sub-pipeline cost never vanishes.
    let op = PhysicalOp::OptionalApply {
        input: Box::new(PhysicalOp::Empty),
        steps: vec![],
    };
    let cost = model.estimate(&op, &stats);
    assert!(cost.cpu > 0.0, "OptionalApply over no rows must have cost");
}

#[test]
fn test_optional_apply_cardinality_left_outer_floor() {
    let model = CostModel::default();
    let stats = test_stats();

    // Left-outer semantics: at least one output row per input row.
    let op = PhysicalOp::OptionalApply {
        input: Box::new(PhysicalOp::NodeLookup {
            node_ids: vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()],
        }),
        steps: vec![],
    };
    assert_eq!(model.estimate_cardinality(&op, &stats), 2);

    // The estimate never drops below one row: the standalone form gives one
    // null row when its scan is empty.
    let standalone = PhysicalOp::OptionalApply {
        input: Box::new(PhysicalOp::Empty),
        steps: vec![],
    };
    assert_eq!(model.estimate_cardinality(&standalone, &stats), 1);
}

#[test]
fn a_range_lookup_costs_by_its_ids() {
    let model = CostModel::default();
    let stats = test_stats();
    let lookup = |count: u64| PhysicalOp::TemporalNodeRangeLookup {
        node_ids: (1..=count).map(|id| NodeId::new(id).unwrap()).collect(),
        valid_range: crate::core::TimeRange::new(1.into(), 2.into()).unwrap(),
        transaction_time: 3.into(),
    };
    // A node can have several states in the range.
    assert_eq!(model.estimate_cardinality(&lookup(3), &stats), 6);
    let (few, many) = (lookup(1), lookup(100));
    assert!(model.estimate(&few, &stats).cpu > 0.0);
    assert!(model.estimate(&many, &stats).cpu > model.estimate(&few, &stats).cpu);
}
