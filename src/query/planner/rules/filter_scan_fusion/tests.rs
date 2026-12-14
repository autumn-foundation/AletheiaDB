use super::*;
use crate::query::ir::Predicate;
use crate::query::plan::ScanOp;
use crate::query::planner::stats::Statistics;

fn test_stats() -> Statistics {
    Statistics::default()
}

#[test]
fn test_fuses_eq_filter_on_labeled_scan() {
    let rule = FilterScanFusion;
    let stats = test_stats();

    let plan = LogicalPlan::new(LogicalOp::unary(
        UnaryOp::Filter(Predicate::eq("name", "Alice")),
        LogicalOp::Scan(ScanOp::NodeScan {
            label: Some("Person".to_string()),
            estimated_rows: None,
        }),
    ));

    let result = rule.apply(&plan, &stats).unwrap();
    assert!(result.is_some(), "Should fuse Filter+NodeScan");

    let new_plan = result.unwrap();
    match &new_plan.root {
        LogicalOp::Scan(ScanOp::PropertyScan { label, key, .. }) => {
            assert_eq!(label, "Person");
            assert_eq!(key, "name");
        }
        other => panic!("Expected PropertyScan, got {:?}", other),
    }
}

#[test]
fn test_no_fusion_without_label() {
    let rule = FilterScanFusion;
    let stats = test_stats();

    // NodeScan without label - can't fuse
    let plan = LogicalPlan::new(LogicalOp::unary(
        UnaryOp::Filter(Predicate::eq("name", "Alice")),
        LogicalOp::Scan(ScanOp::NodeScan {
            label: None,
            estimated_rows: None,
        }),
    ));

    let result = rule.apply(&plan, &stats).unwrap();
    assert!(result.is_none(), "Should not fuse without label");
}

#[test]
fn test_no_fusion_for_non_eq_filter() {
    let rule = FilterScanFusion;
    let stats = test_stats();

    // Gt filter - not an Eq, so no fusion
    let plan = LogicalPlan::new(LogicalOp::unary(
        UnaryOp::Filter(Predicate::gt("age", 30i64)),
        LogicalOp::Scan(ScanOp::NodeScan {
            label: Some("Person".to_string()),
            estimated_rows: None,
        }),
    ));

    let result = rule.apply(&plan, &stats).unwrap();
    assert!(result.is_none(), "Should not fuse non-Eq filter");
}

#[test]
fn test_preserves_temporal_context() {
    use crate::query::plan::TemporalContext;

    let rule = FilterScanFusion;
    let stats = test_stats();

    let plan = LogicalPlan::new(LogicalOp::unary(
        UnaryOp::Filter(Predicate::eq("name", "Alice")),
        LogicalOp::Scan(ScanOp::NodeScan {
            label: Some("Person".to_string()),
            estimated_rows: None,
        }),
    ))
    .with_temporal_context(TemporalContext::default());

    let result = rule.apply(&plan, &stats).unwrap();
    assert!(result.is_some());
    assert!(result.unwrap().temporal_context.is_some());
}

#[test]
fn test_no_fusion_under_a_pinned_time() {
    use crate::core::temporal::{TimeRange, time};
    use crate::query::plan::TemporalContext;

    let rule = FilterScanFusion;
    let stats = test_stats();
    let t = time::from_secs(1_577_836_800);
    let range = TimeRange::new(t, time::from_secs(1_577_923_200)).unwrap();

    for ctx in [
        TemporalContext::as_of(t, t),
        TemporalContext::as_of_valid_time(t),
        TemporalContext::as_of_transaction_time(t),
        TemporalContext::valid_time_between(range),
        TemporalContext::transaction_time_between(range),
    ] {
        let plan = LogicalPlan::new(LogicalOp::unary(
            UnaryOp::Filter(Predicate::eq("name", "Alice")),
            LogicalOp::Scan(ScanOp::NodeScan {
                label: Some("Person".to_string()),
                estimated_rows: None,
            }),
        ))
        .with_temporal_context(ctx.clone());

        assert!(
            rule.apply(&plan, &stats).unwrap().is_none(),
            "fused a current-state PropertyScan under {ctx:?}"
        );
    }
}

#[test]
fn test_pins_time() {
    use crate::core::temporal::time;
    use crate::query::plan::TemporalContext;

    assert!(!TemporalContext::default().pins_time());
    assert!(!TemporalContext::default().with_history(true).pins_time());
    assert!(TemporalContext::as_of_valid_time(time::from_secs(1)).pins_time());
}

fn person_scan() -> LogicalOp {
    LogicalOp::Scan(ScanOp::NodeScan {
        label: Some("Person".to_string()),
        estimated_rows: None,
    })
}

