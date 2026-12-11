//! Warden: a tenant's quota must bind on every write surface, not only on the
//! `TenantHandle` write methods.
//!
//! Threat model: an agent (an LLM or any MCP client) handed a tenant's MCP
//! server — `TenantHandle::mcp_server()`, the tenant-scoped server the
//! multi-tenancy guide documents — can create nodes and edges past the quota the
//! operator set for that tenant, without limit, through the `create_node`,
//! `create_edge` and `apply_batch` tools. The operator did nothing the guide told
//! them not to do. On a shared host one tenant can then fill the memory and disk
//! the other tenants rely on.
//!
//! Each test seeds a tenant with a small quota, drives writes through a real
//! entry point (the MCP tool dispatcher or the public Rust API), and requires
//! that the tenant never holds more than its quota and that the refused write
//! answers `RESOURCE_EXHAUSTED`.

#![cfg(feature = "mcp-server")]

use aletheiadb::core::tenant::{QuotaDimension, TenantError, TenantQuota};
use aletheiadb::mcp::AletheiaMcpServer;
use aletheiadb::prelude::*;
use aletheiadb::tenant::{TenantHandle, TenantManager};
use serde_json::{Value, json};

fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let text = server.dispatch_tool_json(tool, args);
    serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }))
}

fn error_code(resp: &Value) -> Option<&str> {
    resp.get("error")
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
}

fn node_count(t: &TenantHandle) -> usize {
    t.db().stats().current.node_count
}

fn edge_count(t: &TenantHandle) -> usize {
    t.db().stats().current.edge_count
}

/// `create_node` over the tenant-scoped MCP server stops at the node quota.
#[test]
fn mcp_create_node_cannot_exceed_tenant_node_quota() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant("acme", TenantQuota::unlimited().with_max_nodes(2))
        .expect("tenant");
    let server = t.mcp_server();

    let mut refused = Vec::new();
    for i in 0..5 {
        let resp = call(
            &server,
            "create_node",
            json!({ "label": "Doc", "properties": { "n": i } }),
        );
        if let Some(code) = error_code(&resp) {
            refused.push(code.to_string());
        }
    }

    assert_eq!(
        node_count(&t),
        2,
        "the tenant holds more nodes than its quota of 2 allows"
    );
    assert_eq!(t.usage().node_count, 2, "usage must count MCP writes");
    assert_eq!(refused, vec!["RESOURCE_EXHAUSTED"; 3]);
}

/// `create_edge` over the tenant-scoped MCP server stops at the edge quota.
#[test]
fn mcp_create_edge_cannot_exceed_tenant_edge_quota() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant("acme", TenantQuota::unlimited().with_max_edges(1))
        .expect("tenant");
    let a = t.create_node("N", PropertyMap::default()).expect("a");
    let b = t.create_node("N", PropertyMap::default()).expect("b");
    let server = t.mcp_server();

    let mut codes = Vec::new();
    for _ in 0..4 {
        let resp = call(
            &server,
            "create_edge",
            json!({ "source_id": a.as_u64(), "target_id": b.as_u64(), "label": "R" }),
        );
        codes.push(error_code(&resp).map(str::to_string));
    }

    assert_eq!(edge_count(&t), 1, "edge quota of 1 did not bind");
    assert_eq!(codes[0], None);
    assert!(
        codes[1..]
            .iter()
            .all(|c| c.as_deref() == Some("RESOURCE_EXHAUSTED")),
        "{codes:?}"
    );
}

/// One `apply_batch` call cannot slip a whole batch past the quota: the batch is
/// atomic, so it is refused as a unit.
#[test]
fn mcp_apply_batch_cannot_exceed_tenant_node_quota() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant("acme", TenantQuota::unlimited().with_max_nodes(3))
        .expect("tenant");
    let server = t.mcp_server();

    let ops: Vec<Value> = (0..50)
        .map(|i| json!({ "op": "create_node", "label": "Doc", "properties": { "n": i } }))
        .collect();
    let resp = call(&server, "apply_batch", json!({ "operations": ops }));

    assert_eq!(node_count(&t), 0, "an over-quota batch must apply nothing");
    assert_eq!(error_code(&resp), Some("RESOURCE_EXHAUSTED"), "{resp}");

    // A batch that fits is still admitted.
    let ops: Vec<Value> = (0..3)
        .map(|i| json!({ "op": "create_node", "label": "Doc", "properties": { "n": i } }))
        .collect();
    let resp = call(&server, "apply_batch", json!({ "operations": ops }));
    assert_eq!(error_code(&resp), None, "{resp}");
    assert_eq!(node_count(&t), 3);
    assert_eq!(t.usage().node_count, 3);
}

/// Deletes through MCP free quota, so the tenant can write again.
#[test]
fn mcp_delete_frees_tenant_quota() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant("acme", TenantQuota::unlimited().with_max_nodes(1))
        .expect("tenant");
    let server = t.mcp_server();

    let first = call(&server, "create_node", json!({ "label": "Doc" }));
    assert_eq!(error_code(&first), None, "{first}");
    let full = call(&server, "create_node", json!({ "label": "Doc" }));
    assert_eq!(error_code(&full), Some("RESOURCE_EXHAUSTED"), "{full}");

    let id = node_ids(&t)[0];
    let del = call(&server, "delete_node", json!({ "node_id": id }));
    assert_eq!(error_code(&del), None, "{del}");
    assert_eq!(t.usage().node_count, 0, "an MCP delete must free quota");

    let again = call(&server, "create_node", json!({ "label": "Doc" }));
    assert_eq!(error_code(&again), None, "{again}");
    assert_eq!(node_count(&t), 1);
}

/// The same bypass through the public Rust API: a write through `db()` (what
/// every surface built on the tenant's database does) also binds.
#[test]
fn db_handle_write_cannot_exceed_tenant_node_quota() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant("acme", TenantQuota::unlimited().with_max_nodes(2))
        .expect("tenant");

    let mut refused = 0;
    for _ in 0..5 {
        match t.db().create_node("Doc", PropertyMap::default()) {
            Ok(_) => {}
            Err(Error::Tenant(TenantError::QuotaExceeded {
                dimension: QuotaDimension::Nodes,
                limit: 2,
                ..
            })) => refused += 1,
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert_eq!(node_count(&t), 2);
    assert_eq!(refused, 3);

    // The handle and the database share one ledger.
    assert!(matches!(
        t.create_node("Doc", PropertyMap::default()),
        Err(Error::Tenant(TenantError::QuotaExceeded { .. }))
    ));
}

fn node_ids(t: &TenantHandle) -> Vec<u64> {
    t.db()
        .scan_nodes_by_label("Doc")
        .map(NodeId::as_u64)
        .collect::<Vec<_>>()
}
