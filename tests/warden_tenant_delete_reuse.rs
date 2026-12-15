//! Warden: deleting a tenant must delete its data, and a tenant created later
//! under the same id must start empty.
//!
//! Threat model: a customer who is provisioned as tenant `acme` on a durable
//! multi-tenant deployment, after an earlier customer's tenant `acme` was
//! deleted, can read the earlier customer's graph through their own tenant
//! handle or tenant-scoped MCP server. The operator only called
//! `TenantManager::delete_tenant` and then `create_tenant` with a free id,
//! which the multi-tenancy guide documents as the tenant lifecycle.
//!
//! Mechanism on trunk: `delete_tenant` removes the tenant directory while the
//! tenant's database is still open, then drops the database. The drop runs the
//! shutdown index persist, which recreates `{root}/tenants/{id}` and writes the
//! deleted tenant's indexes (string interner in plaintext) back into it. The
//! next `create_tenant` with that id opens the directory and recovers them.
//!
//! Each test seeds sentinel values in the first tenant and checks the second
//! tenant and the disk for them.

#![cfg(feature = "mcp-server")]

use std::path::Path;

use aletheiadb::core::tenant::{TenantError, TenantQuota};
use aletheiadb::prelude::*;
use aletheiadb::tenant::{TenantHandle, TenantManager};
use serde_json::json;

const SENTINEL: &str = "WARDEN-SENTINEL-DELETED-TENANT";

/// Seed the sentinel node and return its id.
fn seed_secret(t: &TenantHandle) -> NodeId {
    let props = PropertyMapBuilder::new().insert("secret", SENTINEL).build();
    t.create_node("Secret", props).expect("seed node")
}

/// Every file under `dir` whose bytes contain the sentinel.
fn files_with_sentinel(dir: &Path) -> Vec<String> {
    let mut hits = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return hits;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            hits.extend(files_with_sentinel(&path));
        } else if std::fs::read(&path)
            .map(|bytes| {
                bytes
                    .windows(SENTINEL.len())
                    .any(|w| w == SENTINEL.as_bytes())
            })
            .unwrap_or(false)
        {
            hits.push(path.display().to_string());
        }
    }
    hits
}

/// The new tenant's own MCP server must not return the deleted tenant's node.
#[test]
fn recreated_tenant_does_not_see_deleted_tenants_data() {
    let root = tempfile::tempdir().expect("tempdir");
    let mgr = TenantManager::open(root.path()).expect("open");

    let first = mgr
        .create_tenant("acme", TenantQuota::unlimited())
        .expect("first tenant");
    let secret = seed_secret(&first);
    drop(first);
    mgr.delete_tenant("acme").expect("delete");

    let second = mgr
        .create_tenant("acme", TenantQuota::unlimited())
        .expect("second tenant");
    // Node ids start at 0 in every tenant, so the new tenant can walk them.
    let fetched = second
        .mcp_server()
        .dispatch_tool_json("get_node", json!({ "node_id": secret.as_u64() }));

    assert!(
        !fetched.contains(SENTINEL),
        "the new tenant 'acme' reads the deleted tenant's data: {fetched}"
    );
    assert_eq!(
        second.db().stats().current.node_count,
        0,
        "a newly created tenant must start empty"
    );
    assert_eq!(second.usage().node_count, 0);
}

/// After `delete_tenant` returns, nothing of the tenant is left on disk.
#[test]
fn deleted_tenant_leaves_no_data_on_disk() {
    let root = tempfile::tempdir().expect("tempdir");
    let mgr = TenantManager::open(root.path()).expect("open");

    let t = mgr
        .create_tenant("acme", TenantQuota::unlimited())
        .expect("tenant");
    seed_secret(&t);
    drop(t);
    mgr.delete_tenant("acme").expect("delete");

    assert!(
        !root.path().join("tenants").join("acme").exists(),
        "the deleted tenant's directory is still on disk"
    );
    assert_eq!(files_with_sentinel(root.path()), Vec::<String>::new());
}

/// The reused id survives a restart without the deleted tenant's data.
#[test]
fn recreated_tenant_stays_clean_after_restart() {
    let root = tempfile::tempdir().expect("tempdir");
    let secret = {
        let mgr = TenantManager::open(root.path()).expect("open");
        let first = mgr
            .create_tenant("acme", TenantQuota::unlimited())
            .expect("first tenant");
        let secret = seed_secret(&first);
        drop(first);
        mgr.delete_tenant("acme").expect("delete");
        let second = mgr
            .create_tenant("acme", TenantQuota::unlimited())
            .expect("second tenant");
        second
            .create_node("Doc", PropertyMapBuilder::new().insert("n", 1).build())
            .expect("own node");
        secret
    };

    let mgr = TenantManager::open(root.path()).expect("reopen");
    let second = mgr.get_tenant("acme").expect("tenant after restart");
    assert_eq!(
        second.db().stats().current.node_count,
        1,
        "after restart the tenant must hold exactly its own node"
    );
    let fetched = second
        .mcp_server()
        .dispatch_tool_json("get_node", json!({ "node_id": secret.as_u64() }));
    assert!(!fetched.contains(SENTINEL), "leak after restart: {fetched}");
}

