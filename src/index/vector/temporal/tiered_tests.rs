//! Tests for the snapshot tiers: lazy search indexes, the disk tier, and the
//! memory bound.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use proptest::prelude::*;

use super::search::SCANS_PER_BUILD;
use super::*;
use crate::index::vector::HnswConfig;

const DIMS: usize = 4;

fn config(max_snapshots: usize, full_interval: usize) -> TemporalVectorConfig {
    TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
        retention_policy: RetentionPolicy::KeepAll,
        max_snapshots,
        full_snapshot_interval: full_interval,
        hnsw_config: Some(HnswConfig::new(DIMS, DistanceMetric::Cosine)),
    }
}

fn tiers(window: usize) -> SnapshotTierConfig {
    SnapshotTierConfig::default().with_recent_window(window)
}

fn index(max_snapshots: usize, tiers: SnapshotTierConfig) -> TemporalVectorIndex {
    TemporalVectorIndex::with_tiers_at(config(max_snapshots, 4), tiers, ts(0)).unwrap()
}

fn ts(t: i64) -> Timestamp {
    Timestamp::from(t)
}

fn id(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

fn vector(seed: u64) -> [f32; DIMS] {
    let s = seed as f32;
    [1.0 + s, (s * 0.37).sin(), (s * 0.11).cos(), 0.5]
}

/// One commit that writes `node` and takes a snapshot at `t`.
fn commit(index: &TemporalVectorIndex, t: i64, node: u64, seed: u64) {
    index.add(id(node), &vector(seed), ts(t)).unwrap();
    index.on_transaction_at(ts(t)).unwrap();
}

fn hits(index: &TemporalVectorIndex, t: i64) -> Vec<(NodeId, f32)> {
    index
        .find_similar_as_of(&[1.0, 0.0, 0.0, 0.0], 100, ts(t))
        .unwrap()
}

fn ids(hits: &[(NodeId, f32)]) -> Vec<u64> {
    let mut ids: Vec<u64> = hits.iter().map(|(n, _)| n.as_u64()).collect();
    ids.sort_unstable();
    ids
}

#[test]
fn commit_builds_no_hnsw() {
    let index = index(1000, tiers(8).with_exact_search_limit(0));
    for t in 1..=50 {
        commit(&index, t * 10, t as u64 % 7 + 1, t as u64);
    }
    assert_eq!(index.snapshot_count(), 50);
    assert_eq!(index.tier_stats().hnsw_builds, 0);
}

#[test]
fn first_as_of_search_builds_an_hnsw_and_the_cache_keeps_it() {
    let index = index(1000, tiers(8).with_exact_search_limit(0));
    for t in 1..=20 {
        commit(&index, t * 10, t as u64, t as u64);
    }
    let first = hits(&index, 155);
    assert_eq!(ids(&first), (1..=15).collect::<Vec<_>>());
    let builds = index.tier_stats().hnsw_builds;
    assert!(builds >= 1, "the first search builds an index");
    assert_eq!(hits(&index, 155), first);
    assert_eq!(
        index.tier_stats().hnsw_builds,
        builds,
        "a hit uses the cache"
    );
}

#[test]
fn small_snapshot_uses_exact_scan_without_hnsw() {
    let index = index(1000, tiers(8));
    for t in 1..=20 {
        commit(&index, t * 10, t as u64, t as u64);
    }
    assert_eq!(ids(&hits(&index, 55)), vec![1, 2, 3, 4, 5]);
    assert_eq!(index.tier_stats().hnsw_builds, 0);
}

#[test]
fn backfill_builds_no_hnsw() {
    let index = index(1000, tiers(16).with_exact_search_limit(0));
    let changes = (1..=1200)
        .map(|t| VectorChange {
            at: ts(t * 10),
            node: id(t as u64 % 300 + 1),
            vector: Some(Arc::from(&vector(t as u64)[..])),
        })
        .collect();
    let report = index.backfill(changes, std::iter::empty()).unwrap();
    assert_eq!(report.snapshots, 1000);
    assert_eq!(index.snapshot_count(), 1000);
    assert_eq!(index.tier_stats().hnsw_builds, 0);
    assert!(!hits(&index, 12_000).is_empty());
    assert!(index.tier_stats().hnsw_builds >= 1);
}

#[test]
fn backfill_defers_the_spill_to_the_backlog_job() {
    let index = index(1000, tiers(8));
    let changes = (1..=100)
        .map(|t| VectorChange {
            at: ts(t * 10),
            node: id(t as u64 % 30 + 1),
            vector: Some(Arc::from(&vector(t as u64)[..])),
        })
        .collect();
    index.backfill(changes, std::iter::empty()).unwrap();
    let before: Vec<_> = (1..=100).map(|t| hits(&index, t * 10)).collect();
    assert_eq!(
        index.tier_stats().disk_snapshots,
        0,
        "the open writes no file"
    );
    assert_eq!(index.tier_stats().recent_snapshots, 100);

    index.spill_backlog();
    let stats = index.tier_stats();
    assert_eq!(stats.recent_snapshots, 8);
    assert_eq!(stats.disk_snapshots, 92);
    let after: Vec<_> = (1..=100).map(|t| hits(&index, t * 10)).collect();
    assert_eq!(before, after);
}

#[test]
fn a_commit_drains_a_backlog_a_few_records_at_a_time() {
    let index = index(1000, tiers(4));
    let changes = (1..=40)
        .map(|t| VectorChange {
            at: ts(t * 10),
            node: id(t as u64),
            vector: Some(Arc::from(&vector(t as u64)[..])),
        })
        .collect();
    index.backfill(changes, std::iter::empty()).unwrap();
    commit(&index, 1000, 1, 99);
    let stats = index.tier_stats();
    assert!(stats.disk_snapshots > 0 && stats.disk_snapshots < 37);
    for t in 0..40 {
        commit(&index, 2000 + t, 2, t as u64);
    }
    assert_eq!(index.tier_stats().recent_snapshots, 4);
}

#[test]
fn old_snapshots_move_to_disk() {
    let index = index(1000, tiers(8));
    for t in 1..=40 {
        commit(&index, t * 10, t as u64 % 5 + 1, t as u64);
    }
    let stats = index.tier_stats();
    assert_eq!(stats.recent_snapshots, 8);
    assert_eq!(stats.disk_snapshots, 32);
    assert!(stats.disk_bytes > 0);
    assert_eq!(stats.spill_errors, 0);
}

#[test]
fn as_of_search_on_disk_gives_the_same_hits_as_before_the_move() {
    for exact_limit in [0, usize::MAX] {
        let index = index(1000, tiers(4).with_exact_search_limit(exact_limit));
        for t in 1..=4 {
            commit(&index, t * 10, t as u64, t as u64);
        }
        let before: Vec<_> = (1..=4).map(|t| hits(&index, t * 10)).collect();
        assert_eq!(index.tier_stats().disk_snapshots, 0);
        for t in 5..=30 {
            commit(&index, t * 10, t as u64 % 6 + 1, t as u64 + 100);
        }
        assert!(index.tier_stats().disk_snapshots >= 4);
        let after: Vec<_> = (1..=4).map(|t| hits(&index, t * 10)).collect();
        assert_eq!(before, after, "exact_limit={exact_limit}");
    }
}

#[test]
fn recent_tier_and_cache_are_bounded() {
    let index = index(1000, tiers(4).with_cache_capacity(2));
    for t in 1..=200 {
        commit(&index, t * 10, t as u64 % 9 + 1, t as u64);
    }
    for t in (10..=2000).step_by(70) {
        hits(&index, t);
    }
    let stats = index.tier_stats();
    assert_eq!(stats.recent_snapshots, 4);
    assert_eq!(stats.disk_snapshots, 196);
    assert!(stats.cache_entries <= 2);
    assert!(stats.recent_change_entries <= 4 * 2);
}

#[test]
fn dropped_snapshot_frees_superseded_vector() {
    // Memory only: the rebase on drop must release the old vector.
    let index = index(2, SnapshotTierConfig::memory_only());
    commit(&index, 10, 1, 1);
    let old = Arc::downgrade(index.current_state.read().vectors.get(&id(1)).unwrap());
    commit(&index, 20, 1, 2);
    assert!(old.upgrade().is_some(), "snapshot at 10 still holds it");
    commit(&index, 30, 1, 3);
    assert_eq!(index.snapshot_count(), 2);
    assert!(old.upgrade().is_none(), "dropped snapshot frees the vector");
}

#[test]
fn spilled_snapshot_frees_its_vectors() {
    let index = index(1000, tiers(1));
    commit(&index, 10, 1, 1);
    let old = Arc::downgrade(index.current_state.read().vectors.get(&id(1)).unwrap());
    commit(&index, 20, 1, 2);
    commit(&index, 30, 1, 3);
    assert!(old.upgrade().is_none(), "spilled vector leaves memory");
    assert_eq!(ids(&hits(&index, 10)), vec![1]);
}

#[test]
fn spill_failure_keeps_snapshots_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let not_a_dir = dir.path().join("file");
    std::fs::write(&not_a_dir, b"x").unwrap();
    let index = index(1000, tiers(2).with_spill_dir(not_a_dir));
    for t in 1..=10 {
        commit(&index, t * 10, t as u64, t as u64);
    }
    let stats = index.tier_stats();
    assert!(stats.spill_errors >= 1);
    assert_eq!(stats.disk_snapshots, 0);
    assert_eq!(stats.recent_snapshots, 10);
    assert_eq!(ids(&hits(&index, 35)), vec![1, 2, 3]);
}

