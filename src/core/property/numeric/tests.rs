use super::*;
use proptest::prelude::*;

const P53: i64 = 1 << 53;

#[test]
fn compares_at_the_edges_of_the_i64_range() {
    let cases = [
        (i64::MAX, TWO_POW_63, Some(Ordering::Less)),
        (i64::MIN, -TWO_POW_63, Some(Ordering::Equal)),
        (i64::MIN, (-TWO_POW_63).next_down(), Some(Ordering::Greater)),
        (i64::MAX, f64::INFINITY, Some(Ordering::Less)),
        (i64::MIN, f64::NEG_INFINITY, Some(Ordering::Greater)),
        (0, f64::NAN, None),
        (0, -0.0, Some(Ordering::Equal)),
        (0, 5e-324, Some(Ordering::Less)),
        (0, -5e-324, Some(Ordering::Greater)),
        (-1, -1.5, Some(Ordering::Greater)),
        (1, 1.5, Some(Ordering::Less)),
        (P53 + 1, P53 as f64, Some(Ordering::Greater)),
    ];
    for (int, float, want) in cases {
        assert_eq!(cmp_int_float(int, float), want, "{int} vs {float:?}");
    }
}

#[test]
fn conversions_reject_a_changed_value() {
    assert_eq!(int_to_float(P53), Some(P53 as f64));
    assert_eq!(int_to_float(P53 + 1), None);
    assert_eq!(int_to_float(i64::MAX), None);
    assert_eq!(float_to_int(30.0), Some(30));
    assert_eq!(float_to_int(-0.0), Some(0));
    for f in [0.5, f64::NAN, f64::INFINITY, TWO_POW_63] {
        assert_eq!(float_to_int(f), None, "{f:?}");
    }
}

#[test]
fn query_eq_coerces_numbers_only() {
    use PropertyValue::{Bool, Float, Int};
    assert!(query_eq(&Int(30), &Float(30.0)));
    assert!(query_eq(&Float(30.0), &Int(30)));
    assert!(!query_eq(&Int(1), &Bool(true)));
    assert!(!query_eq(&Int(30), &PropertyValue::from("30")));
    assert!(!query_eq(&Float(f64::NAN), &Float(f64::NAN)));
}

proptest! {
    /// Halves up to 2^52 double to an exact `i128`, which gives an oracle.
    #[test]
    fn matches_exact_integer_arithmetic(half in -(1i64 << 53)..(1i64 << 53), delta in -2i64..=2) {
        let float = half as f64 / 2.0;
        let int = half / 2 + delta;
        prop_assert_eq!(
            cmp_int_float(int, float),
            Some((i128::from(int) * 2).cmp(&i128::from(half)))
        );
    }

    /// Any float with magnitude in the integer range, against its neighbours.
    #[test]
    fn matches_i128_for_large_floats(int in any::<i64>(), delta in -2i64..=2) {
        let float = int as f64;
        let near = int.saturating_add(delta);
        prop_assert_eq!(cmp_int_float(near, float), Some(i128::from(near).cmp(&(float as i128))));
    }
}
