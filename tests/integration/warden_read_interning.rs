//! Warden: a read must not add a string to the process-global interner.
//!
//! Threat model: an attacker who holds a `reader` API key can grow the
//! process-global string interner through the MCP `list_nodes` tool (stdio, the
//! daemon's `/mcp` endpoint and `GET /nodes`), and no operator did anything the
//! docs told them not to do. The interner never evicts: every distinct label a
//! read is handed stays in memory for the life of the process (unbounded by
//! default), and when the operator configures `persistence.max_interned_strings`
//! it is the reader who uses up that budget and refuses every writer's next new
//! label. An index save writes the table to disk, so a restart does not free it.
//!
//! The fix is that a read resolves its label with `get_id` (a lookup, no insert):
//! an absent label matches nothing and leaves the interner untouched. These
//! tests prove that invariant, which is order- and pollution-independent (each
//! probe label is unique, so only this test could ever add it). The
//! interner's cap is process-global and reset by every durable open, so the
//! end-to-end exhaustion-blocks-writes demonstration lives in its own single
//! test binary: `crates/aletheia-server/tests/warden_read_interning.rs`.
//!
//! Run with: `cargo test --test integration --features mcp-server`

#![cfg(feature = "mcp-server")]

use std::sync::Arc;

use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore, Role, SecretString};
use aletheiadb::core::GLOBAL_INTERNER;
use aletheiadb::mcp::{AletheiaMcpServer, McpAuthConfig};
use serde_json::{Value, json};

const READER_TOKEN: &str = "reader-token-warden-interning-01";
const WRITER_TOKEN: &str = "writer-token-warden-interning-01";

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

/// The MCP `list_nodes` read must resolve its label with `get_id`, not intern
/// it: an absent label matches nothing and never enters the interner, while a
/// label that a node actually carries still lists.
#[test]
fn a_read_tool_does_not_intern_its_label() {
    let db = Arc::new(AletheiaDB::new().expect("db"));

    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("reader", Role::Reader, READER_TOKEN)
        .expect("reader key");
    store
        .insert_bootstrap_key("writer", Role::Writer, WRITER_TOKEN)
        .expect("writer key");
    let reader = server(&db, &store, READER_TOKEN);
    let writer = server(&db, &store, WRITER_TOKEN);

    // A label a node actually carries. The interner already holds it (the write
    // interned it), so a read that looks it up changes nothing.
    let seeded = call(
        &writer,
        "create_node",
        json!({ "label": "WardenInterningDoc" }),
    );
    assert!(seeded.get("error").is_none(), "seed write: {seeded}");

    // Distinct labels no node carries. On the unfixed code each `list_nodes`
    // interned its label; the fix looks it up and leaves it absent.
    let probes: Vec<String> = (0..64)
        .map(|i| format!("warden-interning-probe-{i}"))
        .collect();
    for label in &probes {
        let page = call(&reader, "list_nodes", json!({ "label": label }));
        assert_eq!(
            page["count"],
            json!(0),
            "absent label must list nothing: {page}"
        );
        assert_eq!(page["has_more"], json!(false), "{page}");
    }

    // The core invariant: none of the read-only probe labels entered the
    // interner. Each is unique to this test, so this holds whatever else the
    // shared process interned.
    for label in &probes {
        assert!(
            !GLOBAL_INTERNER.contains(label),
            "a read-only list_nodes interned its absent label {label:?}"
        );
    }

    // The scoped listing still finds the label a node carries.
    let found = call(
        &reader,
        "list_nodes",
        json!({ "label": "WardenInterningDoc" }),
    );
    assert_eq!(found["count"], json!(1), "{found}");
}

/// Regression for the sibling intern-on-read site: the vector search label
/// filter (a read on the public Rust API) must resolve its label with `get_id`,
/// not intern it.
#[test]
fn vector_search_label_filter_does_not_intern() {
    use aletheiadb::SimilarityQuery;
    use aletheiadb::index::vector::{DistanceMetric, HnswConfig};

    let db = AletheiaDB::new().expect("db");
    db.enable_vector_index("embedding", HnswConfig::new(3, DistanceMetric::Cosine))
        .expect("index");

    // A label unique to this test that no node carries: the search must return
    // nothing without interning it.
    const ABSENT: &str = "warden-vector-absent-label-7f3a";
    let hits = db
        .similarity_search(
            SimilarityQuery::from_embedding(vec![1.0_f32, 0.0, 0.0])
                .with_label(ABSENT)
                .k(10),
        )
        .expect("search");
    assert!(hits.is_empty(), "absent label must match nothing: {hits:?}");
    assert!(
        !GLOBAL_INTERNER.contains(ABSENT),
        "a vector search with an absent label filter interned it"
    );
}