#[test]
fn spill_works_again_after_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let spill = dir.path().join("spill");
    std::fs::write(&spill, b"x").unwrap();
    let index = index(1000, tiers(2).with_spill_dir(spill.clone()));
    for t in 1..=4 {
        commit(&index, t * 10, t as u64, t as u64);
    }
    assert!(index.tier_stats().spill_errors >= 1);
    std::fs::remove_file(&spill).unwrap();
    for t in 5..=20 {
        commit(&index, t * 10, t as u64, t as u64);
    }
    let stats = index.tier_stats();
    assert_eq!(stats.recent_snapshots, 2, "the window holds again");
    assert_eq!(stats.disk_snapshots, 18);
    assert_eq!(ids(&hits(&index, 35)), vec![1, 2, 3]);
}

#[test]
fn a_limit_one_above_the_window_writes_only_changes() {
    let index = index(5, tiers(4));
    for n in 1..=50 {
        index.add(id(n), &vector(n), ts(1)).unwrap();
    }
    for t in 1..=100 {
        commit(&index, t * 10, t as u64 % 50 + 1, t as u64 + 7);
    }
    let stats = index.tier_stats();
    assert_eq!(stats.disk_snapshots + stats.recent_snapshots, 5);
    // The file grows by one change at each commit. A full rewrite at each
    // commit would start the file again at about 850 bytes.
    assert!(
        (2_000..20_000).contains(&stats.disk_bytes),
        "{} bytes",
        stats.disk_bytes
    );
    assert_eq!(ids(&hits(&index, 970)).len(), 50);
}

