//! Issue #4043: node and edge bodies carry `version_id`, the exact fact
//! version the body reflects, so a client can cite it in `derived_from`
//! straight from the response it just received (derivation-lineage guide,
//! § MCP surface).

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;

fn setup() -> AletheiaMcpServer {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    AletheiaMcpServer::new(db)
}

fn ok(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let result = server.dispatch_tool(tool, args);
    let is_error = result.is_error.unwrap_or(false);
    let text = AletheiaMcpServer::extract_text(result);
    let value: Value = serde_json::from_str(&text).expect("tool output is JSON");
    assert!(!is_error, "{tool}: {value}");
    value
}

fn version_of(body: &Value) -> u64 {
    body["version_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("body has no numeric version_id: {body}"))
}

/// The `version_id` of the newest entry `get_*_history` lists.
fn latest_history_version(server: &AletheiaMcpServer, tool: &str, key: &str, id: u64) -> u64 {
    let history = ok(server, tool, json!({ key: id }));
    let versions = history["versions"].as_array().expect("versions array");
    versions
        .last()
        .and_then(|v| v["version_id"].as_u64())
        .unwrap_or_else(|| panic!("history has a last version_id: {history}"))
}

fn node_ref(id: u64, version: u64) -> Value {
    json!({"entity_kind": "node", "id": id, "version": version})
}

#[test]
fn node_writes_and_reads_carry_the_version_history_lists() {
    let server = setup();
    let created = ok(
        &server,
        "create_node",
        json!({"label": "Doc", "properties": {"t": "A"}}),
    );
    let id = created["id"].as_u64().expect("id");
    let v1 = version_of(&created);
    assert_eq!(
        v1,
        latest_history_version(&server, "get_node_history", "node_id", id)
    );
    assert_eq!(
        version_of(&ok(&server, "get_node", json!({"node_id": id}))),
        v1
    );

    let updated = ok(
        &server,
        "update_node",
        json!({"node_id": id, "properties": {"t": "A2"}}),
    );
    let v2 = version_of(&updated);
    assert_ne!(v1, v2, "an update is a new fact version");
    assert_eq!(
        v2,
        latest_history_version(&server, "get_node_history", "node_id", id)
    );
    assert_eq!(
        version_of(&ok(&server, "get_node", json!({"node_id": id}))),
        v2
    );

    // A list read reports the same version as the point read.
    let listed = ok(&server, "list_nodes", json!({"label": "Doc"}));
    let row = listed["nodes"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["id"] == id))
        .unwrap_or_else(|| panic!("list_nodes has the node: {listed}"));
    assert_eq!(version_of(row), v2);
}

#[test]
fn edge_writes_and_reads_carry_the_version_history_lists() {
    let server = setup();
    let a = ok(&server, "create_node", json!({"label": "Doc"}))["id"].clone();
    let b = ok(&server, "create_node", json!({"label": "Doc"}))["id"].clone();
    let created = ok(
        &server,
        "create_edge",
        json!({"source_id": a, "target_id": b, "label": "CITES", "properties": {}}),
    );
    let id = created["id"].as_u64().expect("id");
    let e1 = version_of(&created);
    assert_eq!(
        e1,
        latest_history_version(&server, "get_edge_history", "edge_id", id)
    );
    assert_eq!(
        version_of(&ok(&server, "get_edge", json!({"edge_id": id}))),
        e1
    );

    let updated = ok(
        &server,
        "update_edge",
        json!({"edge_id": id, "properties": {"w": 2}}),
    );
    let e2 = version_of(&updated);
    assert_ne!(e1, e2);
    assert_eq!(
        e2,
        latest_history_version(&server, "get_edge_history", "edge_id", id)
    );
    assert_eq!(
        version_of(&ok(&server, "get_edge", json!({"edge_id": id}))),
        e2
    );
}