#[test]
fn fuses_the_equality_conjunct_of_an_and_filter() {
    let plan = LogicalPlan::new(LogicalOp::unary(
        UnaryOp::Filter(Predicate::And(vec![
            Predicate::eq("city", "Paris"),
            Predicate::gt("age", 40i64),
        ])),
        person_scan(),
    ));

    let fused = FilterScanFusion
        .apply(&plan, &test_stats())
        .unwrap()
        .expect("an AND with an equality conjunct fuses");

    match &fused.root {
        LogicalOp::Unary {
            op: UnaryOp::Filter(rest),
            input,
        } => {
            assert_eq!(
                rest,
                &Predicate::gt("age", 40i64),
                "the rest stays a filter"
            );
            match input.as_ref() {
                LogicalOp::Scan(ScanOp::PropertyScan { label, key, value }) => {
                    assert_eq!(label, "Person");
                    assert_eq!(key, "city");
                    assert_eq!(value, &crate::query::ir::PredicateValue::from("Paris"));
                }
                other => panic!("expected PropertyScan under the filter, got {other:?}"),
            }
        }
        other => panic!("expected Filter over PropertyScan, got {other:?}"),
    }
}

#[test]
fn fuses_the_first_equality_conjunct_and_keeps_the_others_in_order() {
    let plan = LogicalPlan::new(LogicalOp::unary(
        UnaryOp::Filter(Predicate::And(vec![
            Predicate::gt("age", 1i64),
            Predicate::eq("_label", "Person"),
            Predicate::eq("status", "open"),
            Predicate::Not(Box::new(Predicate::eq("city", "Paris"))),
            Predicate::eq("verified", true),
        ])),
        person_scan(),
    ));

    let fused = FilterScanFusion
        .apply(&plan, &test_stats())
        .unwrap()
        .expect("fuses");

    let LogicalOp::Unary {
        op: UnaryOp::Filter(rest),
        input,
    } = &fused.root
    else {
        panic!("expected Filter over PropertyScan, got {:?}", fused.root);
    };
    assert!(
        matches!(input.as_ref(), LogicalOp::Scan(ScanOp::PropertyScan { key, .. }) if key == "status"),
        "the first non-pseudo-key equality is fused, got {input:?}"
    );
    assert_eq!(
        rest,
        &Predicate::And(vec![
            Predicate::gt("age", 1i64),
            Predicate::eq("_label", "Person"),
            Predicate::Not(Box::new(Predicate::eq("city", "Paris"))),
            Predicate::eq("verified", true),
        ])
    );
}

#[test]
fn single_equality_and_fuses_to_a_bare_property_scan() {
    let plan = LogicalPlan::new(LogicalOp::unary(
        UnaryOp::Filter(Predicate::And(vec![Predicate::eq("city", "Paris")])),
        person_scan(),
    ));
    let fused = FilterScanFusion
        .apply(&plan, &test_stats())
        .unwrap()
        .expect("fuses");
    assert!(
        matches!(&fused.root, LogicalOp::Scan(ScanOp::PropertyScan { key, .. }) if key == "city"),
        "got {:?}",
        fused.root
    );
}

#[test]
fn and_without_a_fusable_equality_is_left_alone() {
    for preds in [
        vec![Predicate::gt("age", 1i64), Predicate::lt("age", 9i64)],
        vec![
            Predicate::eq("_label", "Person"),
            Predicate::gt("age", 1i64),
        ],
        vec![
            Predicate::EdgeScoped(Box::new(Predicate::eq("since", 2020i64))),
            Predicate::gt("age", 1i64),
        ],
        vec![
            Predicate::Or(vec![
                Predicate::eq("city", "Paris"),
                Predicate::eq("city", "Rome"),
            ]),
            Predicate::gt("age", 1i64),
        ],
    ] {
        let plan = LogicalPlan::new(LogicalOp::unary(
            UnaryOp::Filter(Predicate::And(preds.clone())),
            person_scan(),
        ));
        assert!(
            FilterScanFusion
                .apply(&plan, &test_stats())
                .unwrap()
                .is_none(),
            "fused {preds:?}"
        );
    }
}

#[test]
fn and_over_an_unlabeled_scan_or_a_pinned_time_is_left_alone() {
    use crate::core::temporal::time;
    use crate::query::plan::TemporalContext;

    let and = || {
        UnaryOp::Filter(Predicate::And(vec![
            Predicate::eq("city", "Paris"),
            Predicate::gt("age", 40i64),
        ]))
    };
    let unlabeled = LogicalPlan::new(LogicalOp::unary(
        and(),
        LogicalOp::Scan(ScanOp::NodeScan {
            label: None,
            estimated_rows: None,
        }),
    ));
    assert!(
        FilterScanFusion
            .apply(&unlabeled, &test_stats())
            .unwrap()
            .is_none()
    );

    let pinned = LogicalPlan::new(LogicalOp::unary(and(), person_scan()))
        .with_temporal_context(TemporalContext::as_of_valid_time(time::from_secs(1)));
    assert!(
        FilterScanFusion
            .apply(&pinned, &test_stats())
            .unwrap()
            .is_none()
    );
}

