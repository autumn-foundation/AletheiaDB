//! Tests for the JSON to property converter (Issue #3978).

use super::*;
use crate::core::error::{Error, StorageError};
use crate::core::error_code::ErrorCode;
use crate::core::interning::GLOBAL_INTERNER;
use proptest::prelude::*;
use serde_json::{Value, json};

fn map_of(value: Value) -> HashMap<String, Value> {
    serde_json::from_value(value).expect("a JSON object")
}

/// Returns the key and reason of an `InvalidProperty` error.
fn invalid_property(err: &Error) -> (&str, &str) {
    match err {
        Error::Storage(StorageError::InvalidProperty { key, reason }) => (key, reason),
        other => panic!("expected InvalidProperty, got {other:?}"),
    }
}

#[test]
fn scalars_and_arrays_convert() {
    let map = json_to_property_map(&map_of(json!({
        "s": "x", "i": 1, "f": 1.5, "b": true, "n": null,
        "mixed": [1, "a"], "nums": [1, 2], "empty": []
    })))
    .expect("valid properties");
    assert_eq!(map.len(), 8);
    assert_eq!(
        map.get("mixed")
            .and_then(PropertyValue::as_array)
            .map(<[_]>::len),
        Some(2)
    );
    assert_eq!(
        map.get("nums").and_then(PropertyValue::as_vector),
        Some(&[1.0, 2.0][..])
    );
    assert_eq!(
        map.get("empty")
            .and_then(PropertyValue::as_array)
            .map(<[_]>::len),
        Some(0)
    );
}

#[test]
fn object_value_is_refused() {
    assert!(json_to_property_value(&json!({"lang": "en"})).is_err());
}

#[test]
fn object_in_array_is_refused_not_dropped() {
    assert!(json_to_property_value(&json!([1, {"x": 1}])).is_err());
    assert!(json_to_property_value(&json!([{"x": 1}])).is_err());
    assert!(json_to_property_value(&json!([[1], [{"x": 1}]])).is_err());
}

#[test]
fn map_error_names_the_key_and_is_invalid_argument() {
    let err =
        json_to_property_map(&map_of(json!({"meta": {"lang": "en"}}))).expect_err("object refused");
    let (key, reason) = invalid_property(&err);
    assert_eq!(key, "meta");
    assert!(reason.contains("object"), "{reason}");
    assert_eq!(err.code(), ErrorCode::InvalidArgument);
    assert!(!err.is_retriable());
}

#[test]
fn map_error_names_the_key_for_an_object_in_an_array() {
    let err = json_to_property_map(&map_of(json!({"tags": [1, {"x": 1}]})))
        .expect_err("object in array refused");
    assert_eq!(invalid_property(&err).0, "tags");
}

#[test]
fn map_error_names_the_key_for_a_too_deep_array() {
    let mut deep = json!(1);
    for _ in 0..=MAX_RECURSION_DEPTH {
        deep = json!([deep]);
    }
    let err = json_to_property_map(&map_of(json!({ "deep": deep }))).expect_err("too deep");
    let (key, reason) = invalid_property(&err);
    assert_eq!(key, "deep");
    assert!(reason.contains("Recursion limit"), "{reason}");
}

#[test]
fn u64_above_i64_max_is_a_float() {
    let pv = json_to_property_value(&json!(u64::MAX)).expect("converts");
    assert!(
        matches!(pv, PropertyValue::Float(f) if f == u64::MAX as f64),
        "{pv:?}"
    );
}

#[test]
fn refused_map_interns_no_key() {
    // Many good keys, so map order cannot put all of them after "bad".
    let keys: Vec<String> = (0..20)
        .map(|i| format!("issue_3978_unused_key_{i}"))
        .collect();
    let mut json: HashMap<String, Value> = keys.iter().map(|k| (k.clone(), json!(1))).collect();
    json.insert("bad".to_string(), json!({"x": 1}));
    assert!(json_to_property_map(&json).is_err());
    for key in &keys {
        assert!(
            !GLOBAL_INTERNER.contains(key),
            "a refused map interned '{key}'"
        );
    }
}

fn contains_object(value: &Value) -> bool {
    match value {
        Value::Object(_) => true,
        Value::Array(items) => items.iter().any(contains_object),
        _ => false,
    }
}

/// True if `pv` holds exactly the data of `json`: same kinds, same order,
/// no element lost. A vector element is compared as `f32`.
fn same_data(json: &Value, pv: &PropertyValue) -> bool {
    match (json, pv) {
        (Value::Null, PropertyValue::Null) => true,
        (Value::Bool(a), PropertyValue::Bool(b)) => a == b,
        (Value::Number(n), PropertyValue::Int(i)) => n.as_i64() == Some(*i),
        (Value::Number(n), PropertyValue::Float(f)) => {
            n.as_i64().is_none() && n.as_f64() == Some(*f)
        }
        (Value::String(a), PropertyValue::String(b)) => a.as_str() == b.as_ref(),
        (Value::Array(items), PropertyValue::Vector(v)) => {
            !items.is_empty()
                && items.len() == v.len()
                && items
                    .iter()
                    .zip(v.iter())
                    .all(|(j, f)| j.as_f64().map(|x| x as f32) == Some(*f))
        }
        (Value::Array(items), PropertyValue::Array(values)) => {
            items.len() == values.len()
                && items
                    .iter()
                    .zip(values.iter())
                    .all(|(j, p)| same_data(j, p))
        }
        _ => false,
    }
}

fn arb_leaf() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        any::<f64>()
            .prop_filter("finite", |f| f.is_finite())
            .prop_map(Value::from),
        "[a-z]{0,4}".prop_map(Value::from),
    ]
}

/// JSON with no object at any depth.
fn arb_json_no_object() -> impl Strategy<Value = Value> {
    arb_leaf().prop_recursive(4, 32, 4, |inner| {
        prop::collection::vec(inner, 0..4).prop_map(Value::Array)
    })
}

fn arb_json() -> impl Strategy<Value = Value> {
    arb_leaf().prop_recursive(4, 32, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::hash_map("[a-z]{1,3}", inner, 0..3)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

proptest! {
    /// A value converts if and only if it has no object.
    #[test]
    fn converts_iff_no_object(value in arb_json()) {
        let converted = json_to_property_value(&value);
        prop_assert_eq!(converted.is_ok(), !contains_object(&value));
        if let Ok(pv) = converted {
            prop_assert!(same_data(&value, &pv), "{value} -> {pv:?}");
        }
    }

    /// A value with no object always converts and keeps all of its data.
    #[test]
    fn value_without_object_keeps_all_data(value in arb_json_no_object()) {
        let pv = json_to_property_value(&value).expect("no object converts");
        prop_assert!(same_data(&value, &pv), "{value} -> {pv:?}");
    }
}