#[test]
fn snapshot_at_an_older_time_is_skipped() {
    let index = index(1000, tiers(8));
    commit(&index, 20, 1, 1);
    index.add(id(2), &vector(2), ts(30)).unwrap();
    index.on_transaction_at(ts(10)).unwrap();
    assert_eq!(index.snapshot_count(), 1);
    commit(&index, 40, 3, 3);
    assert_eq!(ids(&hits(&index, 40)), vec![1, 2, 3]);
    assert_eq!(ids(&hits(&index, 25)), vec![1]);
}

#[test]
fn prune_keep_n_drops_from_the_disk_tier() {
    let mut cfg = config(1000, 4);
    cfg.retention_policy = RetentionPolicy::KeepN(5);
    let index = TemporalVectorIndex::with_tiers_at(cfg, tiers(2), ts(0)).unwrap();
    for t in 1..=20 {
        commit(&index, t * 10, t as u64, t as u64);
    }
    assert_eq!(index.prune_snapshots().unwrap(), 15);
    assert_eq!(index.snapshot_count(), 5);
    assert!(hits(&index, 155).is_empty());
    assert_eq!(ids(&hits(&index, 160)).len(), 16);
}

#[test]
fn range_queries_match_across_tiers() {
    let memory = index(1000, SnapshotTierConfig::memory_only());
    let tiered = index(1000, tiers(3));
    for index in [&memory, &tiered] {
        for t in 1..=30 {
            commit(index, t * 10, t as u64 % 4 + 1, t as u64);
        }
    }
    let range = TimeRange::new(ts(15), ts(275)).unwrap();
    let q = [1.0, 0.0, 0.0, 0.0];
    assert_eq!(
        memory.find_similar_in_range(&q, 3, range).unwrap(),
        tiered.find_similar_in_range(&q, 3, range).unwrap()
    );
    assert_eq!(
        memory.semantic_evolution(id(2), range).unwrap(),
        tiered.semantic_evolution(id(2), range).unwrap()
    );
    let drift = |index: &TemporalVectorIndex| {
        let mut d = index
            .find_semantic_drift(0.0, range, DriftMetric::Cosine)
            .unwrap();
        d.sort_by_key(|(n, _)| *n);
        d
    };
    assert_eq!(drift(&memory), drift(&tiered));
    assert!(!drift(&tiered).is_empty());
}

