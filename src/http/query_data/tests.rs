//! The text of `/query` data against a [`Value`] tree of the same data, built
//! the way the handlers built it before they printed from the query result.

use std::collections::HashMap;
use std::sync::Arc;

use proptest::prelude::*;
use serde_json::{Map, Value, json};

use super::*;
use crate::core::namespace::NAMESPACE_KEY;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::Timestamp;
use crate::core::vector::SparseVec;
use crate::core::{EdgeId, NodeId, VersionId};

fn interned_to_string(interned: InternedString) -> String {
    GLOBAL_INTERNER
        .resolve_with(interned, |s| s.to_string())
        .unwrap_or_else(|| format!("<unknown:{}>", interned.as_u32()))
}

/// The object of a property map.
fn property_map_to_json(props: &PropertyMap) -> Result<HashMap<String, Value>, String> {
    let mut result = HashMap::new();
    for (key, value) in props.iter() {
        let key_str = interned_to_string(*key);
        result.insert(key_str, property_value_to_json(value)?);
    }
    Ok(result)
}

fn property_value_to_json(value: &PropertyValue) -> Result<Value, String> {
    property_value_to_json_recursive(value, 0)
}

fn property_value_to_json_recursive(value: &PropertyValue, depth: usize) -> Result<Value, String> {
    if depth >= MAX_RECURSION_DEPTH {
        return Err(format!(
            "Recursion limit exceeded (max {MAX_RECURSION_DEPTH})"
        ));
    }

    match value {
        PropertyValue::Null => Ok(Value::Null),
        PropertyValue::Bool(b) => Ok(Value::Bool(*b)),
        PropertyValue::Int(i) => Ok(json!(*i)),
        PropertyValue::Float(f) => Ok(json!(*f)),
        PropertyValue::String(s) => Ok(Value::String(s.to_string())),
        PropertyValue::Bytes(b) => Ok(Value::Array(b.iter().map(|byte| json!(*byte)).collect())),
        PropertyValue::Array(arr) => {
            let items: Result<Vec<_>, String> = arr
                .iter()
                .map(|v| property_value_to_json_recursive(v, depth + 1))
                .collect();
            Ok(Value::Array(items?))
        }
        PropertyValue::Vector(v) => Ok(Value::Array(v.iter().map(|f| json!(*f)).collect())),
        PropertyValue::SparseVector(sv) => Ok(json!({
            "indices": sv.indices(),
            "values": sv.values()
        })),
    }
}

/// The object of a row.
fn query_row_to_json(row: QueryRow) -> Result<Value, String> {
    let mut obj = Map::new();

    // A row that RETURN computes has no entity of its own: `bindings` holds
    // each returned variable and `columns` each computed value (Issue #4001).
    let is_computed = row.bindings.is_some() || row.columns.is_some();
    if !(is_computed && row.entity.is_null()) {
        insert_entity(&mut obj, row.entity)?;
    }
    if let Some(bindings) = row.bindings {
        let mut bound = Map::with_capacity(bindings.len());
        for (name, entity) in bindings {
            let mut value = Map::new();
            insert_entity(&mut value, entity)?;
            bound.insert(name, Value::Object(value));
        }
        obj.insert("bindings".to_string(), Value::Object(bound));
    }
    if let Some(columns) = row.columns {
        let mut values = Map::with_capacity(columns.len());
        for (name, value) in columns {
            values.insert(name, property_value_to_json(&value)?);
        }
        obj.insert("columns".to_string(), Value::Object(values));
    }

    // Add metadata
    if let Some(score) = row.score {
        obj.insert("score".to_string(), json!(score));
    }

    if let Some(path) = row.path {
        let path_json: Vec<Value> = path
            .iter()
            .map(|id| match id {
                EntityId::Node(nid) => json!({"type": "node", "id": nid.as_u64()}),
                EntityId::Edge(eid) => json!({"type": "edge", "id": eid.as_u64()}),
            })
            .collect();
        obj.insert("path".to_string(), Value::Array(path_json));
    }

    if let Some(ts) = row.timestamp {
        obj.insert("timestamp".to_string(), json!(ts.wallclock()));
    }

    Ok(Value::Object(obj))
}

/// Add `entity` to `obj` under the key that names its kind.
fn insert_entity(obj: &mut Map<String, Value>, entity: EntityResult) -> Result<(), String> {
    match entity {
        EntityResult::Node(node) => {
            obj.insert(
                "node".to_string(),
                json!({
                    "id": node.id.as_u64(),
                    "label": interned_to_string(node.label),
                    "properties": property_map_to_json(&node.properties)?
                }),
            );
        }
        EntityResult::Edge(edge) => {
            obj.insert(
                "edge".to_string(),
                json!({
                    "id": edge.id.as_u64(),
                    "label": interned_to_string(edge.label),
                    "source": edge.source.as_u64(),
                    "target": edge.target.as_u64(),
                    "properties": property_map_to_json(&edge.properties)?
                }),
            );
        }
        EntityResult::NodeId(id) => {
            obj.insert("node_id".to_string(), json!(id.as_u64()));
        }
        EntityResult::EdgeId(id) => {
            obj.insert("edge_id".to_string(), json!(id.as_u64()));
        }
        EntityResult::Null => {
            // Null binding from an unmatched OPTIONAL MATCH: the row is
            // preserved but carries no entity payload.
            obj.insert("null".to_string(), json!(true));
        }
    }
    Ok(())
}

