use super::*;

fn eq(key: &str, value: impl Into<PredicateValue>) -> Predicate {
    Predicate::Eq {
        key: key.to_owned(),
        value: value.into(),
    }
}

/// Index buckets: `email` holds one row, `city` 30, everything else is
/// unindexed.
fn buckets(key: &str, _value: &PredicateValue) -> Option<usize> {
    match key {
        "email" => Some(1),
        "city" => Some(30),
        _ => None,
    }
}

#[test]
fn a_bare_indexed_equality_takes_the_scan_from_an_unindexed_one() {
    let got =
        reselect_scan_conjunct("status", &"active".into(), &eq("email", "u1"), buckets).unwrap();
    assert_eq!(got.key, "email");
    assert_eq!(got.value, PredicateValue::from("u1"));
    assert_eq!(got.predicate, eq("status", "active"));
}

#[test]
fn the_smallest_bucket_wins_and_the_old_scan_takes_its_place() {
    let filter = Predicate::And(vec![
        eq("city", "c1"),
        Predicate::gt("age", 3),
        eq("email", "u1"),
    ]);
    let got = reselect_scan_conjunct("status", &"active".into(), &filter, buckets).unwrap();
    assert_eq!(got.key, "email");
    assert_eq!(
        got.predicate,
        Predicate::And(vec![
            eq("city", "c1"),
            Predicate::gt("age", 3),
            eq("status", "active"),
        ])
    );
}

#[test]
fn the_plan_is_kept_without_a_cheaper_indexed_equality() {
    // The scan is already the smallest bucket.
    let filter = Predicate::And(vec![eq("city", "c1"), eq("status", "a")]);
    assert_eq!(
        reselect_scan_conjunct("email", &"u1".into(), &filter, buckets),
        None
    );
    // A tie keeps the scan.
    assert_eq!(
        reselect_scan_conjunct("city", &"c2".into(), &eq("city", "c1"), buckets),
        None
    );
    // No indexed candidate.
    assert_eq!(
        reselect_scan_conjunct("status", &"a".into(), &eq("verified", true), buckets),
        None
    );
    // Pseudo-keys and non-equality conjuncts are never candidates.
    let filter = Predicate::And(vec![eq("_label", "Person"), Predicate::gt("email", 1)]);
    assert_eq!(
        reselect_scan_conjunct("status", &"a".into(), &filter, |_, _| Some(0)),
        None
    );
    assert_eq!(
        reselect_scan_conjunct(
            "status",
            &"a".into(),
            &Predicate::Or(vec![eq("email", "u1")]),
            |_, _| Some(0)
        ),
        None
    );
}

#[test]
fn ties_between_conjuncts_pick_the_earliest() {
    let filter = Predicate::And(vec![eq("email", "u1"), eq("email", "u2")]);
    let got = reselect_scan_conjunct("status", &"a".into(), &filter, buckets).unwrap();
    assert_eq!(got.value, PredicateValue::from("u1"));
}

/// End-to-end: with any subset of keys indexed, `WHERE` of several
/// equalities and other conjuncts returns the same rows as its De Morgan form
/// `NOT (NOT a OR NOT b ..)`, which has no top-level equality and always runs
/// as a filter over the label scan.
mod differential {
    use proptest::prelude::*;

    use crate::core::property::{PropertyMapBuilder, PropertyValue};
    use crate::query::executor::EntityResult;

    const KEYS: [&str; 3] = ["k", "j", "m"];

    /// A stored value: absent, a stored null, or a typed value.
    fn stored() -> impl Strategy<Value = Option<PropertyValue>> {
        prop_oneof![
            Just(None),
            Just(Some(PropertyValue::Null)),
            (0_i64..3).prop_map(|i| Some(PropertyValue::Int(i))),
            (0_i64..3).prop_map(|i| Some(PropertyValue::Float(i as f64))),
            prop::sample::select(vec!["a", "b"]).prop_map(|s| Some(PropertyValue::from(s))),
            any::<bool>().prop_map(|b| Some(PropertyValue::Bool(b))),
        ]
    }

    fn literal() -> impl Strategy<Value = &'static str> {
        prop::sample::select(vec![
            "null", "0", "1", "1.0", "0.5", "'a'", "'b'", "true", "false",
        ])
    }

    fn conjunct() -> impl Strategy<Value = String> {
        let key = prop::sample::select(KEYS.to_vec());
        prop_oneof![
            3 => (key.clone(), literal()).prop_map(|(k, v)| format!("n.{k} = {v}")),
            1 => (key.clone(), literal()).prop_map(|(k, v)| format!("n.{k} > {v}")),
            1 => (key.clone(), literal()).prop_map(|(k, v)| format!("NOT n.{k} = {v}")),
            1 => key.prop_map(|k| format!("n.{k} IS NULL")),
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
        #![proptest_config(ProptestConfig::with_cases(128))]
        #[test]
        fn reselected_scan_equals_the_unfused_filter(
            nodes in prop::collection::vec(
                (any::<bool>(), stored(), stored(), stored(), prop::bool::weighted(0.15)),
                0..24,
            ),
            indexed in prop::array::uniform3(any::<bool>()),
            conjuncts in prop::collection::vec(conjunct(), 2..5),
        ) {
            let db = crate::AletheiaDB::new().expect("db");
            for (key, on) in KEYS.iter().zip(indexed) {
                if on {
                    db.property_index("Person", key).enable().expect("index");
                }
            }
            for (person, k, j, m, delete) in &nodes {
                let mut props = PropertyMapBuilder::new();
                for (name, v) in KEYS.iter().zip([k, j, m]) {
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
            let want = sorted_ids(&db, &unfused);
            prop_assert!(want.is_ok(), "{} failed: {:?}", unfused, want);
            prop_assert_eq!(got, want, "{} vs {}", fused, unfused);
        }
    }
}
