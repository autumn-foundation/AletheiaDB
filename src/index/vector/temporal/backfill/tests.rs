use super::*;
use crate::index::vector::temporal::{RetentionPolicy, SnapshotStrategy, TemporalVectorConfig};
use crate::index::vector::{DistanceMetric, HnswConfig};

fn index(max_snapshots: usize) -> TemporalVectorIndex {
    TemporalVectorIndex::new(TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TransactionInterval(1000),
        retention_policy: RetentionPolicy::KeepAll,
        max_snapshots,
        full_snapshot_interval: 2,
        hnsw_config: Some(HnswConfig::new(2, DistanceMetric::Cosine)),
    })
    .unwrap()
}

fn ts(t: i64) -> Timestamp {
    Timestamp::from(t)
}

fn id(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

fn change(t: i64, n: u64, v: Option<[f32; 2]>) -> VectorChange {
    VectorChange {
        at: ts(t),
        node: id(n),
        vector: v.map(|v| Arc::from(&v[..])),
    }
}

fn ids_at(index: &TemporalVectorIndex, t: i64) -> Vec<u64> {
    let mut ids: Vec<u64> = index
        .find_similar_as_of(&[1.0, 0.0], 100, ts(t))
        .unwrap()
        .into_iter()
        .map(|(n, _)| n.as_u64())
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn replays_changes_in_commit_order() {
    let index = index(100);
    // Unsorted input; the same `at` is one commit.
    let changes = vec![
        change(30, 1, None),
        change(10, 1, Some([1.0, 0.0])),
        change(20, 2, Some([1.0, 1.0])),
        change(20, 3, Some([1.0, 2.0])),
    ];
    let live = vec![(id(2), Arc::from(&[1.0f32, 1.0][..]))];
    let live = live
        .into_iter()
        .chain([(id(3), Arc::from(&[1.0f32, 2.0][..]))]);
    let report = index.backfill(changes, live).unwrap();

    assert_eq!(report.snapshots, 3);
    assert_eq!(report.changes, 4);
    assert!(
        ids_at(&index, 5).is_empty(),
        "no snapshot before the first commit"
    );
    assert_eq!(ids_at(&index, 10), vec![1]);
    assert_eq!(ids_at(&index, 25), vec![1, 2, 3]);
    assert_eq!(ids_at(&index, 30), vec![2, 3]);
    assert_eq!(index.current_index().len(), 2);
}

#[test]
fn keeps_only_newest_max_snapshots() {
    let index = index(2);
    let changes = (1..=5)
        .map(|t| change(t * 10, t as u64, Some([1.0, 0.0])))
        .collect();
    let report = index.backfill(changes, std::iter::empty()).unwrap();
    assert_eq!(report.snapshots, 2);
    assert_eq!(index.snapshot_count(), 2);
    // The first kept snapshot still holds the older changes.
    assert_eq!(ids_at(&index, 40), vec![1, 2, 3, 4]);
    assert!(ids_at(&index, 30).is_empty());
}

#[test]
fn skips_unusable_vectors() {
    let index = index(10);
    let changes = vec![
        VectorChange {
            at: ts(10),
            node: id(1),
            vector: Some(Arc::from(&[1.0f32, 0.0, 0.0][..])),
        },
        change(10, 2, Some([f32::NAN, 0.0])),
        change(10, 3, Some([1.0, 0.0])),
    ];
    let live = vec![(id(4), Arc::from(&[f32::INFINITY, 0.0][..]))];
    let report = index.backfill(changes, live).unwrap();
    assert_eq!(report.skipped, 3);
    assert_eq!(ids_at(&index, 10), vec![3]);
    assert_eq!(index.current_index().len(), 0);
}

#[test]
fn live_state_differences_go_into_next_snapshot() {
    let index = index(10);
    let changes = vec![change(10, 1, Some([1.0, 0.0]))];
    // Current storage also holds node 2, which history did not show.
    let live = vec![
        (id(1), Arc::from(&[1.0f32, 0.0][..])),
        (id(2), Arc::from(&[1.0f32, 1.0][..])),
    ];
    index.backfill(changes, live).unwrap();
    assert_eq!(ids_at(&index, 10), vec![1]);
    index.on_transaction_at(ts(20)).unwrap();
    index.create_manual_snapshot().unwrap();
    assert_eq!(ids_at(&index, i64::MAX / 2), vec![1, 2]);
}

#[test]
fn refuses_an_index_that_is_not_new() {
    let index = index(10);
    index.add(id(1), &[1.0, 0.0], ts(1)).unwrap();
    let err = index.backfill(Vec::new(), std::iter::empty()).unwrap_err();
    assert!(err.to_string().contains("new temporal vector index"));
}

#[test]
fn all_finite_finds_each_bad_value() {
    assert!(all_finite(&[0.0, -1.5, f32::MAX, f32::MIN_POSITIVE]));
    assert!(all_finite(&[]));
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut v = vec![1.0f32; 37];
        v[29] = bad;
        assert!(!all_finite(&v));
    }
}

#[test]
fn a_changed_live_vector_replaces_the_replayed_one() {
    let index = index(10);
    let changes = vec![change(10, 1, Some([1.0, 0.0]))];
    // Same values, another `Arc`: no change. Other values: a change.
    let live = vec![
        (id(1), Arc::from(&[1.0f32, 0.0][..])),
        (id(2), Arc::from(&[0.0f32, 1.0][..])),
    ];
    index.backfill(changes, live).unwrap();
    assert_eq!(index.memory_stats().changes_accumulated_size, 1);
}

#[test]
fn empty_history_gives_no_snapshots() {
    let index = index(10);
    let report = index.backfill(Vec::new(), std::iter::empty()).unwrap();
    assert_eq!(report, BackfillReport::default());
    assert_eq!(index.snapshot_count(), 0);
}
