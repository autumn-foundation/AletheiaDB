//! Type conversion utilities for the HTTP API.
//!
//! This module converts the JSON values of a request to AletheiaDB's internal
//! types. `query_data.rs` prints the data of a response.

pub(crate) use crate::core::property::json::json_to_property_map;
use crate::http::query_data::NodeJson;
use crate::query::converter::ParameterValue;
use crate::query::ir::PredicateValue;
use std::collections::HashMap;
use std::sync::Arc;

/// Serialize a [`Node`](crate::core::Node) to the exact `{id, label, properties}`
/// JSON object the `POST /query` `GetNode` operation returns.
///
/// Extracted (Issue #3524) so the `POST /query` GetNode handler and the
/// autumn-web 0.5.0 migration-spike `GET /nodes/{id}` handler call the *same*
/// serializer — making the spike's HTTP↔MCP↔`POST /query` byte-parity test a
/// true equality assertion rather than a reimplementation. Behavior is
/// identical to the previous inline `json!` in `handle_get_node`.
///
/// # Errors
///
/// Returns an error string if a property value is too deeply nested (100
/// arrays or more, one in the other).
pub fn node_to_query_json(node: &crate::core::Node) -> Result<serde_json::Value, String> {
    serde_json::to_value(NodeJson(node)).map_err(|e| e.to_string())
}

/// Converts a JSON parameter map to AletheiaDB parameter values.
pub fn json_to_parameter_map(
    json: &HashMap<String, serde_json::Value>,
) -> Result<HashMap<String, ParameterValue>, String> {
    let mut params = HashMap::new();
    for (key, value) in json {
        params.insert(key.clone(), json_to_parameter_value(value)?);
    }
    Ok(params)
}

/// Converts a JSON value to a ParameterValue.
pub fn json_to_parameter_value(value: &serde_json::Value) -> Result<ParameterValue, String> {
    match value {
        serde_json::Value::Null => Ok(ParameterValue::Value(PredicateValue::Null)),
        serde_json::Value::Bool(b) => Ok(ParameterValue::Value(PredicateValue::Bool(*b))),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(ParameterValue::Value(PredicateValue::Int(i)))
            } else {
                let f = n
                    .as_f64()
                    .ok_or_else(|| "Invalid number format".to_string())?;
                Ok(ParameterValue::Value(PredicateValue::Float(f)))
            }
        }
        serde_json::Value::String(s) => {
            Ok(ParameterValue::Value(PredicateValue::String(s.clone())))
        }
        serde_json::Value::Array(arr) => {
            // Structural width cap (defense-in-depth, Issue #3426). This
            // mirrors the sibling property path's structural vector-dimension
            // bound (`json_to_property_value`): it bounds the converted
            // embedding allocation (the downstream `Arc<[f32]>`) and rejects
            // absurd dimensions early with a clear error.
            //
            // NOTE: this check runs *after* serde_json has already
            // materialized the full `Vec<serde_json::Value>` for the array, so
            // it does NOT bound peak parse-time memory for the request body --
            // that remains governed by `max_request_body_bytes`
            // (`DefaultBodyLimit`, Issue #3108 / #3424), exactly like the
            // post-parse property-path cap. The two limits are complementary:
            // the body-size limit bounds request bytes, this cap bounds the
            // embedding width we convert to.
            //
            // This path is non-recursive: a parameter array is ALWAYS
            // interpreted as a flat numeric embedding (a nested array or object
            // element yields the float error below, never a general list and
            // never deeper recursion), so depth is bounded at 1 by construction
            // and `MAX_VECTOR_DIMENSIONS` is the single, semantically-precise
            // structural cap. Unlike the sibling property path, which can also
            // produce a generic `Array` and therefore needs the broader
            // `MAX_ARRAY_ELEMENTS` bound, that cap would be provably unreachable
            // here: the compile-time invariant below guarantees
            // `MAX_VECTOR_DIMENSIONS < MAX_ARRAY_ELEMENTS`, so the vector cap
            // always rejects first. The assert makes the invariant explicit at
            // the check site (enforced in every build, not just tests) so nobody
            // re-adds a redundant array-elements check should the constants ever
            // drift.
            const {
                assert!(
                    crate::core::property::MAX_VECTOR_DIMENSIONS
                        < crate::core::property::MAX_ARRAY_ELEMENTS
                )
            };
            if arr.len() > crate::core::property::MAX_VECTOR_DIMENSIONS {
                return Err(format!(
                    "Vector dimension {} exceeds limit {}",
                    arr.len(),
                    crate::core::property::MAX_VECTOR_DIMENSIONS
                ));
            }

            // Check if it's an embedding (vector of floats)
            let floats: Result<Vec<f32>, String> = arr
                .iter()
                .map(|v| {
                    v.as_f64()
                        .map(|f| f as f32)
                        .ok_or_else(|| "Invalid float in embedding array".to_string())
                })
                .collect();

            match floats {
                Ok(f) => Ok(ParameterValue::Embedding(Arc::from(f))),
                Err(e) => Err(e),
            }
        }
        serde_json::Value::Object(_) => {
            Err("Objects are not supported as parameter values".to_string())
        }
    }
}

#[cfg(test)]
mod tests;
