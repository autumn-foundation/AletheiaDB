use super::*;
use crate::core::changefeed::{ChangeType, EntityKind};
use crate::core::temporal::{TimeRange, Timestamp};

fn record(
    entity_id: u64,
    version_id: u64,
    kind: EntityKind,
    change_type: ChangeType,
    label: &str,
    tx: i64,
) -> ChangeRecord {
    let start = Timestamp::from(tx);
    // Open-ended tx range (start..MAX) so the derived cursor uses `start`.
    let tx_range = TimeRange::new(start, Timestamp::from(i64::MAX - 1000)).unwrap();
    let valid_range = if change_type == ChangeType::Deleted {
        // Tombstone: empty valid range (a point at the deletion instant).
        TimeRange::new(start, start).unwrap()
    } else {
        TimeRange::new(start, Timestamp::from(i64::MAX - 1000)).unwrap()
    };
    ChangeRecord {
        entity_id,
        version_id,
        kind,
        change_type,
        label: label.to_string(),
        transaction_time_range: tx_range,
        valid_time_range: valid_range,
        namespace: crate::core::namespace::Namespace::default(),
    }
}

#[test]
fn filterless_matches_everything() {
    let f = ChangeFilter::all();
    assert!(f.matches(&record(
        1,
        1,
        EntityKind::Node,
        ChangeType::Created,
        "Person",
        10
    )));
    assert!(f.matches(&record(
        2,
        2,
        EntityKind::Edge,
        ChangeType::Deleted,
        "KNOWS",
        11
    )));
}

#[test]
fn node_label_filter_excludes_edges_and_other_labels() {
    let f = ChangeFilter::all().with_node_labels(["Person"]);
    assert!(f.matches(&record(
        1,
        1,
        EntityKind::Node,
        ChangeType::Created,
        "Person",
        10
    )));
    assert!(!f.matches(&record(
        1,
        1,
        EntityKind::Node,
        ChangeType::Created,
        "Company",
        10
    )));
    // An edge is excluded when only node labels are specified.
    assert!(!f.matches(&record(
        2,
        2,
        EntityKind::Edge,
        ChangeType::Created,
        "KNOWS",
        11
    )));
}

#[test]
fn edge_type_filter_excludes_nodes() {
    let f = ChangeFilter::all().with_edge_types(["KNOWS"]);
    assert!(f.matches(&record(
        2,
        2,
        EntityKind::Edge,
        ChangeType::Created,
        "KNOWS",
        11
    )));
    assert!(!f.matches(&record(
        2,
        2,
        EntityKind::Edge,
        ChangeType::Created,
        "LIKES",
        11
    )));
    assert!(!f.matches(&record(
        1,
        1,
        EntityKind::Node,
        ChangeType::Created,
        "Person",
        10
    )));
}

#[test]
fn change_type_filter_is_kind_independent_and() {
    let f = ChangeFilter::all().with_change_types([ChangeType::Deleted]);
    assert!(f.matches(&record(
        1,
        1,
        EntityKind::Node,
        ChangeType::Deleted,
        "Person",
        10
    )));
    assert!(f.matches(&record(
        2,
        2,
        EntityKind::Edge,
        ChangeType::Deleted,
        "KNOWS",
        11
    )));
    assert!(!f.matches(&record(
        1,
        1,
        EntityKind::Node,
        ChangeType::Created,
        "Person",
        10
    )));
}

#[test]
fn combined_filter_and_composes() {
    let f = ChangeFilter::all()
        .with_node_labels(["Person"])
        .with_change_types([ChangeType::Created]);
    assert!(f.matches(&record(
        1,
        1,
        EntityKind::Node,
        ChangeType::Created,
        "Person",
        10
    )));
    // Right label, wrong change type.
    assert!(!f.matches(&record(
        1,
        1,
        EntityKind::Node,
        ChangeType::Modified,
        "Person",
        10
    )));
    // Right change type, wrong label.
    assert!(!f.matches(&record(
        1,
        1,
        EntityKind::Node,
        ChangeType::Created,
        "Company",
        10
    )));
}

