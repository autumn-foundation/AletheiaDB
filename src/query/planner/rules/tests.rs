use super::*;
use crate::core::id::NodeId;
use crate::query::ir::Predicate;
use crate::query::plan::{ScanOp, SortKey, TemporalContext};

#[test]
fn test_default_rules_exist() {
    let rules = default_rules();
    assert!(!rules.is_empty());

    // Check rule names
    let names: Vec<&str> = rules.iter().map(|r| r.name()).collect();
    assert!(names.contains(&"predicate-pushdown"));
    assert!(names.contains(&"filter-scan-fusion"));
    assert!(names.contains(&"limit-pushdown"));
    assert!(names.contains(&"operation-reordering"));
}

fn lookup(id: u64) -> LogicalOp {
    LogicalOp::Scan(ScanOp::NodeLookup(vec![NodeId::new(id).unwrap()]))
}

fn sort(input: LogicalOp) -> LogicalOp {
    LogicalOp::unary(
        UnaryOp::Sort {
            key: SortKey::Property("age".to_string()),
            descending: false,
        },
        input,
    )
}

fn filter(key: &str, input: LogicalOp) -> LogicalOp {
    LogicalOp::unary(UnaryOp::Filter(Predicate::eq(key, 1_i64)), input)
}

#[test]
fn no_rule_rewrites_a_plan_that_is_already_optimal() {
    let plan = LogicalPlan::new(LogicalOp::binary(
        BinaryOp::Union,
        LogicalOp::unary(UnaryOp::Limit(3), sort(filter("age", lookup(1)))),
        LogicalOp::Empty,
    ));
    for rule in default_rules() {
        let rewritten = rule.apply(&plan, &Statistics::default()).unwrap();
        assert_eq!(rewritten, None, "{}", rule.name());
    }
}

#[test]
fn a_change_in_one_branch_keeps_the_other_branch() {
    // Only the right branch has a filter above a sort.
    let left = sort(filter("age", lookup(1)));
    let plan = LogicalPlan::new(LogicalOp::unary(
        UnaryOp::Limit(3),
        LogicalOp::binary(
            BinaryOp::Union,
            left.clone(),
            filter("age", sort(lookup(2))),
        ),
    ))
    .with_temporal_context(TemporalContext::as_of(1.into(), 2.into()));

    let rewritten = PredicatePushdown
        .apply(&plan, &Statistics::default())
        .unwrap()
        .unwrap();

    let expected = LogicalOp::unary(
        UnaryOp::Limit(3),
        LogicalOp::binary(BinaryOp::Union, left, sort(filter("age", lookup(2)))),
    );
    assert_eq!(rewritten.root, expected);
    assert_eq!(rewritten.temporal_context, plan.temporal_context);
}

#[test]
fn a_filter_moves_below_every_sort_in_one_pass() {
    let plan = LogicalPlan::new(filter("a", filter("b", sort(lookup(1)))));
    let rewritten = PredicatePushdown
        .apply(&plan, &Statistics::default())
        .unwrap()
        .unwrap();
    // The inner filter moves, and the outer one then sees the sort.
    assert_eq!(rewritten.root, sort(filter("a", filter("b", lookup(1)))));
}

#[test]
fn a_join_swaps_only_when_the_right_side_is_smaller() {
    let join = |left, right, left_key: &str, right_key: &str| {
        LogicalOp::binary(
            BinaryOp::Join {
                left_key: left_key.to_string(),
                right_key: right_key.to_string(),
            },
            left,
            right,
        )
    };
    let two = LogicalOp::Scan(ScanOp::NodeLookup(vec![
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
    ]));
    let stats = Statistics::default();

    let ordered = LogicalPlan::new(join(lookup(3), two.clone(), "l", "r"));
    assert_eq!(OperationReordering.apply(&ordered, &stats).unwrap(), None);

    let reversed = LogicalPlan::new(join(two.clone(), lookup(3), "l", "r"));
    let swapped = OperationReordering
        .apply(&reversed, &stats)
        .unwrap()
        .unwrap();
    assert_eq!(swapped.root, join(lookup(3), two, "r", "l"));
}
