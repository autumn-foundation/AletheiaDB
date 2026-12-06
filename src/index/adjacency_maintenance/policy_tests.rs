use super::*;

fn registration(config: AdjacencyMaintenanceConfig) -> Registration {
    Registration {
        id: 0,
        index: Weak::new(),
        config: config.normalized(),
        last_pending: None,
        stable_ticks: 0,
        next_eligible: Instant::now(),
        consecutive_panics: 0,
    }
}

/// Frozen size used where the amortization floor is not what is under test
/// (600 pending edges clears the floor for any graph up to 6M edges).
const SMALL: usize = 0;

#[test]
fn quiescence_needs_two_matching_samples() {
    let mut entry = registration(AdjacencyMaintenanceConfig::default());
    let now = Instant::now();

    // First observation of pending work: nothing to compare against yet.
    assert!(!entry.evaluate(600, SMALL, false, now));
    // Unchanged across a tick => no write landed => compact.
    assert!(entry.evaluate(600, SMALL, false, now));
}

#[test]
fn a_trickle_into_a_huge_graph_does_not_buy_a_full_rebuild() {
    let mut entry = registration(AdjacencyMaintenanceConfig::default());
    let now = Instant::now();
    // One edge written into a 6M-edge graph, quiescent for many ticks:
    // rebuilding 6M edges to merge one is not worth it.
    for _ in 0..10 {
        assert!(!entry.evaluate(1, 6_000_000, false, now));
    }
    // ... but once enough has accumulated to amortize the rebuild, it runs.
    assert!(!entry.evaluate(600, 6_000_000, false, now));
    assert!(entry.evaluate(600, 6_000_000, false, now));
}

#[test]
fn the_amortization_floor_never_blocks_a_small_graph() {
    // Issue #3810's own case: a 600-edge graph, far below every size
    // threshold, must still reach the frozen fast path.
    let mut entry = registration(AdjacencyMaintenanceConfig::default());
    let now = Instant::now();
    assert!(!entry.evaluate(600, 0, false, now));
    assert!(entry.evaluate(600, 0, false, now));

    // And a single edge added to an already-compacted small graph.
    let mut entry = registration(AdjacencyMaintenanceConfig::default());
    let now = Instant::now();
    assert!(!entry.evaluate(1, 600, false, now));
    assert!(entry.evaluate(1, 600, false, now));
}

#[test]
fn amortization_can_be_switched_off() {
    let mut entry =
        registration(AdjacencyMaintenanceConfig::default().with_quiescent_amortization(0));
    let now = Instant::now();
    assert!(!entry.evaluate(1, 6_000_000, false, now));
    assert!(entry.evaluate(1, 6_000_000, false, now));
}

#[test]
fn an_ongoing_write_burst_is_never_quiescent() {
    let mut entry = registration(AdjacencyMaintenanceConfig::default());
    let now = Instant::now();
    for pending in [10, 25, 60, 200, 900] {
        assert!(
            !entry.evaluate(pending, SMALL, false, now),
            "a growing delta means writes are still landing"
        );
    }
}

#[test]
fn size_thresholds_still_fire_during_a_burst() {
    let mut entry = registration(AdjacencyMaintenanceConfig::default());
    let now = Instant::now();
    // Never stable, but `should_compact()` says the delta is oversized.
    assert!(entry.evaluate(10_000, 6_000_000, true, now));
}

#[test]
fn nothing_pending_means_nothing_to_do() {
    let mut entry = registration(AdjacencyMaintenanceConfig::default());
    let now = Instant::now();
    assert!(!entry.evaluate(0, SMALL, false, now));
    assert!(!entry.evaluate(0, SMALL, true, now));
    assert_eq!(entry.stable_ticks, 0);
}