fn record_ns(
    entity_id: u64,
    kind: EntityKind,
    change_type: ChangeType,
    label: &str,
    tx: i64,
    namespace: &str,
) -> ChangeRecord {
    let mut r = record(entity_id, entity_id, kind, change_type, label, tx);
    r.namespace = crate::core::namespace::Namespace::new(namespace).unwrap();
    r
}

#[test]
fn no_namespace_filter_matches_every_namespace() {
    // Back-compat (Issue #3349, PR3c): an unset namespace axis matches all.
    let f = ChangeFilter::all();
    assert!(f.matches(&record_ns(
        1,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        10,
        "agent:a"
    )));
    assert!(f.matches(&record_ns(
        2,
        EntityKind::Edge,
        ChangeType::Created,
        "K",
        11,
        "agent:b"
    )));
    assert!(f.matches(&record(
        3,
        3,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        12
    )));
}

#[test]
fn namespace_scope_isolates_single() {
    use crate::core::namespace::{Namespace, NamespaceScope};
    let f = ChangeFilter::all()
        .with_namespace_scope(NamespaceScope::Single(Namespace::new("agent:a").unwrap()));
    // In scope.
    assert!(f.matches(&record_ns(
        1,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        10,
        "agent:a"
    )));
    assert!(f.matches(&record_ns(
        2,
        EntityKind::Edge,
        ChangeType::Deleted,
        "K",
        11,
        "agent:a"
    )));
    // Out of scope — B's changes never match an A-scoped filter.
    assert!(!f.matches(&record_ns(
        3,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        12,
        "agent:b"
    )));
    // Default is also out of scope for an explicit non-default single scope.
    assert!(!f.matches(&record(
        4,
        4,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        13
    )));
}

#[test]
fn namespace_scope_union_and_all() {
    use crate::core::namespace::{Namespace, NamespaceScope};
    let union = ChangeFilter::all().with_namespace_scope(
        NamespaceScope::list(vec![
            Namespace::new("agent:a").unwrap(),
            Namespace::new("shared").unwrap(),
        ])
        .unwrap(),
    );
    assert!(union.matches(&record_ns(
        1,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        10,
        "agent:a"
    )));
    assert!(union.matches(&record_ns(
        2,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        11,
        "shared"
    )));
    assert!(!union.matches(&record_ns(
        3,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        12,
        "agent:b"
    )));

    // `All` imposes no namespace filter.
    let all = ChangeFilter::all().with_namespace_scope(NamespaceScope::All);
    assert!(all.matches(&record_ns(
        4,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        13,
        "agent:b"
    )));
}

#[test]
fn namespace_axis_ands_with_label_and_change_type() {
    use crate::core::namespace::{Namespace, NamespaceScope};
    let f = ChangeFilter::all()
        .with_node_labels(["Person"])
        .with_namespace_scope(NamespaceScope::Single(Namespace::new("agent:a").unwrap()));
    // Right label, right namespace.
    assert!(f.matches(&record_ns(
        1,
        EntityKind::Node,
        ChangeType::Created,
        "Person",
        10,
        "agent:a"
    )));
    // Right label, wrong namespace.
    assert!(!f.matches(&record_ns(
        2,
        EntityKind::Node,
        ChangeType::Created,
        "Person",
        11,
        "agent:b"
    )));
    // Right namespace, wrong label.
    assert!(!f.matches(&record_ns(
        3,
        EntityKind::Node,
        ChangeType::Created,
        "Company",
        12,
        "agent:a"
    )));
}

