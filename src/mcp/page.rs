//! Direct serialization of the typed rows in a tool response.
//!
//! A page of nodes or edges is built as typed rows. Turning those rows into a
//! [`Value`] first copies every key and string into a tree that is dropped as
//! soon as it is printed. [`PageBody`] prints the rows straight from their
//! types.
//!
//! The text must stay what printing the `Value` gives. A `Value` object keeps
//! its keys sorted and holds each `f32` as an `f64`, so the row types in
//! `tools.rs` declare their fields in alphabetical order and use the
//! `serialize_with` functions here. `page/tests.rs` compares both paths for
//! each row type.

use std::collections::HashMap;

use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::tools::NodeResponse;

/// The body of a page response: the object `fields`, plus `rows` under `key`.
pub(super) struct PageBody<'a, T> {
    fields: Map<String, Value>,
    key: &'static str,
    rows: &'a [T],
}

impl<'a, T: Serialize> PageBody<'a, T> {
    /// A `fields` that is not an object counts as empty. The rows replace a
    /// value that `fields` holds under `key`.
    pub(super) fn new(fields: Value, key: &'static str, rows: &'a [T]) -> Self {
        let mut fields = match fields {
            Value::Object(fields) => fields,
            _ => Map::new(),
        };
        // The null holds the place of the rows, so they print where the map
        // orders their key.
        fields.insert(key.to_owned(), Value::Null);
        Self { fields, key, rows }
    }
}

impl<T: Serialize> Serialize for PageBody<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.fields.len()))?;
        for (key, value) in &self.fields {
            if key == self.key {
                map.serialize_entry(key, self.rows)?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

/// A row of a namespace-scoped `traverse`, which has no path or depth.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ScopedTraversalResult {
    pub(super) node: NodeResponse,
}

/// Serialize a property map in key order.
pub(super) fn sorted_properties<S: Serializer>(
    properties: &HashMap<String, Value>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut entries: Vec<(&String, &Value)> = properties.iter().collect();
    entries.sort_unstable_by_key(|(key, _)| *key);
    serializer.collect_map(entries)
}

/// Serialize through a [`Value`], for a type whose fields are not in
/// alphabetical order.
pub(super) fn via_value<T: Serialize, S: Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serde_json::to_value(value)
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

/// Serialize an `f32` with the digits a [`Value`] prints for it.
pub(super) fn f32_as_f64<S: Serializer>(value: &f32, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(f64::from(*value))
}

/// [`f32_as_f64`] for an optional score.
pub(super) fn opt_f32_as_f64<S: Serializer>(
    value: &Option<f32>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value.map(f64::from).serialize(serializer)
}

#[cfg(test)]
mod tests;
