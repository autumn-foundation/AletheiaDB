//! Warden: a tenant's `.albk` backup must hold only that tenant's strings.
//!
//! Threat model: tenant B, handed its own backup (`TenantHandle::backup`, the
//! "independent per-tenant backup" that the multi-tenancy guide documents), can
//! read tenant A's labels, property keys and string property values out of the
//! artifact, and no operator did anything the guide told them not to do. The
//! string interner is process-global, and the backup wrote the whole interner
//! table into every artifact, so B's file carried every string any tenant in
//! the process had interned. A backup or an index save of tenant A interns A's
//! string *values* too, so after either one A's values sat in B's next backup.
//!
//! Each test seeds sentinels in tenant `alpha`, backs up tenant `beta` through
//! the public API, decompresses beta's artifact (zstd over bitcode, which keeps
//! strings as raw UTF-8) and requires that no alpha sentinel appears in it. The
//! round-trip test requires that beta's own strings, history and edges still
//! restore after the fix.
//!
//! The interner is process-global and this file is its own test binary, so every
//! test uses sentinels no other test in the file writes.

use aletheiadb::core::GLOBAL_INTERNER;
use aletheiadb::core::tenant::TenantQuota;
use aletheiadb::prelude::*;
use aletheiadb::tenant::{TenantHandle, TenantManager};

/// The `.albk` header: 4-byte magic + 2-byte format version, then zstd.
const ALBK_HEADER_LEN: usize = 6;