#[test]
fn subscribe_deregisters_on_drop() {
    let b = Arc::new(ChangefeedBroadcaster::new());
    assert_eq!(b.subscription_count(), 0);
    let sub = b.subscribe(ChangeFilter::all()).unwrap();
    assert_eq!(b.subscription_count(), 1);
    assert!(b.has_subscribers());
    drop(sub);
    assert_eq!(b.subscription_count(), 0);
    assert!(!b.has_subscribers());
}

#[test]
fn max_subscriptions_cap_is_enforced() {
    let b = Arc::new(ChangefeedBroadcaster::with_config(ChangefeedConfig {
        max_subscriptions: 2,
        buffer_capacity: 16,
        ..ChangefeedConfig::default()
    }));
    let _s1 = b.subscribe(ChangeFilter::all()).unwrap();
    let _s2 = b.subscribe(ChangeFilter::all()).unwrap();
    let err = b.subscribe(ChangeFilter::all()).unwrap_err();
    match err {
        crate::core::error::Error::Storage(StorageError::CapacityExceeded {
            resource,
            current,
            limit,
        }) => {
            assert_eq!(resource, "changefeed subscriptions");
            assert_eq!(current, 2);
            assert_eq!(limit, 2);
        }
        other => panic!("expected CapacityExceeded, got {other:?}"),
    }
}

#[test]
fn emit_delivers_only_matching_records_in_order() {
    let b = Arc::new(ChangefeedBroadcaster::new());
    let sub = b
        .subscribe(ChangeFilter::all().with_node_labels(["Person"]))
        .unwrap();
    let records = vec![
        record(1, 1, EntityKind::Node, ChangeType::Created, "Person", 10),
        record(2, 2, EntityKind::Edge, ChangeType::Created, "KNOWS", 11),
        record(3, 3, EntityKind::Node, ChangeType::Created, "Person", 12),
    ];
    b.emit(&records);
    let got = sub.poll();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].entity_id, 1);
    assert_eq!(got[1].entity_id, 3);
}

#[test]
fn overflow_marks_lagged_and_preserves_resume_token() {
    let b = Arc::new(ChangefeedBroadcaster::with_config(ChangefeedConfig {
        max_subscriptions: 8,
        buffer_capacity: 2,
        ..ChangefeedConfig::default()
    }));
    let sub = b.subscribe(ChangeFilter::all()).unwrap();

    // Deliver two, drain them → resume_token advances.
    b.emit(&[
        record(1, 1, EntityKind::Node, ChangeType::Created, "P", 10),
        record(2, 2, EntityKind::Node, ChangeType::Created, "P", 11),
    ]);
    let drained = sub.poll();
    assert_eq!(drained.len(), 2);
    let token = sub.resume_token().expect("token after drain");

    // Now overflow: push 3 into a cap-2 buffer while consumer never drains.
    b.emit(&[
        record(3, 3, EntityKind::Node, ChangeType::Created, "P", 12),
        record(4, 4, EntityKind::Node, ChangeType::Created, "P", 13),
        record(5, 5, EntityKind::Node, ChangeType::Created, "P", 14),
    ]);
    assert!(sub.is_lagged());
    // Drain the buffered prefix, then observe the Lagged signal.
    let _prefix = sub.poll();
    match sub.recv_timeout(Duration::from_millis(10)) {
        Err(RecvError::Lagged { resume_token }) => {
            assert!(resume_token.is_some());
        }
        other => panic!("expected Lagged, got {other:?}"),
    }
    // The stashed token is a valid cursor.
    assert!(!token.is_empty());
}

#[test]
fn recv_timeout_returns_empty_on_timeout() {
    let b = Arc::new(ChangefeedBroadcaster::new());
    let sub = b.subscribe(ChangeFilter::all()).unwrap();
    let start = Instant::now();
    let got = sub.recv_timeout(Duration::from_millis(50)).unwrap();
    assert!(got.is_empty());
    assert!(start.elapsed() >= Duration::from_millis(40));
}