#[derive(Debug, Clone)]
enum Op {
    Add(u64, u64),
    Remove(u64),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (1u64..12, 0u64..1000).prop_map(|(n, s)| Op::Add(n, s)),
        1 => (1u64..12).prop_map(Op::Remove),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Every retained snapshot gives the state of the model at its time,
    /// whatever the window, the limit, and the search path.
    #[test]
    fn tiers_match_a_model(
        commits in prop::collection::vec(prop::collection::vec(op(), 1..4), 1..60),
        window in 1usize..6,
        max_snapshots in 1usize..40,
        full_interval in 1usize..6,
        exact in any::<bool>(),
    ) {
        let tiers = tiers(window).with_exact_search_limit(if exact { usize::MAX } else { 0 });
        let index =
            TemporalVectorIndex::with_tiers_at(config(max_snapshots, full_interval), tiers, ts(0))
                .unwrap();
        let mut model: HashMap<u64, [f32; DIMS]> = HashMap::new();
        let mut states: BTreeMap<i64, Vec<u64>> = BTreeMap::new();
        for (i, ops) in commits.iter().enumerate() {
            let t = (i as i64 + 1) * 10;
            for op in ops {
                match *op {
                    Op::Add(n, s) => {
                        index.add(id(n), &vector(s), ts(t)).unwrap();
                        model.insert(n, vector(s));
                    }
                    Op::Remove(n) => {
                        index.remove(id(n), ts(t)).unwrap();
                        model.remove(&n);
                    }
                }
            }
            index.on_transaction_at(ts(t)).unwrap();
            let mut live: Vec<u64> = model.keys().copied().collect();
            live.sort_unstable();
            states.insert(t, live);
        }
        let retained: Vec<(i64, Vec<u64>)> =
            states.into_iter().rev().take(max_snapshots).collect();
        prop_assert_eq!(index.snapshot_count(), retained.len());
        for (t, expected) in &retained {
            prop_assert_eq!(&ids(&hits(&index, *t)), expected, "t={}", t);
        }
        let oldest = retained.last().map_or(0, |(t, _)| *t);
        prop_assert!(hits(&index, oldest - 1).is_empty());
        prop_assert!(index.tier_stats().recent_snapshots <= window);
    }
}

/// What the vectors of a node in a time range look like, as `(time, bits)`.
type Evolution = Vec<(i64, Vec<u32>)>;

