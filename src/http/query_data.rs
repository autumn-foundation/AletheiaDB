//! The `data` of a `POST /query` response, printed straight from what the
//! database returned.
//!
//! The text is what printing the same data as a [`Value`] gives: the fields of
//! an object are in name order, and an `f32` prints as an `f64`. `tests.rs`
//! compares the two.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::ser::{Error, Serialize, SerializeMap, Serializer};
use serde_json::Value;

use crate::core::property::MAX_RECURSION_DEPTH;
use crate::core::{Edge, GLOBAL_INTERNER, InternedString, Node, PropertyMap, PropertyValue};
use crate::query::executor::{EntityId, EntityResult, QueryRow};

/// What one `/query` operation returns.
#[derive(Debug)]
pub(crate) enum QueryData {
    /// Data that is JSON already, such as the acknowledgement of a delete.
    Json(Value),
    /// One node.
    Node(Node),
    /// A list of nodes.
    Nodes(Vec<Node>),
    /// The answer of `bulk_get_nodes`.
    FoundNodes {
        /// The nodes that exist, in request order.
        nodes: Vec<Node>,
        /// The requested ids that name no node.
        missing_node_ids: Vec<u64>,
    },
    /// The rows of one statement.
    Rows(CappedRows),
    /// The rows of each statement of a `bulk_execute_query`.
    Statements(Vec<StatementRows>),
}

/// One statement of a `bulk_execute_query`, and its rows.
#[derive(Debug)]
pub(crate) struct StatementRows {
    /// The text of the statement.
    pub(crate) query: String,
    /// What it returned.
    pub(crate) result: CappedRows,
}

/// The rows of one statement, after the row cap.
#[derive(Debug)]
pub(crate) struct CappedRows {
    /// The rows that the cap left.
    pub(crate) rows: Vec<QueryRow>,
    /// Whether the cap dropped rows.
    pub(crate) truncated: bool,
}

impl From<Value> for QueryData {
    fn from(value: Value) -> Self {
        Self::Json(value)
    }
}

/// Data to which the result-row cap applies.
pub(crate) trait CapRows {
    /// The length of a list, or `None` for data that is not a list.
    fn row_count(&self) -> Option<usize>;

    /// Keep the first `len` rows of a list.
    fn truncate_rows(&mut self, len: usize);

    /// Whether the cap dropped rows while the operation ran.
    fn is_truncated(&self) -> bool {
        false
    }
}

impl CapRows for Vec<QueryRow> {
    fn row_count(&self) -> Option<usize> {
        Some(self.len())
    }

    fn truncate_rows(&mut self, len: usize) {
        self.truncate(len);
    }
}

impl CapRows for Value {
    fn row_count(&self) -> Option<usize> {
        self.as_array().map(Vec::len)
    }

    fn truncate_rows(&mut self, len: usize) {
        if let Self::Array(rows) = self {
            rows.truncate(len);
        }
    }
}

impl CapRows for QueryData {
    fn row_count(&self) -> Option<usize> {
        match self {
            Self::Json(value) => value.row_count(),
            // The cap applies to the rows of each statement, not to the list of
            // statements.
            Self::Node(_) | Self::FoundNodes { .. } | Self::Statements(_) => None,
            Self::Nodes(nodes) => Some(nodes.len()),
            Self::Rows(result) => Some(result.rows.len()),
        }
    }

    fn truncate_rows(&mut self, len: usize) {
        match self {
            Self::Json(value) => value.truncate_rows(len),
            Self::Node(_) | Self::FoundNodes { .. } | Self::Statements(_) => {}
            Self::Nodes(nodes) => nodes.truncate(len),
            Self::Rows(result) => result.rows.truncate(len),
        }
    }

    fn is_truncated(&self) -> bool {
        match self {
            Self::Json(_) | Self::Node(_) | Self::Nodes(_) | Self::FoundNodes { .. } => false,
            Self::Rows(result) => result.truncated,
            Self::Statements(statements) => statements.iter().any(|s| s.result.truncated),
        }
    }
}

impl Serialize for QueryData {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Json(value) => value.serialize(serializer),
            Self::Node(node) => NodeJson(node).serialize(serializer),
            Self::Nodes(nodes) => serializer.collect_seq(nodes.iter().map(NodeJson)),
            Self::FoundNodes {
                nodes,
                missing_node_ids,
            } => FoundNodesJson {
                missing_node_ids,
                nodes: nodes.iter().map(NodeJson).collect(),
            }
            .serialize(serializer),
            Self::Rows(result) => serializer.collect_seq(result.rows.iter().map(RowJson)),
            Self::Statements(statements) => {
                serializer.collect_seq(statements.iter().map(|statement| StatementJson {
                    query: &statement.query,
                    rows: statement.result.rows.iter().map(RowJson).collect(),
                    truncated: statement.result.truncated,
                }))
            }
        }
    }
}

// The fields of each struct below are in alphabetical order: see the module
// docs.

#[derive(serde::Serialize)]
struct FoundNodesJson<'a> {
    missing_node_ids: &'a [u64],
    nodes: Vec<NodeJson<'a>>,
}

#[derive(serde::Serialize)]
struct StatementJson<'a> {
    query: &'a str,
    rows: Vec<RowJson<'a>>,
    /// Omitted unless the cap dropped rows.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
}

/// A node as `{id, label, properties}`.
pub(super) struct NodeJson<'a>(pub(super) &'a Node);

impl Serialize for NodeJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct Fields<'a> {
            id: u64,
            label: Name,
            properties: PropertiesJson<'a>,
        }
        Fields {
            id: self.0.id.as_u64(),
            label: self.0.label.into(),
            properties: PropertiesJson(&self.0.properties),
        }
        .serialize(serializer)
    }
}

