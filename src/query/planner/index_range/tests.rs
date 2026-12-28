use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::property_index::PropertyIndexKind;
use crate::query::builder::{Query, QueryBuilder, state::HasNodes};
use crate::query::ir::QueryOp;
use crate::query::planner::{QueryPlanner, Statistics};
use std::sync::Arc;

/// 100 `P` nodes: `age` 0..100, `city` one of two, `email` unique.
fn storage() -> Arc<CurrentStorage> {
    let storage = Arc::new(CurrentStorage::new());
    for i in 0..100i64 {
        let props = PropertyMapBuilder::new()
            .insert("age", i)
            .insert("city", if i % 2 == 0 { "a" } else { "b" })
            .insert("email", format!("u{i}").as_str())
            .build();
        storage.create_node("P", props).expect("node");
    }
    storage
}

type Nodes = QueryBuilder<HasNodes>;

fn with_index(kinds: &[(&str, PropertyIndexKind)]) -> Arc<CurrentStorage> {
    let storage = storage();
    for (key, kind) in kinds {
        storage
            .ensure_property_index("P", key, *kind)
            .expect("index");
    }
    storage
}

fn plan(storage: &Arc<CurrentStorage>, query: Nodes) -> String {
    plan_query(storage, query.build())
}

fn plan_query(storage: &Arc<CurrentStorage>, query: Query) -> String {
    QueryPlanner::new(Arc::new(Statistics::default()), Arc::clone(storage))
        .plan(query)
        .expect("plan")
        .root
        .explain()
}

fn scan() -> Nodes {
    QueryBuilder::new().scan(Some("P"))
}

use PropertyIndexKind::{Equality, Ordered};

#[test]
fn a_range_uses_an_ordered_index_only() {
    let query = || scan().filter(Predicate::gt("age", 90));
    assert!(plan(&with_index(&[("age", Ordered)]), query()).contains("PropertyRangeScan"));
    for storage in [
        storage(),
        with_index(&[("age", Equality)]),
        with_index(&[("city", Ordered)]),
    ] {
        assert!(plan(&storage, query()).contains("NodeScan"));
    }
}

#[test]
fn the_smallest_range_wins() {
    let storage = with_index(&[("age", Ordered), ("email", Ordered)]);
    let starts = Predicate::StartsWith {
        key: "email".into(),
        prefix: "u1".into(),
    };
    // 11 emails start with "u1".
    let choice = |age| {
        let predicate = Predicate::gt("age", age).and(starts.clone());
        let choice = range_for_label_scan(&storage, "P", &predicate).expect("range");
        (choice.key, choice.rows)
    };
    assert_eq!(choice(10), ("email".to_owned(), 11));
    assert_eq!(choice(95), ("age".to_owned(), 4));
}

#[test]
fn a_range_replaces_an_equality_only_if_it_reads_fewer_rows() {
    let query = |age| scan().filter(Predicate::eq("city", "a").and(Predicate::gt("age", age)));
    // The equality has no index: its scan reads the label in place.
    let ranges = with_index(&[("age", Ordered)]);
    assert!(plan(&ranges, query(90)).contains("PropertyRangeScan"));
    assert!(plan(&ranges, query(10)).contains("PropertyScan"));
    // The equality index returns 50 rows.
    let both = with_index(&[("age", Ordered), ("city", Equality)]);
    assert!(plan(&both, query(60)).contains("PropertyRangeScan"));
    assert!(plan(&both, query(40)).contains("PropertyScan"));
    // The filter above the range still checks the equality.
    assert!(plan(&both, query(60)).contains("\"city\""));
}

#[test]
fn a_sort_reads_the_index_in_order_only_with_a_limit() {
    let storage = with_index(&[("age", Ordered)]);
    let sort = |key: &str| QueryOp::Sort {
        key: SortKey::Property(key.to_owned()),
        descending: true,
    };
    let reads_in_order = |ops: &[QueryOp]| {
        let mut query = scan().build();
        query.ops.extend_from_slice(ops);
        plan_query(&storage, query).contains("PropertyOrderScan")
    };
    let (limit, skip) = (QueryOp::Limit(5), QueryOp::Skip(3));
    assert!(reads_in_order(&[sort("age"), limit.clone()]));
    assert!(reads_in_order(&[sort("age"), skip.clone(), limit.clone()]));
    assert!(!reads_in_order(&[sort("age")]));
    assert!(!reads_in_order(&[sort("age"), skip]));
    assert!(!reads_in_order(&[sort("city"), limit.clone()]));
    // The second key decides between ties, which the index does not know.
    assert!(!reads_in_order(&[sort("age"), sort("city"), limit]));
}

