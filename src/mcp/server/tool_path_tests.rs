//! MCP tool paths the coverage job found unexercised (Issue #3948):
//! property lookups in `list_nodes`, the no-label hint, the `query` tool's
//! namespace errors, `traverse` time travel, and `find_nodes_at_time` by
//! property, scoped and unscoped.

use std::sync::Arc;

use serde_json::json;

use super::AletheiaMcpServer;
use crate::core::property::PropertyMapBuilder;
use crate::db::AletheiaDB;

fn call(server: &AletheiaMcpServer, tool: &str, args: serde_json::Value) -> serde_json::Value {
    let text = server.dispatch_tool_json(tool, args);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{tool}: not JSON ({e}): {text}"))
}

/// a -R-> b, both in the default namespace with `team: "x"`, and c in `team`.
fn seeded() -> (AletheiaMcpServer, u64, u64) {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    let a = call(
        &server,
        "create_node",
        json!({"label": "P", "properties": {"name": "a", "team": "x"}}),
    );
    let b = call(
        &server,
        "create_node",
        json!({"label": "P", "properties": {"name": "b", "team": "x"}}),
    );
    let (a, b) = (
        a["id"].as_u64().expect("a id"),
        b["id"].as_u64().expect("b id"),
    );
    call(
        &server,
        "create_edge",
        json!({"source_id": a, "target_id": b, "label": "R"}),
    );
    db.create_node_in_namespace(
        "P",
        PropertyMapBuilder::new().insert("name", "c").build(),
        "team",
    )
    .expect("c");
    (server, a, b)
}

fn is_rfc3339_utc(value: &serde_json::Value) -> bool {
    value
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .is_some()
}

#[test]
fn list_nodes_by_property_pages_the_matches() {
    let (server, a, b) = seeded();
    let first = call(
        &server,
        "list_nodes",
        json!({"label": "P", "property_key": "team", "property_value": "x", "limit": 1}),
    );
    assert_eq!(first["total_matching"], 2, "{first}");
    assert_eq!(first["has_more"], true, "{first}");
    assert_eq!(first["next_offset"], 1, "{first}");
    assert_eq!(first["nodes"][0]["id"], a, "{first}");

    let second = call(
        &server,
        "list_nodes",
        json!({"label": "P", "property_key": "team", "property_value": "x", "limit": 1, "offset": 1}),
    );
    assert_eq!(second["has_more"], false, "{second}");
    assert_eq!(second["nodes"][0]["id"], b, "{second}");

    let bad = call(
        &server,
        "list_nodes",
        json!({"label": "P", "property_key": "team", "property_value": {"nested": 1}}),
    );
    assert_eq!(bad["error"]["code"], "INVALID_ARGUMENT", "{bad}");

    // Without a label there is no index to list from: the tool says so and
    // reports the total instead.
    let hint = call(&server, "list_nodes", json!({}));
    assert_eq!(hint["count"], 0, "{hint}");
    assert_eq!(hint["total_count"], 2, "{hint}");
    assert!(
        hint["message"]
            .as_str()
            .is_some_and(|m| m.contains("label")),
        "{hint}"
    );
}

#[test]
fn query_tool_reports_each_namespace_error() {
    let (server, _, _) = seeded();
    let query = |namespace: &str, text: &str| {
        call(
            &server,
            "query",
            json!({"language": "cypher", "query": text, "namespace": namespace}),
        )
    };

    let unknown = query("nope", "MATCH (n:P) RETURN n");
    assert_eq!(unknown["error"]["code"], "NOT_FOUND", "{unknown}");
    assert_eq!(
        unknown["error"]["details"]["namespace"], "nope",
        "{unknown}"
    );

    let conflict = query("team", "USE NAMESPACE 'other' MATCH (n:P) RETURN n");
    assert_eq!(conflict["error"]["code"], "INVALID_ARGUMENT", "{conflict}");
    assert_eq!(conflict["error"]["kind"], "invalid_request", "{conflict}");
    // A conflict never names the namespaces involved.
    assert!(conflict["error"]["details"].is_null(), "{conflict}");

    let reserved = query("__aletheia_x", "MATCH (n:P) RETURN n");
    assert_eq!(reserved["error"]["code"], "INVALID_ARGUMENT", "{reserved}");
    assert_eq!(
        reserved["error"]["details"]["namespace"], "__aletheia_x",
        "{reserved}"
    );

    let multi = query("team", "MATCH (a:P)-[r:R]->(b) RETURN r");
    assert_eq!(multi["error"]["code"], "INVALID_ARGUMENT", "{multi}");
    assert_eq!(multi["error"]["kind"], "unsupported_construct", "{multi}");
}

#[test]
fn traverse_as_of_reports_its_coordinates_as_rfc3339() {
    let (server, a, b) = seeded();
    for args in [
        json!({"start_node_id": a, "edge_label": "R", "as_of_valid_time": "2099-01-01T00:00:00Z"}),
        json!({"start_node_id": a, "edge_label": "R", "namespace": "all",
               "as_of_valid_time": "2099-01-01T00:00:00Z"}),
    ] {
        let out = call(&server, "traverse", args.clone());
        assert_eq!(out["count"], 1, "{args}: {out}");
        assert_eq!(out["results"][0]["node"]["id"], b, "{out}");
        assert_eq!(
            out["as_of_valid_time"], "2099-01-01T00:00:00.000000Z",
            "{out}"
        );
        assert!(is_rfc3339_utc(&out["as_of_transaction_time"]), "{out}");
    }

    let unknown = call(
        &server,
        "traverse",
        json!({"start_node_id": a, "edge_label": "R", "namespace": ["default", "nope"]}),
    );
    assert_eq!(unknown["error"]["code"], "NOT_FOUND", "{unknown}");
}

#[test]
fn find_nodes_at_time_by_property_respects_the_scope() {
    let (server, a, b) = seeded();
    let unscoped = call(
        &server,
        "find_nodes_at_time",
        json!({"label": "P", "property_key": "team", "property_value": "x",
               "valid_time": "2099-01-01T00:00:00Z"}),
    );
    let ids: Vec<u64> = unscoped["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .filter_map(|n| n["id"].as_u64())
        .collect();
    assert_eq!(ids, [a, b], "{unscoped}");

    let scoped = call(
        &server,
        "find_nodes_at_time",
        json!({"label": "P", "property_key": "name", "property_value": "c",
               "valid_time": "2099-01-01T00:00:00Z", "namespace": "team"}),
    );
    assert_eq!(scoped["count"], 1, "{scoped}");
    assert_eq!(scoped["nodes"][0]["namespace"], "team", "{scoped}");

    // `c` is not in the default namespace.
    let isolated = call(
        &server,
        "find_nodes_at_time",
        json!({"label": "P", "property_key": "name", "property_value": "c",
               "valid_time": "2099-01-01T00:00:00Z"}),
    );
    assert_eq!(isolated["count"], 0, "{isolated}");
}
