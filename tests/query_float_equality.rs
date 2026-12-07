//! `WHERE n.x = <float>` uses exact IEEE 754 equality in AQL, Cypher and SQL.
//!
//! The shared evaluator compared floats with `(a - b).abs() < f64::EPSILON`.
//! That tolerance is absolute, so it was wrong at both ends: near zero it is
//! wider than the values, so `1e-300 = 2e-300` matched, and above 2.0 it is
//! smaller than one ULP, so it was exact anyway. It also disagreed with the
//! fused label + equality scan, `PropertyValue`'s `==` and multi-pattern
//! Cypher, which were all exact, so whether a query matched depended on the
//! plan. Found by battle testing.

use aletheiadb::AletheiaDB;
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};
use proptest::prelude::*;

/// One node per value, labelled `p`, with `name` = its index and `x` = value.
fn db_with(values: &[f64]) -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    for (i, v) in values.iter().enumerate() {
        let props = PropertyMapBuilder::new()
            .insert("name", i.to_string())
            .insert("x", PropertyValue::Float(*v))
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
        prop_assert_eq!(aql(&db, &format!("MATCH (n) WHERE n.x = {b} RETURN n")), want.clone());
        prop_assert_eq!(aql(&db, &format!("MATCH (n:p) WHERE n.x = {b} RETURN n")), want.clone());
        prop_assert_eq!(aql(&db, &format!("MATCH (n) WHERE n.x IN [{b}] RETURN n")), want);
        prop_assert_eq!(aql(&db, &format!("MATCH (n) WHERE n.x <> {b} RETURN n")), not_want);
    }
}