fn evolution(index: &TemporalVectorIndex, node: u64, from: i64, to: i64) -> Evolution {
    index
        .semantic_evolution(id(node), TimeRange::new(ts(from), ts(to)).unwrap())
        .unwrap()
        .into_iter()
        .map(|(t, v)| (t.wallclock(), v.iter().map(|x| x.to_bits()).collect()))
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// The evolution of every node, in every kind of range, is what a full
    /// copy of the state at each snapshot gives: whichever tier holds the
    /// snapshots, across a retention drop, a compaction and a removal.
    #[test]
    fn evolution_matches_a_model(
        commits in prop::collection::vec(prop::collection::vec(op(), 1..4), 1..60),
        window in 1usize..8,
        max_snapshots in 1usize..50,
        compact_after in prop::option::of(1usize..60),
        spans in prop::collection::vec((0i64..620, 0i64..620), 1..6),
    ) {
        let index =
            TemporalVectorIndex::with_tiers_at(config(max_snapshots, 4), tiers(window), ts(0))
                .unwrap();
        let mut model: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
        let mut states: Vec<(i64, BTreeMap<u64, Vec<u32>>)> = Vec::new();
        for (i, ops) in commits.iter().enumerate() {
            let t = (i as i64 + 1) * 10;
            for op in ops {
                match *op {
                    Op::Add(n, s) => {
                        index.add(id(n), &vector(s), ts(t)).unwrap();
                        model.insert(n, vector(s).iter().map(|x| x.to_bits()).collect());
                    }
                    Op::Remove(n) => {
                        index.remove(id(n), ts(t)).unwrap();
                        model.remove(&n);
                    }
                }
            }
            index.on_transaction_at(ts(t)).unwrap();
            states.push((t, model.clone()));
            if compact_after == Some(i) {
                index.timeline.write().compact_now().unwrap();
            }
        }
        let retained = &states[states.len().saturating_sub(max_snapshots)..];
        let all = std::iter::once((0, i64::MAX - 1));
        for (a, b) in all.chain(spans) {
            let (from, to) = (a.min(b), a.max(b) + 1);
            // Node 12 is never written.
            for node in 1..=12 {
                let expected: Evolution = retained
                    .iter()
                    .filter(|(t, _)| (from..=to).contains(t))
                    .filter_map(|(t, state)| Some((*t, state.get(&node)?.clone())))
                    .collect();
                prop_assert_eq!(
                    evolution(&index, node, from, to), expected, "node {} {}..={}", node, from, to
                );
            }
        }
    }
}

/// As-of hits as `(node, score)`, with the scores cut to four digits: an HNSW
/// and a scan add the same products in a different order.
fn rounded(hits: &[(NodeId, f32)]) -> Vec<(u64, i32)> {
    let mut rows: Vec<(u64, i32)> = hits
        .iter()
        .map(|(n, s)| (n.as_u64(), (s * 1e4).round() as i32))
        .collect();
    rows.sort_unstable();
    rows
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// The search path never changes the answer: an index that scans, one that
    /// builds HNSWs, and one with snapshots on both sides of
    /// `exact_search_limit` give the same hits, whatever ran before.
    #[test]
    fn a_large_snapshot_answers_like_a_scan(
        commits in prop::collection::vec(prop::collection::vec(op(), 1..4), 1..30),
        window in 1usize..6,
        max_snapshots in 1usize..40,
        full_interval in 1usize..6,
        limit in 1usize..8,
        searches in prop::collection::vec((0i64..31, 1usize..200), 1..12),
    ) {
        let build = |limit| {
            let index = TemporalVectorIndex::with_tiers_at(
                config(max_snapshots, full_interval),
                tiers(window).with_exact_search_limit(limit),
                ts(0),
            )
            .unwrap();
            for (i, ops) in commits.iter().enumerate() {
                let t = (i as i64 + 1) * 10;
                for op in ops {
                    match *op {
                        Op::Add(n, s) => index.add(id(n), &vector(s), ts(t)).unwrap(),
                        Op::Remove(n) => index.remove(id(n), ts(t)).unwrap(),
                    }
                }
                index.on_transaction_at(ts(t)).unwrap();
            }
            index
        };
        let (scan, mixed) = (build(usize::MAX), build(limit));
        let close = |a: &[(u64, i32)], b: &[(u64, i32)]| {
            a.len() == b.len()
                && a.iter().zip(b).all(|(a, b)| a.0 == b.0 && (a.1 - b.1).abs() <= 1)
        };
        for (i, (step, repeat)) in searches.iter().enumerate() {
            let t = step * 10 + 5;
            let want = rounded(&hits(&scan, t));
            // Repeats reach a snapshot index; the next moment starts again.
            for _ in 0..*repeat {
                let got = rounded(&hits(&mixed, t));
                prop_assert!(close(&got, &want), "t={}: {:?} != {:?}", t, got, want);
            }
            if i % 3 == 0 {
                let range = TimeRange::new(ts(t - 5), ts(t + 45)).unwrap();
                let q = [1.0, 0.0, 0.0, 0.0];
                let want = scan.find_similar_in_range(&q, 100, range).unwrap();
                let got = mixed.find_similar_in_range(&q, 100, range).unwrap();
                prop_assert_eq!(got.len(), want.len());
                for ((got_t, got), (want_t, want)) in got.iter().zip(&want) {
                    prop_assert_eq!(got_t, want_t);
                    prop_assert!(close(&rounded(got), &rounded(want)), "range at {}", want_t);
                }
            }
        }
    }
}

