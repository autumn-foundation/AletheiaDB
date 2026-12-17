use super::*;
use crate::api::transaction::WriteOps;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;

fn range(a: i64, b: i64) -> TimeRange {
    TimeRange::new(time::from_secs(a), time::from_secs(b)).unwrap()
}

#[test]
fn test_merge_intervals_empty() {
    assert!(Chronos::merge_intervals(Vec::new()).unwrap().is_empty());
}

#[test]
fn test_merge_intervals_overlap_adjacent_and_disjoint() {
    let merged = Chronos::merge_intervals(vec![
        range(50, 60),
        range(0, 10),
        range(10, 20), // adjacent
        range(5, 15),  // overlap
        range(55, 58), // contained
    ])
    .unwrap();
    assert_eq!(merged, vec![range(0, 20), range(50, 60)]);
}

#[test]
fn test_path_stability_before_during_after_creation() {
    let db = AletheiaDB::new().unwrap();
    let props = PropertyMapBuilder::new().build();
    let pause = || std::thread::sleep(std::time::Duration::from_millis(10));

    let t_a = time::now();
    pause();
    let t_b = time::now();
    pause();
    let a = db.create_node("Node", props.clone()).unwrap();
    let b = db.create_node("Node", props.clone()).unwrap();
    let c = db.create_node("Node", props.clone()).unwrap();
    let e1 = db.create_edge(a, b, "NEXT", props.clone()).unwrap();
    let e2 = db.create_edge(b, c, "NEXT", props.clone()).unwrap();
    pause();
    let t_c = time::now();
    pause();
    let t_d = time::now();

    let chronos = Chronos::new(&db);
    let before = TimeRange::new(t_a, t_b).unwrap();
    let during = TimeRange::new(t_b, t_c).unwrap();
    let after = TimeRange::new(t_c, t_d).unwrap();

    // Empty path is trivially stable.
    assert_eq!(chronos.path_stability(&[], after).unwrap(), 1.0);
    // Edges did not exist yet.
    assert_eq!(chronos.path_stability(&[e1, e2], before).unwrap(), 0.0);
    // Edges existed for the whole window.
    assert_eq!(chronos.path_stability(&[e1], after).unwrap(), 1.0);
    assert_eq!(chronos.path_stability(&[e1, e2], after).unwrap(), 1.0);
    // Edges appeared inside the window.
    let partial = chronos.path_stability(&[e1, e2], during).unwrap();
    assert!(partial > 0.0 && partial < 1.0, "got {partial}");
}

#[test]
fn test_snapshot_pathfinding() {
    let db = AletheiaDB::new().unwrap();

    let _t0 = time::now();
    // Wait a bit to ensure t1 > t0
    std::thread::sleep(std::time::Duration::from_millis(10));
    let _t1 = time::now();

    let props = PropertyMapBuilder::new().build();

    // A -> B -> C created at T1
    // Create A, B, C
    let a = db.create_node("Node", props.clone()).unwrap();
    let b = db.create_node("Node", props.clone()).unwrap();
    let c = db.create_node("Node", props.clone()).unwrap();

    // Edges
    let e1 = db.create_edge(a, b, "NEXT", props.clone()).unwrap();
    let _e2 = db.create_edge(b, c, "NEXT", props.clone()).unwrap(); // Keep e2 alive

    std::thread::sleep(std::time::Duration::from_millis(10));
    let t2 = time::now();

    // Delete A->B at T2
    db.write(|tx| tx.delete_edge(e1)).unwrap();

    std::thread::sleep(std::time::Duration::from_millis(10));
    let t3 = time::now();

    let chronos = Chronos::new(&db);

    // Path should exist at T2 (between creation and deletion?)
    // Create edge happened "at" some time between t1 and t2 (when create_edge returned).
    // Let's use the exact returned time if we could, but here we bracket it.
    // Actually, create_edge uses `time::now()` internally for tx_time.
    // We need to query *after* creation but *before* deletion.

    // Path at T3 (after deletion): Should NOT exist
    let path_t3 = chronos.find_path_at_time(a, c, t3, t3).unwrap();
    assert!(path_t3.is_none(), "Path should be broken at T3");

    // Path at T2 (before deletion): Should exist.
    // We need a time between creation and deletion.
    // Since we slept, `t2` is *before* the deletion transaction started?
    // Wait, `t2` was captured *before* `db.write(...)`. So T2 is safe.
    // `create_edge` was called before T2.

    let path_t2 = chronos.find_path_at_time(a, c, t2, t2).unwrap();
    assert!(path_t2.is_some(), "Path should exist at T2");
    assert_eq!(path_t2.unwrap(), vec![a, b, c]);
}

#[test]
fn test_node_volatility() {
    let db = AletheiaDB::new().unwrap();
    let props = PropertyMapBuilder::new().insert("val", 0).build();
    let node = db.create_node("Node", props.clone()).unwrap();

    let t_start = time::now();

    // Update 5 times
    for i in 1..=5 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        db.write(|tx| tx.update_node(node, PropertyMapBuilder::new().insert("val", i).build()))
            .unwrap();
    }

    let t_end = time::now();

    let chronos = Chronos::new(&db);
    let window = TimeRange::new(t_start, t_end).unwrap();

    let vol = chronos.node_volatility(node, window).unwrap();

    // 1 creation + 5 updates = 6 versions overlap the window. Compare with the
    // window actually measured: the sleeps can run far past 10 ms on a loaded
    // CI runner, so a fixed floor (the old `> 10.0`) failed at 9.4/s.
    let window_secs = (t_end.wallclock() - t_start.wallclock()) as f32 / 1_000_000.0;
    let expected = 6.0 / window_secs;
    assert!(
        (vol - expected).abs() <= expected * 1e-3,
        "volatility {vol} != 6 versions / {window_secs}s = {expected}"
    );
}