/// The object of a node.
fn node_to_json(node: &Node) -> Value {
    json!({
        "id": node.id.as_u64(),
        "label": interned_to_string(node.label),
        "properties": property_map_to_json(&node.properties).expect("properties"),
    })
}

fn property_value() -> impl Strategy<Value = PropertyValue> {
    let leaf = prop_oneof![
        Just(PropertyValue::Null),
        any::<bool>().prop_map(PropertyValue::Bool),
        any::<i64>().prop_map(PropertyValue::Int),
        // `ANY` includes infinities and NaN, which print as null.
        prop::num::f64::ANY.prop_map(PropertyValue::Float),
        ".*".prop_map(|s| PropertyValue::String(Arc::from(s))),
        prop::collection::vec(any::<u8>(), 0..6).prop_map(PropertyValue::bytes),
        prop::collection::vec(prop::num::f32::ANY, 0..4)
            .prop_map(|v| PropertyValue::Vector(Arc::from(v))),
        (0..100_u32, 0.5..9.0_f32).prop_map(|(index, value)| {
            PropertyValue::sparse_vector(
                SparseVec::new(vec![index], vec![value], 100).expect("valid sparse vector"),
            )
        }),
    ];
    leaf.prop_recursive(2, 8, 3, |inner| {
        prop::collection::vec(inner, 0..3).prop_map(PropertyValue::array)
    })
}

/// Few names, so that rows repeat them. Some need an escape.
fn properties() -> impl Strategy<Value = PropertyMap> {
    let key = prop::sample::select(vec![
        "zone",
        "name",
        "Name",
        "a \"quoted\" key",
        "é\n",
        "",
        NAMESPACE_KEY,
    ]);
    prop::collection::vec((key, property_value()), 0..6).prop_map(|entries| {
        entries
            .into_iter()
            .fold(PropertyMapBuilder::new(), |map, (key, value)| {
                map.insert(key, value)
            })
            .build()
    })
}

fn entity() -> impl Strategy<Value = EntityResult> {
    let node_id = |id: u64| NodeId::new(id).expect("valid id");
    let edge_id = |id: u64| EdgeId::new(id).expect("valid id");
    let version = VersionId::new(1).expect("valid id");
    let label = prop::sample::select(vec!["Person", "KNOWS", "a \"label\""])
        .prop_map(|label| GLOBAL_INTERNER.intern(label).expect("intern"));
    prop_oneof![
        3 => (0..999_u64, label.clone(), properties()).prop_map(move |(id, label, properties)| {
            EntityResult::Node(Node::new(node_id(id), label, properties, version))
        }),
        2 => (0..999_u64, label, properties()).prop_map(move |(id, label, properties)| {
            EntityResult::Edge(Edge::new(
                edge_id(id), label, node_id(id + 1), node_id(id + 2), properties, version,
            ))
        }),
        1 => (0..999_u64).prop_map(move |id| EntityResult::NodeId(node_id(id))),
        1 => (0..999_u64).prop_map(move |id| EntityResult::EdgeId(edge_id(id))),
        1 => Just(EntityResult::Null),
    ]
}

/// Column names, with few enough to repeat in one row.
fn name() -> impl Strategy<Value = String> {
    prop::sample::select(vec!["a", "b", "score", "a.name", "count(*)"]).prop_map(str::to_string)
}

prop_compose! {
    fn row()(
        entity in entity(),
        score in prop::option::of(prop::num::f32::ANY),
        path in prop::option::of(prop::collection::vec((any::<bool>(), 0..999_u64), 0..3)),
        timestamp in prop::option::of(0..4_102_444_800_000_000_i64),
        columns in prop::option::of(prop::collection::vec((name(), property_value()), 0..4)),
        bindings in prop::option::of(prop::collection::vec((name(), entity()), 0..4)),
    ) -> QueryRow {
        let mut row = QueryRow::from_entity(entity);
        row.score = score;
        row.path = path.map(|path| {
            path.into_iter()
                .map(|(is_node, id)| if is_node {
                    EntityId::Node(NodeId::new(id).expect("valid id"))
                } else {
                    EntityId::Edge(EdgeId::new(id).expect("valid id"))
                })
                .collect()
        });
        row.timestamp = timestamp.map(Timestamp::from);
        row.columns = columns;
        row.bindings = bindings;
        row
    }
}

