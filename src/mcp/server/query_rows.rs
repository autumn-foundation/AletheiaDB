//! Prints the rows of a `query` response straight from the query result.
//!
//! The text is what printing the rows as a [`serde_json::Value`] gives: the
//! fields of an object are in name order, and an `f32` prints as an `f64`.
//! `query_rows_tests.rs` compares the two.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use serde::ser::{Serialize, Serializer};

use super::AletheiaMcpServer;
use crate::core::namespace::is_reserved_property_key;
use crate::core::{GLOBAL_INTERNER, InternedString, PropertyMap, PropertyValue};
use crate::query::executor::{EntityId, EntityResult, QueryRow};

/// The rows of a response, as a list.
pub(super) struct QueryRows<'a> {
    pub(super) server: &'a AletheiaMcpServer,
    pub(super) rows: &'a [QueryRow],
}

impl<'a> QueryRows<'a> {
    fn iter(&self) -> impl ExactSizeIterator<Item = RowJson<'a>> {
        let server = self.server;
        self.rows.iter().map(move |row| RowJson { server, row })
    }

    /// The names of the columns, or `None` when no row is computed and the
    /// rows have the fixed entity columns.
    ///
    /// A row of several variables (#549) names each variable, then its scalar
    /// columns, then the score of a ranked row. An aggregate or projected row
    /// (#558) names the entity that `RETURN` lists beside its columns, then the
    /// columns.
    pub(super) fn computed_columns(&self) -> Option<Vec<String>> {
        let row = self
            .rows
            .iter()
            .find(|row| row.bindings.is_some() || row.columns.is_some())?;
        let mut names: Vec<String> = match &row.bindings {
            Some(bindings) => bindings.iter().map(|(name, _)| name.clone()).collect(),
            None => row.entity_names.clone(),
        };
        names.extend(row.columns.iter().flatten().map(|(name, _)| name.clone()));
        let ranked = row.bindings.is_some() && row.score.is_some();
        if ranked && !names.iter().any(|name| name == "score") {
            names.push("score".to_string());
        }
        Some(names)
    }

    /// The size that the refusal of a `body` over `cap` reports: that of the
    /// compact rows up to the first one that passes the cap, else that of the
    /// whole body.
    pub(super) fn bytes_over(&self, cap: usize, body: &impl Serialize) -> usize {
        let mut size = ByteCount(0);
        for row in self.iter() {
            // `ByteCount` takes every write.
            let _ = serde_json::to_writer(&mut size, &row);
            if size.0 > cap {
                return size.0;
            }
        }
        let mut size = ByteCount(0);
        let _ = serde_json::to_writer_pretty(&mut size, body);
        size.0
    }
}

impl Serialize for QueryRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

/// Print `body` with indentation. An I/O error means that the text is longer
/// than `cap` bytes (`0` = no cap); no more than `cap` bytes were kept.
pub(super) fn print_within(cap: usize, body: &impl Serialize) -> serde_json::Result<String> {
    let mut out = CappedText {
        text: Vec::new(),
        cap: if cap == 0 { usize::MAX } else { cap },
    };
    serde_json::to_writer_pretty(&mut out, body)?;
    String::from_utf8(out.text).map_err(serde::ser::Error::custom)
}

/// Text that refuses the write that would take it over `cap` bytes.
struct CappedText {
    text: Vec<u8>,
    cap: usize,
}

impl io::Write for CappedText {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.cap - self.text.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.text.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Counts the bytes written to it.
struct ByteCount(usize);

impl io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One row.
struct RowJson<'a> {
    server: &'a AletheiaMcpServer,
    row: &'a QueryRow,
}

impl<'a> RowJson<'a> {
    fn entity(&self, entity: &'a EntityResult) -> Field<'a> {
        Field::Entity(EntityJson {
            server: self.server,
            entity,
        })
    }

    /// The fields of a row that `RETURN` computes: each variable or named
    /// entity, and each scalar column. A later field replaces an earlier one
    /// of the same name.
    fn computed_fields(&self) -> BTreeMap<&'a str, Field<'a>> {
        let row = self.row;
        let mut fields = BTreeMap::new();
        match &row.bindings {
            Some(bindings) => {
                for (name, entity) in bindings {
                    fields.insert(name.as_str(), self.entity(entity));
                }
            }
            None => {
                for name in &row.entity_names {
                    fields.insert(name.as_str(), self.entity(&row.entity));
                }
            }
        }
        for (name, value) in row.columns.iter().flatten() {
            let server = self.server;
            fields.insert(name, Field::Value(ValueJson { server, value }));
        }
        // `RANK BY ... RETURN a, b` (Issue #4001): keep the score that a
        // one-entity row reports.
        if let (Some(_), Some(score)) = (&row.bindings, row.score) {
            fields.entry("score").or_insert(Field::Score(score));
        }
        fields
    }
}

impl Serialize for RowJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let row = self.row;
        if row.bindings.is_some() || row.columns.is_some() {
            return serializer.collect_map(self.computed_fields());
        }
        EntityRow {
            entity: EntityJson {
                server: self.server,
                entity: &row.entity,
            },
            path: row
                .path
                .as_ref()
                .map(|path| path.iter().map(IdJson::from).collect()),
            score: row.score.map(f64::from),
            timestamp: row.timestamp.map(|at| at.wallclock().to_string()),
        }
        .serialize(serializer)
    }
}

/// A row that holds one entity.
// Fields are in alphabetical order: see the module docs.
#[derive(serde::Serialize)]
struct EntityRow<'a> {
    entity: EntityJson<'a>,
    path: Option<Vec<IdJson>>,
    score: Option<f64>,
    timestamp: Option<String>,
}

