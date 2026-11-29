//! AQL errors on HTTP `/query` keep their #3234 code (Issue #3899).
//!
//! Run with: `cargo test --test http_aql_error_codes --features http-server`

#![cfg(feature = "http-server")]

use std::sync::Arc;

use aletheiadb::auth::AuthMode;
use aletheiadb::config::WalConfigBuilder;
use aletheiadb::core::PropertyMapBuilder;
use aletheiadb::http::{AppState, ServerConfig, build_test_router};
use aletheiadb::query::EngineQueryLimitsConfig;
use aletheiadb::{AletheiaDB, AletheiaDBConfig};
use autumn_web::test::{TestApp, TestClient};
use serde_json::{Value, json};

fn client_for(db: Arc<AletheiaDB>) -> TestClient {
    let config = ServerConfig::builder()
        .auth_mode(AuthMode::Anonymous)
        .build();
    TestApp::from_router(build_test_router(AppState::new(db), &config).expect("build router"))
}

fn client() -> (TestClient, Arc<AletheiaDB>) {
    let db = Arc::new(AletheiaDB::new().expect("create DB"));
    (client_for(db.clone()), db)
}

/// An engine row cap of 1, with 3 `Person` nodes. A scan hits the cap. Keep
/// the `TempDir` while the client is in use.
fn client_with_engine_row_cap() -> (TestClient, tempfile::TempDir) {
    let limits = EngineQueryLimitsConfig {
        default_max_result_rows: 1,
        ..EngineQueryLimitsConfig::default()
    };
    // Each test needs its own WAL dir. The default dir is shared, and parallel
    // tests corrupt it.
    let wal_home = tempfile::tempdir().expect("create tempdir");
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(wal_home.path().join("wal"))
                .build(),
        )
        .query_limits(limits)
        .build();
    let db = Arc::new(AletheiaDB::with_unified_config(config).expect("create DB"));
    for i in 0..3_i64 {
        db.create_node("Person", PropertyMapBuilder::new().insert("i", i).build())
            .expect("seed node");
    }
    (client_for(db), wal_home)
}

/// An engine row limit is `413 RESOURCE_EXHAUSTED`, as for the HTTP row limit.
fn assert_row_limit(status: u16, body: &Value) {
    assert_eq!(status, 413, "body: {body}");
    assert_eq!(body["error"]["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(body["error"]["retriable"], false);
    assert_eq!(body["error"]["details"]["dimension"], "result_rows");
    assert_eq!(body["error"]["details"]["limit"], 1);
}

async fn post_query(client: &TestClient, body: &Value) -> (u16, Value) {
    let resp = client.post("/query").json(body).send().await;
    let json = serde_json::from_slice::<Value>(&resp.body).unwrap_or(Value::Null);
    (resp.status.as_u16(), json)
}

/// A vector query with no vector index is a caller precondition, not a 500.
fn missing_index_query(db: &AletheiaDB) -> String {
    let id = db
        .create_node("Doc", PropertyMapBuilder::new().insert("n", 1i64).build())
        .expect("seed node");
    format!("FIND SIMILAR TO ({}) LIMIT 5", id.as_u64())
}

#[tokio::test]
async fn execute_query_missing_index_is_failed_precondition() {
    let (client, db) = client();
    let query = missing_index_query(&db);

    let (status, body) = post_query(
        &client,
        &json!({ "operation": "execute_query", "query": query }),
    )
    .await;

    assert_eq!(status, 412, "body: {body}");
    assert_eq!(body["error"]["code"], "FAILED_PRECONDITION");
    assert_eq!(body["error"]["retriable"], false);
}

#[tokio::test]
async fn bulk_execute_query_missing_index_is_failed_precondition() {
    let (client, db) = client();
    let query = missing_index_query(&db);

    let (status, body) = post_query(
        &client,
        &json!({ "operation": "bulk_execute_query", "queries": [{ "query": query }] }),
    )
    .await;

    assert_eq!(status, 412, "body: {body}");
    assert_eq!(body["error"]["code"], "FAILED_PRECONDITION");
    assert_eq!(body["error"]["retriable"], false);
}

/// Regression: a parse error stays `400 INVALID_ARGUMENT`.
#[tokio::test]
async fn execute_query_syntax_error_stays_invalid_argument() {
    let (client, _db) = client();

    let (status, body) = post_query(
        &client,
        &json!({ "operation": "execute_query", "query": "CREATE (n:Person) RETURN n" }),
    )
    .await;

    assert_eq!(status, 400, "body: {body}");
    assert_eq!(body["error"]["code"], "INVALID_ARGUMENT");
    assert_eq!(body["error"]["retriable"], false);
}

/// Regression: a parse error with parameters stays `400 INVALID_ARGUMENT`.
#[tokio::test]
async fn execute_query_with_params_syntax_error_stays_invalid_argument() {
    let (client, _db) = client();

    let (status, body) = post_query(
        &client,
        &json!({
            "operation": "execute_query",
            "query": "MATCH (n:Person {name: $name}",
            "parameters": { "name": "Alice" }
        }),
    )
    .await;

    assert_eq!(status, 400, "body: {body}");
    assert_eq!(body["error"]["code"], "INVALID_ARGUMENT");
}

/// The engine row limit stops the scan. The code is `RESOURCE_EXHAUSTED`, not
/// `INTERNAL`.
#[tokio::test]
async fn engine_row_limit_during_iteration_is_resource_exhausted() {
    let (client, _wal_home) = client_with_engine_row_cap();

    let (status, body) = post_query(
        &client,
        &json!({ "operation": "execute_query", "query": "MATCH (n:Person) RETURN n" }),
    )
    .await;

    assert_row_limit(status, &body);
}

/// `find_node` uses the same engine. Its row errors keep their code too.
#[tokio::test]
async fn find_node_engine_row_limit_is_resource_exhausted() {
    let (client, _wal_home) = client_with_engine_row_cap();

    let (status, body) = post_query(
        &client,
        &json!({ "operation": "find_node", "label": "Person" }),
    )
    .await;

    assert_row_limit(status, &body);
}

#[tokio::test]
async fn bulk_execute_query_engine_row_limit_is_resource_exhausted() {
    let (client, _wal_home) = client_with_engine_row_cap();

    let (status, body) = post_query(
        &client,
        &json!({
            "operation": "bulk_execute_query",
            "queries": [{ "query": "MATCH (n:Person) RETURN n" }]
        }),
    )
    .await;

    assert_row_limit(status, &body);
}

/// The old text check sent this conversion error to `500`. Its text has no
/// "syntax" or "parse". It is a bad request.
#[tokio::test]
async fn execute_query_conversion_error_is_invalid_argument() {
    let (client, _db) = client();
    let query = "MATCH (o:Purchase)-[:PLACED_BY]->(c:Customer) \
                 ALIGN EVENTS DRIVER z \
                 OVER VALID_TIME FROM '2024-01-01T00:00:00Z' TO '2025-01-01T00:00:00Z' \
                 RETURN o.total";

    let (status, body) = post_query(
        &client,
        &json!({ "operation": "execute_query", "query": query }),
    )
    .await;

    assert_eq!(status, 400, "body: {body}");
    assert_eq!(body["error"]["code"], "INVALID_ARGUMENT");
    assert_eq!(body["error"]["retriable"], false);
}