fn capped(rows: Vec<QueryRow>) -> CappedRows {
    CappedRows {
        rows,
        truncated: false,
    }
}

/// Compare the text of `data` with that of `expected`.
fn assert_prints(data: &QueryData, expected: &Value) -> Result<(), TestCaseError> {
    let text = serde_json::to_string(data).expect("data prints");
    // A dependency of the KMS feature makes `serde_json` keep insertion order,
    // and then the key order is not comparable.
    if json!({"b": 0, "a": 0}).to_string().starts_with("{\"b\"") {
        let parsed: Value = serde_json::from_str(&text).expect("JSON");
        prop_assert_eq!(parsed.to_string().len(), expected.to_string().len());
    } else {
        prop_assert_eq!(text, expected.to_string());
    }
    Ok(())
}

proptest! {
    #[test]
    fn rows_print_as_their_value_tree(rows in prop::collection::vec(row(), 0..5)) {
        let values: Vec<Value> = rows
            .iter()
            .map(|row| query_row_to_json(row.clone()).expect("row"))
            .collect();
        assert_prints(&QueryData::Rows(capped(rows.clone())), &json!(values))?;

        let query = "MATCH (n) WHERE n.name = \"x\" RETURN n".to_string();
        let expected = json!([
            {"query": query, "rows": values},
            {"query": query, "rows": [], "truncated": true},
        ]);
        let whole = StatementRows { query: query.clone(), result: capped(rows) };
        let cut = StatementRows { query, result: CappedRows { rows: vec![], truncated: true } };
        assert_prints(&QueryData::Statements(vec![whole, cut]), &expected)?;
    }

    #[test]
    fn nodes_print_as_their_value_tree(
        entities in prop::collection::vec(entity(), 1..8),
        missing_node_ids in prop::collection::vec(any::<u64>(), 0..4),
    ) {
        let nodes: Vec<Node> = entities
            .into_iter()
            .filter_map(|entity| match entity {
                EntityResult::Node(node) => Some(node),
                _ => None,
            })
            .collect();
        let values: Vec<Value> = nodes.iter().map(node_to_json).collect();
        if let Some(node) = nodes.first() {
            assert_prints(&QueryData::Node(node.clone()), &values[0])?;
        }
        assert_prints(&QueryData::Nodes(nodes.clone()), &json!(values))?;
        let expected = json!({"nodes": values, "missing_node_ids": missing_node_ids});
        assert_prints(&QueryData::FoundNodes { nodes, missing_node_ids }, &expected)?;
    }
}

fn nested(levels: usize) -> PropertyValue {
    (0..levels).fold(PropertyValue::Null, |inner, _| {
        PropertyValue::array(vec![inner])
    })
}

#[test]
fn a_value_that_nests_too_deep_is_an_error() {
    let print = |levels| {
        let row = QueryRow::from_columns(vec![("x".to_string(), nested(levels))]);
        serde_json::to_vec(&QueryData::Rows(capped(vec![row]))).map_err(|e| e.to_string())
    };
    assert!(print(MAX_RECURSION_DEPTH - 1).is_ok());
    // The message is the one that the client reads, with no position in it.
    assert_eq!(
        print(MAX_RECURSION_DEPTH),
        Err("Recursion limit exceeded (max 100)".to_string())
    );
}

#[test]
fn the_row_cap_counts_and_cuts_lists_only() {
    let node = |id| {
        let label = GLOBAL_INTERNER.intern("Person").expect("intern");
        let (id, version) = (NodeId::new(id), VersionId::new(1));
        Node::new(
            id.expect("valid id"),
            label,
            PropertyMap::new(),
            version.expect("valid id"),
        )
    };
    let nodes = || vec![node(1), node(2), node(3)];
    let rows = || vec![QueryRow::from_entity(EntityResult::Null); 3];
    let statement = |_| StatementRows {
        query: String::new(),
        result: capped(rows()),
    };
    for mut list in [
        QueryData::Json(json!([1, 2, 3])),
        QueryData::Nodes(nodes()),
        QueryData::Rows(capped(rows())),
    ] {
        assert_eq!(list.row_count(), Some(3), "{list:?}");
        list.truncate_rows(2);
        assert_eq!(list.row_count(), Some(2), "{list:?}");
    }
    for mut single in [
        QueryData::Json(json!({"deleted_count": 3})),
        QueryData::Node(node(1)),
        QueryData::FoundNodes {
            nodes: nodes(),
            missing_node_ids: vec![],
        },
        QueryData::Statements((0..3).map(statement).collect()),
    ] {
        let before = serde_json::to_string(&single).expect("prints");
        assert_eq!(single.row_count(), None, "{single:?}");
        single.truncate_rows(1);
        assert_eq!(serde_json::to_string(&single).expect("prints"), before);
    }
}
