//! Warden: `GET /nodes` on the daemon must not add to the process-global
//! interner — the HTTP/daemon sibling of the main crate's
//! `tests/warden_read_interning.rs`.
//!
//! Threat model: an attacker who holds a `reader` API key for `aletheia-daemon`
//! can exhaust the process-global string interner through `GET /nodes` (and the
//! `/mcp` `list_nodes` projection), and no operator did anything the docs told
//! them not to do. `list_nodes` forwards raw arguments through the shared MCP
//! server's `dispatch_tool_json`, so the daemon reaches the same
//! `AletheiaDB::list_nodes_scoped` label-filter path. The interner never evicts,
//! so a filled interner refuses every writer's next new label process-wide.
//!
//! The interner and its cap are process-global and set by the first durable
//! open, so this file is its own test binary with one driver.

use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role};
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::GLOBAL_INTERNER;
use aletheiadb::storage::index_persistence::PersistenceConfig;
use autumn_web::test::TestClient;
use serde_json::Value;

const READER_TOKEN: &str = "reader-token-warden-http-interning-01";

/// A small interner cap keeps the test short; it changes nothing but the
/// number of requests the exhaustion takes.
const INTERNER_CAP: usize = 256;

async fn get(client: &TestClient, uri: &str) -> Value {
    let resp = client
        .get(uri)
        .header("authorization", &format!("Bearer {READER_TOKEN}"))
        .send()
        .await;
    serde_json::from_str(&resp.text()).expect("JSON body")
}

#[tokio::test]
async fn a_reader_cannot_use_up_the_interner_over_http() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: dir.path().to_path_buf(),
            max_interned_strings: INTERNER_CAP,
            ..PersistenceConfig::default()
        })
        .build();
    let db = Arc::new(AletheiaDB::with_unified_config(config).expect("db"));
    assert_eq!(GLOBAL_INTERNER.max_capacity(), INTERNER_CAP);
    // A real node so the writer's later create is the only new label.
    db.create_node("Doc", Default::default())
        .expect("seed node");

    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("reader", Role::Reader, READER_TOKEN)
        .expect("reader key");
    let client = build_server_client(Arc::clone(&db), store, AuthMode::Required);

    let before = GLOBAL_INTERNER.len();
    for i in 0..=INTERNER_CAP {
        // A label no node carries matches nothing: an empty page, not an error.
        let page = get(&client, &format!("/nodes?label=warden-http-probe-{i}")).await;
        assert!(page.get("error").is_none(), "request {i}: {page}");
        assert_eq!(page["count"], Value::from(0), "request {i}: {page}");
    }

    assert!(
        GLOBAL_INTERNER.len() <= before + 1,
        "after {} read-only GET /nodes requests the interner grew from {before} to {} \
         (cap {INTERNER_CAP}): a reader can exhaust it and block every writer",
        INTERNER_CAP + 1,
        GLOBAL_INTERNER.len(),
    );
    assert!(!GLOBAL_INTERNER.contains("warden-http-probe-0"));

    // A write that needs a new label still succeeds.
    let created = db.create_node("Invoice", Default::default());
    assert!(
        created.is_ok(),
        "writer refused after reader probing: {created:?}"
    );
}
