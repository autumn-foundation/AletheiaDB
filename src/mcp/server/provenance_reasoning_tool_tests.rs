//! The audit-export, provenance-chain, drift, belief-revision, contradiction,
//! counterfactual and trust tools after the move to typed `run_*` functions:
//! each argument error keeps its code and message, and the database outcomes
//! still reach the caller.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;

/// An id above `MAX_VALID_ID`, which every id constructor refuses.
const BAD_ID: u64 = u64::MAX;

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

fn message(value: &Value) -> &str {
    value["error"]["message"].as_str().unwrap_or_default()
}

/// Assert an `INVALID_ARGUMENT` whose message contains `needle`.
fn invalid(server: &AletheiaMcpServer, tool: &str, args: Value, needle: &str) {
    let value = err(server, tool, args);
    assert_eq!(code(&value), "INVALID_ARGUMENT", "{tool}: {value}");
    assert!(
        message(&value).contains(needle),
        "{tool}: expected {needle:?} in {value}"
    );
}

fn create_node(server: &AletheiaMcpServer) -> u64 {
    let created = ok(
        server,
        "create_node",
        json!({"label": "Doc", "properties": {"n": 1}}),
    );
    created["id"].as_u64().expect("node id")
}

fn chain_enabled_server() -> (tempfile::TempDir, AletheiaMcpServer) {
    use crate::config::WalConfigBuilder;
    use crate::provenance_chain::{ChainConfig, ChainFsyncMode};

    let dir = tempfile::tempdir().expect("temp dir");
    let config = crate::config::AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .chain(ChainConfig {
            enabled: true,
            fsync: ChainFsyncMode::Batched,
            dir: None,
        })
        .build();
    let db = AletheiaDB::with_unified_config(config).expect("chain-enabled db");
    (dir, AletheiaMcpServer::new(Arc::new(db)))
}

// ---------------------------------------------------------------------------
// verify_chain / export_chain_head
// ---------------------------------------------------------------------------

#[test]
fn verify_chain_null_args_mean_a_full_check() {
    let (_db, server) = setup();
    let value = err(&server, "verify_chain", Value::Null);
    assert_eq!(code(&value), "FAILED_PRECONDITION", "{value}");
}

#[test]
fn verify_chain_rejects_a_wrong_argument_type() {
    let (_db, server) = setup();
    invalid(
        &server,
        "verify_chain",
        json!({"id": "seven"}),
        "Invalid arguments:",
    );
}

#[test]
fn verify_chain_needs_both_kind_and_id() {
    let (_db, server) = setup();
    invalid(
        &server,
        "verify_chain",
        json!({"id": 1}),
        "entity_kind is required when `id` is supplied",
    );
    invalid(
        &server,
        "verify_chain",
        json!({"entity_kind": "node"}),
        "`id` is required when `entity_kind` is supplied",
    );
}

#[test]
fn verify_chain_kind_is_trimmed_and_case_insensitive() {
    let (_dir, server) = chain_enabled_server();
    let id = create_node(&server);
    let value = ok(
        &server,
        "verify_chain",
        json!({"entity_kind": " NODE ", "id": id}),
    );
    assert_eq!(value["scope"], "entity");
    assert_eq!(value["passed"], true);
}

#[test]
fn verify_chain_edge_scope_reaches_the_chain() {
    let (_dir, server) = chain_enabled_server();
    let a = create_node(&server);
    let b = create_node(&server);
    let edge = ok(
        &server,
        "create_edge",
        json!({"source_id": a, "target_id": b, "label": "LINKS"}),
    );
    let edge_id = edge["id"].as_u64().expect("edge id");
    let value = ok(
        &server,
        "verify_chain",
        json!({"entity_kind": "edge", "id": edge_id}),
    );
    assert_eq!(value["scope"], "entity");
}

#[test]
fn verify_chain_each_scope_fails_precondition_when_the_chain_is_off() {
    let (_dir, enabled) = chain_enabled_server();
    create_node(&enabled);
    let head = ok(&enabled, "export_chain_head", json!({}));

    let (_db, server) = setup();
    for args in [
        json!({}),
        json!({"entity_kind": "node", "id": 1}),
        json!({"against": head}),
    ] {
        let value = err(&server, "verify_chain", args.clone());
        assert_eq!(code(&value), "FAILED_PRECONDITION", "{args}: {value}");
    }
}