/// A field of a computed row.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum Field<'a> {
    Entity(EntityJson<'a>),
    Value(ValueJson<'a>),
    #[serde(serialize_with = "crate::mcp::page::f32_as_f64")]
    Score(f32),
}

/// An entity that is known by its id only.
#[derive(serde::Serialize)]
struct IdJson {
    id: u64,
    r#type: &'static str,
}

impl IdJson {
    fn node(id: u64) -> Self {
        Self { id, r#type: "node" }
    }

    fn edge(id: u64) -> Self {
        Self { id, r#type: "edge" }
    }
}

impl From<&EntityId> for IdJson {
    fn from(id: &EntityId) -> Self {
        match id {
            EntityId::Node(id) => Self::node(id.as_u64()),
            EntityId::Edge(id) => Self::edge(id.as_u64()),
        }
    }
}

/// A node or an edge with its label, namespace and stored properties, vectors in
/// full.
///
/// It has no provenance or time fields, so that a row needs no lookup of its
/// version (Issue #3391).
struct EntityJson<'a> {
    server: &'a AletheiaMcpServer,
    entity: &'a EntityResult,
}

impl<'a> EntityJson<'a> {
    fn properties(&self, properties: &'a PropertyMap) -> PropertiesJson<'a> {
        PropertiesJson {
            server: self.server,
            properties,
        }
    }
}

// Fields are in alphabetical order: see the module docs.
#[derive(serde::Serialize)]
struct NodeJson<'a> {
    id: u64,
    label: Name,
    /// Left out for the `default` namespace.
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<String>,
    properties: PropertiesJson<'a>,
    r#type: &'static str,
}

// Fields are in alphabetical order: see the module docs.
#[derive(serde::Serialize)]
struct EdgeJson<'a> {
    id: u64,
    label: Name,
    /// Left out for the `default` namespace.
    #[serde(skip_serializing_if = "Option::is_none")]
    namespace: Option<String>,
    properties: PropertiesJson<'a>,
    source_id: u64,
    target_id: u64,
    r#type: &'static str,
}

impl Serialize for EntityJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.entity {
            EntityResult::Node(node) => NodeJson {
                id: node.id.as_u64(),
                label: node.label.into(),
                namespace: AletheiaMcpServer::namespace_field(node.namespace()),
                properties: self.properties(&node.properties),
                r#type: "node",
            }
            .serialize(serializer),
            EntityResult::Edge(edge) => EdgeJson {
                id: edge.id.as_u64(),
                label: edge.label.into(),
                namespace: AletheiaMcpServer::namespace_field(edge.namespace()),
                properties: self.properties(&edge.properties),
                source_id: edge.source.as_u64(),
                target_id: edge.target.as_u64(),
                r#type: "edge",
            }
            .serialize(serializer),
            EntityResult::NodeId(id) => IdJson::node(id.as_u64()).serialize(serializer),
            EntityResult::EdgeId(id) => IdJson::edge(id.as_u64()).serialize(serializer),
            // An `OPTIONAL MATCH` that matched nothing.
            EntityResult::Null => serializer.serialize_unit(),
        }
    }
}

/// The properties of an entity, without the keys that the engine reserves.
struct PropertiesJson<'a> {
    server: &'a AletheiaMcpServer,
    properties: &'a PropertyMap,
}

impl Serialize for PropertiesJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut entries = Vec::with_capacity(self.properties.len());
        for (key, value) in self.properties.iter() {
            let name = Name::from(*key);
            if !is_reserved_property_key(&name.0) {
                let server = self.server;
                entries.push((name, ValueJson { server, value }));
            }
        }
        entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        serializer.collect_map(entries)
    }
}

/// A property value, as `AletheiaMcpServer::property_value_to_json` renders it
/// with its vectors.
struct ValueJson<'a> {
    server: &'a AletheiaMcpServer,
    value: &'a PropertyValue,
}

impl Serialize for ValueJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let server = self.server;
        match self.value {
            PropertyValue::Null => serializer.serialize_unit(),
            PropertyValue::Bool(value) => serializer.serialize_bool(*value),
            PropertyValue::Int(value) => serializer.serialize_i64(*value),
            PropertyValue::Float(value) => serializer.serialize_f64(*value),
            PropertyValue::String(value) => serializer.serialize_str(value),
            PropertyValue::Array(values) => {
                serializer.collect_seq(values.iter().map(|value| ValueJson { server, value }))
            }
            PropertyValue::Vector(values) => {
                serializer.collect_seq(values.iter().map(|value| f64::from(*value)))
            }
            value @ (PropertyValue::Bytes(_) | PropertyValue::SparseVector(_)) => server
                .property_value_to_json(value, true)
                .serialize(serializer),
        }
    }
}

/// The text of an interned label or key.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Name(Arc<str>);

impl From<InternedString> for Name {
    // `resolve` is deprecated for a caller that only reads the text. This one
    // sorts the names, so it needs to own them.
    #[allow(deprecated)]
    fn from(name: InternedString) -> Self {
        Self(
            GLOBAL_INTERNER
                .resolve(name)
                .unwrap_or_else(|| format!("<unknown:{}>", name.as_u32()).into()),
        )
    }
}

impl Serialize for Name {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

#[cfg(test)]
impl AletheiaMcpServer {
    /// One row as a `Value`.
    pub(super) fn query_row_to_json(&self, row: QueryRow) -> serde_json::Value {
        let row = RowJson {
            server: self,
            row: &row,
        };
        serde_json::to_value(row).expect("a row is JSON")
    }
}
