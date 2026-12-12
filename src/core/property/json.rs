//! JSON to property conversion. The HTTP and MCP surfaces use it.
//!
//! A JSON object is not a property value. The converter refuses it at
//! all depths. It never drops a value (Issue #3978).

use super::MAX_RECURSION_DEPTH;
use crate::core::error::{Error, StorageError};
use crate::core::{PropertyMap, PropertyMapBuilder, PropertyValue};
use std::collections::HashMap;
use std::sync::Arc;

/// Converts a JSON object to a [`PropertyMap`].
///
/// # Errors
///
/// - [`StorageError::InvalidProperty`] names the key of a value that does not
///   convert (see [`json_to_property_value`]). It is `INVALID_ARGUMENT`.
/// - [`StorageError::CapacityExceeded`] if the key interner is full. It is
///   `FAILED_PRECONDITION`.
pub fn json_to_property_map(
    json: &HashMap<String, serde_json::Value>,
) -> Result<PropertyMap, Error> {
    // Convert every value before the first key goes into the interner, so a
    // refused map uses no interner capacity.
    let values = json
        .iter()
        .map(|(key, value)| {
            json_to_property_value(value)
                .map(|pv| (key, pv))
                .map_err(|reason| {
                    Error::Storage(StorageError::InvalidProperty {
                        key: key.clone(),
                        reason,
                    })
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut builder = PropertyMapBuilder::new();
    for (key, pv) in values {
        builder = builder.try_insert(key.as_str(), pv)?;
    }
    Ok(builder.build())
}

/// Converts a JSON value to a [`PropertyValue`].
///
/// | JSON | Property value |
/// |------|----------------|
/// | null | `Null` |
/// | boolean | `Bool` |
/// | integer that fits in `i64` | `Int` |
/// | other number | `Float` |
/// | string | `String` |
/// | non-empty array of numbers only | `Vector` (`f32`) |
/// | other array | `Array` |
/// | object | error |
///
/// # Errors
///
/// - The value is an object, or an array holds an object at any depth.
/// - The arrays nest [`MAX_RECURSION_DEPTH`] levels or more.
/// - An array has more than
///   [`MAX_ARRAY_ELEMENTS`](super::MAX_ARRAY_ELEMENTS) elements, or a vector
///   has more than [`MAX_VECTOR_DIMENSIONS`](super::MAX_VECTOR_DIMENSIONS).
pub fn json_to_property_value(value: &serde_json::Value) -> Result<PropertyValue, String> {
    json_to_property_value_recursive(value, 0)
}

fn json_to_property_value_recursive(
    value: &serde_json::Value,
    depth: usize,
) -> Result<PropertyValue, String> {
    if depth >= MAX_RECURSION_DEPTH {
        return Err(format!(
            "Recursion limit exceeded (max {MAX_RECURSION_DEPTH})"
        ));
    }

    match value {
        serde_json::Value::Null => Ok(PropertyValue::Null),
        serde_json::Value::Bool(b) => Ok(PropertyValue::Bool(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(PropertyValue::Int(i))
            } else {
                n.as_f64()
                    .map(PropertyValue::Float)
                    .ok_or_else(|| "Invalid number format".to_string())
            }
        }
        serde_json::Value::String(s) => Ok(PropertyValue::String(Arc::from(s.as_str()))),
        serde_json::Value::Array(arr) => {
            // Check the array size first.
            if arr.len() > crate::core::property::MAX_ARRAY_ELEMENTS {
                return Err(format!(
                    "Array count {} exceeds maximum allowed {}",
                    arr.len(),
                    crate::core::property::MAX_ARRAY_ELEMENTS
                ));
            }

            if arr.iter().all(|v| v.is_number()) && !arr.is_empty() {
                // Early check for vector dimension limit before allocation
                if arr.len() > crate::core::property::MAX_VECTOR_DIMENSIONS {
                    return Err(format!(
                        "Vector dimension {} exceeds limit {}",
                        arr.len(),
                        crate::core::property::MAX_VECTOR_DIMENSIONS
                    ));
                }

                let floats: Result<Vec<f32>, String> = arr
                    .iter()
                    .map(|v| {
                        v.as_f64()
                            .map(|f| f as f32)
                            .ok_or_else(|| "Invalid float in array".to_string())
                    })
                    .collect();

                if let Ok(floats) = floats {
                    return Ok(PropertyValue::Vector(Arc::from(floats)));
                }
            }

            let values: Result<Vec<PropertyValue>, String> = arr
                .iter()
                .map(|v| json_to_property_value_recursive(v, depth + 1))
                .collect();
            Ok(PropertyValue::Array(Arc::new(values?)))
        }
        serde_json::Value::Object(_) => Err(
            "JSON objects are not supported. Use a string, number, boolean, null, \
                 or an array of these."
                .to_string(),
        ),
    }
}

#[cfg(test)]
mod tests;
