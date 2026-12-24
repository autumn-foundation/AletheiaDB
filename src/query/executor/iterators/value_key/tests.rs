use super::*;
use PropertyValue::{Array, Bool, Bytes, Float, Int, Null, Vector};
use proptest::prelude::*;

fn same(a: &PropertyValue, b: &PropertyValue) -> bool {
    ValueKey::new(a) == ValueKey::new(b)
}

fn list(items: Vec<PropertyValue>) -> PropertyValue {
    Array(Arc::new(items))
}

#[test]
fn equivalent_values_share_a_key() {
    for (a, b) in [
        (Int(2), Float(2.0)),
        (Int(0), Float(-0.0)),
        (Float(0.0), Float(-0.0)),
        (Float(f64::NAN), Float(-f64::NAN)),
        (Int(i64::MIN), Float(i64::MIN as f64)),
        (Float(f64::INFINITY), Float(f64::INFINITY)),
        (PropertyValue::from("a"), PropertyValue::from("a")),
        (Bytes(Arc::from([1, 2])), Bytes(Arc::from([1, 2]))),
        (list(vec![Int(1), Null]), list(vec![Float(1.0), Null])),
        (
            Vector(Arc::from([0.0, 1.5, f32::NAN])),
            Vector(Arc::from([-0.0, 1.5, -f32::NAN])),
        ),
    ] {
        assert!(same(&a, &b), "{a:?} and {b:?}");
    }
    assert_eq!(ValueKey::from_property(None), ValueKey::new(&Null));
}

#[test]
fn sparse_vectors_compare_by_content() {
    let sparse = |value: f32| {
        let v = crate::core::vector::SparseVec::new(vec![1, 3], vec![value, 2.0], 5).unwrap();
        PropertyValue::SparseVector(Arc::new(v))
    };
    assert!(same(&sparse(1.0), &sparse(1.0)));
    assert!(!same(&sparse(1.0), &sparse(1.5)));
}

#[test]
fn different_values_have_different_keys() {
    for (a, b) in [
        (Int(2), Float(2.5)),
        (Int(2), PropertyValue::from("2")),
        (Int(1), Bool(true)),
        (Int(0), Null),
        (Float(f64::INFINITY), Float(f64::NEG_INFINITY)),
        (Float(f64::INFINITY), Float(f64::NAN)),
        // 2^63 is one more than the largest `i64`.
        (Int(i64::MAX), Float(9_223_372_036_854_775_808.0)),
        // Exact, not rounded to `f64`.
        (Int((1 << 53) + 1), Float(9_007_199_254_740_992.0)),
        (Bytes(Arc::from([1])), Bytes(Arc::from([2]))),
        (list(vec![Int(1), Int(2)]), list(vec![Int(2), Int(1)])),
        (list(vec![Int(1)]), Int(1)),
        (list(vec![]), Null),
        (Vector(Arc::from([1.0])), Vector(Arc::from([1.5]))),
        (Vector(Arc::from([1.0])), list(vec![Float(1.0)])),
    ] {
        assert!(!same(&a, &b), "{a:?} and {b:?}");
    }
}

/// `DISTINCT` and `ORDER BY` agree: two values share a key exactly when neither
/// sorts before the other.
#[test]
fn keys_agree_with_the_sort_order() {
    let mut values = vec![
        Null,
        Bool(false),
        Bool(true),
        Int(0),
        Int(1),
        Int((1 << 53) + 1),
        Int(i64::MAX),
        Int(i64::MIN),
        Float(-0.0),
        Float(0.0),
        Float(1.0),
        Float(1.5),
        Float(9_007_199_254_740_992.0),
        Float(9_223_372_036_854_775_808.0),
        Float(i64::MIN as f64),
        Float(f64::INFINITY),
        Float(f64::NAN),
        Float(-f64::NAN),
        PropertyValue::from("1"),
        Bytes(Arc::from([1])),
        Vector(Arc::from([0.0, 1.0])),
        Vector(Arc::from([-0.0, 1.0])),
    ];
    let lists: Vec<_> = values.iter().map(|v| list(vec![v.clone()])).collect();
    values.extend(lists);
    for a in &values {
        for b in &values {
            assert_eq!(same(a, b), a.total_order(b).is_eq(), "{a:?} and {b:?}");
        }
    }
}

proptest! {
    /// Within `±2^53`, where `f64` is exact, the key agrees with numeric `=`.
    #[test]
    fn numeric_keys_agree_with_numeric_equality(
        i in -(1i64 << 53)..=(1i64 << 53),
        delta in prop_oneof![Just(0.0), Just(0.5), Just(1.0)],
    ) {
        let f = i as f64 + delta;
        prop_assert_eq!(same(&Int(i), &Float(f)), i as f64 == f);
    }
}
