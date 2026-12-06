use super::*;
use crate::core::id::{EdgeId, NodeId};
use crate::core::interning::GLOBAL_INTERNER;
use crate::index::adjacency::AdjacencyEntry;
use proptest::prelude::*;

/// Index with `edges` delta edges and an empty frozen CSR.
fn index_with_delta(edges: u64) -> Arc<IncrementalAdjacencyIndex> {
    let index = Arc::new(IncrementalAdjacencyIndex::new());
    let label = GLOBAL_INTERNER.intern("KNOWS").expect("intern label");
    let source = NodeId::new(1).expect("node id");
    for i in 0..edges {
        let target = NodeId::new(2 + i).expect("node id");
        let edge = EdgeId::new(100 + i).expect("edge id");
        index.insert(source, AdjacencyEntry::new(target, edge, label));
    }
    index
}

/// The most eager policy: every tick is a chance to compact.
fn eager() -> AdjacencyMaintenanceConfig {
    AdjacencyMaintenanceConfig::default()
        .with_tick_interval_ms(1)
        .with_idle_tick_interval_ms(1)
        .with_quiet_ticks(1)
        .with_min_compaction_interval_ms(0)
        .with_quiescent_amortization(0)
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn holds_nest_and_release_on_drop() {
    let index = Arc::new(IncrementalAdjacencyIndex::new());
    assert!(!index.is_maintenance_held());

    let first = MaintenanceHold::new(&index);
    let second = MaintenanceHold::new(&index);
    assert!(index.is_maintenance_held());

    drop(first);
    assert!(index.is_maintenance_held(), "one hold is still live");

    drop(second);
    assert!(!index.is_maintenance_held());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 256 }))]

    /// Any order of acquire and release keeps `held == (live holds > 0)`.
    #[test]
    fn held_state_tracks_live_hold_count(ops in proptest::collection::vec(any::<bool>(), 0..64)) {
        let index = Arc::new(IncrementalAdjacencyIndex::new());
        let mut live: Vec<MaintenanceHold> = Vec::new();
        for acquire in ops {
            if acquire {
                live.push(MaintenanceHold::new(&index));
            } else {
                live.pop();
            }
            prop_assert_eq!(index.is_maintenance_held(), !live.is_empty());
        }
        live.clear();
        prop_assert!(!index.is_maintenance_held());
    }
}

#[test]
fn worth_rebuilding_applies_the_amortization_floor() {
    let cfg = AdjacencyMaintenanceConfig::default(); // floor 10,000
    assert!(cfg.worth_rebuilding(1, 0), "empty CSR: any delta pays");
    assert!(cfg.worth_rebuilding(1, 10_000));
    assert!(!cfg.worth_rebuilding(1, 10_001));
    assert!(cfg.worth_rebuilding(600, 6_000_000));
    assert!(!cfg.worth_rebuilding(599, 6_000_000));

    let no_floor = cfg.with_quiescent_amortization(0);
    assert!(no_floor.worth_rebuilding(1, usize::MAX));
}

#[test]
fn settle_skips_a_disabled_config() {
    let index = index_with_delta(10);
    assert!(!settle(&index, &AdjacencyMaintenanceConfig::disabled()));
    assert_eq!(index.delta_edge_count(), 10, "the opt-out must hold");
}

#[test]
fn settle_skips_an_index_with_nothing_pending() {
    let index = Arc::new(IncrementalAdjacencyIndex::new());
    assert!(!settle(&index, &AdjacencyMaintenanceConfig::default()));
}

#[test]
#[cfg(not(any(miri, target_arch = "wasm32")))]
fn settle_compacts_when_the_worker_would() {
    if disabled_by_env() {
        return;
    }
    let index = index_with_delta(10);
    assert!(settle(&index, &AdjacencyMaintenanceConfig::default()));
    assert!(index.layer_stats().is_compacted());
    assert_eq!(index.frozen_edge_count(), 10);
    assert_eq!(
        index.background_compaction_count(),
        0,
        "settle runs on the caller's thread, not on the worker"
    );
}

