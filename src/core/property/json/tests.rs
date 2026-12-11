//! Tests for the JSON to property converter (Issue #3978).

use super::*;
use crate::core::error::{Error, StorageError};
use crate::core::error_code::ErrorCode;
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
    for _ in 0..=MAX_JSON_RECURSION_DEPTH {
        deep = json!([deep]);
    }
    let err = json_to_property_map(&map_of(json!({ "deep": deep }))).expect_err("too deep");
    let (key, reason) = invalid_property(&err);
    assert_eq!(key, "deep");
    assert!(reason.contains("Recursion limit"), "{reason}");
}

fn contains_object(value: &Value) -> bool {
    match value {
        Value::Object(_) => true,
        Value::Array(items) => items.iter().any(contains_object),
        _ => false,
    }
}

fn json_leaves(value: &Value) -> usize {
    match value {
        Value::Array(items) => items.iter().map(json_leaves).sum(),
        _ => 1,
    }
}

fn property_leaves(value: &PropertyValue) -> usize {
    if let Some(items) = value.as_array() {
        items.iter().map(property_leaves).sum()
    } else if let Some(v) = value.as_vector() {
        v.len()
    } else {
        1
    }
}

fn arb_json() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        "[a-z]{0,4}".prop_map(Value::from),
    ];
    leaf.prop_recursive(4, 32, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::hash_map("[a-z]{1,3}", inner, 0..3)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

proptest! {
    /// A value converts if and only if it has no object, and a
    /// converted value keeps every element.
    #[test]
    fn converts_iff_no_object_and_keeps_every_element(value in arb_json()) {
        match json_to_property_value(&value) {
            Ok(pv) => {
                prop_assert!(!contains_object(&value));
                prop_assert_eq!(property_leaves(&pv), json_leaves(&value));
            }
            Err(_) => prop_assert!(contains_object(&value)),
        }
    }
}
