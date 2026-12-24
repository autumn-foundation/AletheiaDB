//! Issue #4045: a tool that takes no `as_of_*` argument refuses one. Before,
//! it dropped the key and answered with the current state.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{
    AletheiaMcpServer, PROVENANCE_FILTERABLE_TOOLS, is_provenance_filterable_tool, tool_definitions,
};
use crate::core::{PropertyMap, PropertyMapBuilder};
use crate::db::AletheiaDB;

const AS_OF_KEYS: [&str; 2] = ["as_of_valid_time", "as_of_transaction_time"];
const PAST: &str = "2000-01-01T00:00:00Z";

fn setup() -> (Arc<AletheiaDB>, AletheiaMcpServer) {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    (db, server)
}

fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> (Value, bool) {
    let result = server.dispatch_tool(tool, args);
    let is_error = result.is_error.unwrap_or(false);
    let text = AletheiaMcpServer::extract_text(result);
    (
        serde_json::from_str(&text).expect("tool output is JSON"),
        is_error,
    )
}

fn props(n: i64) -> PropertyMap {
    PropertyMapBuilder::new().insert("n", n).build()
}

/// Whether the advertised input schema of `tool` has the parameter `key`.
fn advertises(tool: &rmcp::model::Tool, key: &str) -> bool {
    tool.input_schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| properties.contains_key(key))
}

fn assert_refused(value: &Value, is_error: bool, tool: &str, field: &str) {
    assert!(is_error, "{tool} accepted {field}: {value}");
    let error = &value["error"];
    assert_eq!(error["code"], "INVALID_ARGUMENT", "{tool}: {value}");
    assert_eq!(error["retriable"], false, "{tool}: {value}");
    assert_eq!(error["details"]["field"], field, "{tool}: {value}");
    assert_eq!(error["details"]["tool"], tool, "{tool}: {value}");
    assert_eq!(
        error["details"]["reason"], "as_of_not_supported",
        "{tool}: {value}"
    );
    let message = error["message"].as_str().unwrap_or_default();
    assert!(message.contains(field), "{tool}: {message}");
}

#[test]
fn current_state_reads_refuse_as_of_and_name_the_tool_to_use() {
    let (db, server) = setup();
    let a = db.create_node("Person", props(1)).expect("a").as_u64();
    for (tool, args, alternative) in [
        ("get_node", json!({"node_id": a}), "get_node_at_time"),
        (
            "list_nodes",
            json!({"label": "Person"}),
            "find_nodes_at_time",
        ),
        ("get_outgoing_edges", json!({"node_id": a}), "traverse"),
        ("get_incoming_edges", json!({"node_id": a}), "traverse"),
        (
            "find_similar",
            json!({"property_name": "v", "embedding": [0.1]}),
            "find_nodes_at_time",
        ),
        // Its own `valid_time` and `transaction_time` read the past.
        (
            "hybrid_query",
            json!({"start_node_id": a}),
            "Its parameter is `",
        ),
        ("get_edge", json!({"edge_id": 0}), "get_edge_at_time"),
        ("count_nodes", json!({}), "get_schema"),
    ] {
        for field in AS_OF_KEYS {
            let mut args = args.clone();
            args[field] = json!(PAST);
            let (value, is_error) = call(&server, tool, args);
            assert_refused(&value, is_error, tool, field);
            let message = value["error"]["message"].as_str().unwrap_or_default();
            assert!(message.contains(alternative), "{tool}: {message}");
        }
    }
}

/// Walks every advertised tool, so a tool added later is covered too: a key
/// that the schema lists gets past the check, and any other is refused.
#[test]
fn every_tool_refuses_exactly_the_as_of_keys_it_does_not_advertise() {
    let (_db, server) = setup();
    let mut accepted = 0;
    for tool in tool_definitions() {
        for field in AS_OF_KEYS {
            let (value, is_error) = call(&server, &tool.name, json!({ field: PAST }));
            if advertises(&tool, field) {
                accepted += 1;
                assert_ne!(
                    value["error"]["details"]["reason"], "as_of_not_supported",
                    "{}: {value}",
                    tool.name
                );
            } else {
                assert_refused(&value, is_error, &tool.name, field);
            }
        }
    }
    assert!(accepted >= 4, "traverse and get_schema take both keys");
}

/// The tools the refusal names must exist, and must not refuse as well.
#[test]
fn named_alternatives_are_advertised_tools() {
    let (_db, server) = setup();
    let tools = tool_definitions();
    for tool in &tools {
        let (value, _) = call(&server, &tool.name, json!({ "as_of_valid_time": PAST }));
        let Some(alternatives) = value["error"]["details"]["use_instead"].as_array() else {
            continue;
        };
        for name in alternatives {
            assert!(
                tools.iter().any(|t| Some(t.name.as_ref()) == name.as_str()),
                "{} points at {name}",
                tool.name
            );
        }
    }
}

