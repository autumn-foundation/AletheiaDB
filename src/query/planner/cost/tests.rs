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

/// The scan reads every edge from history, so it costs more than the scan of
/// the current edges.
#[test]
fn a_temporal_edge_scan_is_estimated_over_every_edge() {
    use crate::query::planner::physical::ReadTime;

    let model = CostModel::default();
    let stats = test_stats();
    stats.refresh(10, 200, 0, vec![], 1.0);
    let now = crate::core::temporal::time::now();
    let past = PhysicalOp::TemporalEdgeScan {
        edge_type: None,
        read_time: ReadTime::At {
            valid_time: now,
            transaction_time: now,
        },
    };
    let current = PhysicalOp::EdgeScan {
        edge_type: None,
        estimated_rows: stats.edge_count(),
    };
    assert_eq!(model.estimate_cardinality(&past, &stats), 200);
    assert!(model.estimate(&past, &stats).cpu > model.estimate(&current, &stats).cpu);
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
