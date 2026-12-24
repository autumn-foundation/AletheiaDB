//! `WHERE n.x = <float>` uses exact IEEE 754 equality in AQL, Cypher and SQL.
//!
//! The shared evaluator compared floats with `(a - b).abs() < f64::EPSILON`.
//! That tolerance is absolute, so it was wrong at both ends: near zero it is
//! wider than the values, so `1e-300 = 2e-300` matched, and above 2.0 it is
//! smaller than one ULP, so it was exact anyway. It also disagreed with the
//! fused label + equality scan, `PropertyValue`'s `==` and multi-pattern
//! Cypher, which were all exact, so whether a query matched depended on the
//! plan. Found by battle testing.
//!
//! An integer and a float compare by exact numeric value, so a stored `30.0`
//! is `= 30` in every evaluator, with or without an equality index (Issue
//! #4068).

use aletheiadb::AletheiaDB;
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};
use proptest::prelude::*;

/// One node per value, labelled `p`, with `name` = its index and `x` = value.
fn db_with(values: &[f64]) -> AletheiaDB {
    let values: Vec<PropertyValue> = values.iter().map(|v| PropertyValue::Float(*v)).collect();
    db_with_values(&values)
}

fn db_with_values(values: &[PropertyValue]) -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    for (i, v) in values.iter().enumerate() {
        let props = PropertyMapBuilder::new()
            .insert("name", i.to_string())
            .insert("x", v.clone())
            .build();
        db.create_node("p", props).expect("node");
    }
    db
}

fn names(rows: &[aletheiadb::query::QueryRow]) -> Vec<usize> {
    // A multi-pattern row binds `n`; a single-pattern row is the node itself.
    let mut out: Vec<usize> = rows
        .iter()
        .filter_map(|r| {
            r.bindings
                .as_ref()
                .and_then(|b| b.iter().find(|(v, _)| v == "n"))
                .and_then(|(_, e)| e.as_node())
                .or_else(|| r.as_node())
        })
        .filter_map(|n| n.properties.get("name").and_then(|v| v.as_str()))
        .map(|s| s.parse().expect("index name"))
        .collect();
    out.sort_unstable();
    out
}

fn aql(db: &AletheiaDB, q: &str) -> Vec<usize> {
    names(
        &db.execute_aql(q)
            .and_then(|r| r.collect_all())
            .unwrap_or_else(|e| panic!("{q}: {e}")),
    )
}

/// Indexes of `values` that are `==` to `b`.
fn expected(values: &[f64], b: f64) -> Vec<usize> {
    (0..values.len()).filter(|&i| values[i] == b).collect()
}

/// A literal that the AQL lexer reads back as exactly `f`. `{:?}` is the
/// shortest round-trip form and keeps a `.0` or exponent, so it lexes as a
/// float, never an integer.
fn lit(f: f64) -> String {
    format!("{f:?}")
}

#[test]
fn tiny_distinct_floats_are_not_equal() {
    let db = db_with(&[1e-300, 2e-300, 1e-17, 0.0]);
    // Every one of these differs from the others by less than f64::EPSILON.
    assert_eq!(aql(&db, "MATCH (n) WHERE n.x = 1e-300 RETURN n"), [0]);
    assert_eq!(aql(&db, "MATCH (n:p) WHERE n.x = 1e-300 RETURN n"), [0]);
    assert_eq!(aql(&db, "MATCH (n) WHERE n.x = 0.0 RETURN n"), [3]);
    assert_eq!(aql(&db, "MATCH (n) WHERE n.x <> 0.0 RETURN n"), [0, 1, 2]);
    assert_eq!(aql(&db, "MATCH (n) WHERE n.x IN [2e-300] RETURN n"), [1]);
}

#[test]
fn large_floats_compare_exactly() {
    let big: f64 = 1e300;
    let next = f64::from_bits(big.to_bits() + 1);
    let db = db_with(&[big, next]);
    let q = format!("MATCH (n) WHERE n.x = {} RETURN n", lit(next));
    assert_eq!(aql(&db, &q), [1]);
}