/// Snapshots 1 to `n`, one new node each, all over an exact limit of 1 from
/// the second one on.
fn large(n: i64, max_snapshots: usize) -> TemporalVectorIndex {
    let index = index(max_snapshots, tiers(8).with_exact_search_limit(1));
    for t in 1..=n {
        commit(&index, t * 10, t as u64, t as u64);
    }
    index
}

#[test]
fn a_large_snapshot_is_scanned_until_its_searches_pay_for_an_hnsw() {
    let index = large(20, 1000);
    let first = hits(&index, 155);
    for _ in 1..SCANS_PER_BUILD {
        assert_eq!(hits(&index, 155), first);
    }
    assert_eq!(index.tier_stats().hnsw_builds, 0);

    // The next one builds: the anchor and the changes since it.
    assert_eq!(rounded(&hits(&index, 155)), rounded(&first));
    assert_eq!(index.tier_stats().hnsw_builds, 2);
    for _ in 0..3 * SCANS_PER_BUILD {
        assert_eq!(rounded(&hits(&index, 155)), rounded(&first));
    }
    assert_eq!(index.tier_stats().hnsw_builds, 2, "the cache keeps it");
}

#[test]
fn searches_of_one_group_count_together() {
    // Ids 12 to 15 are one group: snapshots at 130, 140, 150 and 160.
    let index = large(20, 1000);
    for i in 0..i64::from(SCANS_PER_BUILD) {
        hits(&index, 130 + 10 * (i % 4));
    }
    assert_eq!(index.tier_stats().hnsw_builds, 0);
    hits(&index, 170);
    assert_eq!(index.tier_stats().hnsw_builds, 0, "another group");
    hits(&index, 130);
    assert_eq!(
        index.tier_stats().hnsw_builds,
        1,
        "the anchor has no changes"
    );
}

#[test]
fn searches_at_many_moments_build_no_hnsw() {
    let index = large(100, 1000);
    for t in 1..=100 {
        assert_eq!(ids(&hits(&index, t * 10)).len(), t as usize);
    }
    assert_eq!(index.tier_stats().hnsw_builds, 0);
}

#[test]
fn a_range_search_scans_large_snapshots_and_counts_them() {
    let index = large(20, 1000);
    let q = [1.0, 0.0, 0.0, 0.0];
    let group = TimeRange::new(ts(130), ts(160)).unwrap();
    let first = index.find_similar_in_range(&q, 100, group).unwrap();
    assert_eq!(first.len(), 4);
    for _ in 1..SCANS_PER_BUILD / 4 {
        assert_eq!(index.find_similar_in_range(&q, 100, group).unwrap(), first);
    }
    let stats = index.tier_stats();
    assert_eq!(stats.hnsw_builds, 0);
    // It scans the state that it holds, and loads no snapshot a second time.
    assert_eq!(stats.cache_entries, 0);
    let indexed = index.find_similar_in_range(&q, 100, group).unwrap();
    assert!(index.tier_stats().hnsw_builds >= 1);
    for ((t, hits), (first_t, first_hits)) in indexed.iter().zip(&first) {
        assert_eq!(t, first_t);
        assert_eq!(rounded(hits), rounded(first_hits));
    }
}

#[test]
fn a_quantized_index_builds_at_the_first_search() {
    let mut cfg = config(1000, 4);
    let mut hnsw = HnswConfig::new(DIMS, DistanceMetric::Cosine);
    hnsw.quantization = crate::index::vector::Quantization::F16;
    cfg.hnsw_config = Some(hnsw);
    let index = TemporalVectorIndex::with_tiers_at(cfg, tiers(8).with_exact_search_limit(1), ts(0))
        .unwrap();
    for t in 1..=4 {
        commit(&index, t * 10, t as u64, t as u64);
    }
    assert_eq!(ids(&hits(&index, 40)), vec![1, 2, 3, 4]);
    assert!(index.tier_stats().hnsw_builds >= 1);
}