#[test]
fn export_chain_head_null_args_and_bad_args() {
    let (_db, server) = setup();
    let value = err(&server, "export_chain_head", Value::Null);
    assert_eq!(code(&value), "FAILED_PRECONDITION", "{value}");
    invalid(
        &server,
        "export_chain_head",
        json!("not an object"),
        "Invalid arguments:",
    );

    let (_dir, enabled) = chain_enabled_server();
    create_node(&enabled);
    let head = ok(&enabled, "export_chain_head", Value::Null);
    assert!(head["seq"].as_u64().is_some(), "{head}");
}

// ---------------------------------------------------------------------------
// audit_export
// ---------------------------------------------------------------------------

#[test]
fn audit_export_argument_errors_come_before_the_signing_key() {
    let (_db, server) = setup();
    invalid(
        &server,
        "audit_export",
        json!({"entity_type": "node"}),
        "Invalid arguments:",
    );
    for kind in ["node", "edge"] {
        let value = err(
            &server,
            "audit_export",
            json!({"entity_type": kind, "entity_id": BAD_ID}),
        );
        assert_eq!(code(&value), "INVALID_ARGUMENT", "{kind}: {value}");
        assert!(!message(&value).contains("signing key"), "{value}");
    }
    invalid(
        &server,
        "audit_export",
        json!({"entity_type": "vertex", "entity_id": 1}),
        "entity_type must be 'node' or 'edge', got 'vertex'",
    );
}

#[cfg(feature = "audit-export")]
mod signed {
    use super::*;

    const KEY_ENV: &str = "ALETHEIADB_AUDIT_SIGNING_KEY";

    /// Run `body` with a signing key set, removing it afterwards.
    fn with_key(body: impl FnOnce()) {
        // SAFETY: every test that touches this variable is #[serial].
        unsafe { std::env::set_var(KEY_ENV, crate::core::hex::encode(&[7u8; 32])) };
        body();
        // SAFETY: as above.
        unsafe { std::env::remove_var(KEY_ENV) };
    }

    #[test]
    #[serial_test::serial]
    fn audit_export_of_an_unknown_entity_is_not_found() {
        with_key(|| {
            let (_db, server) = setup();
            let value = err(
                &server,
                "audit_export",
                json!({"entity_type": "node", "entity_id": 424_242}),
            );
            assert_eq!(code(&value), "NOT_FOUND", "{value}");
            assert!(message(&value).starts_with("no exportable history"));
        });
    }

    #[test]
    #[serial_test::serial]
    fn audit_export_of_an_edge_uses_the_default_database_id() {
        with_key(|| {
            let (_db, server) = setup();
            let a = create_node(&server);
            let b = create_node(&server);
            let edge = ok(
                &server,
                "create_edge",
                json!({"source_id": a, "target_id": b, "label": "LINKS"}),
            );
            let value = ok(
                &server,
                "audit_export",
                json!({"entity_type": "edge", "entity_id": edge["id"]}),
            );
            assert_eq!(value["version_count"], 1);
            assert_eq!(value["entity_count"], 1);
            assert!(value["public_key"].as_str().is_some());
            let artifact = value["artifact"].to_string();
            assert!(artifact.contains("aletheiadb"), "{artifact}");
        });
    }
}

// ---------------------------------------------------------------------------
// semantic-temporal: belief revisions, drift, contradictions, counterfactuals
// ---------------------------------------------------------------------------

#[cfg(feature = "semantic-temporal")]
mod temporal {
    use super::*;

    #[test]
    fn get_belief_revisions_argument_errors() {
        let (_db, server) = setup();
        invalid(
            &server,
            "get_belief_revisions",
            json!({"entity_kind": "vertex", "id": 1}),
            "entity_kind must be 'node' or 'edge', got 'vertex'",
        );
        for kind in ["node", "edge"] {
            let value = err(
                &server,
                "get_belief_revisions",
                json!({"entity_kind": kind, "id": BAD_ID}),
            );
            assert_eq!(code(&value), "INVALID_ARGUMENT", "{kind}: {value}");
        }
        let id = create_node(&server);
        let value = err(
            &server,
            "get_belief_revisions",
            json!({"entity_kind": "node", "id": id, "as_of_transaction_time": "soon"}),
        );
        assert_eq!(code(&value), "INVALID_ARGUMENT", "{value}");
    }

