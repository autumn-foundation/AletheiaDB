//! Unit tests for the multi-tenant runtime (Issue #3365).

use super::*;
use crate::api::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::core::tenant::TenantError;

fn props(name: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("name", name).build()
}

// --- Lifecycle -----------------------------------------------------------

#[test]
fn get_tenant_info_returns_single_metadata() {
    let mgr = TenantManager::new_ephemeral();
    let q = TenantQuota::unlimited().with_max_nodes(42);
    mgr.create_tenant("acme", q).unwrap();
    let info = mgr.get_tenant_info("acme").unwrap();
    assert_eq!(info.id.as_str(), "acme");
    assert_eq!(info.quota.max_nodes, Some(42));
    assert!(matches!(
        mgr.get_tenant_info("ghost"),
        Err(Error::Tenant(TenantError::NotFound { .. }))
    ));
}

/// A write through `db()` is counted like one through the handle (the quota is
/// enforced at commit), so a delete through the handle of an entity created via
/// `db()` balances the counter instead of underflowing it to `u64::MAX` and
/// bricking the tenant's create path (review Finding 1/2).
#[test]
fn counter_never_underflows_on_db_handle_delete() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant("t", TenantQuota::unlimited().with_max_nodes(5))
        .unwrap();
    let n = t.db().create_node("N", props("via-db")).unwrap();
    assert_eq!(t.usage().node_count, 1, "db() writes are accounted");
    t.delete_node(n).unwrap();
    assert_eq!(t.usage().node_count, 0, "counter back to 0, did not wrap");
    // The tenant is NOT bricked — quota'd creates still work afterward.
    for _ in 0..5 {
        t.create_node("N", props("ok")).unwrap();
    }
    assert_eq!(t.usage().node_count, 5);
    assert!(t.create_node("N", props("over")).is_err());
}

/// A transaction that deletes as many nodes as it creates fits a full quota,
/// and a failed commit gives its reservation back.
#[test]
fn net_growth_is_reserved_and_released_on_failure() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant("t", TenantQuota::unlimited().with_max_nodes(1))
        .unwrap();
    let a = t.create_node("N", props("a")).unwrap();

    // Swap at the cap: one delete + one create is net zero.
    t.db()
        .write(|tx| {
            tx.delete_node(a)?;
            tx.create_node("N", props("b"))?;
            Ok::<(), Error>(())
        })
        .unwrap();
    assert_eq!(t.usage().node_count, 1);

    // A refused commit leaves the counter where it was.
    assert!(t.create_node("N", props("over")).is_err());
    assert_eq!(t.usage().node_count, 1);

    // A commit that fails after admission drops its ticket, which gives the
    // reserved growth back.
    t.set_quota(TenantQuota::unlimited().with_max_nodes(3));
    let delta = WriteDelta {
        nodes_created: 2,
        ..WriteDelta::default()
    };
    let ticket = t.tenant.ledger.admit(&delta).unwrap();
    assert_eq!(t.usage().node_count, 3, "admission reserved the growth");
    assert!(
        t.tenant.ledger.admit(&delta).is_err(),
        "no room for a second"
    );
    drop(ticket);
    assert_eq!(
        t.usage().node_count,
        1,
        "dropped ticket released its reservation"
    );
}

/// An edge-quota refusal does not leak the node reservation taken just before.
#[test]
fn edge_refusal_releases_node_reservation() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant(
            "t",
            TenantQuota::unlimited()
                .with_max_nodes(10)
                .with_max_edges(0),
        )
        .unwrap();
    let delta = WriteDelta {
        nodes_created: 2,
        edges_created: 1,
        ..WriteDelta::default()
    };
    assert!(matches!(
        t.tenant.ledger.admit(&delta),
        Err(Error::Tenant(TenantError::QuotaExceeded {
            dimension: QuotaDimension::Edges,
            ..
        }))
    ));
    assert_eq!(t.usage().node_count, 0);
}

#[test]
fn create_list_get_drop_lifecycle() {
    let mgr = TenantManager::new_ephemeral();
    assert_eq!(mgr.tenant_count(), 0);

    let a = mgr.create_tenant("acme", TenantQuota::unlimited()).unwrap();
    assert_eq!(a.id().as_str(), "acme");
    mgr.create_tenant("globex", TenantQuota::unlimited())
        .unwrap();
    assert_eq!(mgr.tenant_count(), 2);

    let names: Vec<String> = mgr
        .list_tenants()
        .into_iter()
        .map(|i| i.id.into_string())
        .collect();
    assert_eq!(names, vec!["acme", "globex"], "sorted by id");

    // get resolves.
    assert_eq!(mgr.get_tenant("acme").unwrap().id().as_str(), "acme");

    // drop deregisters.
    mgr.delete_tenant("acme").unwrap();
    assert_eq!(mgr.tenant_count(), 1);
    assert!(matches!(
        mgr.get_tenant("acme"),
        Err(Error::Tenant(TenantError::NotFound { .. }))
    ));
}

