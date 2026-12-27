use super::*;
use crate::core::property::json::json_to_property_value;
use crate::core::{GLOBAL_INTERNER, NodeId, PropertyValue};
use crate::http::query_data::{RowJson, ValueJson};
use crate::query::executor::{EntityResult, QueryRow};
use serde_json::json;

fn query_row_to_json(row: QueryRow) -> Result<serde_json::Value, String> {
    serde_json::to_value(RowJson(&row)).map_err(|e| e.to_string())
}

fn property_value_to_json(value: &PropertyValue) -> Result<serde_json::Value, String> {
    serde_json::to_value(ValueJson { value, depth: 0 }).map_err(|e| e.to_string())
}

#[test]
fn test_json_recursion_limit() {
    // Create deeply nested JSON: [[[[...]]]]
    let mut value = json!(1);
    let depth = 200;
    for _ in 0..depth {
        value = json!([value]);
    }

    let result = json_to_property_value(&value);

    match result {
        Ok(_) => panic!("Recursion limit was not enforced!"),
        Err(e) => assert!(
            e.contains("Recursion limit exceeded"),
            "Unexpected error: {e}"
        ),
    }
}

#[test]
fn test_json_recursion_boundary() {
    // Depth 99 should succeed (depth 0 is root, so 0..99 is 100 levels)
    // Use "null" to avoid vector optimization shortcut
    let mut value_99 = json!(null);

    // Creating nesting level 99
    for _ in 0..99 {
        value_99 = json!([value_99]);
    }
    assert!(
        json_to_property_value(&value_99).is_ok(),
        "Depth 99 should pass"
    );

    // Creating nesting level 100
    let mut value_100 = json!(null);
    for _ in 0..100 {
        value_100 = json!([value_100]);
    }
    let res = json_to_property_value(&value_100);
    assert!(res.is_err(), "Depth 100 should fail");
    assert!(res.unwrap_err().contains("Recursion limit exceeded"));
}

#[test]
fn test_property_value_to_json_recursion_limit() {
    // Create deeply nested PropertyValue
    let mut val = PropertyValue::Int(1);
    let depth = 200;
    for _ in 0..depth {
        val = PropertyValue::Array(Arc::new(vec![val]));
    }

    let result = property_value_to_json(&val);
    match result {
        Ok(_) => panic!("Recursion limit was not enforced for serialization!"),
        Err(e) => assert!(
            e.contains("Recursion limit exceeded"),
            "Unexpected error: {e}"
        ),
    }
}

#[test]
fn test_json_vector_dimension_bypass() {
    use crate::core::property::MAX_VECTOR_DIMENSIONS;

    // Create a JSON array that exceeds MAX_VECTOR_DIMENSIONS
    // We use a small overflow to verify boundary condition
    let too_large = MAX_VECTOR_DIMENSIONS + 1;

    // Construct a large vector of numbers
    // Note: generating this large structure in memory is acceptable for a test
    let large_vec: Vec<serde_json::Value> = std::iter::repeat_n(json!(1.0), too_large).collect();
    let json_val = serde_json::Value::Array(large_vec);

    let result = json_to_property_value(&json_val);

    // This should now fail with a dimension limit error
    match result {
        Ok(_) => panic!("Validation failed: should have rejected large vector"),
        Err(e) => {
            assert!(e.contains("exceeds limit"), "Unexpected error message: {e}");
        }
    }
}

#[test]
fn test_json_array_limit_enforced() {
    use crate::core::property::MAX_ARRAY_ELEMENTS;

    // Create array slightly over limit
    // We use nulls to ensure fallback to PropertyValue::Array (generic array)
    // instead of PropertyValue::Vector (numeric vector)
    let limit = MAX_ARRAY_ELEMENTS + 1;
    let vec: Vec<serde_json::Value> = std::iter::repeat_n(json!(null), limit).collect();
    let val = serde_json::Value::Array(vec);

    let res = json_to_property_value(&val);
    assert!(res.is_err(), "Should enforce MAX_ARRAY_ELEMENTS");
    assert!(res.unwrap_err().contains("exceeds maximum allowed"));
}

