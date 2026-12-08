//! The `namespace: "all"` paths of `list_nodes` and `find_similar`: the
//! unscoped property lookup, label scan and similarity search, each with and
//! without a provenance filter (Issue #3948).

use std::sync::Arc;

use serde_json::json;

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;

fn call(server: &AletheiaMcpServer, tool: &str, args: serde_json::Value) -> serde_json::Value {
    let text = server.dispatch_tool_json(tool, args);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{tool}: not JSON ({e}): {text}"))
}

/// Three `Doc` nodes: `near` and `mid` from source "sensor", `far` from
/// "manual"; all with team "x" and a 2-d embedding.
fn docs() -> (AletheiaMcpServer, Vec<u64>) {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    let enabled = call(
        &server,
        "enable_vector_index",
        json!({"property_name": "embedding", "dimensions": 2, "distance_metric": "cosine"}),
    );
    assert_eq!(enabled["success"], true, "{enabled}");
    let ids = [
        ("near", [1.0, 0.0], "sensor"),
        ("mid", [0.8, 0.6], "sensor"),
        ("far", [0.0, 1.0], "manual"),
    ]
    .into_iter()
    .map(|(name, embedding, source)| {
        let made = call(
            &server,
            "create_node",
            json!({
                "label": "Doc",
                "properties": {"name": name, "team": "x", "embedding": embedding},
                "provenance": {"source": source}
            }),
        );
        made["id"].as_u64().unwrap_or_else(|| panic!("{made}"))
    })
    .collect();
    (server, ids)
}

fn names(nodes: &serde_json::Value) -> Vec<String> {
    nodes
        .as_array()
        .expect("array")
        .iter()
        .map(|n| {
            let node = n.get("node").unwrap_or(n);
            node["properties"]["name"]
                .as_str()
                .expect("name")
                .to_string()
        })
        .collect()
}

#[test]
fn unscoped_property_lookup_pages_and_filters_by_provenance() {
    let (server, _) = docs();
    let page = call(
        &server,
        "list_nodes",
        json!({"namespace": "all", "label": "Doc", "property_key": "team",
               "property_value": "x", "limit": 2}),
    );
    assert_eq!(page["count"], 2, "{page}");
    assert_eq!(page["total_matching"], 3, "{page}");
    assert_eq!(page["has_more"], true, "{page}");
    assert_eq!(page["next_offset"], 2, "{page}");

    let filtered = call(
        &server,
        "list_nodes",
        json!({"namespace": "all", "label": "Doc", "property_key": "team",
               "property_value": "x", "provenance_source": "manual"}),
    );
    assert_eq!(names(&filtered["nodes"]), ["far"], "{filtered}");
    // A filtered page does not claim an unfiltered total.
    assert!(filtered.get("total_matching").is_none(), "{filtered}");

    let bad = call(
        &server,
        "list_nodes",
        json!({"namespace": "all", "label": "Doc", "property_key": "team",
               "property_value": {"nested": 1}}),
    );
    assert_eq!(bad["error"]["code"], "INVALID_ARGUMENT", "{bad}");
}

#[test]
fn unscoped_label_scan_pages_and_hints_without_a_label() {
    let (server, _) = docs();
    let first = call(
        &server,
        "list_nodes",
        json!({"namespace": "all", "label": "Doc", "limit": 2}),
    );
    assert_eq!(first["count"], 2, "{first}");
    assert_eq!(first["has_more"], true, "{first}");
    let rest = call(
        &server,
        "list_nodes",
        json!({"namespace": "all", "label": "Doc", "limit": 2, "offset": 2}),
    );
    assert_eq!(rest["count"], 1, "{rest}");
    assert_eq!(rest["has_more"], false, "{rest}");

    let sensor = call(
        &server,
        "list_nodes",
        json!({"namespace": "all", "label": "Doc", "provenance_source": "sensor"}),
    );
    let mut got = names(&sensor["nodes"]);
    got.sort();
    assert_eq!(got, ["mid", "near"], "{sensor}");

    let hint = call(&server, "list_nodes", json!({"namespace": "all"}));
    assert_eq!(hint["total_count"], 3, "{hint}");
    assert_eq!(hint["count"], 0, "{hint}");
}

#[test]
fn unscoped_similarity_ranks_pages_and_filters_candidates() {
    let (server, _) = docs();
    let top = call(
        &server,
        "find_similar",
        json!({"namespace": "all", "property_name": "embedding",
               "embedding": [1.0, 0.0], "k": 2}),
    );
    assert_eq!(names(&top["results"]), ["near", "mid"], "{top}");
    assert_eq!(top["has_more"], true, "{top}");

    let next = call(
        &server,
        "find_similar",
        json!({"namespace": "all", "property_name": "embedding",
               "embedding": [1.0, 0.0], "k": 2, "offset": 2}),
    );
    assert_eq!(names(&next["results"]), ["far"], "{next}");
    assert_eq!(next["has_more"], false, "{next}");

    // The filter applies to candidates before paging, so the top result
    // is the best *matching* node, not an empty page.
    let manual = call(
        &server,
        "find_similar",
        json!({"namespace": "all", "property_name": "embedding",
               "embedding": [1.0, 0.0], "k": 1, "provenance_source": "manual"}),
    );
    assert_eq!(names(&manual["results"]), ["far"], "{manual}");
    assert_eq!(manual["has_more"], false, "{manual}");
}