/// The documented flow end to end: write sources, cite the `version_id`
/// from their write responses, then walk the lineage both ways.
#[test]
fn derived_from_accepts_the_version_id_a_write_returned() {
    let server = setup();
    let a = ok(
        &server,
        "create_node",
        json!({"label": "Doc", "properties": {"t": "A"}}),
    );
    let b = ok(
        &server,
        "create_node",
        json!({"label": "Doc", "properties": {"t": "B"}}),
    );
    let (a_id, a_ver) = (a["id"].as_u64().expect("id"), version_of(&a));
    let (b_id, b_ver) = (b["id"].as_u64().expect("id"), version_of(&b));

    let summary = ok(
        &server,
        "create_node",
        json!({
            "label": "Summary",
            "properties": {"t": "A+B"},
            "derived_from": [node_ref(a_id, a_ver), node_ref(b_id, b_ver)],
        }),
    );
    let s_id = summary["id"].as_u64().expect("id");
    let s_ver = version_of(&summary);

    let up = ok(&server, "lineage_upstream", node_ref(s_id, s_ver));
    assert_eq!(up["count"], 2, "{up}");
    let mut cited: Vec<(u64, u64)> = up["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|e| {
            (
                e["id"].as_u64().expect("id"),
                e["version"].as_u64().expect("v"),
            )
        })
        .collect();
    cited.sort_unstable();
    let mut expected = vec![(a_id, a_ver), (b_id, b_ver)];
    expected.sort_unstable();
    assert_eq!(cited, expected, "{up}");

    // Revise A: the cited version is now superseded, and the response to the
    // revision names the new version, which is not yet cited by anything.
    let revised = ok(
        &server,
        "update_node",
        json!({"node_id": a_id, "properties": {"t": "A2"}}),
    );
    let a2 = version_of(&revised);
    let down = ok(&server, "lineage_downstream", node_ref(a_id, a_ver));
    assert_eq!(down["count"], 1, "{down}");
    assert_eq!(down["entries"][0]["id"], s_id, "{down}");
    let up = ok(&server, "lineage_upstream", node_ref(s_id, s_ver));
    let a_entry = up["entries"]
        .as_array()
        .and_then(|es| es.iter().find(|e| e["id"] == a_id))
        .unwrap_or_else(|| panic!("A in closure: {up}"));
    assert_eq!(a_entry["status"], "superseded", "{up}");
    assert_eq!(
        ok(&server, "lineage_downstream", node_ref(a_id, a2))["count"],
        0
    );
}

/// An as-of read names the version that was visible then, not the head.
#[test]
fn point_in_time_reads_carry_the_version_visible_then() {
    let server = setup();
    let created = ok(
        &server,
        "create_node",
        json!({"label": "Doc", "properties": {"t": "A"}, "valid_time": "2024-01-01T00:00:00Z"}),
    );
    let id = created["id"].as_u64().expect("id");
    let v1 = version_of(&created);
    let updated = ok(
        &server,
        "update_node",
        json!({"node_id": id, "properties": {"t": "B"}, "valid_time": "2024-06-01T00:00:00Z"}),
    );
    let v2 = version_of(&updated);

    let then = ok(
        &server,
        "get_node_at_time",
        json!({"node_id": id, "valid_time": "2024-03-01T00:00:00Z"}),
    )["node"]
        .clone();
    assert_eq!(then["properties"]["t"], "A", "{then}");
    let then_version = version_of(&then);
    assert_ne!(then_version, v2, "{then}");

    // Whatever id the read reports, it must be one lineage accepts and the
    // history lists, so it can be cited.
    let history = ok(&server, "get_node_history", json!({"node_id": id}));
    let listed: Vec<u64> = history["versions"]
        .as_array()
        .expect("versions")
        .iter()
        .filter_map(|v| v["version_id"].as_u64())
        .collect();
    assert!(
        listed.contains(&then_version),
        "{then_version} in {history}"
    );
    assert_eq!(then_version, v1, "{history}");

    let now = ok(&server, "get_node", json!({"node_id": id}));
    assert_eq!(version_of(&now), v2);
    let cited = ok(
        &server,
        "create_node",
        json!({"label": "Note", "derived_from": [node_ref(id, then_version)]}),
    );
    let up = ok(
        &server,
        "lineage_upstream",
        node_ref(cited["id"].as_u64().expect("id"), version_of(&cited)),
    );
    assert_eq!(up["count"], 1, "{up}");
}

/// A backdated update re-asserts the open head as a structural version.
/// The response must still name a citable fact version.
#[test]
fn backdated_update_reports_a_non_structural_version() {
    let server = setup();
    let created = ok(
        &server,
        "create_node",
        json!({"label": "Doc", "properties": {"t": "A"}, "valid_time": "2024-01-01T00:00:00Z"}),
    );
    let id = created["id"].as_u64().expect("id");
    ok(
        &server,
        "update_node",
        json!({"node_id": id, "properties": {"t": "C"}, "valid_time": "2024-09-01T00:00:00Z"}),
    );
    let backfill = ok(
        &server,
        "update_node",
        json!({"node_id": id, "properties": {"t": "B"}, "valid_time": "2024-05-01T00:00:00Z"}),
    );
    let history = ok(&server, "get_node_history", json!({"node_id": id}));
    let listed: Vec<u64> = history["versions"]
        .as_array()
        .expect("versions")
        .iter()
        .filter_map(|v| v["version_id"].as_u64())
        .collect();
    let reported = version_of(&backfill);
    assert!(
        !crate::core::id::VersionId::new(reported)
            .expect("valid id")
            .is_structural(),
        "{backfill}"
    );
    assert!(listed.contains(&reported), "{reported} in {history}");
    let read = ok(&server, "get_node", json!({"node_id": id}));
    let read_version = version_of(&read);
    assert!(
        listed.contains(&read_version),
        "{read_version} in {history}"
    );
}