#[test]
fn recv_timeout_wakes_on_emit() {
    let b = Arc::new(ChangefeedBroadcaster::new());
    let sub = b.subscribe(ChangeFilter::all()).unwrap();
    let b2 = Arc::clone(&b);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        b2.emit(&[record(1, 1, EntityKind::Node, ChangeType::Created, "P", 10)]);
    });
    let got = sub.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(got.len(), 1);
    handle.join().unwrap();
}

#[test]
fn sequencer_releases_records_in_ascending_seq_order() {
    // HIGH review fix: submitting seq 1 (records B@101) BEFORE seq 0 (records A@100) must
    // deliver NOTHING until seq 0 is submitted, then both in ascending cursor order.
    let b = Arc::new(ChangefeedBroadcaster::new());
    let sub = b.subscribe(ChangeFilter::all()).unwrap();

    let t0 = b.reserve_emit_ticket();
    let t1 = b.reserve_emit_ticket();
    assert_eq!(t0.seq(), 0);
    assert_eq!(t1.seq(), 1);

    // Submit the LATER sequence first: it must park, delivering nothing.
    t1.submit(vec![record(
        101,
        101,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        101,
    )]);
    assert!(
        sub.poll().is_empty(),
        "seq 1 must not be delivered before seq 0 is released"
    );

    // Now release seq 0: both cascade out in ascending order (A then B).
    t0.submit(vec![record(
        100,
        100,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        100,
    )]);
    let got = sub.poll();
    assert_eq!(
        got.len(),
        2,
        "both records released once the hole is filled"
    );
    assert_eq!(got[0].entity_id, 100, "A (seq 0) delivered first");
    assert_eq!(got[1].entity_id, 101, "B (seq 1) delivered second");
}

#[test]
fn dropped_ticket_empty_release_does_not_stall_sequencer() {
    // RAII contract: reserving seq 0 then DROPPING it without submit must not stall the
    // sequencer — seq 1 must still be released.
    let b = Arc::new(ChangefeedBroadcaster::new());
    let sub = b.subscribe(ChangeFilter::all()).unwrap();

    let t0 = b.reserve_emit_ticket();
    let t1 = b.reserve_emit_ticket();
    assert_eq!(t0.seq(), 0);
    assert_eq!(t1.seq(), 1);

    // Abort seq 0: Drop submits an empty release so the watermark advances past it.
    drop(t0);

    // seq 1 must now flow through (no permanent stall on the never-submitted seq 0).
    t1.submit(vec![record(
        101,
        101,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        101,
    )]);
    let got = sub.poll();
    assert_eq!(got.len(), 1, "seq 1 released despite seq 0 being dropped");
    assert_eq!(got[0].entity_id, 101);
}

#[test]
fn dropped_ticket_before_earlier_submit_still_orders() {
    // A dropped middle ticket must not block a later one, and an earlier real submit still
    // leads. Reserve 0,1,2; drop 1 (empty); submit 2 then 0. Expect [A(0), C(2)].
    let b = Arc::new(ChangefeedBroadcaster::new());
    let sub = b.subscribe(ChangeFilter::all()).unwrap();

    let t0 = b.reserve_emit_ticket();
    let t1 = b.reserve_emit_ticket();
    let t2 = b.reserve_emit_ticket();

    drop(t1); // seq 1 empty-released (parked until seq 0 releases)
    t2.submit(vec![record(
        102,
        102,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        102,
    )]);
    // Nothing yet: seq 0 still outstanding.
    assert!(sub.poll().is_empty());

    t0.submit(vec![record(
        100,
        100,
        EntityKind::Node,
        ChangeType::Created,
        "P",
        100,
    )]);
    let got = sub.poll();
    // seq 0 -> A, seq 1 -> empty (dropped), seq 2 -> C.
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].entity_id, 100);
    assert_eq!(got[1].entity_id, 102);
}