#[test]
fn test_json_vector_pre_allocation_limit() {
    use crate::core::property::MAX_ARRAY_ELEMENTS;
    use crate::core::property::MAX_VECTOR_DIMENSIONS;

    // Verify that numeric vectors are checked BEFORE allocation
    // This test relies on the fact that MAX_VECTOR_DIMENSIONS < MAX_ARRAY_ELEMENTS
    const { assert!(MAX_VECTOR_DIMENSIONS < MAX_ARRAY_ELEMENTS) };

    // Create a numeric vector that is larger than MAX_VECTOR_DIMENSIONS but smaller than MAX_ARRAY_ELEMENTS
    // This should fail with "Vector dimension X exceeds limit"
    let size = MAX_VECTOR_DIMENSIONS + 100;
    let vec: Vec<serde_json::Value> = std::iter::repeat_n(json!(1.0), size).collect();
    let val = serde_json::Value::Array(vec);

    let res = json_to_property_value(&val);
    assert!(res.is_err());
    // Should hit vector limit, not array limit
    assert!(res.unwrap_err().contains("Vector dimension"));
}

#[test]
fn test_json_to_parameter_value_vector_dimension_limit() {
    use crate::core::property::MAX_VECTOR_DIMENSIONS;

    // A parameter/embedding array that exceeds MAX_VECTOR_DIMENSIONS must be
    // rejected structurally (Issue #3426), independent of the request
    // body-size limit. One element over the boundary is enough.
    let too_large = MAX_VECTOR_DIMENSIONS + 1;
    let large_vec: Vec<serde_json::Value> = std::iter::repeat_n(json!(1.0), too_large).collect();
    let json_val = serde_json::Value::Array(large_vec);

    let result = json_to_parameter_value(&json_val);
    match result {
        Ok(_) => panic!("oversized embedding parameter should have been rejected"),
        Err(e) => assert!(e.contains("exceeds limit"), "unexpected error message: {e}"),
    }
}

#[test]
fn test_json_to_parameter_value_dimension_boundary() {
    use crate::core::property::MAX_VECTOR_DIMENSIONS;

    // Exactly MAX_VECTOR_DIMENSIONS elements is accepted (the cap rejects
    // strictly-greater, mirroring the property path's boundary).
    let at_limit: Vec<serde_json::Value> =
        std::iter::repeat_n(json!(0.5), MAX_VECTOR_DIMENSIONS).collect();
    let ok = json_to_parameter_value(&serde_json::Value::Array(at_limit));
    assert!(
        matches!(ok, Ok(ParameterValue::Embedding(_))),
        "an embedding exactly at the dimension cap must be accepted"
    );
}

