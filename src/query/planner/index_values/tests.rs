use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::property_index::PropertyIndexKind::{self, Equality, Ordered};
use crate::query::builder::QueryBuilder;
use crate::query::planner::{QueryPlanner, Statistics};
use std::sync::Arc;

/// 100 `P` nodes: `age` 0..100, `city` one of ten, `email` unique.
fn storage(kinds: &[(&str, PropertyIndexKind)]) -> Arc<CurrentStorage> {
    let storage = Arc::new(CurrentStorage::new());
    for i in 0..100_i64 {
        let props = PropertyMapBuilder::new()
            .insert("age", i)
            .insert("city", format!("c{}", i % 10).as_str())
            .insert("email", format!("u{i}").as_str())
            .build();
        storage.create_node("P", props).expect("node");
    }
    for (key, kind) in kinds {
        storage
            .ensure_property_index("P", key, *kind)
            .expect("index");
    }
    storage
}

fn one_of(key: &str, values: &[&str]) -> Predicate {
    Predicate::In {
        key: key.into(),
        values: values.iter().map(|v| (*v).into()).collect(),
    }
}

fn plan(storage: &Arc<CurrentStorage>, predicate: Predicate) -> String {
    let query = QueryBuilder::new().scan(Some("P")).filter(predicate);
    QueryPlanner::new(Arc::new(Statistics::default()), Arc::clone(storage))
        .plan(query.build())
        .expect("plan")
        .explain()
}

fn listed(predicate: &Predicate) -> Option<(&str, usize)> {
    value_list(predicate).map(|(key, values)| (key, values.len()))
}

#[test]
fn a_list_is_an_in_or_equalities_on_one_property() {
    let eq = |key: &str, value: &str| Predicate::eq(key, value);
    let null = || Predicate::Eq {
        key: "a".into(),
        value: PredicateValue::Null,
    };
    let with_null = Predicate::In {
        key: "a".into(),
        values: vec!["x".into(), PredicateValue::Null],
    };
    assert_eq!(listed(&one_of("a", &["x", "y"])), Some(("a", 2)));
    assert_eq!(listed(&one_of("a", &[])), Some(("a", 0)));
    assert_eq!(listed(&with_null), Some(("a", 1)));
    let nested = Predicate::Or(vec![
        eq("a", "x"),
        Predicate::Or(vec![one_of("a", &["y", "z"]), eq("a", "w")]),
    ]);
    assert_eq!(listed(&nested), Some(("a", 4)));
    for other in [
        Predicate::Or(vec![eq("a", "x"), eq("b", "x")]),
        Predicate::Or(vec![eq("a", "x"), Predicate::gt("a", 1)]),
        // `IS NULL` is true for a stored null.
        Predicate::Or(vec![eq("a", "x"), null()]),
        Predicate::Or(Vec::new()),
        one_of("_internal", &["x"]),
        !one_of("a", &["x"]),
    ] {
        assert_eq!(listed(&other), None, "{other:?}");
    }
}

#[test]
fn both_kinds_of_index_answer_a_list() {
    let list = || one_of("email", &["u1", "u2"]);
    assert!(plan(&storage(&[]), list()).contains("NodeScan"));
    assert!(plan(&storage(&[("city", Equality)]), list()).contains("NodeScan"));
    for kind in [Equality, Ordered] {
        let plan = plan(&storage(&[("email", kind)]), list());
        assert!(
            plan.contains("PropertyValuesScan (rows: ~2) [label=P, key=email, values=2]"),
            "{plan}"
        );
    }
}

#[test]
fn the_scan_with_the_fewest_rows_wins() {
    let storage = storage(&[("email", Equality), ("city", Equality), ("age", Ordered)]);
    let key_of = |predicate: Predicate| {
        let plan = plan(&storage, predicate);
        let scan = plan.lines().last().unwrap_or_default().trim().to_owned();
        let name = scan.trim_start_matches("└─ ").split(' ').next();
        let key = scan
            .split("key=")
            .nth(1)
            .and_then(|k| k.split([',', ']']).next());
        format!("{} {}", name.unwrap_or_default(), key.unwrap_or_default())
    };
    let cities = || one_of("city", &["c1", "c2"]);
    let emails = || one_of("email", &["u1", "u2", "u3"]);
    assert_eq!(key_of(cities().and(emails())), "PropertyValuesScan email");
    // An equality with an index: 1 row, then 10 rows.
    let email = Predicate::eq("email", "u1");
    assert_eq!(key_of(email.and(cities())), "PropertyScan email");
    let city = || Predicate::eq("city", "c1");
    assert_eq!(key_of(city().and(emails())), "PropertyValuesScan email");
    assert_eq!(key_of(cities().and(city())), "PropertyScan city");
    // A range: 2 rows, then 50 rows.
    let above = |age| Predicate::gt("age", age);
    assert_eq!(key_of(above(97).and(emails())), "PropertyRangeScan age");
    assert_eq!(key_of(above(49).and(emails())), "PropertyValuesScan email");
}

#[test]
fn a_list_replaces_an_equality_without_an_index_only_if_it_keeps_few_nodes() {
    let storage = storage(&[("city", Equality)]);
    let with_email = |cities: &[&str]| {
        plan(
            &storage,
            Predicate::eq("email", "u1").and(one_of("city", cities)),
        )
    };
    let few = with_email(&["c1", "c2"]);
    assert!(few.contains("PropertyValuesScan"), "{few}");
    assert!(
        few.contains("\"email\""),
        "the filter keeps the equality: {few}"
    );
    assert!(with_email(&["c1", "c2", "c3"]).contains("PropertyScan"));
}

#[test]
fn a_list_of_every_node_reads_the_label() {
    let storage = storage(&[("city", Equality)]);
    let all: Vec<String> = (0..10).map(|c| format!("c{c}")).collect();
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    assert!(plan(&storage, one_of("city", &all)).contains("NodeScan"));
    assert!(plan(&storage, one_of("city", &all[1..])).contains("PropertyValuesScan"));
}

#[test]
fn storage_answers_a_list_only_if_the_index_holds_every_value() {
    let storage = storage(&[("age", Equality)]);
    let ids = |label: &str, key: &str, values: &[PropertyValue]| {
        storage
            .find_nodes_by_query_in(label, key, values)
            .map(|ids| ids.len())
    };
    // Numbers compare by value, and a repeated value counts once.
    let (one, one_f) = (PropertyValue::Int(1), PropertyValue::Float(1.0));
    let list = [one_f.clone(), one.clone(), PropertyValue::Int(2)];
    assert_eq!(ids("P", "age", &list), Some(2));
    assert_eq!(ids("P", "age", &[one_f]), Some(1));
    // NaN equals nothing.
    let nan = PropertyValue::Float(f64::NAN);
    assert_eq!(ids("P", "age", &[nan, one.clone()]), Some(1));
    assert_eq!(ids("P", "age", &[PropertyValue::Null, one.clone()]), None);
    assert_eq!(ids("P", "city", &["c1".into()]), None, "no index");
    assert_eq!(ids("NoSuchLabel", "age", &[one]), Some(0));
}
