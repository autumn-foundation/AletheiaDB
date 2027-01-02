//! The namespace and crypto-shred subject tools after the move to typed
//! `run_*` functions: success paths, argument errors, the designate-target
//! cap on both the JSON and typed paths, and wrapper parity.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{AletheiaMcpServer, tool_definitions};
use crate::core::PropertyMapBuilder;
use crate::db::AletheiaDB;
use crate::mcp::tools::{
    CreateNamespaceRequest, DescribeNamespaceRequest, DesignateSubjectRequest,
    DesignationTargetInput, ListNamespacesRequest,
};

fn setup() -> (Arc<AletheiaDB>, AletheiaMcpServer) {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    (db, server)
}

/// A persistent, encryption-configured database, so the crypto-shred key
/// hierarchy is available.
fn encrypted_db(root: &std::path::Path) -> Arc<AletheiaDB> {
    use crate::config::{AletheiaDBConfig, WalConfigBuilder};
    use crate::encryption::config::EncryptionConfig;
    use crate::storage::index_persistence::PersistenceConfig;

    let key_file = root.join("mek.key");
    crate::encryption::FileKeyProvider::generate_key_file(&key_file).expect("generate key file");
    let config = AletheiaDBConfig::builder()
        .wal(WalConfigBuilder::new().wal_dir(root.join("wal")).build())
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: root.join("data"),
            load_on_startup: true,
            ..Default::default()
        })
        .encryption(EncryptionConfig::file_based(&key_file))
        .build();
    Arc::new(AletheiaDB::with_unified_config(config).expect("encrypted db init"))
}

/// Dispatch a tool by name and parse its text payload.
fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> (Value, bool) {
    let result = server.dispatch_tool(tool, args);
    let is_error = result.is_error.unwrap_or(false);
    let text = AletheiaMcpServer::extract_text(result);
    (
        serde_json::from_str(&text).expect("tool output is JSON"),
        is_error,
    )
}

fn ok(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let (value, is_error) = call(server, tool, args);
    assert!(!is_error, "{tool}: {value}");
    value
}

fn err(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let (value, is_error) = call(server, tool, args);
    assert!(is_error, "{tool} should fail: {value}");
    value
}

fn code(value: &Value) -> &str {
    value["error"]["code"].as_str().unwrap_or_default()
}

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("tool output is JSON")
}

#[test]
fn namespaces_are_created_listed_and_described_with_counts() {
    let (db, server) = setup();
    let created = ok(
        &server,
        "create_namespace",
        json!({"name": "team", "description": "shared"}),
    );
    assert_eq!(created["name"], "team");
    assert_eq!(created["description"], "shared");
    db.create_node_in_namespace("Doc", Default::default(), "team")
        .expect("team node");

    let listed = ok(&server, "list_namespaces", json!({}));
    assert_eq!(listed["count"], 2, "{listed}");
    let team = listed["namespaces"]
        .as_array()
        .expect("namespaces")
        .iter()
        .find(|ns| ns["name"] == "team")
        .expect("team listed")
        .clone();
    assert_eq!(team["node_count"], 1, "{team}");
    assert_eq!(team["edge_count"], 0, "{team}");

    let described = ok(&server, "describe_namespace", json!({"name": "team"}));
    assert_eq!(described, team);
    let described = ok(&server, "describe_namespace", json!({"name": "default"}));
    assert_eq!(described["node_count"], 0, "{described}");
}

#[test]
fn namespace_tools_report_conflicts_and_bad_arguments() {
    let (_db, server) = setup();
    ok(&server, "create_namespace", json!({"name": "team"}));
    let cases = [
        ("create_namespace", json!({"name": "team"}), "CONFLICT"),
        ("create_namespace", json!({"name": "default"}), "CONFLICT"),
        (
            "create_namespace",
            json!({"name": "all"}),
            "INVALID_ARGUMENT",
        ),
        ("create_namespace", json!({}), "INVALID_ARGUMENT"),
        (
            "describe_namespace",
            json!({"name": "missing"}),
            "NOT_FOUND",
        ),
        ("describe_namespace", json!({"name": 3}), "INVALID_ARGUMENT"),
        ("list_namespaces", json!([1]), "INVALID_ARGUMENT"),
    ];
    for (tool, args, expected) in cases {
        let v = err(&server, tool, args.clone());
        assert_eq!(code(&v), expected, "{tool} {args}: {v}");
    }
}