#[test]
fn negative_zero_equals_zero() {
    let db = db_with(&[-0.0, 0.0]);
    assert_eq!(aql(&db, "MATCH (n) WHERE n.x = 0.0 RETURN n"), [0, 1]);
    assert_eq!(aql(&db, "MATCH (n:p) WHERE n.x = -0.0 RETURN n"), [0, 1]);
}

#[test]
fn filter_and_fused_scan_agree() {
    // `MATCH (n:p) WHERE n.x = v` is fused into a property scan;
    // `MATCH (n) WHERE ...` runs the filter. Before, only the filter used a
    // tolerance, so the two plans returned different rows.
    let db = db_with(&[0.1 + 0.2, 0.3]);
    assert_eq!(aql(&db, "MATCH (n) WHERE n.x = 0.3 RETURN n"), [1]);
    assert_eq!(aql(&db, "MATCH (n:p) WHERE n.x = 0.3 RETURN n"), [1]);
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_nan_and_infinity_follow_ieee() {
    use aletheiadb::cypher::CypherParameterValue;
    use std::collections::HashMap;

    let db = db_with(&[f64::NAN, f64::INFINITY, f64::MAX]);
    let run = |q: &str, v: f64| {
        let params = HashMap::from([("v".to_string(), CypherParameterValue::Float(v))]);
        names(
            &db.execute_cypher_with_params(q, params)
                .and_then(|r| r.collect_all())
                .unwrap_or_else(|e| panic!("{q}: {e}")),
        )
    };
    for q in [
        "MATCH (n) WHERE n.x = $v RETURN n",
        "MATCH (n:p) WHERE n.x = $v RETURN n",
    ] {
        assert_eq!(run(q, f64::NAN), Vec::<usize>::new(), "{q}");
        assert_eq!(run(q, f64::INFINITY), [1], "{q}");
        assert_eq!(run(q, f64::MAX), [2], "{q}");
    }
    // NaN <> NaN is true under IEEE 754.
    assert_eq!(
        run("MATCH (n) WHERE n.x <> $v RETURN n", f64::NAN),
        [0, 1, 2]
    );
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_single_and_multi_pattern_agree() {
    let db = db_with(&[1e-300, 2e-300]);
    db.create_node("q", PropertyMapBuilder::new().build())
        .expect("q");
    for q in [
        "MATCH (n:p) WHERE n.x = 1e-300 RETURN n",
        "MATCH (n:p), (m:q) WHERE n.x = 1e-300 RETURN n",
    ] {
        let rows = db
            .execute_cypher(q)
            .and_then(|r| r.collect_all())
            .unwrap_or_else(|e| panic!("{q}: {e}"));
        let got = names(&rows);
        assert_eq!(got, [0], "{q}");
    }
}

#[cfg(feature = "sql")]
#[test]
fn sql_tiny_distinct_floats_are_not_equal() {
    let db = db_with(&[1e-300, 2e-300]);
    let q = "SELECT * FROM nodes WHERE x = 1e-300";
    let query = aletheiadb::sql::parse_sql(q).unwrap_or_else(|e| panic!("{q}: {e}"));
    let rows = db
        .execute_query(query)
        .and_then(|r| r.collect_all())
        .unwrap_or_else(|e| panic!("{q}: {e}"));
    assert_eq!(names(&rows), [0]);
}

/// Finite floats with a bias toward the values a tolerance gets wrong:
/// subnormals, values near zero, and neighbours one ULP apart.
fn float() -> impl Strategy<Value = f64> {
    prop_oneof![
        any::<f64>().prop_filter("finite", |f| f.is_finite()),
        (-1e-12f64..1e-12),
        Just(0.0),
        Just(-0.0),
        Just(f64::MIN_POSITIVE),
        Just(5e-324),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// `=`, `<>` and `IN` match exactly the stored values that are `==` to the
    /// literal, through both the filter and the fused scan.
    #[test]
    fn equality_is_ieee(a in float(), ulps in -2i64..=2, pick_neighbour in any::<bool>()) {
        // Half the cases query a neighbour of `a` a few ULPs away.
        let b = if pick_neighbour && a != 0.0 {
            f64::from_bits(a.to_bits().wrapping_add_signed(ulps))
        } else {
            a
        };
        prop_assume!(b.is_finite());
        let values = [a, b, -a];
        let db = db_with(&values);
        let want = expected(&values, b);
        let not_want: Vec<usize> = (0..values.len()).filter(|i| !want.contains(i)).collect();
        let b = lit(b);
        prop_assert_eq!(&aql(&db, &format!("MATCH (n) WHERE n.x = {b} RETURN n")), &want);
        prop_assert_eq!(&aql(&db, &format!("MATCH (n:p) WHERE n.x = {b} RETURN n")), &want);
        prop_assert_eq!(&aql(&db, &format!("MATCH (n) WHERE n.x IN [{b}] RETURN n")), &want);
        prop_assert_eq!(&aql(&db, &format!("MATCH (n) WHERE n.x <> {b} RETURN n")), &not_want);
    }
}

use PropertyValue::{Float, Int};

/// Issue #4068: `30`, `30.0`, `31`, `30.5` and the string `"30"`.
fn mixed() -> Vec<PropertyValue> {
    vec![
        Int(30),
        Float(30.0),
        Int(31),
        Float(30.5),
        PropertyValue::from("30"),
    ]
}

/// (predicate on `n.x`, matching indexes of [`mixed`]).
const MIXED_CASES: [(&str, &[usize]); 7] = [
    ("n.x = 30", &[0, 1]),
    ("n.x = 30.0", &[0, 1]),
    ("n.x = 30.5", &[3]),
    ("n.x IN [30]", &[0, 1]),
    ("n.x IN [30.0, 31.0]", &[0, 1, 2]),
    ("n.x <> 30", &[2, 3, 4]),
    ("n.x >= 30 AND n.x <= 30", &[0, 1]),
];

#[test]
fn aql_int_and_float_compare_by_value() {
    for indexed in [false, true] {
        let db = db_with_values(&mixed());
        if indexed {
            db.property_index("p", "x").enable().expect("index");
        }
        for (pred, want) in MIXED_CASES {
            for pattern in ["(n)", "(n:p)"] {
                let q = format!("MATCH {pattern} WHERE {pred} RETURN n");
                assert_eq!(aql(&db, &q), want, "{q} indexed={indexed}");
            }
        }
    }
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_int_and_float_compare_by_value() {
    let db = db_with_values(&mixed());
    db.create_node("q", PropertyMapBuilder::new().build())
        .expect("q");
    for (pred, want) in MIXED_CASES {
        for pattern in ["(n)", "(n:p)", "(n:p), (m:q)"] {
            let q = format!("MATCH {pattern} WHERE {pred} RETURN n");
            let rows = db
                .execute_cypher(&q)
                .and_then(|r| r.collect_all())
                .unwrap_or_else(|e| panic!("{q}: {e}"));
            assert_eq!(names(&rows), want, "{q}");
        }
    }
}

#[cfg(feature = "sql")]
#[test]
fn sql_int_and_float_compare_by_value() {
    let db = db_with_values(&mixed());
    for (pred, want) in [("x = 30", &[0, 1][..]), ("x <> 30", &[2, 3, 4])] {
        let q = format!("SELECT * FROM nodes WHERE {pred}");
        let query = aletheiadb::sql::parse_sql(&q).unwrap_or_else(|e| panic!("{q}: {e}"));
        let rows = db
            .execute_query(query)
            .and_then(|r| r.collect_all())
            .unwrap_or_else(|e| panic!("{q}: {e}"));
        assert_eq!(names(&rows), want, "{q}");
    }
}

/// Above 2^53 not every integer is a float. Widening the integer would make
/// 2^53 + 1 equal to 2^53.
#[test]
fn large_ints_do_not_equal_a_rounded_float() {
    const P53: i64 = 1 << 53;
    let db = db_with_values(&[Int(P53), Int(P53 + 1), Float(P53 as f64), Int(i64::MAX)]);
    for indexed in [false, true] {
        if indexed {
            db.property_index("p", "x").enable().expect("index");
        }
        for (pred, want) in [
            (format!("n.x = {P53}"), &[0, 2][..]),
            (format!("n.x = {}", P53 + 1), &[1]),
            (format!("n.x = {P53}.0"), &[0, 2]),
            (format!("n.x >= {}", P53 + 1), &[1, 3]),
            ("n.x = 9223372036854775808.0".to_string(), &[]),
        ] {
            for pattern in ["(n)", "(n:p)"] {
                let q = format!("MATCH {pattern} WHERE {pred} RETURN n");
                assert_eq!(aql(&db, &q), want, "{q} indexed={indexed}");
            }
        }
    }
}

/// The public lookup keeps [`PropertyValue`]'s `==`, which is type-strict,
/// with and without an index. Only the query languages compare across types.
#[test]
fn find_nodes_by_property_stays_type_strict() {
    let db = db_with_values(&mixed());
    for indexed in [false, true] {
        if indexed {
            db.property_index("p", "x").enable().expect("index");
        }
        assert_eq!(db.find_nodes_by_property("p", "x", &Int(30)).len(), 1);
        assert_eq!(db.find_nodes_by_property("p", "x", &Float(30.0)).len(), 1);
    }
}

fn number() -> impl Strategy<Value = PropertyValue> {
    prop_oneof![
        (-3i64..3).prop_map(Int),
        (-6i32..6).prop_map(|h| Float(f64::from(h) / 2.0)),
        Just(Float(-0.0)),
        (-2i64..=2).prop_map(|d| Int((1 << 53) + d)),
        (-2i64..=2).prop_map(|d| Float(((1i64 << 53) + d) as f64)),
        Just(Int(i64::MAX)),
        Just(Float(9_223_372_036_854_775_808.0)),
    ]
}

/// Exact comparison of the generated numbers: each is a multiple of one half,
/// so twice its value is an exact `i128`.
fn doubled(v: &PropertyValue) -> i128 {
    match v {
        Int(i) => i128::from(*i) * 2,
        Float(f) => (*f * 2.0) as i128,
        other => panic!("not a number: {other:?}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Filter, label scan and index give the exact numeric answer, also after
    /// updates move a node between the integer and float form of a value.
    #[test]
    fn mixed_numbers_compare_exactly_on_every_plan(
        before in prop::collection::vec(number(), 1..8),
        after in prop::collection::vec(number(), 8),
        needle in number(),
        indexed in any::<bool>(),
    ) {
        let db = db_with_values(&before);
        if indexed {
            db.property_index("p", "x").enable().expect("index");
        }
        // Rewrite every second node.
        let mut values = before;
        for i in (0..values.len()).step_by(2) {
            let id = db.find_nodes_by_property("p", "name", &PropertyValue::from(i.to_string()))[0];
            let props = PropertyMapBuilder::new().insert("x", after[i].clone()).build();
            db.update_node_with_valid_time(id, props, None).expect("update");
            values[i] = after[i].clone();
        }
        let lit = match &needle {
            Int(i) => i.to_string(),
            Float(f) => format!("{f:?}"),
            other => panic!("not a number: {other:?}"),
        };
        let pick = |keep: &dyn Fn(i128, i128) -> bool| -> Vec<usize> {
            (0..values.len())
                .filter(|&i| keep(doubled(&values[i]), doubled(&needle)))
                .collect()
        };
        for pattern in ["(n)", "(n:p)"] {
            let run = |op: &str| aql(&db, &format!("MATCH {pattern} WHERE n.x {op} RETURN n"));
            prop_assert_eq!(run(&format!("= {lit}")), pick(&|a, b| a == b));
            prop_assert_eq!(run(&format!("<> {lit}")), pick(&|a, b| a != b));
            prop_assert_eq!(run(&format!("IN [{lit}]")), pick(&|a, b| a == b));
            prop_assert_eq!(run(&format!("<= {lit}")), pick(&|a, b| a <= b));
            prop_assert_eq!(run(&format!("> {lit}")), pick(&|a, b| a > b));
        }
    }
}
