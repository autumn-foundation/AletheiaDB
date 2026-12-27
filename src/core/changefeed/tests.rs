use super::*;

fn cur(tx: i64, logical: u32, kind_ord: u8, entity_id: u64, version_id: u64) -> ChangeCursor {
    ChangeCursor {
        tx_wallclock: tx,
        tx_logical: logical,
        kind_ord,
        entity_id,
        version_id,
    }
}

#[test]
fn entity_kind_ord_and_str() {
    assert_eq!(EntityKind::Node.ord(), 0);
    assert_eq!(EntityKind::Edge.ord(), 1);
    assert!(EntityKind::Node.ord() < EntityKind::Edge.ord());
    assert_eq!(EntityKind::Node.as_str(), "node");
    assert_eq!(EntityKind::Edge.as_str(), "edge");
    assert_eq!(EntityKind::from_ord(0), EntityKind::Node);
    assert_eq!(EntityKind::from_ord(1), EntityKind::Edge);
}

#[test]
fn change_type_str() {
    assert_eq!(ChangeType::Created.as_str(), "created");
    assert_eq!(ChangeType::Modified.as_str(), "modified");
    assert_eq!(ChangeType::Deleted.as_str(), "deleted");
}

#[test]
fn cursor_round_trips() {
    let c = cur(1_700_000_000_000_000, 7, 1, 42, 99);
    let token = c.encode();
    let decoded = ChangeCursor::decode(&token).expect("round-trip should succeed");
    assert_eq!(c, decoded);
}

#[test]
fn cursor_token_is_opaque_hex() {
    let token = cur(10, 0, 0, 1, 1).encode();
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
}

#[test]
fn cursor_ordering_is_total_and_correct() {
    let a = cur(10, 0, 0, 5, 1);
    // Later tx-time dominates everything else.
    let b = cur(11, 0, 0, 1, 1);
    // Same tx-time, edge (kind_ord 1) after node (kind_ord 0).
    let c = cur(10, 0, 1, 1, 1);
    // Same tx-time + kind, higher id is later.
    let d = cur(10, 0, 0, 6, 1);
    // Same tx-time + kind + entity, higher version_id is later (the collision tiebreak).
    let e = cur(10, 0, 0, 5, 2);
    assert!(a < b);
    assert!(a < c);
    assert!(a < d);
    assert!(d < c);
    assert!(a < e);
    assert!(e < d);
}

#[test]
fn decode_rejects_malformed_tokens() {
    // Not hex.
    assert!(ChangeCursor::decode("zzzz").is_err());
    // Odd length.
    assert!(ChangeCursor::decode("abc").is_err());
    // Valid hex but too few fields ("1:2:0:3" -> 4 fields, need 5).
    assert!(ChangeCursor::decode(&crate::core::hex::encode(b"1:2:0:3")).is_err());
    // Valid hex, right field count, but a non-numeric field.
    assert!(ChangeCursor::decode(&crate::core::hex::encode(b"1:2:0:3:x")).is_err());
}

/// A full accumulator rejects a version it would evict before the namespace is
/// resolved, and still keeps the smallest cursors.
#[test]
fn consider_version_resolves_no_namespace_for_a_version_it_would_evict() {
    let window = TimeRange::new(Timestamp::from(0), Timestamp::from(1_000)).unwrap();
    let label = GLOBAL_INTERNER.intern("ConsiderVersion").unwrap();
    let namespace = crate::core::namespace::intern_namespace(&Namespace::default());
    let resolved = std::cell::Cell::new(0);
    let offer = |acc: &mut BoundedChanges, tx: i64| {
        let start = Timestamp::from(tx);
        let temporal = BiTemporalInterval::new(TimeRange::from(start), TimeRange::from(start));
        let id = u64::try_from(tx).unwrap();
        consider_version(
            acc,
            None,
            id,
            id,
            EntityKind::Node,
            &temporal,
            label,
            true,
            &window,
            None,
            None,
            || {
                resolved.set(resolved.get() + 1);
                namespace
            },
        );
    };

    let mut acc = BoundedChanges::new(2);
    for tx in [20, 30, 40, 50, 10] {
        offer(&mut acc, tx);
    }

    assert_eq!(resolved.get(), 3, "40 and 50 sort after a full page");
    let mut kept: Vec<i64> = acc
        .into_vec()
        .iter()
        .map(|change| change.cursor.tx_wallclock)
        .collect();
    kept.sort_unstable();
    assert_eq!(kept, vec![10, 20]);

    let mut unbounded = BoundedChanges::new(usize::MAX);
    for tx in [20, 30, 40] {
        offer(&mut unbounded, tx);
    }
    assert_eq!(unbounded.into_vec().len(), 3);
}
