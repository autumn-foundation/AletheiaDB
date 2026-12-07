//! The embedding routes (`/embed/*`, `/semantic_search`, `/nodes/with_embedding`,
//! `/nodes/update_embedding`, Issue #2906) and the GDPR subject routes
//! (`/subjects/*`, Issue #3359) against the legacy MCP surface.
//!
//! The coverage build has no embedding model and no encryption configured,
//! so each route must give the same structured refusal the legacy MCP tool
//! gives for the same arguments, and the subject routes must stay admin-only.

use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::mcp::AletheiaMcpServer;
use autumn_web::test::TestClient;
use serde_json::{Value, json};

const ADMIN_TOKEN: &str = "admin-token-abcdefghijklmnop";
const WRITER_TOKEN: &str = "writer-token-abcdefghijklmnop";
const READER_TOKEN: &str = "reader-token-abcdefghijklmnop";

fn make_store() -> Arc<AuthStore> {
    let store = Arc::new(AuthStore::new());
    for (name, role, token) in [
        ("admin", Role::Admin, ADMIN_TOKEN),
        ("writer", Role::Writer, WRITER_TOKEN),
        ("reader", Role::Reader, READER_TOKEN),
    ] {
        store
            .insert_bootstrap_key(name, role, token)
            .expect("insert key");
    }
    store
}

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

/// A database with one node, the id of that node, and the surface over it.
fn seeded() -> (Arc<AletheiaDB>, u64) {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let id = db
        .create_node(
            "Doc",
            aletheiadb::PropertyMapBuilder::new()
                .insert("title", "a")
                .build(),
        )
        .expect("seed node")
        .as_u64();
    (db, id)
}

fn legacy(db: &Arc<AletheiaDB>, tool: &str, args: &Value) -> Value {
    let server = AletheiaMcpServer::new(Arc::clone(db));
    serde_json::from_str(&server.dispatch_tool_json(tool, args.clone()))
        .unwrap_or_else(|e| panic!("{tool}: legacy answer not JSON: {e}"))
}

#[tokio::test]
async fn embedding_routes_match_the_legacy_tools() {
    let (db, id) = seeded();
    let (legacy_db, _) = seeded();
    let client = build_server_client(Arc::clone(&db), make_store(), AuthMode::Required);

    let cases = [
        (
            "/embed/query",
            "embed_query",
            json!({"text": "hello", "model": "default"}),
        ),
        (
            "/embed/text",
            "embed_text",
            json!({"texts": ["a long text", "another"], "model": "default", "max_chunks": 2}),
        ),
        (
            "/semantic_search",
            "semantic_search",
            json!({
                "property_name": "embedding",
                "query_text": "hello",
                "k": 3,
                "offset": 0,
                "include_vectors": false,
                "model": "default",
            }),
        ),
        (
            "/nodes/with_embedding",
            "create_node_with_embedding",
            json!({
                "label": "Doc",
                "text": "body",
                "embedding_property": "embedding",
                "properties": {"title": "b"},
            }),
        ),
        (
            "/nodes/update_embedding",
            "update_node_embedding",
            json!({"node_id": id, "text": "new body", "embedding_property": "embedding"}),
        ),
    ];
    for (route, tool, body) in cases {
        let (status, got) = post(&client, route, &body, WRITER_TOKEN).await;
        let expected = legacy(&legacy_db, tool, &body);
        assert_eq!(
            normalize(got.clone()),
            normalize(expected),
            "{route} vs {tool} ({status})"
        );
    }
}

#[tokio::test]
async fn subject_routes_match_the_legacy_tools_and_are_admin_only() {
    let (db, id) = seeded();
    let (legacy_db, _) = seeded();
    let client = build_server_client(Arc::clone(&db), make_store(), AuthMode::Required);

    let designate = json!({
        "subject_id": "user-42",
        "targets": [{"entity_kind": "node", "id": id, "keys": ["title"]}],
    });
    let erase = json!({"subject_id": "user-42"});

    for (route, tool, body) in [
        ("/subjects/designate", "designate_subject", &designate),
        ("/subjects/erase", "erase_subject", &erase),
    ] {
        for token in [WRITER_TOKEN, READER_TOKEN] {
            let (status, got) = post(&client, route, body, token).await;
            assert_eq!(status, 403, "{route} must be admin-only: {got}");
        }
        let (_, got) = post(&client, route, body, ADMIN_TOKEN).await;
        let expected = legacy(&legacy_db, tool, body);
        assert_eq!(
            normalize(got.clone()),
            normalize(expected),
            "{route} vs {tool}"
        );
        // Without encryption there is no key to seal or destroy.
        assert!(
            got.to_string().contains("FAILED_PRECONDITION"),
            "{route} must refuse without encryption: {got}"
        );
    }
}
