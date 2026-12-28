use super::*;
use crate::core::hlc::HybridTimestamp;
use crate::core::temporal::TIMESTAMP_MAX;

fn ts(t: i64) -> Timestamp {
    HybridTimestamp::new(t, 0).unwrap()
}

fn vid(v: u64) -> VersionId {
    VersionId::new(v).unwrap()
}

/// A still-recorded slice `[start, end)` (`end = None` => open-ended).
fn slice(start: i64, end: Option<i64>) -> BiTemporalInterval {
    let t = BiTemporalInterval::with_valid_time(ts(start), ts(1));
    match end {
        Some(e) => t.close_valid_time(ts(e)).unwrap(),
        None => t,
    }
}

#[test]
fn ordinary_update_splits_open_head() {
    let plan = plan_update(Some((vid(1), slice(10, None))), std::iter::empty(), ts(20));
    assert_eq!(
        plan,
        UpdatePlan {
            predecessor: Some(vid(1)),
            carry_from: Some(ts(10)),
            new_valid_to: None,
            reassert: None,
        }
    );
    assert_eq!(plan.structural_ids_needed(), 1);
}

#[test]
fn equal_valid_from_is_degenerate_replace() {
    let plan = plan_update(Some((vid(1), slice(10, None))), std::iter::empty(), ts(10));
    assert_eq!(plan.predecessor, Some(vid(1)));
    assert_eq!(plan.carry_from, None);
    assert_eq!(plan.new_valid_to, None);
    assert_eq!(plan.structural_ids_needed(), 0);
}

#[test]
fn backfill_is_bounded_by_successor_and_reasserts_head() {
    // Slices: [0,10) v1, [10,20) v2, [20,inf) head v3. Backfill at 15.
    let others = [(vid(1), slice(0, Some(10))), (vid(2), slice(10, Some(20)))];
    let plan = plan_update(Some((vid(3), slice(20, None))), others.into_iter(), ts(15));
    assert_eq!(
        plan,
        UpdatePlan {
            predecessor: Some(vid(2)),
            carry_from: Some(ts(10)),
            new_valid_to: Some(ts(20)),
            reassert: Some(vid(3)),
        }
    );
    assert_eq!(plan.structural_ids_needed(), 2);
}

#[test]
fn backfill_at_slice_start_replaces_that_slice_only() {
    let others = [(vid(1), slice(0, Some(10)))];
    let plan = plan_update(Some((vid(2), slice(10, None))), others.into_iter(), ts(0));
    assert_eq!(plan.predecessor, Some(vid(1)));
    assert_eq!(plan.carry_from, None);
    assert_eq!(plan.new_valid_to, Some(ts(10)));
    assert_eq!(plan.reassert, Some(vid(2)));
}

#[test]
fn update_before_every_slice_is_bounded_by_the_first() {
    let plan = plan_update(Some((vid(1), slice(10, None))), std::iter::empty(), ts(5));
    assert_eq!(plan.predecessor, None);
    assert_eq!(plan.carry_from, None);
    assert_eq!(plan.new_valid_to, Some(ts(10)));
    assert_eq!(plan.reassert, Some(vid(1)));
}

#[test]
fn no_live_slice_falls_back_to_plain_append() {
    // Head is a tombstone (empty valid interval): not a slice.
    let tomb = BiTemporalInterval::with_valid_time(ts(10), ts(1))
        .close_valid_time(ts(10))
        .unwrap();
    let plan = plan_update(Some((vid(1), tomb)), std::iter::empty(), ts(20));
    assert_eq!(plan, UpdatePlan::default());
    assert_eq!(
        plan_update(None, std::iter::empty(), ts(20)),
        UpdatePlan::default()
    );
}

#[test]
fn tx_closed_versions_are_not_slices() {
    let closed = slice(0, None).close_transaction_time(ts(5)).unwrap();
    assert!(!is_open_slice(&closed));
    assert!(is_open_slice(&slice(0, None)));
    assert!(is_open_slice(&slice(0, Some(1))));
    let empty = slice(3, Some(3));
    assert!(!is_open_slice(&empty));
    assert_eq!(empty.valid_time().end(), ts(3));
    assert_ne!(empty.valid_time().end(), TIMESTAMP_MAX);
}

