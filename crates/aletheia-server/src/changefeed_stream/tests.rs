use super::*;

#[test]
fn cap_leaves_request_alone_without_a_deadline() {
    assert_eq!(cap_timeout_ms(None, None), None);
    assert_eq!(cap_timeout_ms(Some(40_000), None), Some(40_000));
}

#[test]
fn cap_limits_wait_to_time_left_minus_margin() {
    let left = Some(Duration::from_secs(30));
    assert_eq!(cap_timeout_ms(Some(60_000), left), Some(29_750));
    assert_eq!(cap_timeout_ms(None, left), Some(25_000));
    assert_eq!(cap_timeout_ms(Some(1_000), left), Some(1_000));
}

#[test]
fn cap_never_underflows_when_little_time_is_left() {
    assert_eq!(
        cap_timeout_ms(Some(5_000), Some(Duration::from_millis(100))),
        Some(0)
    );
    assert_eq!(cap_timeout_ms(Some(5_000), Some(Duration::ZERO)), Some(0));
}

#[test]
fn split_csv_trims_and_drops_empties() {
    assert_eq!(split_csv("Person, Company ,"), vec!["Person", "Company"]);
    assert!(split_csv("").is_empty());
    assert!(split_csv(" , ").is_empty());
}

#[test]
fn parse_change_type_accepts_known_and_rejects_unknown() {
    assert_eq!(parse_change_type("created").unwrap(), ChangeType::Created);
    assert_eq!(parse_change_type("modified").unwrap(), ChangeType::Modified);
    assert_eq!(parse_change_type("deleted").unwrap(), ChangeType::Deleted);
    assert!(parse_change_type("upserted").is_err());
}

#[test]
fn parse_namespace_scope_variants() {
    // Omitted / empty → default-only (isolated-by-default).
    assert_eq!(
        parse_namespace_scope(None).unwrap(),
        NamespaceScope::default()
    );
    assert_eq!(
        parse_namespace_scope(Some("")).unwrap(),
        NamespaceScope::default()
    );
    assert_eq!(
        parse_namespace_scope(Some(",,")).unwrap(),
        NamespaceScope::default()
    );
    // "all" → no filter.
    assert!(matches!(
        parse_namespace_scope(Some("all")).unwrap(),
        NamespaceScope::All
    ));
    // Single name.
    assert_eq!(
        parse_namespace_scope(Some("agent:planner")).unwrap(),
        NamespaceScope::Single(Namespace::new("agent:planner").unwrap())
    );
    // Comma-union.
    assert_eq!(
        parse_namespace_scope(Some("agent:planner, shared")).unwrap(),
        NamespaceScope::list(vec![
            Namespace::new("agent:planner").unwrap(),
            Namespace::new("shared").unwrap(),
        ])
        .unwrap()
    );
    // Malformed name → 400.
    assert!(parse_namespace_scope(Some("bad name")).is_err());
}

#[test]
fn build_filter_threads_namespace_scope() {
    let q = ChangesStreamQuery {
        node_labels: None,
        edge_types: None,
        change_types: None,
        namespace: Some("agent:a".to_string()),
    };
    let filter = build_filter(&q).unwrap();
    assert_eq!(
        filter.namespace_scope(),
        Some(&NamespaceScope::Single(Namespace::new("agent:a").unwrap()))
    );
}

#[test]
fn build_filter_rejects_bad_change_type() {
    let q = ChangesStreamQuery {
        node_labels: None,
        edge_types: None,
        change_types: Some("created,bogus".to_string()),
        namespace: None,
    };
    assert!(build_filter(&q).is_err());
}

/// A per-principal quota breach maps to `AletheiaHttpError::PrincipalQuotaExceeded`
/// carrying the caller's `{principal, current, limit}` and rendering 429
/// `RESOURCE_EXHAUSTED` (Issue #3678). A GLOBAL cap breach stays a 503
/// `UNAVAILABLE`, and anything else is a 500 — the three arms are distinct.
#[test]
fn map_subscribe_err_classifies_principal_quota_and_capacity() {
    // Per-principal quota → 429 with details preserved.
    let err = map_subscribe_err(Error::Storage(StorageError::PrincipalQuotaExceeded {
        principal: "alice".to_string(),
        current: 2,
        limit: 2,
    }));
    match err {
        AletheiaHttpError::PrincipalQuotaExceeded {
            ref principal,
            current,
            limit,
        } => {
            assert_eq!(principal, "alice");
            assert_eq!(current, 2);
            assert_eq!(limit, 2);
        }
        other => panic!("expected PrincipalQuotaExceeded, got {other:?}"),
    }

    // Global cap breach → the (retriable) capacity/unavailable envelope.
    let cap = map_subscribe_err(Error::Storage(StorageError::CapacityExceeded {
        resource: "changefeed subscriptions".to_string(),
        current: 128,
        limit: 128,
    }));
    assert!(
        matches!(
            cap,
            AletheiaHttpError::InFlightCapacityExceeded { cap: 128 }
        ),
        "global cap breach maps to the capacity/unavailable envelope"
    );
}