/// Decompress an artifact's payload so a test can search it for strings.
fn artifact_plaintext(path: &std::path::Path) -> Vec<u8> {
    let bytes = std::fs::read(path).expect("read artifact");
    zstd::decode_all(&bytes[ALBK_HEADER_LEN..]).expect("decompress artifact")
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

/// Seed tenant `alpha` with a node that carries `label`, `key` and `value`.
fn seed_alpha(alpha: &TenantHandle, label: &str, key: &str, value: &str) {
    alpha
        .create_node(label, PropertyMapBuilder::new().insert(key, value).build())
        .expect("alpha node");
}

/// Seed tenant `beta` with ordinary data of its own.
fn seed_beta(beta: &TenantHandle, tag: &str) -> NodeId {
    beta.create_node(
        "Ticket",
        PropertyMapBuilder::new()
            .insert("title", format!("beta-own-title-{tag}"))
            .build(),
    )
    .expect("beta node")
}

fn assert_no_alpha_string(plain: &[u8], sentinels: &[&str]) {
    let leaked: Vec<&str> = sentinels
        .iter()
        .copied()
        .filter(|s| contains(plain, s))
        .collect();
    assert!(
        leaked.is_empty(),
        "tenant beta's backup carries tenant alpha's strings: {leaked:?}"
    );
}

/// Labels and property keys are interned on every write, so they reached every
/// other tenant's backup with no further step.
#[test]
fn backup_carries_no_label_or_key_of_another_tenant() {
    let mgr = TenantManager::new_ephemeral();
    let alpha = mgr
        .create_tenant("alpha", TenantQuota::unlimited())
        .expect("alpha");
    let beta = mgr
        .create_tenant("beta", TenantQuota::unlimited())
        .expect("beta");
    seed_alpha(
        &alpha,
        "AlphaPrivateLabelK1",
        "alpha_private_key_k1",
        "alpha-value-k1",
    );
    seed_beta(&beta, "k1");

    let dir = tempfile::tempdir().expect("tempdir");
    let artifact = dir.path().join("beta.albk");
    beta.backup(&artifact).expect("beta backup");

    let plain = artifact_plaintext(&artifact);
    assert!(
        contains(&plain, "beta-own-title-k1"),
        "the search must see beta's own strings"
    );
    assert_no_alpha_string(&plain, &["AlphaPrivateLabelK1", "alpha_private_key_k1"]);
}

/// The operator backs up tenant alpha first. That interns alpha's string
/// values, and beta's next backup carried them.
#[test]
fn backup_carries_no_string_value_of_a_tenant_backed_up_earlier() {
    let mgr = TenantManager::new_ephemeral();
    let alpha = mgr
        .create_tenant("alpha", TenantQuota::unlimited())
        .expect("alpha");
    let beta = mgr
        .create_tenant("beta", TenantQuota::unlimited())
        .expect("beta");
    seed_alpha(
        &alpha,
        "AlphaPrivateLabelV2",
        "alpha_private_key_v2",
        "ALPHA-SECRET-VALUE-V2-7f3c",
    );
    seed_beta(&beta, "v2");

    let dir = tempfile::tempdir().expect("tempdir");
    alpha
        .backup(&dir.path().join("alpha.albk"))
        .expect("alpha backup");
    let artifact = dir.path().join("beta.albk");
    beta.backup(&artifact).expect("beta backup");

    assert_no_alpha_string(
        &artifact_plaintext(&artifact),
        &[
            "ALPHA-SECRET-VALUE-V2-7f3c",
            "AlphaPrivateLabelV2",
            "alpha_private_key_v2",
        ],
    );
}

/// A durable deployment: alpha's index save interns its string values, and
/// beta's backup carried them.
#[test]
fn durable_backup_carries_no_string_value_of_a_persisted_tenant() {
    let root = tempfile::tempdir().expect("root");
    let mgr = TenantManager::open(root.path()).expect("durable manager");
    let alpha = mgr
        .create_tenant("alpha", TenantQuota::unlimited())
        .expect("alpha");
    let beta = mgr
        .create_tenant("beta", TenantQuota::unlimited())
        .expect("beta");
    seed_alpha(
        &alpha,
        "AlphaPrivateLabelD3",
        "alpha_private_key_d3",
        "ALPHA-SECRET-VALUE-D3-91ab",
    );
    alpha.db().persist_indexes().expect("alpha index save");
    seed_beta(&beta, "d3");

    let out = tempfile::tempdir().expect("out");
    let artifact = out.path().join("beta.albk");
    beta.backup(&artifact).expect("beta backup");

    assert_no_alpha_string(
        &artifact_plaintext(&artifact),
        &[
            "ALPHA-SECRET-VALUE-D3-91ab",
            "AlphaPrivateLabelD3",
            "alpha_private_key_d3",
        ],
    );
}

fn label_of(db: &AletheiaDB, id: NodeId) -> String {
    let node = db.get_node(id).expect("node");
    GLOBAL_INTERNER
        .resolve_with(node.label, str::to_owned)
        .expect("label resolves")
}

fn string_prop(db: &AletheiaDB, id: NodeId, key: &str) -> Option<String> {
    db.get_node(id)
        .expect("node")
        .properties
        .get(key)
        .and_then(|v| v.as_str().map(str::to_owned))
}

/// Beta's own labels, keys, string values, edge types and history restore
/// intact from its backup, into the same process (the remap path) as a new
/// tenant.
#[test]
fn backup_still_restores_the_tenants_own_strings_and_history() {
    let mgr = TenantManager::new_ephemeral();
    let alpha = mgr
        .create_tenant("alpha", TenantQuota::unlimited())
        .expect("alpha");
    let beta = mgr
        .create_tenant("beta", TenantQuota::unlimited())
        .expect("beta");
    seed_alpha(
        &alpha,
        "AlphaPrivateLabelR4",
        "alpha_private_key_r4",
        "alpha-value-r4",
    );

    let a = beta
        .create_node(
            "BetaTicketR4",
            PropertyMapBuilder::new()
                .insert("summary", "first summary r4")
                .insert("owner", "beta-owner-r4")
                .build(),
        )
        .expect("a");
    let b = beta
        .create_node(
            "BetaTicketR4",
            PropertyMapBuilder::new()
                .insert("summary", "other r4")
                .build(),
        )
        .expect("b");
    let edge = beta
        .create_edge(a, b, "BLOCKS_R4", PropertyMapBuilder::new().build())
        .expect("edge");
    beta.db()
        .write(|tx| {
            tx.update_node(
                a,
                PropertyMapBuilder::new()
                    .insert("summary", "second summary r4")
                    .build(),
            )?;
            Ok::<_, aletheiadb::Error>(())
        })
        .expect("update");

    let dir = tempfile::tempdir().expect("tempdir");
    let artifact = dir.path().join("beta.albk");
    beta.backup(&artifact).expect("beta backup");

    let restored = mgr
        .restore_tenant("beta-copy", &artifact, TenantQuota::unlimited())
        .expect("restore");
    let db = restored.db();

    assert_eq!(label_of(db, a), "BetaTicketR4");
    assert_eq!(
        string_prop(db, a, "summary").as_deref(),
        Some("second summary r4")
    );
    assert_eq!(
        string_prop(db, a, "owner").as_deref(),
        Some("beta-owner-r4")
    );
    assert_eq!(string_prop(db, b, "summary").as_deref(), Some("other r4"));

    let edge = db.get_edge(edge).expect("edge");
    assert_eq!(
        GLOBAL_INTERNER
            .resolve_with(edge.label, str::to_owned)
            .as_deref(),
        Some("BLOCKS_R4")
    );

    let history = db.get_node_history(a).expect("history");
    let summaries: Vec<Option<String>> = history
        .versions
        .iter()
        .map(|v| {
            v.properties
                .get("summary")
                .and_then(|p| p.as_str().map(str::to_owned))
        })
        .collect();
    assert_eq!(
        summaries,
        vec![
            Some("first summary r4".to_owned()),
            Some("second summary r4".to_owned())
        ]
    );
}