#[test]
fn storage_update_records_carry_forward_and_tracks_slices() {
    let mut storage = HistoricalStorage::new();
    let node = NodeId::new(7).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER.intern("N").unwrap();
    let props = crate::core::property::PropertyMapBuilder::new()
        .insert("k", 1i64)
        .build();
    storage
        .add_node_version(node, vid(1), ts(10), ts(100), label, props.clone(), false)
        .unwrap();

    let plan = storage.plan_node_update(node, ts(20)).unwrap();
    let carry = VersionId::structural(2).unwrap();
    let applied = storage
        .apply_node_update(
            node,
            &plan,
            ts(20),
            ts(200),
            vid(3),
            label,
            PropertyMap::new(),
            None,
            Some(carry),
            None,
        )
        .unwrap();
    let ids: Vec<_> = applied.appended.iter().map(|(v, _)| *v).collect();
    assert_eq!(ids, vec![carry, vid(3)]);
    assert!(carry.is_structural());
    assert_eq!(storage.node_open_slices(node), &[carry]);
    assert_eq!(storage.get_current_node_version(node), Some(vid(3)));
    assert_eq!(storage.reconstruct_node_properties(carry).unwrap(), props);

    // Original version: tx-closed, valid interval untouched (#3504).
    let original = storage.get_node_version(vid(1)).unwrap();
    assert!(original.temporal.valid_time().is_current());
    assert!(!original.temporal.is_currently_recorded());

    // Restore round trip keeps the slice index and the head.
    storage.rebuild_version_chains();
    assert_eq!(storage.node_open_slices(node), &[carry]);
    assert_eq!(storage.get_current_node_version(node), Some(vid(3)));

    // Delete closes every slice.
    storage.close_all_node_slices(node, ts(300)).unwrap();
    assert!(storage.node_open_slices(node).is_empty());
    assert!(
        !storage
            .get_node_version(vid(3))
            .unwrap()
            .temporal
            .is_currently_recorded()
    );
}

#[test]
fn update_capacity_counts_logical_versions_and_is_checked_first() {
    let mut storage = HistoricalStorage::with_config_and_retention(
        crate::core::version::AnchorConfig::default(),
        super::super::RetentionPolicy::new(2, i64::MAX),
    );
    let node = NodeId::new(1).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER.intern("N").unwrap();
    storage
        .add_node_version(
            node,
            vid(1),
            ts(10),
            ts(100),
            label,
            PropertyMap::new(),
            false,
        )
        .unwrap();

    // Second logical version fits (its carry-forward is exempt).
    let plan = storage.plan_node_update(node, ts(20)).unwrap();
    storage
        .apply_node_update(
            node,
            &plan,
            ts(20),
            ts(200),
            vid(3),
            label,
            PropertyMap::new(),
            None,
            Some(VersionId::structural(2).unwrap()),
            None,
        )
        .unwrap();
    assert_eq!(storage.node_logical_version_count(node), 2);

    // A third logical version exceeds the cap of 2: rejected before any
    // mutation, so the head stays open.
    let plan = storage.plan_node_update(node, ts(30)).unwrap();
    let err = storage
        .apply_node_update(
            node,
            &plan,
            ts(30),
            ts(300),
            vid(5),
            label,
            PropertyMap::new(),
            None,
            Some(VersionId::structural(4).unwrap()),
            None,
        )
        .unwrap_err();
    assert!(err.to_string().contains("versions"), "{err}");
    assert!(
        storage
            .get_node_version(vid(3))
            .unwrap()
            .temporal
            .is_currently_recorded()
    );
    assert_eq!(storage.node_open_slices(node).len(), 1);
}

mod fact_version_walk {
    use super::super::fact_version;
    use crate::core::hlc::HybridTimestamp;
    use crate::core::id::VersionId;
    use crate::core::temporal::Timestamp;

    fn ts(micros: i64) -> Timestamp {
        HybridTimestamp::new(micros, 0).expect("valid timestamp")
    }

    fn plain(n: u64) -> VersionId {
        VersionId::new(n).expect("id")
    }

    fn structural(n: u64) -> VersionId {
        VersionId::structural(n).expect("structural id")
    }

    #[test]
    fn an_ordinary_version_maps_to_itself_without_a_lookup() {
        let looked_up = std::cell::Cell::new(false);
        let got = fact_version(plain(7), |_| {
            looked_up.set(true);
            None
        });
        assert_eq!(got, Some(plain(7)));
        assert!(!looked_up.get());
    }

    #[test]
    fn a_structural_version_skips_writes_with_another_valid_start() {
        // chain: 1 (start 10) <- 2 (start 20) <- S (start 10)
        let s = structural(3);
        let got = fact_version(s, |v| match v.as_u64() {
            1 => Some((ts(10), None)),
            2 => Some((ts(20), Some(plain(1)))),
            _ if v == s => Some((ts(10), Some(plain(2)))),
            _ => None,
        });
        assert_eq!(got, Some(plain(1)));
    }

    #[test]
    fn a_structural_version_without_its_write_resolves_to_nothing() {
        let s = structural(3);
        // The chain ends before a write with the same valid start.
        let ended = fact_version(s, |v| match v.as_u64() {
            2 => Some((ts(20), None)),
            _ if v == s => Some((ts(10), Some(plain(2)))),
            _ => None,
        });
        assert_eq!(ended, None);
        // A link points at a version that is no longer available.
        let missing = fact_version(s, |v| (v == s).then(|| (ts(10), Some(plain(2)))));
        assert_eq!(missing, None);
    }
}