#[test]
fn duplicate_create_is_conflict() {
    let mgr = TenantManager::new_ephemeral();
    mgr.create_tenant("t1", TenantQuota::unlimited()).unwrap();
    assert!(matches!(
        mgr.create_tenant("t1", TenantQuota::unlimited()),
        Err(Error::Tenant(TenantError::AlreadyExists { .. }))
    ));
}

#[test]
fn drop_unknown_is_not_found() {
    let mgr = TenantManager::new_ephemeral();
    assert!(matches!(
        mgr.delete_tenant("ghost"),
        Err(Error::Tenant(TenantError::NotFound { .. }))
    ));
}

#[test]
fn malformed_id_is_invalid_argument() {
    let mgr = TenantManager::new_ephemeral();
    for bad in ["bad/id", "", "has space"] {
        assert!(
            matches!(
                mgr.create_tenant(bad, TenantQuota::unlimited()),
                Err(Error::Tenant(TenantError::InvalidId { .. }))
            ),
            "{bad:?} should be INVALID_ARGUMENT"
        );
    }
}

// --- Hard data isolation -------------------------------------------------

#[test]
fn ids_collide_across_tenants_without_interference() {
    let mgr = TenantManager::new_ephemeral();
    let a = mgr.create_tenant("a", TenantQuota::unlimited()).unwrap();
    let b = mgr.create_tenant("b", TenantQuota::unlimited()).unwrap();

    let a_alice = a.create_node("Person", props("alice-in-a")).unwrap();
    let b_alice = b.create_node("Person", props("alice-in-b")).unwrap();

    // IDs may collide (both fresh instances start at the same id space).
    assert_eq!(
        a_alice, b_alice,
        "independent tenants share an id space without interference"
    );

    // Each tenant only ever sees its own data — no cross leak by node id.
    let from_a = a.db().get_node(a_alice).unwrap();
    let from_b = b.db().get_node(b_alice).unwrap();
    assert_eq!(
        from_a.properties.get("name").and_then(|v| v.as_str()),
        Some("alice-in-a")
    );
    assert_eq!(
        from_b.properties.get("name").and_then(|v| v.as_str()),
        Some("alice-in-b")
    );
}

#[test]
fn dropping_one_tenant_does_not_affect_others() {
    let mgr = TenantManager::new_ephemeral();
    let a = mgr.create_tenant("a", TenantQuota::unlimited()).unwrap();
    let b = mgr.create_tenant("b", TenantQuota::unlimited()).unwrap();
    let b_node = b.create_node("Person", props("bob")).unwrap();

    mgr.delete_tenant("a").unwrap();

    // b still fully functional and queryable.
    assert!(b.db().get_node(b_node).is_ok());
    let b_node2 = b.create_node("Person", props("carol")).unwrap();
    assert!(b.db().get_node(b_node2).is_ok());
    // The dropped tenant's handle (a) still owns its live db until it drops, but
    // the registry no longer resolves it.
    assert!(matches!(
        mgr.get_tenant("a"),
        Err(Error::Tenant(TenantError::NotFound { .. }))
    ));
    let _ = a; // keep alive to prove b is unaffected regardless.
}

// --- Quotas: precise node/edge count enforcement -------------------------

#[test]
fn node_quota_is_enforced_with_no_partial_write() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant("t", TenantQuota::unlimited().with_max_nodes(2))
        .unwrap();

    t.create_node("N", props("1")).unwrap();
    t.create_node("N", props("2")).unwrap();
    assert_eq!(t.usage().node_count, 2);

    // Third create is rejected with a structured quota error…
    let err = t.create_node("N", props("3")).unwrap_err();
    match err {
        Error::Tenant(TenantError::QuotaExceeded {
            dimension,
            current,
            limit,
            ..
        }) => {
            assert_eq!(dimension, QuotaDimension::Nodes);
            assert_eq!(current, 2);
            assert_eq!(limit, 2);
        }
        other => panic!("expected QuotaExceeded, got {other:?}"),
    }
    // …and NO partial write occurred: usage is unchanged.
    assert_eq!(t.usage().node_count, 2);
}

