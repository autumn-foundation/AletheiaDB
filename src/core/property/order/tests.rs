use super::*;
use crate::core::vector::SparseVec;
use proptest::prelude::*;

fn float(f: f64) -> PropertyValue {
    PropertyValue::Float(f)
}

fn int(i: i64) -> PropertyValue {
    PropertyValue::Int(i)
}

fn array(values: Vec<PropertyValue>) -> PropertyValue {
    PropertyValue::array(values)
}

fn sparse(indices: Vec<u32>, values: Vec<f32>, dimension: u32) -> PropertyValue {
    PropertyValue::sparse_vector(SparseVec::new(indices, values, dimension).unwrap())
}

/// Every pair of a list written in ascending order compares as its positions.
#[test]
fn values_order_by_type_then_value() {
    let ascending = [
        array(vec![]),
        array(vec![array(vec![int(9)]), int(1)]),
        array(vec!["a".into()]),
        array(vec![int(1)]),
        array(vec![int(1), "z".into()]),
        array(vec![int(1), int(0)]),
        array(vec![float(1.5)]),
        array(vec![PropertyValue::Null]),
        PropertyValue::vector([1.0_f32]),
        PropertyValue::vector([1.0_f32, -5.0]),
        PropertyValue::vector([2.0_f32]),
        sparse(vec![1], vec![2.0], 4),
        sparse(vec![1], vec![3.0], 4),
        sparse(vec![2], vec![1.0], 4),
        sparse(vec![0], vec![1.0], 5),
        PropertyValue::bytes([1_u8]),
        PropertyValue::bytes([1_u8, 0]),
        "".into(),
        "10".into(),
        "9".into(),
        false.into(),
        true.into(),
        float(f64::NEG_INFINITY),
        int(i64::MIN),
        float(-1.5),
        int(-1),
        float(-0.5),
        int(0),
        float(0.5),
        int(1),
        int(i64::MAX),
        float(9_223_372_036_854_775_808.0),
        float(f64::INFINITY),
        float(f64::NAN),
        PropertyValue::Null,
    ];
    for (i, a) in ascending.iter().enumerate() {
        for (j, b) in ascending.iter().enumerate() {
            assert_eq!(a.total_order(b), i.cmp(&j), "{a:?} against {b:?}");
        }
    }
}

#[test]
fn equal_numbers_of_either_type_tie() {
    for (a, b) in [
        (int(3), float(3.0)),
        (int(0), float(-0.0)),
        (float(0.0), float(-0.0)),
        (int(i64::MIN), float(i64::MIN as f64)),
        (float(f64::NAN), float(-f64::NAN)),
    ] {
        assert_eq!(a.total_order(&b), Ordering::Equal, "{a:?} against {b:?}");
        assert_eq!(b.total_order(&a), Ordering::Equal, "{b:?} against {a:?}");
    }
}

#[test]
fn integers_above_two_to_the_53_compare_exactly_with_floats() {
    let two_53 = 1_i64 << 53;
    let f = float(two_53 as f64);
    assert_eq!(int(two_53).total_order(&f), Ordering::Equal);
    assert_eq!(int(two_53 + 1).total_order(&f), Ordering::Greater);
    assert_eq!(f.total_order(&int(two_53 + 1)), Ordering::Less);
}

#[test]
fn a_missing_key_and_a_stored_null_tie_and_go_last_or_first() {
    let null = PropertyValue::Null;
    let one = int(1);
    let order = PropertyValue::sort_key_order;
    for descending in [false, true] {
        assert_eq!(order(None, Some(&null), descending), Ordering::Equal);
        assert_eq!(order(Some(&null), None, descending), Ordering::Equal);
    }
    for missing in [None, Some(&null)] {
        assert_eq!(order(missing, Some(&one), false), Ordering::Greater);
        assert_eq!(order(Some(&one), missing, false), Ordering::Less);
        assert_eq!(order(missing, Some(&one), true), Ordering::Less);
        assert_eq!(order(Some(&one), missing, true), Ordering::Greater);
    }
}

#[test]
fn deeply_nested_arrays_do_not_overflow_the_stack() {
    let nest = |leaf: PropertyValue| (0..200_000).fold(leaf, |v, _| array(vec![v]));
    let (one, two) = (nest(int(1)), nest(int(2)));
    assert_eq!(one.total_order(&two), Ordering::Less);
    assert_eq!(one.total_order(&nest(int(1))), Ordering::Equal);
}

/// Values of every type, drawn from small ranges so that ties and near-ties
/// are common.
fn arb_value() -> impl Strategy<Value = PropertyValue> {
    let two_53 = 1_i64 << 53;
    let leaf = prop_oneof![
        1 => Just(PropertyValue::Null),
        2 => any::<bool>().prop_map(PropertyValue::from),
        4 => (-3_i64..4).prop_map(int),
        3 => (two_53 - 2..two_53 + 3).prop_map(int),
        2 => prop::sample::select(vec![i64::MIN, i64::MIN + 1, i64::MAX - 1, i64::MAX]).prop_map(int),
        4 => (-6_i64..7).prop_map(|n| float(n as f64 / 2.0)),
        3 => (two_53 - 2..two_53 + 3).prop_map(|n| float(n as f64)),
        3 => prop::sample::select(vec![
            f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.0,
            i64::MAX as f64, i64::MIN as f64,
        ])
        .prop_map(float),
        3 => "[a-b0-1]{0,2}".prop_map(PropertyValue::from),
        1 => prop::collection::vec(0_u8..3, 0..3).prop_map(PropertyValue::bytes),
        1 => prop::collection::vec(
            prop::sample::select(vec![f32::NAN, -0.0, 0.0, 1.0]), 0..3,
        )
        .prop_map(PropertyValue::vector),
        1 => (0_u32..2, 1_u8..3, 2_u32..4).prop_map(|(i, v, d)| sparse(vec![i], vec![f32::from(v)], d)),
    ];
    leaf.prop_recursive(3, 12, 3, |inner| {
        prop::collection::vec(inner, 0..4).prop_map(array)
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4096))]

    /// The two laws of a total order; `Ordering` gives totality.
    #[test]
    fn the_order_is_total(a in arb_value(), b in arb_value(), c in arb_value()) {
        prop_assert_eq!(a.total_order(&a), Ordering::Equal);
        prop_assert_eq!(a.total_order(&b), b.total_order(&a).reverse());
        if a.total_order(&b).is_le() && b.total_order(&c).is_le() {
            prop_assert!(a.total_order(&c).is_le());
            if a.total_order(&c).is_eq() {
                prop_assert!(a.total_order(&b).is_eq() && b.total_order(&c).is_eq());
            }
        }
    }
}
