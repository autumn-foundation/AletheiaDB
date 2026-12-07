//! Parity tests for the deferred registry batch (Issues #3367 / #3352 /
//! #3357 / #3382): the drift-alarm, contradiction, counterfactual-replay and
//! trust-propagation routes.
//!
//! Each route forwards its body to the shared MCP server, so its response
//! must equal the legacy MCP surface for the same arguments, whether or not
//! the backing semantic cohort is compiled in (feature off, both answer the
//! same `FAILED_PRECONDITION`). Bodies set every optional field, so each
//! field the handler forwards is checked. The three write routes refuse a
//! reader token.

use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::mcp::AletheiaMcpServer;
use autumn_web::test::TestClient;
use serde_json::{Value, json};

const ADMIN_TOKEN: &str = "admin-token-abcdefghijklmnop";
const READER_TOKEN: &str = "reader-token-abcdefghijklmnop";

fn make_store() -> Arc<AuthStore> {
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("admin", Role::Admin, ADMIN_TOKEN)
        .expect("insert admin key");
    store
        .insert_bootstrap_key("reader", Role::Reader, READER_TOKEN)
        .expect("insert reader key");
    store
}

/// Drop the per-request `trace_id` so two surfaces' answers compare.
fn normalize(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(k, _)| k != "trace_id")
                .map(|(k, val)| (k, normalize(val)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(normalize).collect()),
        other => other,
    }
}

async fn post(client: &TestClient, uri: &str, body: &Value, token: &str) -> (u16, Value) {
    let resp = client
        .post(uri)
        .header("authorization", &format!("Bearer {token}"))
        .json(body)
        .send()
        .await;
    let status = resp.status.as_u16();
    let text = resp.text();
    let body =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{uri}: not JSON ({e}): {text}"));
    (status, body)
}

/// `(route, tool, body, is_write)` for every route in the batch.
fn routes() -> Vec<(&'static str, &'static str, Value, bool)> {
    vec![
        (
            "/drift_monitors",
            "create_drift_monitor",
            json!({
                "property_key": "embedding",
                "label": "Doc",
                "entities": [1, 2],
                "metric": "cosine",
                "threshold": 0.25,
                "window_micros": 1_000_000,
                "target": "per_entity",
                "mode": "scheduled",
                "scheduled_interval_micros": 5_000_000,
            }),
            true,
        ),
        (
            "/drift_monitors/list",
            "list_drift_monitors",
            json!({}),
            false,
        ),
        (
            "/drift_monitors/delete",
            "delete_drift_monitor",
            json!({"id": 99}),
            true,
        ),
        (
            "/drift_alarms/query",
            "query_drift_alarms",
            json!({
                "monitor_id": 1,
                "label": "Doc",
                "resolved": false,
                "time_range_start": "2026-01-01T00:00:00Z",
                "time_range_end": "2026-12-31T00:00:00Z",
                "limit": 10,
            }),
            false,
        ),
        (
            "/drift_alarms/resolve",
            "resolve_drift_alarm",
            json!({"alarm_id": 7}),
            true,
        ),
        (
            "/contradictions/genealogy",
            "contradiction_genealogy",
            json!({
                "entity_kind": "node",
                "id": 1,
                "property": "status",
                "claims": [{"entity_kind": "node", "id": 1, "version": 1}],
                "as_of_transaction_time": "2026-06-01T00:00:00Z",
                "max_claims": 5,
                "max_sources": 5,
            }),
            false,
        ),
        (
            "/contradictions/find",
            "find_contradictions",
            json!({
                "entity_kind": "node",
                "label": "Doc",
                "property": "status",
                "valid_time_start": "2026-01-01T00:00:00Z",
                "valid_time_end": "2026-12-31T00:00:00Z",
                "transaction_time_start": "2026-01-01T00:00:00Z",
                "transaction_time_end": "2026-12-31T00:00:00Z",
                "limit": 10,
                "offset": 0,
            }),
            false,
        ),
        (
            "/counterfactual/replay",
            "counterfactual_replay",
            json!({
                "name": "without-crawler",
                "exclude_source": "crawler",
                "exclude_sources": ["crawler", "scraper"],
                "within_transaction_from": "2026-01-01T00:00:00Z",
                "within_transaction_to": "2026-12-31T00:00:00Z",
                "max_replay_versions": 100,
            }),
            false,
        ),
        (
            "/trust/breakdown",
            "trust_breakdown",
            json!({
                "entity_kind": "node",
                "id": 1,
                "version": 1,
                "max_depth": 3,
                "limit": 10,
                "as_of_transaction_time": "2026-06-01T00:00:00Z",
            }),
            false,
        ),
        ("/trust/policies", "list_trust_policies", json!({}), false),
    ]
}

/// Every route answers exactly what the legacy MCP tool answers for the same
/// arguments. Writes are compared on a twin database so neither side sees
/// the other's effect.
#[tokio::test]
async fn every_route_matches_the_legacy_mcp_tool() {
    let surface_db = Arc::new(AletheiaDB::new().expect("db"));
    let legacy_db = Arc::new(AletheiaDB::new().expect("twin db"));
    let legacy = AletheiaMcpServer::new(legacy_db);
    let client = build_server_client(surface_db, make_store(), AuthMode::Required);

    for (route, tool, body, _) in routes() {
        let (status, got) = post(&client, route, &body, ADMIN_TOKEN).await;
        assert_eq!(status, 200, "{route}: {got}");
        let expected: Value = serde_json::from_str(&legacy.dispatch_tool_json(tool, body.clone()))
            .unwrap_or_else(|e| panic!("{tool}: legacy answer not JSON: {e}"));
        assert_eq!(normalize(got), normalize(expected), "{route} vs {tool}");
    }
}

#[tokio::test]
async fn write_routes_refuse_a_reader_and_reads_accept_one() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let client = build_server_client(db, make_store(), AuthMode::Required);

    for (route, _, body, is_write) in routes() {
        let (status, got) = post(&client, route, &body, READER_TOKEN).await;
        if is_write {
            assert_eq!(status, 403, "{route} must refuse a reader: {got}");
        } else {
            assert_eq!(status, 200, "{route} must accept a reader: {got}");
        }
    }
}
