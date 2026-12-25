//! Direct serialization of the typed rows in a tool response.
//!
//! A page of nodes or edges is built as typed rows. Turning those rows into a
//! [`Value`] first copies every key and string into a tree that is dropped as
//! soon as it is printed. [`PageBody`] prints the rows straight from their
//! types.
//!
//! The text must stay what printing the `Value` gives. A `Value` object keeps
//! its keys sorted and holds each `f32` as an `f64`, so the row types in
//! `tools.rs` and here declare their fields in alphabetical order and use the
//! `serialize_with` functions here. `page/tests.rs` compares both paths for
//! each row type.

use std::collections::HashMap;

use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::tools::NodeResponse;
use crate::core::ChangeRecord;
use crate::core::temporal::{TIMESTAMP_MAX, TimeRange, Timestamp, time};
use crate::query::VersionInfo;

/// The body of a response: the object `fields`, plus `rows` under `key`.
///
/// `rows` is a list of typed rows, or one typed entity.
pub(super) struct PageBody<'a, T: ?Sized> {
    fields: Map<String, Value>,
    key: &'static str,
    rows: &'a T,
}

impl<'a, T: Serialize + ?Sized> PageBody<'a, T> {
    /// A `fields` that is not an object counts as empty. The rows replace a
    /// value that `fields` holds under `key`.
    pub(super) fn new(fields: Value, key: &'static str, rows: &'a T) -> Self {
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

impl<T: Serialize + ?Sized> Serialize for PageBody<'_, T> {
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

/// A changefeed row, the same for `list_changes` and `await_changes`
/// (Issue #3375).
// Fields are in alphabetical order: see the module docs.
#[derive(Serialize)]
pub(super) struct ChangeRow<'a> {
    change_type: &'static str,
    entity_id: u64,
    kind: &'static str,
    label: &'a str,
    namespace: &'a str,
    transaction_time: IsoTime,
    transaction_time_range: IsoRange,
    valid_time_range: IsoRange,
    version_id: u64,
}

impl<'a> From<&'a ChangeRecord> for ChangeRow<'a> {
    fn from(record: &'a ChangeRecord) -> Self {
        Self {
            change_type: record.change_type.as_str(),
            entity_id: record.entity_id,
            kind: record.kind.as_str(),
            label: &record.label,
            namespace: record.namespace.as_str(),
            transaction_time: IsoTime(record.transaction_time()),
            transaction_time_range: record.transaction_time_range.into(),
            valid_time_range: record.valid_time_range.into(),
            version_id: record.version_id,
        }
    }
}

/// A time range in ISO 8601.
#[derive(Serialize)]
struct IsoRange {
    end: IsoTime,
    start: IsoTime,
}

impl From<TimeRange> for IsoRange {
    fn from(range: TimeRange) -> Self {
        Self {
            end: IsoTime(range.end()),
            start: IsoTime(range.start()),
        }
    }
}

/// A timestamp that prints as [`time::to_iso8601`] does.
struct IsoTime(Timestamp);

impl Serialize for IsoTime {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&time::to_iso8601(self.0))
    }
}

/// One version in a `get_node_history` or `get_edge_history` response.
// Fields are in alphabetical order: see the module docs.
#[derive(Serialize)]
pub(super) struct VersionRow<'a> {
    label: &'a str,
    #[serde(serialize_with = "sorted_properties")]
    properties: HashMap<String, Value>,
    /// Left out when the write gave none, never a made-up default
    /// (Issue #3224).
    #[serde(skip_serializing_if = "Option::is_none")]
    provenance: Option<Value>,
    transaction_from: MicrosText,
    /// `null` while the version is the recorded one.
    transaction_to: Option<MicrosText>,
    valid_from: MicrosText,
    /// `null` while the version is valid.
    valid_to: Option<MicrosText>,
    version_id: u64,
    version_number: u64,
}

impl<'a> VersionRow<'a> {
    /// `properties` are the properties of `info`, rendered as JSON.
    pub(super) fn new(info: &'a VersionInfo, properties: HashMap<String, Value>) -> Self {
        let valid_time = info.temporal.valid_time();
        let transaction_time = info.temporal.transaction_time();
        Self {
            label: &info.label,
            properties,
            provenance: info.provenance.as_ref().map(|bundle| json!(bundle)),
            transaction_from: MicrosText(transaction_time.start()),
            transaction_to: MicrosText::closed_end(transaction_time.end()),
            valid_from: MicrosText(valid_time.start()),
            valid_to: MicrosText::closed_end(valid_time.end()),
            version_id: info.version_id.as_u64(),
            version_number: info.version_number,
        }
    }
}

/// A timestamp that prints as a string of microseconds since the epoch.
struct MicrosText(Timestamp);

impl MicrosText {
    /// The end of a range, or `None` if the range is open.
    fn closed_end(end: Timestamp) -> Option<Self> {
        (end != TIMESTAMP_MAX).then_some(Self(end))
    }
}

impl Serialize for MicrosText {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0.wallclock())
    }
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