#[test]
fn an_index_on_another_equality_can_beat_a_range() {
    // `email` keeps one row and `age` four. The scan starts on `city`, which has
    // no index.
    let storage = with_index(&[("age", Ordered), ("email", Equality)]);
    let query = scan().filter(
        Predicate::eq("city", "b")
            .and(Predicate::eq("email", "u97"))
            .and(Predicate::gt("age", 95)),
    );
    let plan = plan(&storage, query);
    assert!(
        plan.contains("PropertyScan") && !plan.contains("\"email\""),
        "{plan}"
    );
}

#[test]
fn a_sort_on_another_property_keeps_the_range_scan() {
    let storage = with_index(&[("age", Ordered), ("email", Ordered)]);
    let planned = |key: &str| {
        let mut query = scan().filter(Predicate::gt("age", 90)).build();
        query.ops.push(QueryOp::Sort {
            key: SortKey::Property(key.to_owned()),
            descending: false,
        });
        query.ops.push(QueryOp::Limit(5));
        plan_query(&storage, query)
    };
    assert!(planned("email").contains("PropertyRangeScan"));
    assert!(planned("age").contains("PropertyOrderScan"));
}

#[test]
fn explain_shows_the_index_and_its_range() {
    let storage = with_index(&[("age", Ordered)]);
    let planner = QueryPlanner::new(Arc::new(Statistics::default()), Arc::clone(&storage));
    let explain = |query| planner.plan(query).expect("plan").explain();
    let range = Predicate::gt("age", 90).and(Predicate::Lte {
        key: "age".into(),
        value: 95i64.into(),
    });
    let plan = explain(scan().filter(range).build());
    assert!(
        plan.contains("PropertyRangeScan (rows: ~5) [label=P, key=age, range=(Int(90), Int(95)]]"),
        "{plan}"
    );

    for (descending, order) in [(false, "asc"), (true, "desc")] {
        let mut query = scan().build();
        query.ops.push(QueryOp::Sort {
            key: SortKey::Property("age".to_owned()),
            descending,
        });
        query.ops.push(QueryOp::Limit(5));
        let plan = explain(query);
        let expected = format!("PropertyOrderScan (rows: ~5) [label=P, key=age, order={order}]");
        assert!(plan.contains(&expected), "{plan}");
    }
}

#[test]
fn a_plan_outlives_its_index() {
    use crate::query::executor::QueryExecutor;
    use crate::storage::historical::HistoricalStorage;

    let storage = with_index(&[("age", Ordered)]);
    let planner = QueryPlanner::new(Arc::new(Statistics::default()), Arc::clone(&storage));
    let range = scan().filter(Predicate::gt("age", 97)).build();
    let mut top = scan().build();
    top.ops.push(QueryOp::Sort {
        key: SortKey::Property("age".to_owned()),
        descending: true,
    });
    top.ops.push(QueryOp::Limit(2));
    let plans = [range, top].map(|query| planner.plan(query).expect("plan"));
    storage.drop_property_index("P", "age").expect("drop");

    let historical = Arc::new(parking_lot::RwLock::new(HistoricalStorage::new()));
    let executor = QueryExecutor::new(storage, historical);
    let ages = plans.map(|plan| {
        let rows = executor.execute(plan).expect("execute");
        rows.collect_all()
            .expect("rows")
            .iter()
            .filter_map(|row| row.as_node()?.get_property("age")?.as_int())
            .collect::<Vec<_>>()
    });
    assert_eq!(ages, [vec![98, 99], vec![99, 98]]);
}

/// The full `EXPLAIN` of a filtered scan with `ops` above it.
fn limited(kinds: &[(&str, PropertyIndexKind)], predicate: Predicate, ops: &[QueryOp]) -> String {
    let mut query = scan().filter(predicate).build();
    query.ops.extend_from_slice(ops);
    let storage = with_index(kinds);
    QueryPlanner::new(Arc::new(Statistics::default()), storage)
        .plan(query)
        .expect("plan")
        .explain()
}