#[test]
fn edge_quota_is_enforced() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant("t", TenantQuota::unlimited().with_max_edges(1))
        .unwrap();
    let n1 = t.create_node("N", props("1")).unwrap();
    let n2 = t.create_node("N", props("2")).unwrap();
    let n3 = t.create_node("N", props("3")).unwrap();

    t.create_edge(n1, n2, "R", PropertyMap::default()).unwrap();
    assert_eq!(t.usage().edge_count, 1);
    let err = t
        .create_edge(n1, n3, "R", PropertyMap::default())
        .unwrap_err();
    assert!(matches!(
        err,
        Error::Tenant(TenantError::QuotaExceeded {
            dimension: QuotaDimension::Edges,
            ..
        })
    ));
    assert_eq!(t.usage().edge_count, 1, "no partial edge write");
}

#[test]
fn delete_frees_quota_headroom() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant("t", TenantQuota::unlimited().with_max_nodes(1))
        .unwrap();
    let n = t.create_node("N", props("1")).unwrap();
    assert!(t.create_node("N", props("2")).is_err());

    // Free the slot, then a create succeeds again.
    t.delete_node(n).unwrap();
    assert_eq!(t.usage().node_count, 0);
    assert!(t.create_node("N", props("2")).is_ok());
    assert_eq!(t.usage().node_count, 1);
}

#[test]
fn cascade_delete_decrements_both_counters() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr.create_tenant("t", TenantQuota::unlimited()).unwrap();
    let n1 = t.create_node("N", props("1")).unwrap();
    let n2 = t.create_node("N", props("2")).unwrap();
    t.create_edge(n1, n2, "R", PropertyMap::default()).unwrap();
    assert_eq!(t.usage().node_count, 2);
    assert_eq!(t.usage().edge_count, 1);

    t.delete_node_cascade(n1).unwrap();
    assert_eq!(t.usage().node_count, 1);
    assert_eq!(
        t.usage().edge_count,
        0,
        "connected edge co-deleted + accounted"
    );
}

// --- Quotas: best-effort byte dimensions ---------------------------------

#[test]
fn storage_byte_quota_rejects_when_over() {
    let mgr = TenantManager::new_ephemeral();
    // A tiny storage budget: the estimator charges EST_ENTITY_BYTES per entity,
    // so a handful of nodes trips the cap.
    let t = mgr
        .create_tenant(
            "t",
            TenantQuota::unlimited().with_max_storage_bytes(EST_ENTITY_BYTES * 2),
        )
        .unwrap();
    // First writes fit under the estimate…
    t.create_node("N", props("1")).unwrap();
    t.create_node("N", props("2")).unwrap();
    // …now usage estimate >= limit, so the next write is rejected.
    let err = t.create_node("N", props("3")).unwrap_err();
    assert!(matches!(
        err,
        Error::Tenant(TenantError::QuotaExceeded {
            dimension: QuotaDimension::StorageBytes,
            ..
        })
    ));
}

#[test]
fn set_quota_adjusts_enforcement() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr
        .create_tenant("t", TenantQuota::unlimited().with_max_nodes(1))
        .unwrap();
    t.create_node("N", props("1")).unwrap();
    assert!(t.create_node("N", props("2")).is_err());

    // Raise the quota → the previously-rejected write now succeeds.
    mgr.set_tenant_quota("t", TenantQuota::unlimited().with_max_nodes(5))
        .unwrap();
    assert!(t.create_node("N", props("2")).is_ok());
    assert_eq!(t.usage().node_count, 2);
}

// --- Usage accounting ----------------------------------------------------

#[test]
fn usage_reflects_counts() {
    let mgr = TenantManager::new_ephemeral();
    let t = mgr.create_tenant("t", TenantQuota::unlimited()).unwrap();
    assert_eq!(t.usage(), TenantUsage::default());
    let n1 = t.create_node("N", props("1")).unwrap();
    let n2 = t.create_node("N", props("2")).unwrap();
    t.create_edge(n1, n2, "R", PropertyMap::default()).unwrap();
    let u = t.usage();
    assert_eq!(u.node_count, 2);
    assert_eq!(u.edge_count, 1);
    assert!(u.storage_bytes > 0, "storage estimate is populated");

    // manager-level usage endpoint agrees.
    assert_eq!(mgr.tenant_usage("t").unwrap(), u);
}

// --- Durable persistence + restart ---------------------------------------

#[cfg(all(feature = "serde", not(target_arch = "wasm32")))]
#[test]
fn durable_tenants_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let node_id;
    {
        let mgr = TenantManager::open(dir.path()).unwrap();
        assert!(mgr.is_durable());
        let t = mgr
            .create_tenant("acme", TenantQuota::unlimited().with_max_nodes(100))
            .unwrap();
        node_id = t.create_node("Person", props("alice")).unwrap();
        // mgr drops here, flushing each tenant db + the registry sidecar.
    }

    // Reopen: the tenant, its quota, and its data all come back.
    let mgr = TenantManager::open(dir.path()).unwrap();
    assert_eq!(mgr.tenant_count(), 1);
    let t = mgr.get_tenant("acme").unwrap();
    assert_eq!(t.quota().max_nodes, Some(100));
    let node = t.db().get_node(node_id).unwrap();
    assert_eq!(
        node.properties.get("name").and_then(|v| v.as_str()),
        Some("alice")
    );
    // Reservation counter was reseeded from storage, so quota still enforces.
    assert_eq!(t.usage().node_count, 1);
}