/// A client that sends every optional field, unset ones as null, still works.
#[test]
fn a_null_as_of_is_an_absent_as_of() {
    let (db, server) = setup();
    let a = db.create_node("Person", props(1)).expect("a").as_u64();
    let (value, is_error) = call(
        &server,
        "get_node",
        json!({"node_id": a, "as_of_valid_time": null, "as_of_transaction_time": null}),
    );
    assert!(!is_error, "{value}");
    assert_eq!(value["properties"]["n"], 1, "{value}");
}

/// The refusal is about the argument, so it must not hide an unknown tool.
#[test]
fn an_unknown_tool_is_still_not_found() {
    let (_db, server) = setup();
    let (value, _) = call(&server, "no_such_tool", json!({ "as_of_valid_time": PAST }));
    assert_eq!(value["error"]["code"], "NOT_FOUND", "{value}");
}

/// A refused write writes nothing.
#[test]
fn a_write_with_as_of_is_refused_and_points_at_valid_time() {
    let (db, server) = setup();
    let (value, is_error) = call(
        &server,
        "create_node",
        json!({"label": "Person", "properties": {}, "as_of_valid_time": PAST}),
    );
    assert_refused(&value, is_error, "create_node", "as_of_valid_time");
    let message = value["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("`valid_time`"), "{message}");
    assert_eq!(db.node_count(), 0);
}

/// `as_of_*` in a description tells an agent that the tool takes it.
#[test]
fn provenance_hint_offers_as_of_only_where_it_is_accepted() {
    for tool in tool_definitions() {
        if !is_provenance_filterable_tool(&tool.name) {
            continue;
        }
        let description = tool.description.as_deref().unwrap_or_default();
        assert_eq!(
            description.contains("composes with `as_of_*`"),
            advertises(&tool, "as_of_valid_time"),
            "{}: {description}",
            tool.name
        );
    }
    assert!(PROVENANCE_FILTERABLE_TOOLS.contains(&"get_node"));
}

/// Issue #4045, finding 2: version numbers passed where version ids belong.
#[test]
fn diff_with_version_numbers_names_the_version_ids() {
    let (db, server) = setup();
    let a = db.create_node("Person", props(1)).expect("a");
    let b = db.create_node("Person", props(1)).expect("b");
    let e = db.create_edge(a, b, "KNOWS", props(1)).expect("e");
    db.update_node_with_valid_time(a, props(2), None)
        .expect("update a");
    db.update_edge_with_valid_time(e, props(2), None)
        .expect("update e");

    for (diff_tool, history_tool, key, id) in [
        (
            "diff_node_versions",
            "get_node_history",
            "node_id",
            a.as_u64(),
        ),
        (
            "diff_edge_versions",
            "get_edge_history",
            "edge_id",
            e.as_u64(),
        ),
    ] {
        let (history, _) = call(&server, history_tool, json!({ key: id }));
        let ids: Vec<u64> = history["versions"]
            .as_array()
            .expect("versions")
            .iter()
            .map(|v| v["version_id"].as_u64().expect("version_id"))
            .collect();

        // A version id that no entity has, then one that another entity has.
        let foreign = (0..ids[1]).find(|v| !ids.contains(v)).expect("foreign id");
        for (from, to, field, bad) in [
            (ids[0], 9_999, "to_version", 9_999),
            (foreign, ids[1], "from_version", foreign),
        ] {
            let (value, is_error) = call(
                &server,
                diff_tool,
                json!({ key: id, "from_version": from, "to_version": to }),
            );
            assert!(is_error, "{diff_tool}: {value}");
            let error = &value["error"];
            assert_eq!(error["code"], "NOT_FOUND", "{value}");
            assert_eq!(error["details"]["field"], field, "{value}");
            assert_eq!(error["details"]["version_id"], bad, "{value}");
            assert_eq!(error["details"][key], id, "{value}");
            assert_eq!(error["details"]["history_tool"], history_tool, "{value}");
            assert_eq!(
                error["details"]["versions"],
                json!([
                    {"version_number": 1, "version_id": ids[0]},
                    {"version_number": 2, "version_id": ids[1]},
                ]),
                "{value}"
            );
            let message = error["message"].as_str().unwrap_or_default();
            assert!(message.contains("version_number"), "{message}");
            assert!(message.contains(history_tool), "{message}");
        }
    }
}

/// The listed versions are bounded: an entity can have thousands.
#[test]
fn diff_error_lists_only_the_newest_versions() {
    let (db, server) = setup();
    let a = db.create_node("Person", props(0)).expect("a");
    for n in 1..30 {
        db.update_node_with_valid_time(a, props(n), None)
            .expect("update");
    }
    let (value, _) = call(
        &server,
        "diff_node_versions",
        json!({"node_id": a.as_u64(), "from_version": 9_998, "to_version": 9_999}),
    );
    let versions = value["error"]["details"]["versions"]
        .as_array()
        .unwrap_or_else(|| panic!("versions: {value}"));
    assert_eq!(versions.len(), 20, "{value}");
    assert_eq!(versions[19]["version_number"], 30, "{value}");
    assert_eq!(value["error"]["details"]["version_count"], 30, "{value}");
}