/// An edge as `{id, label, properties, source, target}`.
struct EdgeJson<'a>(&'a Edge);

impl Serialize for EdgeJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct Fields<'a> {
            id: u64,
            label: Name,
            properties: PropertiesJson<'a>,
            source: u64,
            target: u64,
        }
        Fields {
            id: self.0.id.as_u64(),
            label: self.0.label.into(),
            properties: PropertiesJson(&self.0.properties),
            source: self.0.source.as_u64(),
            target: self.0.target.as_u64(),
        }
        .serialize(serializer)
    }
}

/// One row of a statement: the entity of the row under the name of its kind, and
/// each other part that the row has.
pub(super) struct RowJson<'a>(pub(super) &'a QueryRow);

impl Serialize for RowJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let row = self.0;
        let mut map = serializer.serialize_map(None)?;
        if let Some(bindings) = &row.bindings {
            // When two variables have one name, the later one wins.
            let bindings: BTreeMap<_, _> = bindings
                .iter()
                .map(|(name, entity)| (name.as_str(), EntityJson(entity)))
                .collect();
            map.serialize_entry("bindings", &bindings)?;
        }
        if let Some(columns) = &row.columns {
            let columns: BTreeMap<_, _> = columns
                .iter()
                .map(|(name, value)| (name.as_str(), ValueJson { value, depth: 0 }))
                .collect();
            map.serialize_entry("columns", &columns)?;
        }
        // A row that RETURN computes has no entity of its own: `bindings` holds
        // each returned variable and `columns` each computed value (Issue #4001).
        let is_computed = row.bindings.is_some() || row.columns.is_some();
        if !(is_computed && row.entity.is_null()) {
            serialize_entity(&mut map, &row.entity)?;
        }
        if let Some(path) = &row.path {
            let path: Vec<PathStep> = path.iter().map(PathStep::from).collect();
            map.serialize_entry("path", &path)?;
        }
        if let Some(score) = row.score {
            map.serialize_entry("score", &f64::from(score))?;
        }
        if let Some(at) = row.timestamp {
            map.serialize_entry("timestamp", &at.wallclock())?;
        }
        map.end()
    }
}

/// A bound entity, as an object with one field.
struct EntityJson<'a>(&'a EntityResult);

impl Serialize for EntityJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        serialize_entity(&mut map, self.0)?;
        map.end()
    }
}

/// Add `entity` to `map` under the key that names its kind.
fn serialize_entity<M: SerializeMap>(map: &mut M, entity: &EntityResult) -> Result<(), M::Error> {
    match entity {
        EntityResult::Node(node) => map.serialize_entry("node", &NodeJson(node)),
        EntityResult::Edge(edge) => map.serialize_entry("edge", &EdgeJson(edge)),
        EntityResult::NodeId(id) => map.serialize_entry("node_id", &id.as_u64()),
        EntityResult::EdgeId(id) => map.serialize_entry("edge_id", &id.as_u64()),
        // An `OPTIONAL MATCH` that matched nothing: the row stays, without an
        // entity.
        EntityResult::Null => map.serialize_entry("null", &true),
    }
}

/// One step of the path of a row.
#[derive(serde::Serialize)]
struct PathStep {
    id: u64,
    r#type: &'static str,
}

impl From<&EntityId> for PathStep {
    fn from(id: &EntityId) -> Self {
        let (id, r#type) = match id {
            EntityId::Node(id) => (id.as_u64(), "node"),
            EntityId::Edge(id) => (id.as_u64(), "edge"),
        };
        Self { id, r#type }
    }
}

/// The properties of an entity.
struct PropertiesJson<'a>(&'a PropertyMap);

impl Serialize for PropertiesJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut entries = Vec::with_capacity(self.0.len());
        for (key, value) in self.0.iter() {
            entries.push((Name::from(*key), ValueJson { value, depth: 0 }));
        }
        entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        serializer.collect_map(entries)
    }
}

/// A property value inside `depth` arrays.
///
/// | Type | JSON |
/// |------|------|
/// | `Null`, `Bool`, `Int`, `String` | the same |
/// | `Float` | a number; `null` for NaN and the infinities |
/// | `Bytes` | an array of integers |
/// | `Array`, `Vector` | an array |
/// | `SparseVector` | `{"indices": [...], "values": [...]}` |
///
/// Arrays that nest [`MAX_RECURSION_DEPTH`] levels or more are an error, so a
/// stored value cannot overflow the stack.
pub(super) struct ValueJson<'a> {
    pub(super) value: &'a PropertyValue,
    pub(super) depth: usize,
}

impl Serialize for ValueJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.depth >= MAX_RECURSION_DEPTH {
            return Err(S::Error::custom(format_args!(
                "Recursion limit exceeded (max {MAX_RECURSION_DEPTH})"
            )));
        }
        match self.value {
            PropertyValue::Null => serializer.serialize_unit(),
            PropertyValue::Bool(value) => serializer.serialize_bool(*value),
            PropertyValue::Int(value) => serializer.serialize_i64(*value),
            PropertyValue::Float(value) => serializer.serialize_f64(*value),
            PropertyValue::String(value) => serializer.serialize_str(value),
            PropertyValue::Bytes(bytes) => serializer.collect_seq(bytes.iter()),
            PropertyValue::Array(values) => {
                let depth = self.depth + 1;
                serializer.collect_seq(values.iter().map(|value| ValueJson { value, depth }))
            }
            PropertyValue::Vector(values) => {
                serializer.collect_seq(values.iter().copied().map(f64::from))
            }
            PropertyValue::SparseVector(vector) => {
                let values: Vec<f64> = vector.values().iter().copied().map(f64::from).collect();
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("indices", vector.indices())?;
                map.serialize_entry("values", &values)?;
                map.end()
            }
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
mod tests;