#[test]
#[cfg(not(any(miri, target_arch = "wasm32")))]
fn settle_respects_the_amortization_floor() {
    if disabled_by_env() {
        return;
    }
    let index = index_with_delta(100);
    // Move the 100 edges into the frozen CSR first.
    assert!(settle(&index, &AdjacencyMaintenanceConfig::default()));
    let label = GLOBAL_INTERNER.intern("KNOWS").expect("intern label");
    index.insert(
        NodeId::new(1).expect("node id"),
        AdjacencyEntry::new(
            NodeId::new(500).expect("node id"),
            EdgeId::new(500).expect("edge id"),
            label,
        ),
    );
    // 1 pending * 2 < 100 frozen, and 1 is below 10% of 100, so
    // `should_compact()` is false too: the worker would not rebuild.
    assert!(!index.should_compact());
    let strict = AdjacencyMaintenanceConfig::default().with_quiescent_amortization(2);
    assert!(!settle(&index, &strict));
    assert_eq!(index.delta_edge_count(), 1);
}

#[test]
#[cfg(not(any(miri, target_arch = "wasm32")))]
fn the_worker_skips_a_held_index_and_resumes_after_release() {
    if disabled_by_env() {
        return;
    }
    let index = index_with_delta(50);
    let hold = MaintenanceHold::new(&index);
    register(&index, eager());

    // Two skipped samples: without the hold, the second one compacts.
    assert!(
        wait_until(Duration::from_secs(20), || index.held_samples_skipped()
            >= 2),
        "the worker did not sample the held index"
    );
    assert_eq!(index.delta_edge_count(), 50, "held index was compacted");
    assert_eq!(index.background_compaction_count(), 0);

    drop(hold);
    // The worker publishes the compacted layer before it counts the
    // compaction, so wait for both.
    assert!(
        wait_until(Duration::from_secs(20), || index
            .layer_stats()
            .is_compacted()
            && index.background_compaction_count() >= 1),
        "the worker did not resume after release: {:?}, {} background compactions",
        index.layer_stats(),
        index.background_compaction_count()
    );
}

#[test]
fn earlier_deadline_moves_only_a_later_timed_sleep() {
    let now = Instant::now();
    let first_poll = now + Duration::from_millis(1);
    let later = now + Duration::from_secs(60);
    assert_eq!(earlier_deadline(Some(later), first_poll), Some(first_poll));
    assert_eq!(earlier_deadline(Some(first_poll), first_poll), None);
    assert_eq!(earlier_deadline(Some(now), first_poll), None);
    assert_eq!(
        earlier_deadline(None, first_poll),
        None,
        "not in a timed sleep"
    );
}

/// Regression: `register` woke the worker only when it had no entries, so
/// a 60 s sleep set by a long-tick index delayed a new short-tick index by
/// up to 60 s. Other tests in this binary can keep the worker on short
/// ticks, so this test can pass without the fix. It cannot give a false
/// failure. `earlier_deadline_moves_only_a_later_timed_sleep` is the exact test.
#[test]
#[cfg(not(any(miri, target_arch = "wasm32")))]
fn a_long_sleep_does_not_delay_a_new_short_tick_index() {
    if disabled_by_env() {
        return;
    }
    let slow = Arc::new(IncrementalAdjacencyIndex::new());
    register(
        &slow,
        AdjacencyMaintenanceConfig::default()
            .with_tick_interval_ms(60_000)
            .with_idle_tick_interval_ms(60_000),
    );
    // Let the worker start its long sleep.
    std::thread::sleep(Duration::from_millis(50));

    let fast = index_with_delta(20);
    register(&fast, eager());
    assert!(
        wait_until(Duration::from_secs(5), || fast.layer_stats().is_compacted()),
        "the new index waited for the long sleep: {:?}",
        fast.layer_stats()
    );
    drop(slow);
}
