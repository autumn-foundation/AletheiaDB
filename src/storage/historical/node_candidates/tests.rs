use super::*;
use crate::core::property::PropertyMap;
use crate::core::temporal::Timestamp;
use crate::core::{GLOBAL_INTERNER, VersionId};

/// Storage with one version for each of `ids`, and the given candidate cap.
fn storage(ids: impl IntoIterator<Item = u64>, cap: usize) -> HistoricalStorage {
    let mut storage = HistoricalStorage::new();
    storage.max_schema_as_of_entities = cap;
    let label = GLOBAL_INTERNER.intern("P").expect("label");
    for (version, id) in ids.into_iter().enumerate() {
        storage
            .add_node_version(
                NodeId::new(id).expect("node id"),
                VersionId::new(version as u64).expect("version id"),
                Timestamp::from(1),
                Timestamp::from(1),
                label,
                PropertyMap::default(),
                false,
            )
            .expect("version");
    }
    storage
}

fn drain(storage: &HistoricalStorage, from: u64, chunk: usize) -> (Vec<u64>, Option<u64>) {
    let mut candidates = NodeCandidates::starting_at(from, storage);
    let ids = std::iter::from_fn(|| candidates.next(storage, chunk))
        .map(|id| id.as_u64())
        .collect();
    (ids, candidates.resume_from(storage))
}

#[test]
fn dense_ids_come_in_order_from_the_start_id() {
    let storage = storage(0..500, 10_000);
    for chunk in [1, 7, 64, 5_000] {
        assert_eq!(drain(&storage, 0, chunk), ((0..500).collect(), None));
        assert_eq!(drain(&storage, 490, chunk), ((490..500).collect(), None));
        assert_eq!(drain(&storage, 500, chunk), (vec![], None));
    }
}

#[test]
fn sparse_ids_are_all_found() {
    let ids: Vec<u64> = (0..200).map(|n| n * 1_000).collect();
    let storage = storage(ids.iter().rev().copied(), 10_000);
    for chunk in [1, 7, 64] {
        assert_eq!(drain(&storage, 0, chunk), (ids.clone(), None));
        assert_eq!(drain(&storage, 1, chunk), (ids[1..].to_vec(), None));
    }
}

#[test]
fn the_cap_ends_the_ids_and_names_where_to_resume() {
    for step in [1, 1_000] {
        let ids: Vec<u64> = (0..100).map(|n| n * step).collect();
        let storage = storage(ids.iter().copied(), 40);
        for chunk in [1, 7, 64] {
            let mut seen = Vec::new();
            let mut from = Some(0);
            let mut windows = 0;
            while let Some(start) = from {
                let (window, next) = drain(&storage, start, chunk);
                assert!(window.len() <= 40);
                seen.extend(window);
                from = next;
                windows += 1;
            }
            assert_eq!(seen, ids);
            assert_eq!(windows, 3);
        }
    }
}

#[test]
fn a_cap_that_the_ids_just_fit_leaves_nothing_to_resume() {
    let storage = storage(0..40, 40);
    assert_eq!(drain(&storage, 0, 8), ((0..40).collect(), None));
}

#[test]
fn take_returns_at_most_the_asked_number() {
    let storage = storage(0..100, 10_000);
    let mut candidates = NodeCandidates::starting_at(5, &storage);
    let ids = |v: Vec<NodeId>| v.into_iter().map(|id| id.as_u64()).collect::<Vec<_>>();
    assert_eq!(ids(candidates.take(&storage, 3)), [5, 6, 7]);
    assert_eq!(ids(candidates.take(&storage, 2)), [8, 9]);
    assert_eq!(candidates.take(&storage, 1_000).len(), 90);
    assert!(candidates.take(&storage, 1).is_empty());
}