/// A handle still open at delete time must not write the deleted tenant back
/// into the directory, nor into a new tenant that reuses the id.
#[test]
fn open_handle_at_delete_does_not_leak_into_reused_id() {
    let root = tempfile::tempdir().expect("tempdir");
    let mgr = TenantManager::open(root.path()).expect("open");

    let first = mgr
        .create_tenant("acme", TenantQuota::unlimited())
        .expect("first tenant");
    seed_secret(&first);
    mgr.delete_tenant("acme").expect("delete");

    // While the deleted tenant's database is still open, its id is not free:
    // two databases must never share one directory.
    match mgr.create_tenant("acme", TenantQuota::unlimited()) {
        Err(Error::Tenant(TenantError::AlreadyExists { id })) => assert_eq!(id, "acme"),
        other => panic!(
            "create_tenant reused the id of a deleted tenant that is still open: {:?}",
            other.map(|t| t.id().to_string())
        ),
    }

    drop(first);
    assert_eq!(
        files_with_sentinel(root.path()),
        Vec::<String>::new(),
        "the deleted tenant's data is on disk after its last handle closed"
    );
    assert!(!root.path().join("tenants").join("acme").exists());

    let second = mgr
        .create_tenant("acme", TenantQuota::unlimited())
        .expect("id is free once the old database closed");
    assert_eq!(second.db().stats().current.node_count, 0);
}

/// `restore_tenant` into a reused id restores the artifact, not a mix with the
/// deleted tenant's leftovers.
#[test]
fn restore_into_reused_id_holds_only_the_artifact() {
    let root = tempfile::tempdir().expect("tempdir");
    let backups = tempfile::tempdir().expect("backup dir");
    let mgr = TenantManager::open(root.path()).expect("open");

    let other = mgr
        .create_tenant("globex", TenantQuota::unlimited())
        .expect("globex");
    other
        .create_node("Doc", PropertyMapBuilder::new().insert("n", 7).build())
        .expect("globex node");
    let artifact = backups.path().join("globex.albk");
    other.backup(&artifact).expect("backup");

    let first = mgr
        .create_tenant("acme", TenantQuota::unlimited())
        .expect("first tenant");
    let secret = seed_secret(&first);
    drop(first);
    mgr.delete_tenant("acme").expect("delete");

    let restored = mgr
        .restore_tenant("acme", &artifact, TenantQuota::unlimited())
        .expect("restore into a reused id");
    assert_eq!(restored.db().stats().current.node_count, 1);
    let fetched = restored
        .mcp_server()
        .dispatch_tool_json("get_node", json!({ "node_id": secret.as_u64() }));
    assert!(!fetched.contains(SENTINEL), "leak after restore: {fetched}");
}

/// A directory left at an unregistered tenant's path (a crash between the
/// registry save and the directory removal) is moved aside, not opened.
#[test]
fn leftover_directory_of_unregistered_id_is_not_opened() {
    let root = tempfile::tempdir().expect("tempdir");
    {
        let mgr = TenantManager::open(root.path()).expect("open");
        let first = mgr
            .create_tenant("acme", TenantQuota::unlimited())
            .expect("first tenant");
        seed_secret(&first);
    }
    // Simulate the crash: the registry no longer names `acme`, the data stays.
    std::fs::write(
        root.path().join("tenants.json"),
        br#"{"version":1,"tenants":[]}"#,
    )
    .expect("rewrite registry");

    let mgr = TenantManager::open(root.path()).expect("reopen");
    assert!(mgr.get_tenant("acme").is_err(), "acme must be unregistered");
    let second = mgr
        .create_tenant("acme", TenantQuota::unlimited())
        .expect("second tenant");
    assert_eq!(second.db().stats().current.node_count, 0);
    let moved: Vec<String> = std::fs::read_dir(root.path().join("tenants"))
        .expect("read tenants dir")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".orphaned-acme-"))
        .collect();
    assert_eq!(
        moved.len(),
        1,
        "the leftover directory is kept aside: {moved:?}"
    );
}