fn one_of(key: &str, values: &[&str]) -> Predicate {
    Predicate::In {
        key: key.into(),
        values: values.iter().map(|v| (*v).into()).collect(),
    }
}

#[test]
fn an_order_scan_replaces_a_list_that_keeps_many_nodes() {
    let kinds = [("city", Equality), ("email", Equality), ("age", Ordered)];
    let top = |count| {
        let key = SortKey::Property("age".into());
        [
            QueryOp::Sort {
                key,
                descending: true,
            },
            QueryOp::Limit(count),
        ]
    };
    // 50 nodes pass. The first 5 are in about 10 entries of the order.
    let plan = limited(&kinds, one_of("city", &["a"]), &top(5));
    assert!(plan.contains("PropertyOrderScan"), "{plan}");
    // The first 25 are in about 50 entries, which is no better.
    let plan = limited(&kinds, one_of("city", &["a"]), &top(25));
    assert!(plan.contains("PropertyValuesScan"), "{plan}");
    // 30 of the 50 are in about 60 entries.
    let plan = limited(&kinds, one_of("city", &["a"]), &top(30));
    assert!(plan.contains("PropertyValuesScan"), "{plan}");
    let plan = limited(&kinds, one_of("email", &["u1", "u2"]), &top(1));
    assert!(plan.contains("PropertyValuesScan"), "{plan}");
    // The range of the sorted property stays a bound of the order scan. The
    // list keeps fewer nodes than the range.
    let both = one_of("city", &["a"]).and(Predicate::gt("age", 20));
    let plan = limited(&kinds, both, &top(2));
    assert!(
        plan.contains("PropertyOrderScan") && plan.contains("range=(Int(20)"),
        "{plan}"
    );
    // No ordered index on the sort key.
    let plan = limited(&kinds[..2], one_of("city", &["a"]), &top(5));
    assert!(plan.contains("PropertyValuesScan"), "{plan}");
}

#[test]
fn a_limit_without_a_sort_reads_the_label_until_it_has_its_rows() {
    let kinds = [("city", Equality), ("email", Equality)];
    let plan = |predicate, ops: &[QueryOp]| limited(&kinds, predicate, ops);
    let list = || one_of("city", &["a"]);
    assert!(plan(list(), &[]).contains("PropertyValuesScan"));
    assert!(plan(list(), &[QueryOp::Limit(5)]).contains("NodeScan"));
    assert!(plan(list(), &[QueryOp::Limit(25)]).contains("PropertyValuesScan"));
    assert!(plan(list(), &[QueryOp::Limit(30)]).contains("PropertyValuesScan"));
    let skipped = [QueryOp::Skip(28), QueryOp::Limit(2)];
    assert!(plan(list(), &skipped).contains("PropertyValuesScan"));
    let few = one_of("email", &["u1", "u2"]);
    assert!(plan(few, &[QueryOp::Limit(1)]).contains("PropertyValuesScan"));
}

#[test]
fn a_limit_reaches_the_scan_through_each_projection() {
    let storage = with_index(&[("city", Equality)]);
    let plan = |returned: &str| {
        let text = format!("MATCH (n:P) WHERE n.city IN ['a'] RETURN {returned} LIMIT 5");
        plan_query(
            &storage,
            crate::query::parse_query(&text).unwrap_or_else(|e| panic!("{text}: {e}")),
        )
    };
    for (returned, operator) in [
        ("n", "Filter"),
        ("n.email", "Project"),
        ("n, source(n)", "ProjectProvenance"),
    ] {
        let plan = plan(returned);
        assert!(plan.contains(operator), "{plan}");
        assert!(plan.contains("NodeScan"), "{plan}");
    }
    let values_scan = PhysicalOp::PropertyValuesScan {
        label: "P".into(),
        key: "city".into(),
        values: vec!["a".into()],
        estimated_rows: 50,
    };
    let mut limited = PhysicalOp::Limit {
        input: Box::new(PhysicalOp::Variables {
            input: Box::new(values_scan),
            op: VariableOp::Save("n".into()),
        }),
        count: 5,
        offset: 0,
    };
    keep_early_limits(&storage, &mut limited);
    assert!(limited.explain().contains("NodeScan"));
}
