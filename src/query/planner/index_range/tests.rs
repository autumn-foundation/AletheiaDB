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