#[test]
fn set_config_updates_max() {
    let b = Arc::new(ChangefeedBroadcaster::new());
    b.set_config(ChangefeedConfig {
        max_subscriptions: 1,
        buffer_capacity: 4,
        ..ChangefeedConfig::default()
    });
    let _s1 = b.subscribe(ChangeFilter::all()).unwrap();
    assert!(b.subscribe(ChangeFilter::all()).is_err());
}

// ── Per-principal subscription quota (Issue #3678) ────────────────────────

/// Subscribe with an explicit principal key.
fn sub_as(b: &Arc<ChangefeedBroadcaster>, principal: &str) -> Result<Subscription> {
    b.subscribe_with_baseline_and_principal(ChangeFilter::all(), None, Some(principal.to_string()))
}

fn quota_config(default_per_principal: usize, max_subscriptions: usize) -> ChangefeedConfig {
    ChangefeedConfig {
        max_subscriptions,
        buffer_capacity: 16,
        max_subscriptions_per_principal: default_per_principal,
        per_principal_overrides: HashMap::new(),
    }
}

#[test]
fn per_principal_cap_enforced_below_global() {
    // default per-principal = 2, global far above: the 3rd subscribe for the
    // SAME principal is refused with PrincipalQuotaExceeded even though the
    // global cap is nowhere near.
    let b = Arc::new(ChangefeedBroadcaster::with_config(quota_config(2, 100)));
    let _a1 = sub_as(&b, "alice").unwrap();
    let _a2 = sub_as(&b, "alice").unwrap();
    let err = sub_as(&b, "alice").unwrap_err();
    match err {
        crate::core::error::Error::Storage(StorageError::PrincipalQuotaExceeded {
            principal,
            current,
            limit,
        }) => {
            assert_eq!(principal, "alice");
            assert_eq!(current, 2);
            assert_eq!(limit, 2);
        }
        other => panic!("expected PrincipalQuotaExceeded, got {other:?}"),
    }
    assert_eq!(b.subscription_count(), 2, "the rejected sub is not counted");
    assert_eq!(b.principal_subscription_count("alice"), 2);
}

#[test]
fn two_principals_isolated() {
    // alice at her cap does not affect bob; counts are tracked independently.
    let b = Arc::new(ChangefeedBroadcaster::with_config(quota_config(2, 100)));
    let _a1 = sub_as(&b, "alice").unwrap();
    let _a2 = sub_as(&b, "alice").unwrap();
    assert!(sub_as(&b, "alice").is_err(), "alice at cap");
    // bob is unaffected.
    let _b1 = sub_as(&b, "bob").unwrap();
    let _b2 = sub_as(&b, "bob").unwrap();
    assert_eq!(b.principal_subscription_count("alice"), 2);
    assert_eq!(b.principal_subscription_count("bob"), 2);
}

#[test]
fn per_principal_override_honored() {
    // override {alice: 5} over default 2: alice reaches 5, bob still capped at 2.
    let mut cfg = quota_config(2, 100);
    cfg.per_principal_overrides.insert("alice".to_string(), 5);
    let b = Arc::new(ChangefeedBroadcaster::with_config(cfg));
    let mut alice_subs = Vec::new();
    for _ in 0..5 {
        alice_subs.push(sub_as(&b, "alice").unwrap());
    }
    assert!(sub_as(&b, "alice").is_err(), "alice capped at override 5");
    assert_eq!(b.principal_subscription_count("alice"), 5);
    let _b1 = sub_as(&b, "bob").unwrap();
    let _b2 = sub_as(&b, "bob").unwrap();
    assert!(sub_as(&b, "bob").is_err(), "bob still at default 2");
}

#[test]
fn drop_releases_per_principal_slot() {
    let b = Arc::new(ChangefeedBroadcaster::with_config(quota_config(2, 100)));
    let a1 = sub_as(&b, "alice").unwrap();
    let _a2 = sub_as(&b, "alice").unwrap();
    assert!(sub_as(&b, "alice").is_err());
    assert_eq!(b.principal_subscription_count("alice"), 2);
    drop(a1);
    assert_eq!(b.principal_subscription_count("alice"), 1);
    // A slot freed up: alice can subscribe again.
    let _a3 = sub_as(&b, "alice").unwrap();
    assert_eq!(b.principal_subscription_count("alice"), 2);
}

