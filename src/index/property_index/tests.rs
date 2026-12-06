use super::*;
use proptest::prelude::*;

fn any_value() -> impl Strategy<Value = Option<PropertyValue>> {
    prop_oneof![
        Just(None),
        Just(Some(PropertyValue::Null)),
        any::<bool>().prop_map(|b| Some(PropertyValue::Bool(b))),
        (0i64..3).prop_map(|i| Some(PropertyValue::Int(i))),
        prop_oneof![Just(0.0f64), Just(-0.0), Just(f64::NAN), Just(1.0)]
            .prop_map(|f| Some(PropertyValue::Float(f))),
        "[ab]{0,2}".prop_map(|s| Some(PropertyValue::from(s.as_str()))),
        Just(Some(PropertyValue::Bytes(Arc::from(&b"a"[..])))),
    ]
}

proptest! {
    /// `same_value_key` agrees with a compare of `value_key` results.
    #[test]
    fn same_value_key_matches_value_key(a in any_value(), b in any_value()) {
        let want = a.as_ref().and_then(value_key) == b.as_ref().and_then(value_key);
        prop_assert_eq!(same_value_key(a.as_ref(), b.as_ref()), want);
    }
}

#[test]
fn same_value_key_is_true_for_one_shared_string() {
    let v = PropertyValue::from("x");
    assert!(same_value_key(Some(&v), Some(&v.clone())));
}
