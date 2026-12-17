//! The lineage tools must honor the MCP result and pagination caps.
//!
//! Before the caps, a caller with a `reader` API key could make the MCP
//! server (stdio `aletheia-mcp`, or `aletheia-daemon` through
//! `POST /lineage/upstream`, `POST /lineage/downstream` and `/mcp`) walk and
//! serialize the whole derivation closure of a fact in one call, by passing a
//! `limit` or an `offset` far above the caps every other paginated read tool
//! applies (`limit` at most 10,000, `offset` at most 10,000). On a fact with
//! 200,000 derivations one such call built a 26 MB response in 0.68 s on a
//! runtime worker; the size grows with the data, not with anything the server
//! bounds. Lineage is a default-build read tool, open to the `reader` role.
//!
//! The tests seed a fact derived from more versions than the cap, then ask as a
//! reader for far more than the cap allows.

#![cfg(feature = "mcp-server")]

use std::sync::Arc;

use aletheiadb::auth::{AuthMode, AuthStore, Role, SecretString};
use aletheiadb::core::lineage::LineageRef;
use aletheiadb::mcp::{AletheiaMcpServer, McpAuthConfig};
use aletheiadb::prelude::*;
use serde_json::{Value, json};

const READER_TOKEN: &str = "reader-token-warden-lineage-0001";

/// The documented per-call result cap of the MCP read tools.
const MAX_RESULT_LIMIT: usize = 10_000;

/// The pagination horizon of the MCP read tools.
const MAX_PAGINATION_OFFSET: usize = 10_000;

/// Sources of the seeded fact: more than one capped page plus the horizon.
const SOURCES: usize = MAX_RESULT_LIMIT + MAX_PAGINATION_OFFSET + 50;

/// A database holding `SOURCES` source facts and one fact derived from all of
/// them. Returns the database and the derived fact's `(id, version)`.
fn seeded_db() -> (Arc<AletheiaDB>, u64, u64) {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let mut ids: Vec<NodeId> = Vec::with_capacity(SOURCES);
    // One transaction per 500 sources: a transaction's WAL batch must fit the
    // ring buffer.
    for chunk in (0..SOURCES).collect::<Vec<_>>().chunks(500) {
        let mut tx = db.write_transaction().expect("tx");
        for _ in chunk {
            ids.push(tx.create_node("Doc", PropertyMap::new()).expect("node"));
        }
        tx.commit().expect("commit");
    }
    let refs: Vec<LineageRef> = ids
        .iter()
        .map(|id| db.node_lineage_ref(*id).expect("source version"))
        .collect();
    let claim = db
        .create_node_with_lineage("Claim", PropertyMap::new(), &refs)
        .expect("derived fact");
    let version = db.node_lineage_ref(claim).expect("claim version").version;
    (db, claim.as_u64(), version.as_u64())
}

/// An MCP server whose session runs as a `reader` key.
fn reader_server(db: &Arc<AletheiaDB>) -> AletheiaMcpServer {
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key("reader", Role::Reader, READER_TOKEN)
        .expect("reader key");
    AletheiaMcpServer::with_auth(
        Arc::clone(db),
        McpAuthConfig::new(AuthMode::Required, store)
            .with_credential(SecretString::new(READER_TOKEN)),
    )
}

fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let text = server.dispatch_tool_json(tool, args);
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("{tool} answered non-JSON: {text}"))
}

fn entries(resp: &Value) -> usize {
    resp["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("no entries array: {resp}"))
        .len()
}

#[test]
fn lineage_limit_is_capped_like_every_other_read_tool() {
    let (db, id, version) = seeded_db();
    let server = reader_server(&db);

    let resp = call(
        &server,
        "lineage_upstream",
        json!({
            "entity_kind": "node", "id": id, "version": version,
            "limit": 1_000_000_000_u64,
        }),
    );

    assert!(
        entries(&resp) <= MAX_RESULT_LIMIT,
        "a reader got {} lineage entries in one call; the cap is {MAX_RESULT_LIMIT}",
        entries(&resp)
    );
    assert_eq!(resp["has_more"], json!(true), "{}", resp["has_more"]);
    assert_eq!(resp["next_offset"], json!(MAX_RESULT_LIMIT));
}

#[test]
fn lineage_offset_is_capped_like_every_other_read_tool() {
    let (db, id, version) = seeded_db();
    let server = reader_server(&db);

    // A huge offset makes the store walk offset + limit entries before the
    // page is cut. With the horizon applied, the page starts at the horizon.
    let resp = call(
        &server,
        "lineage_upstream",
        json!({
            "entity_kind": "node", "id": id, "version": version,
            "limit": 10, "offset": 1_000_000_000_u64,
        }),
    );
    assert_eq!(
        entries(&resp),
        10,
        "an offset past the {MAX_PAGINATION_OFFSET} horizon should page from the \
         horizon, as list_nodes does, not walk the whole closure: {}",
        json!({ "count": resp["count"], "has_more": resp["has_more"] })
    );
    assert_eq!(resp["next_offset"], json!(MAX_PAGINATION_OFFSET + 10));
}

#[test]
fn lineage_within_the_caps_is_unchanged() {
    let (db, id, version) = seeded_db();
    let server = reader_server(&db);

    let first = call(
        &server,
        "lineage_upstream",
        json!({ "entity_kind": "node", "id": id, "version": version }),
    );
    assert_eq!(entries(&first), 100, "default page size");
    assert_eq!(first["next_offset"], json!(100));

    let last = call(
        &server,
        "lineage_upstream",
        json!({
            "entity_kind": "node", "id": id, "version": version,
            "limit": MAX_RESULT_LIMIT, "offset": MAX_PAGINATION_OFFSET,
        }),
    );
    assert_eq!(entries(&last), MAX_RESULT_LIMIT);
    assert_eq!(last["has_more"], json!(true));
}
