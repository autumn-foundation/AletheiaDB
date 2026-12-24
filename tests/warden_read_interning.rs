//! Warden: a read must not add a string to the process-global interner.
//!
//! Threat model: an attacker who holds a `reader` API key can use up the string
//! interner through the MCP `list_nodes` tool (stdio, the daemon's `/mcp`
//! endpoint and `GET /nodes`), and no operator did anything the docs told them
//! not to do. The interner never evicts, so once it holds
//! `persistence.max_interned_strings` strings, every write that needs a new
//! label or property key is refused for every client. An index save writes the
//! table to disk, so a restart does not free it. Below the cap, each request
//! leaves its label (up to the 2 MB request body) in memory for good.
//!
//! The interner is process-global and its cap is set by the first durable open,
//! so this file is its own test binary with one test. The sweep over the other
//! read tools is `crates/aletheia-server/tests/warden_read_interning.rs`.

#![cfg(feature = "mcp-server")]

use std::sync::Arc;

use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role, SecretString};
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::GLOBAL_INTERNER;
use aletheiadb::mcp::{AletheiaMcpServer, McpAuthConfig};
use aletheiadb::storage::index_persistence::PersistenceConfig;
use serde_json::{Value, json};

const READER_TOKEN: &str = "reader-token-warden-interning-01";
const WRITER_TOKEN: &str = "writer-token-warden-interning-01";

/// The operator's interner cap. The default is 10,000,000; a small one keeps
/// the test short and changes nothing but the number of requests.
const INTERNER_CAP: usize = 256;

fn server(db: &Arc<AletheiaDB>, store: &Arc<AuthStore>, token: &str) -> AletheiaMcpServer {
    AletheiaMcpServer::with_auth(
        Arc::clone(db),
        McpAuthConfig::new(AuthMode::Required, Arc::clone(store))
            .with_credential(SecretString::new(token)),
    )
}

fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let text = server.dispatch_tool_json(tool, args);
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("{tool} answered non-JSON: {text}"))
}

#[test]
fn a_reader_cannot_use_up_the_interner_and_block_writes() {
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

    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("reader", Role::Reader, READER_TOKEN)
        .expect("reader key");
    store
        .insert_bootstrap_key("writer", Role::Writer, WRITER_TOKEN)
        .expect("writer key");
    let reader = server(&db, &store, READER_TOKEN);
    let writer = server(&db, &store, WRITER_TOKEN);

    let seeded = call(&writer, "create_node", json!({ "label": "Doc" }));
    assert!(seeded.get("error").is_none(), "seed write: {seeded}");
    let before = GLOBAL_INTERNER.len();

    let pages: Vec<Value> = (0..=INTERNER_CAP)
        .map(|i| {
            let label = format!("warden-probe-{i}");
            call(&reader, "list_nodes", json!({ "label": label }))
        })
        .collect();

    let written = call(&writer, "create_node", json!({ "label": "Invoice" }));
    assert!(
        written.get("error").is_none(),
        "after {} read-only requests the interner went from {before} to {} strings \
         (cap {INTERNER_CAP}) and the writer was refused: {written}",
        INTERNER_CAP + 1,
        GLOBAL_INTERNER.len(),
    );
    assert!(!GLOBAL_INTERNER.contains("warden-probe-0"));

    // A label no node has matches nothing: an empty page, not an error.
    for page in &pages {
        assert_eq!(page["count"], json!(0), "{page}");
        assert_eq!(page["has_more"], json!(false), "{page}");
    }

    // The scoped listing still finds what is there.
    let found = call(&reader, "list_nodes", json!({ "label": "Invoice" }));
    assert_eq!(found["count"], json!(1), "{found}");
}

/// Regression for the sibling intern-on-read site: the vector search label
/// filter (`find_similar_by_embedding_with_label`, a read on the public Rust
/// API) must resolve its label with `get_id`, not intern it.
#[test]
fn vector_search_label_filter_does_not_intern() {
    use aletheiadb::SimilarityQuery;
    use aletheiadb::index::vector::{DistanceMetric, HnswConfig};

    let db = AletheiaDB::new().expect("db");
    db.enable_vector_index("embedding", HnswConfig::new(3, DistanceMetric::Cosine))
        .expect("index");

    let before = GLOBAL_INTERNER.len();
    // A label no node carries: the search must return nothing without interning.
    let hits = db
        .similarity_search(
            SimilarityQuery::from_embedding(vec![1.0_f32, 0.0, 0.0])
                .with_label("warden-vector-absent-label")
                .k(10),
        )
        .expect("search");
    assert!(hits.is_empty(), "absent label must match nothing: {hits:?}");
    assert_eq!(
        GLOBAL_INTERNER.len(),
        before,
        "a vector search with an absent label filter interned it"
    );
    assert!(!GLOBAL_INTERNER.contains("warden-vector-absent-label"));
}