#[test]
fn namespace_wrappers_match_the_dispatch_path() {
    let (_db, server) = setup();
    let create = CreateNamespaceRequest {
        name: "team".into(),
        description: None,
    };
    let typed = parse(&server.create_namespace(create.clone()));
    assert_eq!(typed["name"], "team", "{typed}");
    // A second create is a conflict on both paths.
    assert_eq!(
        parse(&server.create_namespace(create.clone())),
        ok_or_err(&server, "create_namespace", &create)
    );
    assert_eq!(
        parse(&server.list_namespaces(ListNamespacesRequest::default())),
        ok(&server, "list_namespaces", json!({}))
    );
    let describe = DescribeNamespaceRequest {
        name: "team".into(),
    };
    assert_eq!(
        parse(&server.describe_namespace(describe.clone())),
        ok_or_err(&server, "describe_namespace", &describe)
    );
}

fn ok_or_err(server: &AletheiaMcpServer, tool: &str, req: &impl serde::Serialize) -> Value {
    call(server, tool, serde_json::to_value(req).expect("serialize")).0
}

#[test]
fn designate_targets_are_validated_and_capped_on_both_paths() {
    let (_db, server) = setup();
    let server = server.with_max_designate_targets(1);
    let target = json!({"entity_kind": "node", "id": 1});

    let v = err(
        &server,
        "designate_subject",
        json!({"subject_id": "s", "targets": [target, target]}),
    );
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    assert_eq!(v["error"]["details"], json!({"limit": 1, "submitted": 2}));
    let typed = DesignateSubjectRequest {
        subject_id: "s".into(),
        targets: vec![
            DesignationTargetInput {
                entity_kind: "node".into(),
                id: 1,
                keys: None,
            };
            2
        ],
    };
    assert_eq!(parse(&server.designate_subject(typed)), v);

    let v = err(
        &server,
        "designate_subject",
        json!({"subject_id": "s", "targets": [{"entity_kind": "vertex", "id": 1}]}),
    );
    assert_eq!(
        v["error"]["message"],
        "invalid entity_kind 'vertex' (expected 'node' or 'edge')"
    );
    let v = err(&server, "designate_subject", json!({"subject_id": "s"}));
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    let v = err(&server, "erase_subject", json!({}));
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
}

#[test]
fn subjects_are_designated_over_every_target_kind_and_erased() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db = encrypted_db(tmp.path());
    let props = || {
        PropertyMapBuilder::new()
            .insert("email", "a@example.test")
            .insert("name", "A")
            .build()
    };
    let a = db.create_node("Person", props()).expect("a");
    let b = db.create_node("Person", props()).expect("b");
    let e = db.create_edge(a, b, "KNOWS", props()).expect("edge");
    let f = db.create_edge(b, a, "KNOWS", props()).expect("edge");
    let server = AletheiaMcpServer::new(Arc::clone(&db));

    let v = ok(
        &server,
        "designate_subject",
        json!({"subject_id": "user-1", "targets": [
            {"entity_kind": "node", "id": a.as_u64()},
            {"entity_kind": "node", "id": b.as_u64(), "keys": ["email"]},
            {"entity_kind": "edge", "id": e.as_u64(), "keys": []},
            {"entity_kind": "edge", "id": f.as_u64(), "keys": ["email"]},
        ]}),
    );
    assert_eq!(v["targets_designated"], 4, "{v}");

    let v = ok(&server, "erase_subject", json!({"subject_id": "user-1"}));
    assert_eq!(v["subject_id"], "user-1", "{v}");
    assert!(v["signature"].is_string(), "{v}");
    assert!(v["timestamp"].is_string(), "{v}");

    let v = err(&server, "erase_subject", json!({"subject_id": "nobody"}));
    assert!(!code(&v).is_empty(), "{v}");
}

/// The schema is all that an LLM client sees. It said "Omit for the current,
/// unscoped behavior", but a read without a scope sees `default` only.
#[test]
fn a_read_schema_says_that_an_omitted_scope_is_the_default_namespace() {
    let tools = tool_definitions();
    for name in [
        "list_nodes",
        "get_edge",
        "traverse",
        "find_similar",
        "get_node_at_time",
        "get_edge_at_time",
        "find_nodes_at_time",
    ] {
        let tool = tools.iter().find(|tool| tool.name == name).expect(name);
        let text = tool.input_schema["properties"]["namespace"]["description"]
            .as_str()
            .expect(name);
        assert!(
            text.contains("the \"default\" namespace only"),
            "{name}: {text}"
        );
        assert!(!text.contains("unscoped"), "{name}: {text}");
    }
}

#[test]
fn a_read_without_a_scope_sees_the_default_namespace_only() {
    let (_db, server) = setup();
    ok(&server, "create_node", json!({"label": "Memory"}));
    ok(
        &server,
        "create_node",
        json!({"label": "Memory", "namespace": "agent"}),
    );
    let count = |args: Value| ok(&server, "list_nodes", args)["count"].clone();
    assert_eq!(count(json!({"label": "Memory"})), 1);
    assert_eq!(count(json!({"label": "Memory", "namespace": "all"})), 2);
}
