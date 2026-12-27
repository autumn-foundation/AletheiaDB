use super::*;
use crate::core::temporal::Timestamp;

fn scan() -> PhysicalOp {
    PhysicalOp::TemporalNodeScan {
        label: None,
        valid_time: Timestamp::from(1),
        transaction_time: Timestamp::from(1),
    }
}

fn limit(input: PhysicalOp, offset: usize, count: usize) -> PhysicalOp {
    PhysicalOp::Limit {
        input: Box::new(input),
        count,
        offset,
    }
}

fn project(input: PhysicalOp) -> PhysicalOp {
    PhysicalOp::Project {
        input: Box::new(input),
        properties: vec!["n".to_string()],
    }
}

fn window(plan: PhysicalOp) -> (usize, usize) {
    let (_, window) = split_limit(plan).expect("resumable plan");
    (window.offset, window.count)
}

#[test]
fn skip_and_limit_combine_into_one_window() {
    assert_eq!(window(scan()), (0, usize::MAX));
    // SKIP 3 LIMIT 5: the limit counts what the skip lets through.
    let skip_then_limit = limit(limit(scan(), 3, usize::MAX), 0, 5);
    assert_eq!(window(skip_then_limit), (3, 5));
    // The other order: 5 rows, of which 3 are dropped.
    assert_eq!(window(limit(limit(scan(), 0, 5), 3, usize::MAX)), (3, 2));
    assert_eq!(window(limit(limit(scan(), 0, 2), 3, usize::MAX)), (3, 0));
    assert_eq!(window(project(limit(project(scan()), 1, 4))), (1, 4));
}

#[test]
fn the_limits_leave_the_plan() {
    let (root, _) = split_limit(limit(project(limit(scan(), 1, 9)), 0, 5)).expect("resumable");
    let PhysicalOp::Project { input, .. } = root else {
        panic!("expected the projection, got {root:?}");
    };
    assert!(matches!(*input, PhysicalOp::TemporalNodeScan { .. }));
}

#[test]
fn an_operator_that_needs_earlier_rows_is_refused() {
    let input = || Box::new(scan());
    let refused = [
        (
            PhysicalOp::Sort {
                input: input(),
                keys: Vec::new(),
            },
            "ORDER BY",
        ),
        (PhysicalOp::Distinct { input: input() }, "DISTINCT"),
        (PhysicalOp::Count { input: input() }, "an aggregate"),
        (
            PhysicalOp::OptionalApply {
                input: input(),
                steps: vec![OptionalPhysicalStep::Scan],
            },
            "OPTIONAL MATCH",
        ),
        (
            PhysicalOp::Filter {
                input: Box::new(limit(scan(), 0, 5)),
                predicate: crate::query::ir::Predicate::HasLabel("P".to_string()),
            },
            "a LIMIT or SKIP before the end",
        ),
        (
            PhysicalOp::HnswSearch {
                embedding: Arc::from([1.0_f32].as_slice()),
                k: 1,
                label_filter: None,
                property_key: None,
            },
            "a vector search",
        ),
        (
            PhysicalOp::NodeScan {
                label: None,
                estimated_rows: 1,
            },
            "this query",
        ),
    ];
    for (plan, reason) in refused {
        let error = split_limit(plan).expect_err(reason).to_string();
        assert!(error.contains(reason), "{reason}: {error}");
    }
}

#[test]
fn a_scan_splits_but_given_nodes_and_limits_do_not() {
    assert!(is_splittable(project(scan())).expect("a scan"));
    let given = PhysicalOp::TemporalNodeLookup {
        node_ids: Vec::new(),
        valid_time: Timestamp::from(1),
        transaction_time: Timestamp::from(1),
        use_batch: false,
    };
    assert!(!is_splittable(project(given)).expect("given nodes"));
    for (offset, count) in [(1, usize::MAX), (0, 5)] {
        let error = is_splittable(project(limit(scan(), offset, count))).expect_err("a limit");
        assert!(error.to_string().contains("SKIP or LIMIT"), "{error}");
    }
}
