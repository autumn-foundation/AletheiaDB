//! Cost and cardinality estimates for joins, set operations and the
//! preset cost models.

use super::*;
use crate::core::NodeId;

fn lookup(n: u64) -> PhysicalOp {
    PhysicalOp::NodeLookup {
        node_ids: (1..=n).map(|i| NodeId::new(i).unwrap()).collect(),
    }
}

fn hash_join(left: PhysicalOp, right: PhysicalOp) -> PhysicalOp {
    PhysicalOp::HashJoin {
        left: Box::new(left),
        right: Box::new(right),
        left_key: "id".to_string(),
        right_key: "id".to_string(),
    }
}

#[test]
fn hash_join_builds_on_the_smaller_side() {
    let model = CostModel::default();
    let stats = Statistics::default();

    let small_left = model.estimate(&hash_join(lookup(2), lookup(50)), &stats);
    let small_right = model.estimate(&hash_join(lookup(50), lookup(2)), &stats);

    // The build side is the smaller input whichever side it is on, so the
    // join costs the same either way round.
    assert_eq!(small_left.cpu, small_right.cpu);
    assert_eq!(small_left.memory, small_right.memory);

    let inputs = model
        .estimate(&lookup(2), &stats)
        .add(&model.estimate(&lookup(50), &stats));
    let expected_cpu = inputs.cpu
        + model.operation_costs.hash_build * 2.0
        + model.operation_costs.hash_probe * 50.0;
    assert!((small_left.cpu - expected_cpu).abs() < 1e-9);
    assert_eq!(
        small_left.memory,
        inputs.memory + 2 * std::mem::size_of::<u64>() * 2
    );
    assert_eq!(small_left.io, inputs.io);
}

#[test]
fn hash_join_cardinality_applies_join_selectivity() {
    let model = CostModel::default();
    let stats = Statistics::default();
    let card = model.estimate_cardinality(&hash_join(lookup(10), lookup(20)), &stats);
    assert_eq!(card, (10.0 * 20.0 * DEFAULT_JOIN_SELECTIVITY) as usize);
}

#[test]
fn set_operations_cost_the_sum_of_their_inputs() {
    let model = CostModel::default();
    let stats = Statistics::default();
    let both = model
        .estimate(&lookup(3), &stats)
        .add(&model.estimate(&lookup(7), &stats));

    for op in [
        PhysicalOp::Union {
            left: Box::new(lookup(3)),
            right: Box::new(lookup(7)),
        },
        PhysicalOp::Intersect {
            left: Box::new(lookup(3)),
            right: Box::new(lookup(7)),
        },
        PhysicalOp::Except {
            left: Box::new(lookup(3)),
            right: Box::new(lookup(7)),
        },
    ] {
        let cost = model.estimate(&op, &stats);
        assert_eq!(cost.cpu, both.cpu, "{}", op.name());
        assert_eq!(cost.memory, both.memory, "{}", op.name());
    }
}

#[test]
fn set_operation_cardinalities_follow_set_semantics() {
    let model = CostModel::default();
    let stats = Statistics::default();
    let card = |op: PhysicalOp| model.estimate_cardinality(&op, &stats);

    assert_eq!(
        card(PhysicalOp::Union {
            left: Box::new(lookup(3)),
            right: Box::new(lookup(7)),
        }),
        10
    );
    assert_eq!(
        card(PhysicalOp::Intersect {
            left: Box::new(lookup(3)),
            right: Box::new(lookup(7)),
        }),
        3
    );
    assert_eq!(
        card(PhysicalOp::Intersect {
            left: Box::new(lookup(7)),
            right: Box::new(lookup(3)),
        }),
        3
    );
    assert_eq!(
        card(PhysicalOp::Except {
            left: Box::new(lookup(7)),
            right: Box::new(lookup(3)),
        }),
        7
    );
}

#[test]
fn limit_never_reports_more_rows_than_its_input() {
    let model = CostModel::default();
    let stats = Statistics::default();
    let limit = |count| PhysicalOp::Limit {
        input: Box::new(lookup(5)),
        count,
        offset: 0,
    };
    assert_eq!(model.estimate_cardinality(&limit(2), &stats), 2);
    assert_eq!(model.estimate_cardinality(&limit(100), &stats), 5);
    // A limit passes its input's cost straight through.
    assert_eq!(
        model.estimate(&limit(2), &stats).cpu,
        model.estimate(&lookup(5), &stats).cpu
    );
}

#[test]
fn preset_models_rank_io_heavy_plans_differently() {
    let io_heavy = Cost {
        cpu: 1.0,
        io: 10.0,
        memory: 0,
        network: 0.0,
    };
    let low_latency = CostModel::low_latency();
    let throughput = CostModel::high_throughput();
    let default = CostModel::new();

    assert_eq!(low_latency.weights.io_weight, 20.0);
    assert_eq!(throughput.weights.cpu_weight, 0.5);
    let ll = io_heavy.total(&low_latency.weights);
    let tp = io_heavy.total(&throughput.weights);
    let df = io_heavy.total(&default.weights);
    assert!(
        ll > df && df > tp,
        "low-latency {ll}, default {df}, throughput {tp}"
    );
}