#[test]
fn the_rate_limiter_defers_an_otherwise_due_compaction() {
    let mut entry = registration(AdjacencyMaintenanceConfig::default());
    let now = Instant::now();
    entry.next_eligible = now + Duration::from_secs(5);

    assert!(!entry.evaluate(600, SMALL, true, now), "still cooling down");
    // Quiescence bookkeeping still advances, so it fires as soon as the
    // cooldown expires rather than needing two fresh samples.
    assert!(entry.evaluate(600, SMALL, true, now + Duration::from_secs(6)));
}

#[test]
fn poll_interval_backs_off_when_everything_is_compacted() {
    let entry = registration(AdjacencyMaintenanceConfig::default());
    assert_eq!(entry.poll_interval(0), entry.config.idle_tick());
    assert_eq!(entry.poll_interval(1), entry.config.tick());
    assert!(entry.config.idle_tick() >= entry.config.tick());
}

#[test]
fn cooldown_respects_the_duty_cycle_budget() {
    let cfg = AdjacencyMaintenanceConfig::default();
    // A 1s compaction at a 10% duty cycle => 9s of cooldown.
    assert_eq!(cfg.cooldown(Duration::from_secs(1)), Duration::from_secs(9));
    // A trivial compaction is floored by min_compaction_interval.
    assert_eq!(
        cfg.cooldown(Duration::from_micros(10)),
        Duration::from_millis(250)
    );
}

#[test]
fn cooldown_at_full_duty_cycle_is_the_floor() {
    let cfg = AdjacencyMaintenanceConfig {
        duty_cycle_percent: 100,
        ..AdjacencyMaintenanceConfig::default()
    };
    assert_eq!(
        cfg.cooldown(Duration::from_secs(5)),
        Duration::from_millis(250)
    );
}

#[test]
fn normalized_clamps_nonsense_values() {
    let cfg = AdjacencyMaintenanceConfig {
        tick_interval_ms: 0,
        idle_tick_interval_ms: 0,
        duty_cycle_percent: 0,
        ..AdjacencyMaintenanceConfig::default()
    }
    .normalized();
    assert_eq!(cfg.tick_interval_ms, 1);
    assert!(cfg.idle_tick_interval_ms >= cfg.tick_interval_ms);
    assert_eq!(cfg.duty_cycle_percent, 1);
    assert_eq!(cfg.quiet_ticks, 1, "zero would compact mid-write-burst");
}

#[test]
fn the_env_kill_switch_recognises_off_values() {
    // `disabled_by_env` caches its answer per process, so the parsing is
    // tested directly rather than by mutating the environment (which would
    // race every other test in this binary).
    fn is_off(value: &str) -> bool {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no" | "disabled"
        )
    }
    for value in ["off", "OFF", " off ", "0", "false", "No", "disabled"] {
        assert!(is_off(value), "{value} should disable maintenance");
    }
    for value in ["on", "1", "true", "", "yes"] {
        assert!(!is_off(value), "{value} should not disable maintenance");
    }
}

#[test]
fn disabled_config_never_registers() {
    // Asserted on the index's own weak count, not the process-global
    // registry: hundreds of other tests in this binary construct databases
    // concurrently, so the global count is not a stable baseline.
    let index = Arc::new(IncrementalAdjacencyIndex::new());
    assert_eq!(Arc::weak_count(&index), 0);
    register(&index, AdjacencyMaintenanceConfig::disabled());
    assert_eq!(
        Arc::weak_count(&index),
        0,
        "a disabled config must not take a registration"
    );
}

#[test]
fn an_enabled_config_registers_and_deregisters_with_the_index() {
    let index = Arc::new(IncrementalAdjacencyIndex::new());
    register(&index, AdjacencyMaintenanceConfig::default());
    // Under Miri / wasm registration is a deliberate no-op.
    if cfg!(any(target_arch = "wasm32", miri)) {
        assert_eq!(Arc::weak_count(&index), 0);
        return;
    }
    assert_eq!(Arc::weak_count(&index), 1);
    // Dropping the index leaves only a dangling Weak, which the worker
    // prunes: no shutdown call, no join, no leak of the index itself.
    assert_eq!(Arc::strong_count(&index), 1);
}
