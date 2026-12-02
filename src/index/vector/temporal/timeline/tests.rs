use super::*;

fn id(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

fn meta(t: i64, id: usize, len: usize) -> SnapshotMeta {
    SnapshotMeta {
        timestamp: Timestamp::from(t),
        id,
        len,
    }
}

fn v(x: f32) -> Arc<[f32]> {
    Arc::from(&[x, 1.0][..])
}

fn changes(entries: &[(u64, Option<f32>)]) -> ChangeSet {
    entries.iter().map(|(n, x)| (id(*n), x.map(v))).collect()
}

fn sorted(state: &VectorMap) -> Vec<(u64, f32)> {
    let mut out: Vec<(u64, f32)> = state.iter().map(|(n, x)| (n.as_u64(), x[0])).collect();
    out.sort_by_key(|(n, _)| *n);
    out
}

/// Timeline with snapshots at 10..=50. Node 1 changes each time; node 2 is
/// added at 20 and removed at 40.
fn timeline(window: usize) -> SnapshotTimeline {
    let mut tl = SnapshotTimeline::new(2, window, None, 2);
    let steps: [&[(u64, Option<f32>)]; 5] = [
        &[(1, Some(1.0))],
        &[(1, Some(2.0)), (2, Some(20.0))],
        &[(1, Some(3.0))],
        &[(1, Some(4.0)), (2, None)],
        &[(1, Some(5.0))],
    ];
    for (i, step) in steps.iter().enumerate() {
        tl.push(meta((i as i64 + 1) * 10, i, 0), changes(step))
            .unwrap();
        tl.spill_excess(usize::MAX);
    }
    tl
}

fn expected(t: i64) -> Vec<(u64, f32)> {
    match t {
        10 => vec![(1, 1.0)],
        20 => vec![(1, 2.0), (2, 20.0)],
        30 => vec![(1, 3.0), (2, 20.0)],
        40 => vec![(1, 4.0)],
        _ => vec![(1, 5.0)],
    }
}

#[test]
fn every_state_is_the_same_in_each_tier() {
    for window in [1, 2, 5, usize::MAX] {
        let tl = timeline(window);
        assert_eq!(tl.len(), 5);
        assert_eq!(tl.recent_len(), window.min(5));
        for pos in 0..5 {
            let t = (pos as i64 + 1) * 10;
            assert_eq!(
                sorted(&tl.state_at(pos).unwrap().load().unwrap()),
                expected(t),
                "w={window} t={t}"
            );
        }
        assert_eq!(tl.spill_errors(), 0);
    }
}

#[test]
fn changes_come_from_each_tier() {
    let tl = timeline(1);
    let c = tl.changes_at(3).unwrap();
    assert_eq!(c.len(), 2);
    assert!(c.get(&id(2)).unwrap().is_none());
    assert_eq!(c.get(&id(1)).unwrap().as_ref().unwrap()[0], 4.0);
    assert!(tl.changes_at(9).is_err());
    assert!(tl.state_at(9).is_err());
}

#[test]
fn pop_oldest_rebases_each_tier() {
    for window in [1, 3, usize::MAX] {
        let mut tl = timeline(window);
        for oldest in 1..5 {
            let popped = tl.pop_oldest().unwrap().unwrap();
            assert_eq!(popped.timestamp, Timestamp::from(oldest * 10));
            for pos in 0..tl.len() {
                let t = (pos as i64 + oldest + 1) * 10;
                assert_eq!(
                    sorted(&tl.state_at(pos).unwrap().load().unwrap()),
                    expected(t)
                );
            }
        }
        tl.pop_oldest().unwrap();
        assert_eq!(tl.len(), 0);
        assert!(tl.pop_oldest().unwrap().is_none());
        // A new snapshot builds on the state at the last removed one.
        tl.push(meta(60, 5, 0), changes(&[(3, Some(6.0))])).unwrap();
        tl.spill_excess(usize::MAX);
        assert_eq!(
            sorted(&tl.state_at(0).unwrap().load().unwrap()),
            vec![(1, 5.0), (3, 6.0)]
        );
    }
}

#[test]
fn locate_finds_the_newest_snapshot_at_or_before() {
    let tl = timeline(2);
    assert_eq!(tl.locate(Timestamp::from(5)), None);
    assert_eq!(tl.locate(Timestamp::from(10)), Some(0));
    assert_eq!(tl.locate(Timestamp::from(39)), Some(2));
    assert_eq!(tl.locate(Timestamp::from(1000)), Some(4));
    assert_eq!(tl.position_of(Timestamp::from(30)), Some(2));
    assert_eq!(tl.position_of(Timestamp::from(31)), None);
    assert_eq!(tl.oldest().unwrap().timestamp, Timestamp::from(10));
    assert_eq!(tl.newest().unwrap().timestamp, Timestamp::from(50));
    assert_eq!(tl.metas().len(), 5);
}

#[test]
fn push_refuses_an_older_timestamp() {
    let mut tl = timeline(2);
    assert!(tl.push(meta(50, 9, 0), ChangeSet::default()).is_err());
    assert!(tl.push(meta(40, 9, 0), ChangeSet::default()).is_err());
}

#[test]
fn spill_failure_backs_off() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("f");
    std::fs::write(&file, b"x").unwrap();
    let mut tl = SnapshotTimeline::new(2, 2, Some(file), 2);
    for t in 1..=6 {
        tl.push(meta(t * 10, t as usize, 0), changes(&[(1, Some(t as f32))]))
            .unwrap();
        tl.spill_excess(usize::MAX);
    }
    // Tries at 3 and 5 records. Each failure waits for `window` more.
    assert_eq!(tl.spill_errors(), 2);
    assert_eq!(tl.disk_len(), 0);
    assert_eq!(
        sorted(&tl.state_at(5).unwrap().load().unwrap()),
        vec![(1, 6.0)]
    );
}
