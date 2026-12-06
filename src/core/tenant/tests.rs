use super::*;

#[test]
fn valid_ids_accepted() {
    for id in [
        "acme",
        "team-42",
        "cust_9",
        "a.b-c_d",
        "a1",
        &"x".repeat(128),
    ] {
        assert!(TenantId::new(id).is_ok(), "{id} should be valid");
    }
}

#[test]
fn invalid_ids_rejected() {
    for bad in [
        "",
        "has space",
        "slash/here",
        "colon:here",
        ".",
        "..",
        "tab\tx",
        // Uppercase is rejected: lowercase-only prevents case-insensitive-FS
        // directory collisions ("Acme" vs "acme").
        "Acme",
        "A1",
        // Leading/trailing dot collapses on Windows.
        ".hidden",
        "trailing.",
        // Windows reserved device names (and with an extension).
        "con",
        "nul",
        "com1",
        "lpt9",
        "con.log",
    ] {
        assert!(
            matches!(TenantId::new(bad), Err(TenantError::InvalidId { .. })),
            "{bad:?} should be rejected"
        );
    }
    // Over the length cap.
    assert!(matches!(
        TenantId::new("z".repeat(129)),
        Err(TenantError::InvalidId { .. })
    ));
}

#[test]
fn case_variant_ids_cannot_both_be_valid() {
    // The lowercase-only rule makes a case-insensitive-FS directory collision
    // impossible by construction: at most one of a case-variant pair is a
    // valid id at all.
    assert!(TenantId::new("acme").is_ok());
    assert!(TenantId::new("Acme").is_err());
    assert!(TenantId::new("ACME").is_err());
}

#[test]
fn invalid_id_carries_offending_value() {
    match TenantId::new("bad/id") {
        Err(TenantError::InvalidId { id, .. }) => assert_eq!(id, "bad/id"),
        other => panic!("expected InvalidId, got {other:?}"),
    }
}

#[test]
fn quota_builder_and_lookup() {
    let q = TenantQuota::unlimited()
        .with_max_nodes(10)
        .with_max_edges(20)
        .with_max_vector_index_bytes(1024)
        .with_max_storage_bytes(4096);
    assert_eq!(q.limit_for(QuotaDimension::Nodes), Some(10));
    assert_eq!(q.limit_for(QuotaDimension::Edges), Some(20));
    assert_eq!(q.limit_for(QuotaDimension::VectorIndexBytes), Some(1024));
    assert_eq!(q.limit_for(QuotaDimension::StorageBytes), Some(4096));
    assert_eq!(
        TenantQuota::default().limit_for(QuotaDimension::Nodes),
        None
    );
}

#[test]
fn usage_used_lookup() {
    let u = TenantUsage {
        node_count: 3,
        edge_count: 5,
        vector_index_bytes: 7,
        storage_bytes: 9,
    };
    assert_eq!(u.used(QuotaDimension::Nodes), 3);
    assert_eq!(u.used(QuotaDimension::Edges), 5);
    assert_eq!(u.used(QuotaDimension::VectorIndexBytes), 7);
    assert_eq!(u.used(QuotaDimension::StorageBytes), 9);
}

#[test]
fn dimension_wire_tokens_stable() {
    assert_eq!(QuotaDimension::Nodes.as_str(), "nodes");
    assert_eq!(QuotaDimension::Edges.as_str(), "edges");
    assert_eq!(
        QuotaDimension::VectorIndexBytes.as_str(),
        "vector_index_bytes"
    );
    assert_eq!(QuotaDimension::StorageBytes.as_str(), "storage_bytes");
}
