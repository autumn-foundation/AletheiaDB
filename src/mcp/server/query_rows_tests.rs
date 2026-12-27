//! The text of a `query` response against a `Value` built from the documented
//! row shape, and the result-byte cap against the sizes of that text.

use std::sync::Arc;

use proptest::prelude::*;
use serde_json::{Map, Value, json};

use super::{AletheiaMcpServer, computed_query_columns, query_columns};
use crate::core::namespace::NAMESPACE_KEY;
use crate::core::property::{PropertyMapBuilder, PropertyValue};
use crate::core::temporal::Timestamp;
use crate::core::vector::SparseVec;
use crate::core::{Edge, EdgeId, GLOBAL_INTERNER, Node, NodeId, PropertyMap, VersionId};
use crate::db::AletheiaDB;
use crate::mcp::limits::EffectiveQueryLimits;
use crate::query::executor::{EntityId, EntityResult, QueryRow};

fn server() -> AletheiaMcpServer {
    AletheiaMcpServer::new(Arc::new(AletheiaDB::new().expect("db init")))
}

/// The object that the `query` tool documents for an entity. It names a
/// namespace other than `default`.
fn entity_value(server: &AletheiaMcpServer, entity: &EntityResult) -> Value {
    let mut value = match entity {
        EntityResult::Node(node) => json!({
            "type": "node",
            "id": node.id.as_u64(),
            "label": server.interned_to_string(node.label),
            "properties": server.property_map_to_json(&node.properties, true),
        }),
        EntityResult::Edge(edge) => json!({
            "type": "edge",
            "id": edge.id.as_u64(),
            "source_id": edge.source.as_u64(),
            "target_id": edge.target.as_u64(),
            "label": server.interned_to_string(edge.label),
            "properties": server.property_map_to_json(&edge.properties, true),
        }),
        EntityResult::NodeId(id) => json!({"type": "node", "id": id.as_u64()}),
        EntityResult::EdgeId(id) => json!({"type": "edge", "id": id.as_u64()}),
        EntityResult::Null => Value::Null,
    };
    let namespace = match entity {
        EntityResult::Node(node) => node.namespace(),
        EntityResult::Edge(edge) => edge.namespace(),
        _ => return value,
    };
    if !namespace.is_default() {
        value["namespace"] = json!(namespace.as_str());
    }
    value
}

/// The object that the `query` tool documents for a row. When two columns
/// have one name, the later one wins.
fn row_value(server: &AletheiaMcpServer, row: &QueryRow) -> Value {
    if row.bindings.is_none() && row.columns.is_none() {
        let path = row.path.as_ref().map(|path| {
            path.iter()
                .map(|id| match id {
                    EntityId::Node(id) => json!({"type": "node", "id": id.as_u64()}),
                    EntityId::Edge(id) => json!({"type": "edge", "id": id.as_u64()}),
                })
                .collect::<Vec<_>>()
        });
        return json!({
            "entity": entity_value(server, &row.entity),
            "score": row.score,
            "path": path,
            "timestamp": row.timestamp.map(|t| t.wallclock().to_string()),
        });
    }
    let mut object = Map::new();
    if let Some(bindings) = &row.bindings {
        for (name, entity) in bindings {
            object.insert(name.clone(), entity_value(server, entity));
        }
    } else {
        for name in &row.entity_names {
            object.insert(name.clone(), entity_value(server, &row.entity));
        }
    }
    for (name, value) in row.columns.iter().flatten() {
        object.insert(name.clone(), server.property_value_to_json(value, true));
    }
    if let (Some(_), Some(score)) = (&row.bindings, row.score) {
        object.entry("score").or_insert_with(|| json!(score));
    }
    Value::Object(object)
}

/// The columns that the first computed row gives the response.
fn columns_value(rows: &[QueryRow]) -> Value {
    let Some(row) = rows
        .iter()
        .find(|row| row.bindings.is_some() || row.columns.is_some())
    else {
        return query_columns();
    };
    let mut names: Vec<String> = match &row.bindings {
        Some(bindings) => bindings.iter().map(|(name, _)| name.clone()).collect(),
        None => row.entity_names.clone(),
    };
    names.extend(row.columns.iter().flatten().map(|(name, _)| name.clone()));
    if row.bindings.is_some() && row.score.is_some() && !names.iter().any(|name| name == "score") {
        names.push("score".to_string());
    }
    computed_query_columns(&names)
}

fn respond(server: &AletheiaMcpServer, rows: Vec<QueryRow>, cap: usize) -> (bool, String) {
    let limits = EffectiveQueryLimits {
        max_response_bytes: cap,
        ..EffectiveQueryLimits::unlimited()
    };
    let mut paging = Map::new();
    paging.insert("has_more".to_string(), json!(true));
    let result = server.query_rows_response(limits, "cypher", rows, true, paging);
    (
        result.is_error.unwrap_or(false),
        AletheiaMcpServer::extract_text(result),
    )
}

/// The size a response over `cap` reports: that of the compact rows up to the
/// first that passes the cap, else that of the whole text.
fn consumed(rows: &[Value], text: &str, cap: usize) -> Option<usize> {
    let mut compact = 0;
    for row in rows {
        compact += row.to_string().len();
        if compact > cap {
            return Some(compact);
        }
    }
    (text.len() > cap).then_some(text.len())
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

/// Few names, so that rows repeat them. One key is the engine's own, which no
/// response shows, and some need an escape.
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
        entity_names in prop::collection::vec(name(), 0..3),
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
        row.entity_names = entity_names;
        row
    }
}

proptest! {
    #[test]
    fn a_response_prints_the_documented_rows(
        rows in prop::collection::vec(row(), 0..5),
        cap_percent in 1..130_usize,
    ) {
        let server = server();
        let row_values: Vec<Value> = rows.iter().map(|row| row_value(&server, row)).collect();
        let expected = json!({
            "language": "cypher",
            "columns": columns_value(&rows),
            "rows": row_values,
            "row_count": rows.len(),
            "truncated": true,
            "has_more": true,
        });
        let expected_text = serde_json::to_string_pretty(&expected).expect("expected");

        let (is_error, text) = respond(&server, rows.clone(), 0);
        prop_assert!(!is_error, "{}", text);
        // A dependency of the KMS feature makes `serde_json` keep insertion
        // order, and then the key order is not comparable.
        if json!({"b": 0, "a": 0}).to_string().starts_with("{\"b\"") {
            prop_assert_eq!(serde_json::from_str::<Value>(&text).expect("JSON").to_string().len(),
                expected.to_string().len());
        } else {
            prop_assert_eq!(&text, &expected_text);
        }

        for cap in [expected_text.len(), expected_text.len() - 1,
            (expected_text.len() * cap_percent / 100).max(1)]
        {
            let (is_error, text) = respond(&server, rows.clone(), cap);
            let consumed = consumed(&row_values, &expected_text, cap);
            prop_assert_eq!(is_error, consumed.is_some());
            if let Some(consumed) = consumed {
                let error: Value = serde_json::from_str(&text).expect("JSON");
                prop_assert_eq!(&error["error"]["details"]["consumed"], &json!(consumed));
            }
        }
    }
}