#[test]
fn deregister_decrements_correct_principal() {
    let b = Arc::new(ChangefeedBroadcaster::with_config(quota_config(4, 100)));
    let _a1 = sub_as(&b, "alice").unwrap();
    let b1 = sub_as(&b, "bob").unwrap();
    let _b2 = sub_as(&b, "bob").unwrap();
    assert_eq!(b.principal_subscription_count("alice"), 1);
    assert_eq!(b.principal_subscription_count("bob"), 2);
    drop(b1);
    assert_eq!(
        b.principal_subscription_count("alice"),
        1,
        "alice untouched"
    );
    assert_eq!(b.principal_subscription_count("bob"), 1);
}

#[test]
fn global_cap_still_wins_when_lower() {
    // global cap 1 below per-principal 10: the 2nd subscribe (any principal)
    // hits the GLOBAL cap, preserving the existing global behavior.
    let b = Arc::new(ChangefeedBroadcaster::with_config(quota_config(10, 1)));
    let _a1 = sub_as(&b, "alice").unwrap();
    let err = sub_as(&b, "bob").unwrap_err();
    match err {
        crate::core::error::Error::Storage(StorageError::CapacityExceeded {
            resource,
            limit,
            ..
        }) => {
            assert_eq!(resource, "changefeed subscriptions");
            assert_eq!(limit, 1);
        }
        other => panic!("expected global CapacityExceeded, got {other:?}"),
    }
}

#[test]
fn none_principal_bypasses_quota() {
    // The bare embedded path (no principal) is unaffected by the per-principal
    // quota even below it (reproduces pre-#3678 behavior).
    let b = Arc::new(ChangefeedBroadcaster::with_config(quota_config(1, 100)));
    let _s1 = b.subscribe(ChangeFilter::all()).unwrap();
    let _s2 = b.subscribe(ChangeFilter::all()).unwrap();
    let _s3 = b.subscribe(ChangeFilter::all()).unwrap();
    assert_eq!(b.subscription_count(), 3);
    assert!(
        b.per_principal_counts().is_empty(),
        "no principal accounting for the bare path"
    );
}

