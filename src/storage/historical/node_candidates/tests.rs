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
    let mut candidates = NodeCandidates::within(from..NO_END, storage);
    let ids = std::iter::from_fn(|| candidates.next(storage, chunk))
        .map(|id| id.as_u64())
        .take(1_000)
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
                assert!(windows <= 3, "the scan does not end");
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
    let mut candidates = NodeCandidates::within(5..NO_END, &storage);
    let ids = |v: Vec<NodeId>| v.into_iter().map(|id| id.as_u64()).collect::<Vec<_>>();
    assert_eq!(ids(candidates.take(&storage, 3)), [5, 6, 7]);
    assert_eq!(ids(candidates.take(&storage, 2)), [8, 9]);
    assert_eq!(candidates.take(&storage, 1_000).len(), 90);
    assert!(candidates.take(&storage, 1).is_empty());
}

/// Probing is what makes a page cheap, so dense ids must not fall back to the
/// pass over all heads.
#[test]
fn dense_ids_are_probed_and_sparse_or_few_ids_are_not() {
    let raw = |found: Option<(Vec<NodeId>, bool)>| {
        found.map(|(ids, more)| (ids.iter().map(|id| id.as_u64()).collect::<Vec<_>>(), more))
    };
    let dense = storage(0..100, 10_000);
    let probe = |from, until, wanted| raw(dense.probe_versioned_nodes(from, until, wanted));
    assert_eq!(probe(7, NO_END, 3), Some((vec![7, 8, 9], true)));
    assert_eq!(probe(98, NO_END, 3), None);
    // Probing 100 ids costs as much as reading the 100 heads.
    assert_eq!(probe(0, NO_END, 25), None);
    assert!(probe(0, NO_END, 24).is_some());
    // The probes that reach the end of the range see all of it.
    assert_eq!(probe(7, 9, 25), Some((vec![7, 8], false)));
    assert_eq!(probe(98, 105, 3), Some((vec![98, 99], false)));
    assert_eq!(probe(7, 7, 3), Some((vec![], false)));

    let sparse = storage((0..100).map(|n| n * 1_000), 10_000);
    assert_eq!(raw(sparse.probe_versioned_nodes(0, NO_END, 3)), None);
}

#[test]
fn a_range_ends_before_its_end() {
    for step in [1, 1_000] {
        let ids: Vec<u64> = (0..100).map(|n| n * step).collect();
        let storage = storage(ids.iter().copied(), 15);
        for chunk in [1, 7, 64] {
            let mut seen = Vec::new();
            let mut from = Some(20 * step);
            while let Some(start) = from {
                let mut candidates = NodeCandidates::within(start..60 * step, &storage);
                let window = std::iter::from_fn(|| candidates.next(&storage, chunk));
                seen.extend(window.take(100).map(|id| id.as_u64()));
                from = candidates.resume_from(&storage);
                assert!(seen.len() <= 40, "past the end: {seen:?}");
            }
            assert_eq!(seen, ids[20..60], "step {step}, chunk {chunk}");
        }
    }
}

#[test]
fn the_ranges_of_a_split_cover_every_id_once_and_evenly() {
    let node = |id| NodeId::new(id).expect("node id");
    for (count, step) in [(0, 1), (1, 1), (3, 1), (100, 1), (101, 7)] {
        let ids: Vec<NodeId> = (0..count).rev().map(|n| node(5 + n * step)).collect();
        for parts in [0, 1, 2, 3, 8, 200] {
            let ranges = split_ids(ids.clone(), parts);
            let name = format!("{count} ids in {parts} parts: {ranges:?}");
            assert_eq!(ranges.len(), parts.clamp(1, ids.len().max(1)), "{name}");
            assert_eq!(ranges[0].start, 0, "{name}");
            assert_eq!(ranges[ranges.len() - 1].end, NO_END, "{name}");
            assert!(ranges.windows(2).all(|w| w[0].end == w[1].start), "{name}");
            let sizes = ranges
                .iter()
                .map(|range| ids.iter().filter(|id| range.contains(&id.as_u64())).count());
            let sizes: Vec<usize> = sizes.collect();
            assert_eq!(sizes.iter().sum::<usize>(), ids.len(), "{name}");
            let spread = sizes.iter().max().unwrap_or(&0) - sizes.iter().min().unwrap_or(&0);
            assert!(spread <= 1, "{name}: {sizes:?}");
        }
    }
}