#[cfg(all(feature = "serde", not(target_arch = "wasm32")))]
#[test]
fn corrupt_registry_is_quarantined_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mgr = TenantManager::open(dir.path()).unwrap();
        mgr.create_tenant("t", TenantQuota::unlimited()).unwrap();
    }
    let sidecar = dir.path().join("tenants.json");
    std::fs::write(&sidecar, b"not json {{{").unwrap();

    // Reopen does not brick; the bad sidecar is quarantined.
    let mgr = TenantManager::open(dir.path()).unwrap();
    assert_eq!(mgr.tenant_count(), 0);
    assert!(!sidecar.exists());
    assert!(dir.path().join("tenants.json.corrupt").exists());
}

/// Characterization of the sidecar load (clone class "registry sidecar
/// load", shared with the snapshot, namespace, trust-policy and drift-monitor
/// registries): a missing file starts empty with nothing moved; a future
/// version and an unreadable path are quarantined to `*.corrupt`.
#[cfg(all(feature = "serde", not(target_arch = "wasm32")))]
#[test]
fn registry_load_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar = dir.path().join("tenants.json");
    let corrupt = dir.path().join("tenants.json.corrupt");

    let mgr = TenantManager::open(dir.path()).unwrap();
    assert_eq!(mgr.tenant_count(), 0, "missing sidecar starts empty");
    assert!(!corrupt.exists());
    drop(mgr);

    std::fs::write(&sidecar, br#"{ "version": 999, "tenants": [] }"#).unwrap();
    let mgr = TenantManager::open(dir.path()).unwrap();
    assert_eq!(mgr.tenant_count(), 0, "future version starts empty");
    assert!(!sidecar.exists());
    assert!(corrupt.is_file());
    std::fs::remove_file(&corrupt).unwrap();
    drop(mgr);

    std::fs::create_dir(&sidecar).unwrap();
    let mgr = TenantManager::open(dir.path()).unwrap();
    assert_eq!(mgr.tenant_count(), 0, "unreadable sidecar starts empty");
    assert!(!sidecar.exists());
    assert!(corrupt.is_dir());
}

// --- Independent per-tenant backup / restore -----------------------------

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn per_tenant_backup_restore_is_independent() {
    let mgr = TenantManager::new_ephemeral();
    let src = mgr.create_tenant("src", TenantQuota::unlimited()).unwrap();
    let other = mgr
        .create_tenant("other", TenantQuota::unlimited())
        .unwrap();
    let n = src.create_node("Person", props("alice")).unwrap();
    other.create_node("Person", props("untouched")).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let artifact = dir.path().join("src.albk");
    src.backup(&artifact).unwrap();

    // Restore into a brand-new tenant; the other tenant is never touched.
    let restored = mgr
        .restore_tenant("restored", &artifact, TenantQuota::unlimited())
        .unwrap();
    let node = restored.db().get_node(n).unwrap();
    assert_eq!(
        node.properties.get("name").and_then(|v| v.as_str()),
        Some("alice")
    );
    assert_eq!(restored.usage().node_count, 1);
    // The unrelated tenant is unaffected by the restore.
    assert_eq!(other.usage().node_count, 1);
}

/// Characterization of the sidecar write (clone class "registry sidecar
/// write", shared with snapshot, namespace, trust-policy and drift-monitor
/// registries): a stale `tenants.tmp` sibling from a crashed save is replaced
/// and gone afterwards, and a second save overwrites the first.
#[cfg(all(feature = "serde", not(target_arch = "wasm32")))]
#[test]
fn sidecar_save_replaces_stale_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tenants.json");
    let mgr = TenantManager::open(dir.path()).unwrap();

    mgr.create_tenant("acme", TenantQuota::unlimited()).unwrap();
    assert!(path.is_file(), "first save writes the sidecar");

    let stale_tmp = dir.path().join("tenants.tmp");
    std::fs::write(&stale_tmp, b"left by a crashed save").unwrap();
    mgr.create_tenant("globex", TenantQuota::unlimited())
        .unwrap();
    assert!(!stale_tmp.exists(), "no temp file is left after a save");

    let on_disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(on_disk["version"], 1);
    assert_eq!(on_disk["tenants"].as_array().unwrap().len(), 2);
}