#[test]
fn test_json_to_parameter_value_empty_array_ok() {
    // The lower boundary: an empty array (len 0) trivially passes the
    // dimension cap and converts to an empty embedding — the cap only
    // rejects the upper end.
    let empty = json_to_parameter_value(&serde_json::Value::Array(vec![]));
    match empty {
        Ok(ParameterValue::Embedding(e)) => assert_eq!(e.len(), 0),
        other => panic!("expected an empty embedding, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn test_json_to_parameter_value_normal_embedding_ok() {
    // A small, legitimate embedding parameter must still convert cleanly —
    // the structural cap must not regress the happy path.
    let val = json!([0.1, 0.2, 0.3, 0.4]);
    match json_to_parameter_value(&val) {
        Ok(ParameterValue::Embedding(e)) => assert_eq!(e.len(), 4),
        other => panic!("expected an embedding, got {:?}", other.map(|_| ())),
    }

    // Scalars remain unaffected.
    assert!(matches!(
        json_to_parameter_value(&json!(7)),
        Ok(ParameterValue::Value(PredicateValue::Int(7)))
    ));
}

#[test]
fn test_query_row_to_json_null_binding() {
    // A null binding from an unmatched OPTIONAL MATCH serializes as
    // documented: `{"null": true}` with no entity payload key.
    let row = QueryRow::from_entity(EntityResult::Null);
    let value = query_row_to_json(row).unwrap();
    assert_eq!(value.get("null"), Some(&json!(true)));
    assert!(value.get("node").is_none());
    assert!(value.get("edge").is_none());
    assert!(value.get("node_id").is_none());
    assert!(value.get("edge_id").is_none());

    // Row metadata still serializes alongside the null marker.
    let row = QueryRow::with_score(EntityResult::Null, 0.5);
    let value = query_row_to_json(row).unwrap();
    assert_eq!(value.get("null"), Some(&json!(true)));
    assert_eq!(value.get("score"), Some(&json!(0.5)));
}

#[test]
fn test_query_row_to_json_computed_row() {
    // `RETURN COUNT(*)`: the value, not `{"null": true}`.
    let row = QueryRow::from_columns(vec![("count".to_string(), PropertyValue::Int(3))]);
    assert_eq!(
        query_row_to_json(row).unwrap(),
        json!({"columns": {"count": 3}})
    );
}

#[test]
fn test_query_row_to_json_bindings() {
    let mut row = QueryRow::from_bindings(
        vec![
            (
                "a".to_string(),
                EntityResult::NodeId(NodeId::new(1).unwrap()),
            ),
            ("b".to_string(), EntityResult::Null),
        ],
        Some(vec![("b.x".to_string(), PropertyValue::Null)]),
    );
    row.score = Some(0.5);
    assert_eq!(
        query_row_to_json(row).unwrap(),
        json!({
            "bindings": {"a": {"node_id": 1}, "b": {"null": true}},
            "columns": {"b.x": null},
            "score": 0.5
        })
    );
}

#[test]
fn test_query_row_to_json_keeps_an_entity_next_to_columns() {
    let mut row = QueryRow::from_entity(EntityResult::EdgeId(crate::core::EdgeId::new(4).unwrap()));
    row.columns = Some(vec![("sim".to_string(), PropertyValue::Int(1))]);
    assert_eq!(
        query_row_to_json(row).unwrap(),
        json!({"edge_id": 4, "columns": {"sim": 1}})
    );
}

#[test]
fn test_query_row_to_json_edges() {
    let node = |id| NodeId::new(id).unwrap();
    let edge_id = crate::core::EdgeId::new(3).unwrap();
    let edge = crate::core::Edge::new(
        edge_id,
        GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        node(1),
        node(2),
        crate::core::PropertyMapBuilder::new()
            .insert("since", 2020i64)
            .build(),
        crate::core::VersionId::new(1).unwrap(),
    );
    let edge_json = json!({
        "id": 3,
        "label": "KNOWS",
        "source": 1,
        "target": 2,
        "properties": {"since": 2020},
    });

    let row = QueryRow::from_entity(EntityResult::Edge(edge.clone()));
    assert_eq!(query_row_to_json(row).unwrap(), json!({"edge": edge_json}));

    let row = QueryRow::from_entity(EntityResult::EdgeId(edge_id));
    assert_eq!(query_row_to_json(row).unwrap(), json!({"edge_id": 3}));

    // A bound edge has the same shape as an edge row.
    let row = QueryRow::from_bindings(vec![("r".to_string(), EntityResult::Edge(edge))], None);
    assert_eq!(
        query_row_to_json(row).unwrap(),
        json!({"bindings": {"r": {"edge": edge_json}}})
    );
}

#[test]
fn test_node_to_query_json() {
    let node = |value| {
        crate::core::Node::new(
            NodeId::new(7).unwrap(),
            GLOBAL_INTERNER.intern("Person").unwrap(),
            crate::core::PropertyMapBuilder::new()
                .insert("name", value)
                .build(),
            crate::core::VersionId::new(1).unwrap(),
        )
    };
    assert_eq!(
        node_to_query_json(&node(PropertyValue::from("Ada"))).unwrap(),
        json!({"id": 7, "label": "Person", "properties": {"name": "Ada"}})
    );

    let too_deep = (0..100).fold(PropertyValue::Null, |inner, _| {
        PropertyValue::array(vec![inner])
    });
    assert_eq!(
        node_to_query_json(&node(too_deep)).unwrap_err(),
        "Recursion limit exceeded (max 100)"
    );
}