#[test]
fn rapid_connect_disconnect_churn_no_leak_no_false_exhaust() {
    // The load-bearing race test (AC d). N threads each subscribe→immediately
    // drop, many iterations, for one principal with cap k. Assert: (i) no
    // iteration is spuriously rejected while fewer than k are concurrently
    // live (no false-exhaustion), and (ii) after quiescence the principal's
    // counter is exactly 0 and a fresh `cap` subscribes succeed (no leak).
    use std::sync::Barrier;
    const THREADS: usize = 8;
    const ITERS: usize = 400;
    const CAP: usize = THREADS; // each thread holds at most 1 at a time → never exceeds CAP

    let b = Arc::new(ChangefeedBroadcaster::with_config(quota_config(
        CAP, 10_000,
    )));
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::new();
    for _ in 0..THREADS {
        let b = Arc::clone(&b);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for _ in 0..ITERS {
                // With CAP == THREADS and each thread holding at most one live
                // subscription at a time, the principal's live count can never
                // exceed CAP, so a rejection here would be a FALSE exhaustion.
                let sub =
                    sub_as(&b, "churn").expect("subscribe within cap must not be falsely rejected");
                drop(sub);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // No leak: after quiescence the counter is exactly 0 (entry pruned).
    assert_eq!(
        b.principal_subscription_count("churn"),
        0,
        "no slot leaked after churn"
    );
    assert!(b.per_principal_counts().is_empty());
    // A fresh `cap` subscribes succeed (the quota is fully released).
    let mut fresh = Vec::new();
    for _ in 0..CAP {
        fresh.push(sub_as(&b, "churn").expect("fresh cap subscribes after churn"));
    }
    assert!(sub_as(&b, "churn").is_err(), "cap binds again after refill");
}

#[test]
fn per_principal_override_zero_always_blocks() {
    // An override of 0 is an intentional per-principal deny switch: the very
    // first subscribe is rejected (current=0, limit=0 → 0 >= 0), unlike the
    // default which is floored at 1. Asymmetry documented on the field.
    let mut cfg = quota_config(16, 1000);
    cfg.per_principal_overrides.insert("blocked".to_string(), 0);
    let b = Arc::new(ChangefeedBroadcaster::with_config(cfg));
    let err = sub_as(&b, "blocked").unwrap_err();
    match err {
        crate::core::error::Error::Storage(StorageError::PrincipalQuotaExceeded {
            principal,
            current,
            limit,
        }) => {
            assert_eq!(principal, "blocked");
            assert_eq!(current, 0);
            assert_eq!(limit, 0, "override 0 blocks even the first subscribe");
        }
        other => panic!("expected PrincipalQuotaExceeded, got {other:?}"),
    }
    assert_eq!(b.principal_subscription_count("blocked"), 0);
    // A different principal is unaffected by another's 0 override.
    let _ok = sub_as(&b, "allowed").expect("un-overridden principal still admitted");
}

#[test]
fn default_max_per_principal_is_16() {
    // Pin the shipped default so a silent change to the constant fails CI
    // (AC "default" as the shipped value, not just a mechanism).
    assert_eq!(DEFAULT_MAX_PER_PRINCIPAL_SUBSCRIPTIONS, 16);
    assert_eq!(
        ChangefeedConfig::default().max_subscriptions_per_principal,
        16
    );
    // And it is actually enforced at the default: a fresh broadcaster admits
    // exactly 16 for one principal, rejecting the 17th.
    let b = Arc::new(ChangefeedBroadcaster::new());
    let mut held = Vec::new();
    for _ in 0..16 {
        held.push(sub_as(&b, "def").expect("first 16 admitted at the default cap"));
    }
    assert!(
        sub_as(&b, "def").is_err(),
        "17th rejected at default cap 16"
    );
}

#[test]
fn concurrent_over_admit_exactly_cap_wins() {
    // Over-admit direction under real contention (AC d complement): with a
    // small cap and many threads each *holding* its subscription, exactly
    // `CAP` subscribes win and every other gets PrincipalQuotaExceeded — the
    // atomic critical section admits no `count > CAP`.
    use std::sync::Barrier;
    const CAP: usize = 4;
    const THREADS: usize = 32;

    let b = Arc::new(ChangefeedBroadcaster::with_config(quota_config(
        CAP, 10_000,
    )));
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::new();
    for _ in 0..THREADS {
        let b = Arc::clone(&b);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || -> Result<Subscription> {
            barrier.wait();
            sub_as(&b, "contended")
        }));
    }
    let mut winners = Vec::new();
    let mut rejections = 0usize;
    for h in handles {
        match h.join().unwrap() {
            Ok(sub) => winners.push(sub), // held alive → count stays at CAP
            Err(crate::core::error::Error::Storage(StorageError::PrincipalQuotaExceeded {
                limit,
                ..
            })) => {
                assert_eq!(limit, CAP);
                rejections += 1;
            }
            Err(other) => panic!("unexpected error under contention: {other:?}"),
        }
    }
    assert_eq!(winners.len(), CAP, "exactly CAP subscribes admitted");
    assert_eq!(
        rejections,
        THREADS - CAP,
        "all others rejected, none over-admitted"
    );
    assert_eq!(b.principal_subscription_count("contended"), CAP);
}