/// End-to-end: `WHERE a AND b` (fusable) returns the same rows as
/// `WHERE NOT (NOT (a) OR NOT (b))`, which is the same predicate under
/// openCypher's three-valued logic but has no top-level equality, so it
/// always runs as `Filter` over the label scan.
mod differential {
    use proptest::prelude::*;

    use crate::core::property::{PropertyMapBuilder, PropertyValue};
    use crate::query::executor::EntityResult;

    /// A stored value for one key: absent, a stored null, or a typed value.
    fn stored() -> impl Strategy<Value = Option<PropertyValue>> {
        prop_oneof![
            Just(None),
            Just(Some(PropertyValue::Null)),
            (0_i64..3).prop_map(|i| Some(PropertyValue::Int(i))),
            (0_i64..3).prop_map(|i| Some(PropertyValue::Float(i as f64))),
            Just(Some(PropertyValue::Float(0.5))),
            prop::sample::select(vec!["a", "b"]).prop_map(|s| Some(PropertyValue::from(s))),
            any::<bool>().prop_map(|b| Some(PropertyValue::Bool(b))),
        ]
    }

    /// A literal in AQL syntax.
    fn literal() -> impl Strategy<Value = String> {
        prop::sample::select(vec![
            "null", "0", "1", "2", "1.0", "0.5", "'a'", "'b'", "true", "false",
        ])
        .prop_map(str::to_owned)
    }

    fn key() -> impl Strategy<Value = &'static str> {
        prop::sample::select(vec!["k", "j", "m"])
    }

    /// One conjunct other than the fused equality.
    fn other() -> impl Strategy<Value = String> {
        prop_oneof![
            (key(), literal()).prop_map(|(k, v)| format!("n.{k} = {v}")),
            (key(), literal()).prop_map(|(k, v)| format!("n.{k} > {v}")),
            (key(), literal()).prop_map(|(k, v)| format!("NOT n.{k} = {v}")),
            key().prop_map(|k| format!("n.{k} IS NULL")),
            key().prop_map(|k| format!("n.{k} IS NOT NULL")),
            (key(), literal(), key(), literal())
                .prop_map(|(a, x, b, y)| format!("(n.{a} < {x} OR n.{b} = {y})")),
        ]
    }

    fn sorted_ids(db: &crate::AletheiaDB, q: &str) -> Result<Vec<u64>, String> {
        let rows = db
            .execute_aql(q)
            .and_then(|r| r.collect_all())
            .map_err(|e| e.to_string())?;
        let mut ids: Vec<u64> = rows
            .iter()
            .filter_map(|r| match &r.entity {
                EntityResult::Node(n) => Some(n.id.as_u64()),
                _ => None,
            })
            .collect();
        ids.sort_unstable();
        Ok(ids)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(96))]
        #[test]
        fn fused_and_equals_unfused_filter(
            nodes in prop::collection::vec(
                (any::<bool>(), stored(), stored(), stored(), prop::bool::weighted(0.15)),
                0..24,
            ),
            index_k in any::<bool>(),
            eq_key in key(),
            eq_value in literal(),
            others in prop::collection::vec(other(), 1..3),
            eq_first in any::<bool>(),
        ) {
            let db = crate::AletheiaDB::new().expect("db");
            if index_k {
                db.property_index("Person", "k").enable().expect("index");
            }
            for (person, k, j, m, delete) in &nodes {
                let mut props = PropertyMapBuilder::new();
                for (name, v) in [("k", k), ("j", j), ("m", m)] {
                    if let Some(v) = v {
                        props = props.insert(name, v.clone());
                    }
                }
                let label = if *person { "Person" } else { "Other" };
                let id = db.create_node(label, props.build()).expect("create");
                if *delete {
                    db.delete_node_with_valid_time(id, None).expect("delete");
                }
            }

            let eq = format!("n.{eq_key} = {eq_value}");
            let mut conjuncts = others.clone();
            if eq_first {
                conjuncts.insert(0, eq);
            } else {
                conjuncts.push(eq);
            }
            let fused = format!(
                "MATCH (n:Person) WHERE {} RETURN n",
                conjuncts.join(" AND ")
            );
            let negated: Vec<String> = conjuncts.iter().map(|c| format!("NOT ({c})")).collect();
            let unfused = format!(
                "MATCH (n:Person) WHERE NOT ({}) RETURN n",
                negated.join(" OR ")
            );
            let got = sorted_ids(&db, &fused);
            prop_assert!(got.is_ok(), "{} failed: {:?}", fused, got);
            prop_assert_eq!(got, sorted_ids(&db, &unfused), "{}", fused);
        }
    }
}