    #[test]
    fn get_belief_revisions_returns_the_log() {
        let (_db, server) = setup();
        let id = create_node(&server);
        let value = ok(
            &server,
            "get_belief_revisions",
            json!({
                "entity_kind": "node",
                "id": id,
                "property_key": "n",
                "as_of_transaction_time": "2200-01-01T00:00:00Z",
                "limit": 5,
            }),
        );
        assert_eq!(value["entity"], json!({"kind": "node", "id": id}));
        assert_eq!(value["property_key"], "n");
    }

    fn monitor_args(extra: Value) -> Value {
        let mut args = json!({
            "property_key": "embedding",
            "label": "Doc",
            "metric": "cosine",
            "threshold": 0.5,
            "window_micros": 1_000_000,
        });
        if let (Some(base), Some(more)) = (args.as_object_mut(), extra.as_object()) {
            base.extend(more.clone());
        }
        args
    }

    #[test]
    fn create_drift_monitor_argument_errors_in_order() {
        let (_db, server) = setup();
        invalid(
            &server,
            "create_drift_monitor",
            monitor_args(json!({"metric": "manhattan", "target": "nowhere"})),
            "manhattan",
        );
        invalid(
            &server,
            "create_drift_monitor",
            monitor_args(json!({"target": "nowhere", "mode": "sometimes"})),
            "target must be 'per_entity' or 'label_centroid', got 'nowhere'",
        );
        invalid(
            &server,
            "create_drift_monitor",
            monitor_args(json!({"mode": "scheduled"})),
            "mode 'scheduled' requires scheduled_interval_micros",
        );
        invalid(
            &server,
            "create_drift_monitor",
            monitor_args(json!({"mode": "sometimes", "scheduled_interval_micros": 5})),
            "mode must be 'on_write' or 'scheduled', got 'sometimes'",
        );
        let value = err(
            &server,
            "create_drift_monitor",
            monitor_args(json!({"entities": [1, BAD_ID]})),
        );
        assert_eq!(code(&value), "INVALID_ARGUMENT", "{value}");
    }

    #[test]
    fn drift_monitor_lifecycle() {
        use crate::index::vector::temporal::{
            RetentionPolicy, SnapshotStrategy, TemporalVectorConfig,
        };
        use crate::index::vector::{DistanceMetric, HnswConfig};

        let (db, server) = setup();
        db.enable_temporal_vector_index(
            "embedding",
            TemporalVectorConfig {
                snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
                retention_policy: RetentionPolicy::KeepAll,
                max_snapshots: 10,
                full_snapshot_interval: 10,
                hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
            },
        )
        .expect("temporal vector index");
        let on_write = ok(&server, "create_drift_monitor", monitor_args(json!({})));
        let scheduled = ok(
            &server,
            "create_drift_monitor",
            monitor_args(json!({
                "target": "label_centroid",
                "mode": "scheduled",
                "scheduled_interval_micros": 60_000_000,
                "entities": [1, 2],
            })),
        );
        let listed = ok(&server, "list_drift_monitors", json!({}));
        assert_eq!(listed["count"], 2, "{listed}");
        invalid(
            &server,
            "list_drift_monitors",
            json!("not an object"),
            "Invalid arguments:",
        );

        for monitor in [&on_write, &scheduled] {
            ok(
                &server,
                "delete_drift_monitor",
                json!({"id": monitor["id"]}),
            );
        }
        let listed = ok(&server, "list_drift_monitors", json!({}));
        assert_eq!(listed["count"], 0, "{listed}");
        let value = err(
            &server,
            "delete_drift_monitor",
            json!({"id": on_write["id"]}),
        );
        assert_eq!(code(&value), "NOT_FOUND", "{value}");
    }