#[cfg(feature = "serde")]
#[test]
fn changefeed_config_serde_round_trip() {
    // A config with a populated per-principal override map round-trips
    // losslessly through JSON.
    let mut cfg = ChangefeedConfig::default()
        .with_max_subscriptions(200)
        .with_buffer_capacity(64)
        .with_max_subscriptions_per_principal(3);
    cfg = cfg
        .with_per_principal_override("vip", 10)
        .with_per_principal_override("blocked", 0);
    let json = serde_json::to_string(&cfg).expect("serialize");
    let back: ChangefeedConfig = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(cfg, back);

    // A legacy blob omitting the two #3678 fields back-fills the defaults via
    // `#[serde(default)]` (not 0), so an old config keeps working.
    let legacy = r#"{"max_subscriptions": 50, "buffer_capacity": 8}"#;
    let filled: ChangefeedConfig = serde_json::from_str(legacy).expect("legacy deserialize");
    assert_eq!(filled.max_subscriptions, 50);
    assert_eq!(filled.buffer_capacity, 8);
    assert_eq!(
        filled.max_subscriptions_per_principal, DEFAULT_MAX_PER_PRINCIPAL_SUBSCRIPTIONS,
        "missing per-principal cap defaults to 16, not 0"
    );
    assert!(filled.per_principal_overrides.is_empty());
}

/// A parked `recv_async` waiter must be woken by a push that arrives while it
/// is suspended — the `Notified::enable()`-before-buffer-check ordering is the
/// lost-wakeup guard. If `enable()` were moved *after* the check, a notify
/// landing in the check→await window would be lost and the waiter would sleep
/// to the (here 5s) timeout instead of returning the pushed record. The tight
/// 1s outer bound turns that regression into a visible failure.
#[cfg(any(feature = "mcp-server", feature = "http-server"))]
#[tokio::test]
async fn recv_async_no_lost_wakeup_on_push_while_parked() {
    let b = Arc::new(ChangefeedBroadcaster::new());
    let sub = b.subscribe(ChangeFilter::all()).unwrap();

    let waiter = tokio::spawn(async move { sub.recv_async(Duration::from_secs(5)).await });
    // Let the waiter enter recv_async and register on the Notify.
    tokio::task::yield_now().await;

    // Push in the race: the wakeup must not be lost.
    b.emit(&[record(1, 1, EntityKind::Node, ChangeType::Created, "P", 10)]);

    let got = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("waiter must wake with data, not sleep to the 5s timeout")
        .expect("join")
        .expect("recv ok");
    assert_eq!(
        got.len(),
        1,
        "the pushed record is delivered to the parked waiter"
    );
}

/// Each subscription gets a distinct id and keeps the filter it was created
/// with; the debug forms name the live counts, not the buffered events.
#[test]
fn subscriptions_expose_their_id_filter_and_debug_summary() {
    let b = Arc::new(ChangefeedBroadcaster::default());
    let people = b
        .subscribe(ChangeFilter::all().with_node_labels(["Person"]))
        .expect("subscribe");
    let everything = b.subscribe(ChangeFilter::all()).expect("subscribe");
    assert_ne!(people.id(), everything.id());
    assert_eq!(b.subscription_count(), 2);

    let filter = format!("{:?}", people.filter());
    assert!(filter.contains("Person"), "{filter}");
    assert!(!format!("{:?}", everything.filter()).contains("Person"));

    let debug = format!("{people:?}");
    assert!(debug.starts_with("Subscription"), "{debug}");
    assert!(debug.contains(&format!("id: {}", people.id())), "{debug}");
    assert!(debug.contains("lagged: false"), "{debug}");

    let broadcaster = format!("{b:?}");
    assert!(broadcaster.contains("subscriber_count: 2"), "{broadcaster}");

    let ticket = b.reserve_emit_ticket();
    let ticket_debug = format!("{ticket:?}");
    assert!(ticket_debug.contains("submitted: false"), "{ticket_debug}");
    drop(ticket);

    drop(people);
    assert_eq!(b.subscription_count(), 1);
}
