//! Unit tests for the `/mcp` argument translation (Issue #4009).

use super::*;

fn routed(tool: &str, args: Value) -> Result<Value, String> {
    let Value::Object(args) = args else {
        panic!("arguments must be an object");
    };
    SHAPES[tool].route_arguments(args).map(Value::Object)
}

/// Each MCP tool has a shape, and each documented argument has one place to go.
#[test]
fn every_tool_has_an_unambiguous_shape() {
    let tools = crate::app::all_routes()
        .into_iter()
        .filter(|route| route.api_doc.mcp_tool)
        .count();
    assert_eq!(SHAPES.len(), tools);
    for (name, shape) in SHAPES.iter() {
        let args = shape.schema["properties"].as_object();
        let documents = |key: &str| args.is_some_and(|args| args.contains_key(key));
        for (documented, _) in &shape.path_params {
            assert!(documents(documented), "{name}: no argument `{documented}`");
        }
        if let Some(wrapper) = shape.wrapper {
            assert!(!documents(wrapper), "{name}: `{wrapper}` is ambiguous");
        } else {
            let other = args.map_or(0, Map::len) - shape.path_params.len();
            assert_eq!(other, 0, "{name}: the route drops arguments");
        }
    }
}

#[test]
fn arguments_go_where_the_route_reads_them() {
    assert_eq!(
        routed("create_node", json!({"label": "A"})),
        Ok(json!({"body": {"label": "A"}}))
    );
    assert_eq!(
        routed("get_edge", json!({"edge_id": 4, "include_vectors": true})),
        Ok(json!({"id": 4, "query": {"include_vectors": true}}))
    );
    // The `query` tool has an argument named `query`. Its wrapper is `body`.
    assert_eq!(
        routed("query", json!({"query": "MATCH (n) RETURN n"})),
        Ok(json!({"body": {"query": "MATCH (n) RETURN n"}}))
    );
}

#[test]
fn property_values_keep_their_type() {
    for (value, want) in [
        (json!(30), json!({"property_value_json": "30"})),
        (json!(true), json!({"property_value_json": "true"})),
        (json!("30"), json!({"property_value": "30"})),
        (json!(null), json!({"property_value": null})),
    ] {
        assert_eq!(
            routed("list_nodes", json!({"property_value": value})),
            Ok(json!({ "query": want }))
        );
    }
}

#[test]
fn only_a_cursor_token_replaces_the_node_id() {
    assert_eq!(
        routed("get_outgoing_edges", json!({"cursor": "t"})),
        Ok(json!({"node_id": 0, "query": {"cursor": "t"}}))
    );
    assert!(routed("get_outgoing_edges", json!({"cursor": null})).is_err());
    assert!(routed("get_node", json!({"cursor": "t"})).is_err());
}

#[test]
fn frames_for_autumn_to_answer_are_forwarded() {
    for frame in [
        json!({"method": "ping"}),
        json!([{"method": "ping"}]),
        json!("tools/call"),
        json!({"method": "tools/call"}),
        json!({"method": "tools/call", "params": {"name": "nope"}}),
        json!({"method": "tools/call", "params": {"name": "get_node", "arguments": 1}}),
        json!({"method": "tools/call", "params": {"name": "call_tool"}}),
        // A notification: there is no id to answer.
        json!({"method": "tools/call", "params": {"name": "get_node"}}),
    ] {
        let text = frame.to_string();
        assert!(matches!(plan(text.as_bytes()), Plan::Forward), "{text}");
    }
    assert!(matches!(plan(b"{"), Plan::Forward));
}

#[test]
fn describe_leaves_errors_and_unknown_tools_alone() {
    for message in [
        json!({"error": {"code": -32600}}),
        json!({"result": {"tools": [{"name": "call_tool", "inputSchema": {"a": 1}}]}}),
    ] {
        let mut described = message.clone();
        describe(&mut described);
        assert_eq!(described, message);
    }
}