    #[test]
    fn query_drift_alarms_window_rules() {
        let (_db, server) = setup();
        invalid(
            &server,
            "query_drift_alarms",
            json!({"time_range_start": "1970-01-01T00:00:00Z"}),
            "time_range_start and time_range_end must be provided together",
        );
        let value = err(
            &server,
            "query_drift_alarms",
            json!({"time_range_start": "soon", "time_range_end": "later"}),
        );
        assert_eq!(code(&value), "INVALID_ARGUMENT", "{value}");
        let value = ok(
            &server,
            "query_drift_alarms",
            json!({
                "time_range_start": "1970-01-01T00:00:00Z",
                "time_range_end": "2200-01-01T00:00:00Z",
                "resolved": false,
                "limit": 3,
            }),
        );
        assert_eq!(value["alarms"], json!([]), "{value}");
    }

    #[test]
    fn resolve_drift_alarm_of_an_unknown_alarm_fails() {
        let (_db, server) = setup();
        let value = err(&server, "resolve_drift_alarm", json!({"alarm_id": 99}));
        assert_eq!(code(&value), "NOT_FOUND", "{value}");
        invalid(
            &server,
            "resolve_drift_alarm",
            json!({}),
            "Invalid arguments:",
        );
    }

    #[test]
    fn find_contradictions_argument_errors() {
        let (_db, server) = setup();
        invalid(
            &server,
            "find_contradictions",
            json!({"entity_kind": "rows"}),
            "entity_kind must be 'nodes', 'edges', or 'both', got 'rows'",
        );
        invalid(
            &server,
            "find_contradictions",
            json!({"entity_kind": "nodes", "valid_time_end": "2200-01-01T00:00:00Z"}),
            "valid_time_start and valid_time_end must be provided together",
        );
        invalid(
            &server,
            "find_contradictions",
            json!({"entity_kind": "nodes", "transaction_time_start": "1970-01-01T00:00:00Z"}),
            "transaction_time_start and transaction_time_end must be provided together",
        );
    }

    #[test]
    fn find_contradictions_with_both_windows_scans() {
        let (_db, server) = setup();
        create_node(&server);
        let value = ok(
            &server,
            "find_contradictions",
            json!({
                "entity_kind": "both",
                "valid_time_start": "1970-01-01T00:00:00Z",
                "valid_time_end": "2200-01-01T00:00:00Z",
                "transaction_time_start": "1970-01-01T00:00:00Z",
                "transaction_time_end": "2200-01-01T00:00:00Z",
            }),
        );
        assert!(value.is_object(), "{value}");
    }

    #[test]
    fn contradiction_genealogy_argument_errors() {
        let (_db, server) = setup();
        invalid(
            &server,
            "contradiction_genealogy",
            json!({}),
            "provide either 'claims' or 'entity_kind' + 'id' + 'property'",
        );
        invalid(
            &server,
            "contradiction_genealogy",
            json!({"entity_kind": "node"}),
            "'id' is required when targeting a single entity",
        );
        invalid(
            &server,
            "contradiction_genealogy",
            json!({"entity_kind": "node", "id": 1}),
            "'property' is required when targeting a single entity",
        );
        invalid(
            &server,
            "contradiction_genealogy",
            json!({"entity_kind": "vertex", "id": 1, "property": "n"}),
            "entity_kind must be 'node' or 'edge', got 'vertex'",
        );
        let claims = json!([
            {"entity_kind": "node", "id": 1, "version": 1},
            {"entity_kind": "node", "id": 2, "version": BAD_ID},
        ]);
        let value = err(
            &server,
            "contradiction_genealogy",
            json!({"claims": claims}),
        );
        assert_eq!(code(&value), "INVALID_ARGUMENT", "{value}");
        let value = err(
            &server,
            "contradiction_genealogy",
            json!({"entity_kind": "node", "id": 1, "property": "n", "as_of_transaction_time": "soon"}),
        );
        assert_eq!(code(&value), "INVALID_ARGUMENT", "{value}");
    }

