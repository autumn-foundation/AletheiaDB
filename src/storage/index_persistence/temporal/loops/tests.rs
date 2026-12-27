use std::collections::HashMap;

use proptest::prelude::*;

use super::*;
use crate::storage::index_persistence::formats::PersistedPropertyValue;

/// The properties with the one value `value`.
fn holds(value: i64) -> PersistedPropertyMap {
    PersistedPropertyMap {
        entries: vec![(1, PersistedPropertyValue::Int(value))],
    }
}

/// Version `id` of node `node`, written at `at`. It is a delta when it has
/// a version before it.
fn version(id: u64, node: u64, at: i64, prev: Option<u64>, next: Option<u64>) -> NodeVersionEntry {
    NodeVersionEntry {
        version_id: id,
        node_id: node,
        label_idx: 0,
        valid_from: at,
        valid_to: None,
        valid_from_logical: 0,
        valid_to_logical: None,
        tx_time: at,
        tx_time_logical: 0,
        version_type: if prev.is_some() {
            PersistedVersionType::Delta {
                base_anchor_tx: 0,
                base_anchor_tx_logical: 0,
                removed_keys: Vec::new(),
            }
        } else {
            PersistedVersionType::Anchor
        },
        properties: holds(at),
        vector_snapshot_id: None,
        provenance: None,
        tx_end: None,
        tx_end_logical: None,
        prev_version: prev,
        next_version: next,
    }
}

/// The links of `versions`: id, before and after.
fn chain(versions: &[NodeVersionEntry]) -> Vec<(u64, Option<u64>, Option<u64>)> {
    versions
        .iter()
        .map(|v| (v.version_id, v.prev_version, v.next_version))
        .collect()
}

/// True when a walk back from each version ends.
fn ends(versions: &[NodeVersionEntry]) -> bool {
    let prev: HashMap<u64, Option<u64>> = versions
        .iter()
        .map(|v| (v.version_id, v.prev_version))
        .collect();
    versions.iter().all(|v| {
        let mut at = Some(v.version_id);
        for _ in 0..=versions.len() {
            match at {
                Some(id) => at = prev.get(&id).copied().flatten(),
                None => return true,
            }
        }
        at.is_none()
    })
}

#[test]
fn a_version_that_names_itself_goes_back_behind_the_one_that_names_it() {
    let mut versions = [
        version(1, 7, 10, None, Some(2)),
        version(2, 7, 20, Some(2), Some(2)),
    ];
    let found = mend_versions(&mut versions, |node| (node == 7).then(|| (2, holds(99))));
    assert_eq!(found, 1);
    assert_eq!(chain(&versions), [(1, None, Some(2)), (2, Some(1), None)]);
    // The live version holds all that the graph holds.
    assert!(!versions[1].is_delta());
    assert_eq!(versions[1].properties, holds(99));
}

#[test]
fn a_past_version_keeps_its_change_when_its_place_is_known() {
    let mut versions = [
        version(1, 7, 10, None, Some(2)),
        version(2, 7, 20, Some(2), Some(3)),
        version(3, 7, 30, Some(2), None),
    ];
    assert_eq!(mend_versions(&mut versions, |_| Some((3, holds(99)))), 1);
    assert_eq!(
        chain(&versions),
        [
            (1, None, Some(2)),
            (2, Some(1), Some(3)),
            (3, Some(2), None)
        ]
    );
    assert!(versions[1].is_delta());
    assert_eq!(versions[1].properties, holds(20));
    assert_eq!(versions[2].properties, holds(99));
}

#[test]
fn a_loop_that_nothing_names_starts_its_chain() {
    // Version 2 took the id of the first version, so nothing is before it.
    let mut versions = [
        version(3, 7, 30, Some(2), Some(2)),
        version(2, 7, 20, Some(3), Some(3)),
        version(4, 7, 40, Some(3), None),
    ];
    assert_eq!(mend_versions(&mut versions, |_| None), 1);
    assert_eq!(
        chain(&versions),
        [(3, Some(2), None), (2, None, Some(3)), (4, Some(3), None)]
    );
    assert!(!versions[1].is_delta(), "a chain starts with a full copy");
    assert!(versions[0].is_delta());
}

#[test]
fn a_version_of_another_node_never_joins_the_chain() {
    let mut versions = [
        version(1, 8, 10, None, Some(2)),
        version(2, 7, 20, Some(2), None),
    ];
    assert_eq!(mend_versions(&mut versions, |_| None), 1);
    assert_eq!(versions[1].prev_version, None);
    assert!(!versions[1].is_delta());
}

proptest! {
    #[test]
    fn a_mended_history_has_no_loop_and_a_sound_one_stays(
        wild in proptest::collection::vec(
            (proptest::option::of(0_u64..12), proptest::option::of(0_u64..12), 0_i64..4, 0_u64..3),
            1..12,
        ),
    ) {
        let mut versions: Vec<NodeVersionEntry> = wild
            .iter()
            .enumerate()
            .map(|(id, &(prev, next, at, node))| version(id as u64, node, at, prev, next))
            .collect();
        let sound = ends(&versions);
        let before = chain(&versions);
        let found = mend_versions(&mut versions, |_| None);
        prop_assert!(ends(&versions));
        prop_assert_eq!(found == 0, sound);
        if sound {
            prop_assert_eq!(chain(&versions), before);
        }
        prop_assert_eq!(mend_versions(&mut versions, |_| None), 0, "one mend is enough");
    }
}