    #[test]
    fn contradiction_genealogy_of_a_node_property() {
        let (_db, server) = setup();
        let id = create_node(&server);
        let value = ok(
            &server,
            "contradiction_genealogy",
            json!({
                "entity_kind": "node",
                "id": id,
                "property": "n",
                "as_of_transaction_time": "2200-01-01T00:00:00Z",
            }),
        );
        assert!(value.is_object(), "{value}");
    }

    #[test]
    fn counterfactual_replay_source_rules() {
        let (_db, server) = setup();
        invalid(
            &server,
            "counterfactual_replay",
            json!({"name": "w"}),
            "provide exactly one of 'exclude_source' or 'exclude_sources'",
        );
        invalid(
            &server,
            "counterfactual_replay",
            json!({"name": "w", "exclude_source": "a", "exclude_sources": ["b"]}),
            "provide only one of 'exclude_source' or 'exclude_sources', not both",
        );
        invalid(
            &server,
            "counterfactual_replay",
            json!({"name": "w", "exclude_sources": []}),
            "exclude_sources must be a non-empty array",
        );
        invalid(
            &server,
            "counterfactual_replay",
            json!({"name": "w", "exclude_source": "a", "within_transaction_from": "soon"}),
            "Invalid within_transaction_from:",
        );
        invalid(
            &server,
            "counterfactual_replay",
            json!({"name": "w", "exclude_source": "a", "within_transaction_to": "soon"}),
            "Invalid within_transaction_to:",
        );
    }

    #[test]
    fn counterfactual_replay_runs_a_window() {
        let (_db, server) = setup();
        create_node(&server);
        let value = ok(
            &server,
            "counterfactual_replay",
            json!({
                "name": "without-crm",
                "exclude_sources": ["crm"],
                "within_transaction_from": "1970-01-01T00:00:00Z",
                "within_transaction_to": "2200-01-01T00:00:00Z",
            }),
        );
        assert!(value.is_object(), "{value}");
    }
}

// ---------------------------------------------------------------------------
// semantic-reasoning: trust
// ---------------------------------------------------------------------------

#[cfg(feature = "semantic-reasoning")]
mod reasoning {
    use super::*;
    use crate::core::id::NodeId;

    fn version_of(db: &AletheiaDB, id: u64) -> u64 {
        let node = NodeId::new(id).expect("node id");
        db.get_node_history(node)
            .expect("history")
            .current_version()
            .expect("a version")
            .version_id
            .as_u64()
    }

    #[test]
    fn trust_breakdown_argument_errors() {
        let (db, server) = setup();
        let id = create_node(&server);
        let version = version_of(&db, id);
        invalid(
            &server,
            "trust_breakdown",
            json!({"entity_kind": "vertex", "id": id, "version": version}),
            "entity_kind must be 'node' or 'edge', got 'vertex'",
        );
        for args in [
            json!({"entity_kind": "node", "id": BAD_ID, "version": version}),
            json!({"entity_kind": "edge", "id": BAD_ID, "version": version}),
            json!({"entity_kind": "node", "id": id, "version": BAD_ID}),
            json!({"entity_kind": "node", "id": id, "version": version, "as_of_transaction_time": "soon"}),
        ] {
            let value = err(&server, "trust_breakdown", args.clone());
            assert_eq!(code(&value), "INVALID_ARGUMENT", "{args}: {value}");
        }
    }

    #[test]
    fn trust_breakdown_of_a_node_reports_has_more() {
        let (db, server) = setup();
        let id = create_node(&server);
        let version = version_of(&db, id);
        let value = ok(
            &server,
            "trust_breakdown",
            json!({
                "entity_kind": " Node ",
                "id": id,
                "version": version,
                "max_depth": 2,
                "limit": 10,
                "as_of_transaction_time": "2200-01-01T00:00:00Z",
            }),
        );
        assert_eq!(value["reference"]["id"], id);
        assert_eq!(value["has_more"], false);
    }

    #[test]
    fn list_trust_policies_checks_its_arguments() {
        let (_db, server) = setup();
        let value = ok(&server, "list_trust_policies", json!({}));
        assert!(value.is_object(), "{value}");
        invalid(
            &server,
            "list_trust_policies",
            json!("not an object"),
            "Invalid arguments:",
        );
    }
}
