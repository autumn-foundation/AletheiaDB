use super::*;

fn nid(n: u64) -> NodeId {
    NodeId::new(n).expect("valid node id")
}

fn ts(micros: i64) -> Timestamp {
    Timestamp::new(micros, 0).expect("valid timestamp")
}

// -- id / token round-trips (do not depend on the todo!() core) ---------

#[test]
fn monitor_id_round_trips() {
    assert_eq!(MonitorId::new(42).get(), 42);
}

#[test]
fn drift_target_tokens_are_stable() {
    assert_eq!(DriftTarget::PerEntity.as_str(), "per_entity");
    assert_eq!(DriftTarget::LabelCentroid.as_str(), "label_centroid");
}

#[test]
fn filter_defaults_and_for_monitor() {
    let f = DriftAlarmFilter::default();
    assert_eq!(f.limit, DEFAULT_ALARM_QUERY_LIMIT);
    assert!(f.monitor_id.is_none());
    let f2 = DriftAlarmFilter::for_monitor(MonitorId::new(7));
    assert_eq!(f2.monitor_id, Some(MonitorId::new(7)));
}

// -- metric correctness (case 8): hand-computable small vectors ----------

#[test]
fn metric_distance_cosine_orthogonal_is_one() {
    // cos([1,0,0],[0,1,0]) = 0 -> cosine distance = 1.0
    let a = [1.0f32, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0];
    let d = metric_distance(&a, &b, DriftMetric::Cosine).expect("distance");
    assert!(
        (d - 1.0).abs() < 1e-6,
        "cosine orthogonal distance = 1.0, got {d}"
    );
}

#[test]
fn metric_distance_cosine_identical_is_zero() {
    let a = [0.6f32, 0.8, 0.0];
    let d = metric_distance(&a, &a, DriftMetric::Cosine).expect("distance");
    assert!(d.abs() < 1e-6, "identical cosine distance = 0.0, got {d}");
}

#[test]
fn metric_distance_euclidean_is_l2() {
    // ||[0,0,0]-[3,4,0]|| = 5
    let a = [0.0f32, 0.0, 0.0];
    let b = [3.0f32, 4.0, 0.0];
    let d = metric_distance(&a, &b, DriftMetric::Euclidean).expect("distance");
    assert!((d - 5.0).abs() < 1e-6, "euclidean distance = 5.0, got {d}");
}

#[test]
fn metric_distance_angular_orthogonal_is_half_pi() {
    // arccos(0) = pi/2
    let a = [1.0f32, 0.0];
    let b = [0.0f32, 1.0];
    let d = metric_distance(&a, &b, DriftMetric::Angular).expect("distance");
    assert!(
        (d - std::f32::consts::FRAC_PI_2).abs() < 1e-6,
        "angular orthogonal distance = pi/2, got {d}"
    );
}

// -- centroid determinism (case 9) --------------------------------------

#[test]
fn centroid_of_empty_is_none() {
    let empty: [&[f32]; 0] = [];
    assert!(centroid(&empty).is_none());
}

#[test]
fn centroid_single_entity_equals_that_entity() {
    let v = [0.2f32, 0.4, 0.6];
    let refs: [&[f32]; 1] = [&v];
    let c = centroid(&refs).expect("centroid");
    assert_eq!(c, vec![0.2, 0.4, 0.6]);
}

#[test]
fn centroid_is_component_wise_arithmetic_mean_not_renormalized() {
    // mean([1,0,0],[0,1,0]) = [0.5, 0.5, 0] (deliberately NOT renormalized)
    let a = [1.0f32, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0];
    let refs: [&[f32]; 2] = [&a, &b];
    let c = centroid(&refs).expect("centroid");
    assert_eq!(c, vec![0.5, 0.5, 0.0]);
}

// -- pure firing decision (cases 1,2,3,5,6) -----------------------------

#[test]
fn firing_below_threshold_does_not_fire() {
    // cosine distance between near-identical unit vectors ~ 0 < 0.5
    let now = [1.0f32, 0.0, 0.0];
    let past = [0.9999f32, 0.01414, 0.0];
    let out = decide_entity_firing(Some(&now), Some(&past), DriftMetric::Cosine, 0.5, false)
        .expect("decision");
    assert!(out.is_none(), "sub-threshold must not fire");
}

#[test]
fn firing_exactly_at_threshold_does_not_fire_strict_gt() {
    // orthogonal -> cosine distance exactly 1.0; threshold 1.0; strict > => no fire
    let now = [1.0f32, 0.0, 0.0];
    let past = [0.0f32, 1.0, 0.0];
    let out = decide_entity_firing(Some(&now), Some(&past), DriftMetric::Cosine, 1.0, false)
        .expect("decision");
    assert!(
        out.is_none(),
        "exactly-at-threshold must not fire (strict >)"
    );
}

#[test]
fn firing_above_threshold_fires_with_distance() {
    // orthogonal -> distance 1.0 > threshold 0.5 => fire, distance reported
    let now = [1.0f32, 0.0, 0.0];
    let past = [0.0f32, 1.0, 0.0];
    let out = decide_entity_firing(Some(&now), Some(&past), DriftMetric::Cosine, 0.5, false)
        .expect("decision");
    let d = out.expect("must fire above threshold");
    assert!((d - 1.0).abs() < 1e-6, "reported distance = 1.0, got {d}");
}

#[test]
fn firing_suppressed_while_unresolved_alarm_exists() {
    // above threshold but an unresolved alarm exists => no re-fire (case 4)
    let now = [1.0f32, 0.0, 0.0];
    let past = [0.0f32, 1.0, 0.0];
    let out = decide_entity_firing(Some(&now), Some(&past), DriftMetric::Cosine, 0.5, true)
        .expect("decision");
    assert!(
        out.is_none(),
        "must not re-fire while unresolved alarm exists"
    );
}

#[test]
fn firing_no_past_embedding_does_not_fire() {
    // case 5: no version in-window => no fire even though "now" is very different
    let now = [1.0f32, 0.0, 0.0];
    let out =
        decide_entity_firing(Some(&now), None, DriftMetric::Cosine, 0.5, false).expect("decision");
    assert!(out.is_none(), "missing past embedding must not fire");
}

#[test]
fn firing_no_current_embedding_does_not_fire() {
    // case 6: no current embedding => no fire
    let past = [0.0f32, 1.0, 0.0];
    let out =
        decide_entity_firing(None, Some(&past), DriftMetric::Cosine, 0.5, false).expect("decision");
    assert!(out.is_none(), "missing current embedding must not fire");
}

// -- validation (cases 11, 12) via the invalid_argument mapping ----------
// Full spec validation (unknown property / metric mismatch) is exercised in
// tests/drift_alarm_e2e.rs against the real write path. Here we assert the
// pure evaluation core rejects a nonsensical monitor deterministically.

#[test]
fn evaluate_monitor_smoke_uses_now() {
    // Ensures the signature is stable; against the todo!() skeleton this
    // panics (RED). Kept as a compile-anchor + Stage B target.
    let db = AletheiaDB::new().expect("db");
    let spec = DriftMonitorSpec {
        property_key: "embedding".to_string(),
        label: Some("Doc".to_string()),
        entities: Some(vec![nid(1)]),
        metric: DriftMetric::Cosine,
        threshold: 0.5,
        window: Duration::from_secs(3600),
        target: DriftTarget::PerEntity,
        mode: EvalMode::OnWrite,
    };
    let monitor = DriftMonitor {
        id: MonitorId::new(1),
        spec,
        created_at: ts(1000),
    };
    let firings = evaluate_monitor(&db, &monitor, ts(10_000)).expect("evaluate");
    assert!(firings.is_empty(), "no in-window history => no firings");
}

// -- Literal-rule firing fixtures (Fix-1, correctness review lens4) --------
//
// These drive the real reconstruction path (`get_node` for e_now,
// `get_node_at_time` for e_past) through the pure `evaluate_monitor(&db,
// &monitor, now)` seam with an EXPLICIT `now`. Because the past anchor is on
// the TRANSACTION-time axis (the engine cannot recall a superseded embedding
// along valid time at tx=now — see `evaluate_monitor`'s doc), the fixtures
// spread the versions' *transaction* times via an injected `SimulatedClock`
// so `now - window` lands strictly between two commits. Each fixture is
// constructed so its assertion is the literal
// `distance(embedding@now, embedding@(now-window))` outcome and would FAIL
// under the OLD "earliest-in-window vs latest-in-window" reading (noted per
// test).

use crate::PropertyMapBuilder;
use crate::core::temporal::time;
use crate::simulation::clock::SimulatedClock;

const HOUR_US: i64 = 3600 * 1_000_000;
const T0: i64 = 1_000_000_000_000;

fn make_node(db: &AletheiaDB, label: &str, embedding: &[f32]) -> NodeId {
    db.create_node(
        label,
        PropertyMapBuilder::new()
            .insert_vector("embedding", embedding)
            .build(),
    )
    .expect("create vector node")
}

fn update_vec(db: &AletheiaDB, node: NodeId, embedding: &[f32]) {
    db.update_node_with_valid_time(
        node,
        PropertyMapBuilder::new()
            .insert_vector("embedding", embedding)
            .build(),
        None,
    )
    .expect("update vector node");
}

fn per_entity_monitor_for(label: &str, threshold: f32, window_secs: u64) -> DriftMonitor {
    DriftMonitor {
        id: MonitorId::new(1),
        spec: DriftMonitorSpec {
            property_key: "embedding".to_string(),
            label: Some(label.to_string()),
            entities: None,
            metric: DriftMetric::Cosine,
            threshold,
            window: Duration::from_secs(window_secs),
            target: DriftTarget::PerEntity,
            mode: EvalMode::OnWrite,
        },
        created_at: ts(1000),
    }
}

fn label_centroid_monitor_for(label: &str, threshold: f32, window_secs: u64) -> DriftMonitor {
    let mut m = per_entity_monitor_for(label, threshold, window_secs);
    m.spec.target = DriftTarget::LabelCentroid;
    m
}

/// Enable a Cosine temporal vector index on `"embedding"` (dim `dim`),
/// needed by `create_drift_monitor` for the persistence-path fixtures.
fn enable_index(db: &AletheiaDB, dim: usize) {
    use crate::index::vector::temporal::{RetentionPolicy, SnapshotStrategy, TemporalVectorConfig};
    use crate::index::vector::{DistanceMetric, HnswConfig};
    let config = TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
        retention_policy: RetentionPolicy::KeepAll,
        max_snapshots: 200,
        full_snapshot_interval: 10,
        hnsw_config: Some(HnswConfig::new(dim, DistanceMetric::Cosine)),
    };
    db.enable_temporal_vector_index("embedding", config)
        .expect("enable temporal vector index");
}

/// An ephemeral DB with a Cosine temporal vector index on `"embedding"`.
fn db_with_index(dim: usize) -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    enable_index(&db, dim);
    db
}

/// Insert a minimal well-formed `__drift_alarm` node directly (bypassing
/// evaluation) so a test can populate many outstanding alarms cheaply.
fn insert_raw_alarm(db: &AletheiaDB, monitor_id: u64, entity_id: u64) {
    let props = PropertyMapBuilder::new()
        .insert(P_MONITOR_ID, monitor_id as i64)
        .insert(P_ENTITY_ID, entity_id as i64)
        .insert(P_DISTANCE, 1.0f64)
        .insert(P_THRESHOLD, 0.5f64)
        .insert(P_METRIC, "cosine")
        .insert(P_NOW_WALL, T0)
        .insert(P_NOW_LOG, 0i64)
        .insert(P_PAST_WALL, T0)
        .insert(P_PAST_LOG, 0i64)
        .insert(P_RESOLVED, false)
        .insert(P_FIRED_WALL, T0)
        .insert(P_FIRED_LOG, 0i64)
        .build();
    db.create_node(DRIFT_ALARM_LABEL, props)
        .expect("insert raw alarm node");
}

// ---- Distinguishing window fixtures (pure evaluate_monitor) --------------

/// New literal rule FIRES where earliest-in-window would NOT.
///
/// Versions A@t0, B@t0+2h (current == B). `now - 1.5h` (= t0+1.5h) lands in
/// A's transaction interval, so `e_past` (as-of tx) = A while `e_now` = B =>
/// distance 1.0 > θ => FIRE. The old earliest-in-window rule sees only B in
/// its tx-window [t0+1.5h, t0+3h] (A's commit at t0 is outside) => single
/// endpoint => no fire, so it would FAIL this `assert_eq!(len, 1)`.
#[test]
fn literal_asof_fires_where_earliest_in_window_would_not() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = AletheiaDB::new().expect("db");
    let node = make_node(&db, "Doc", &a);
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, node, &b);
    clock.jump_to(T0 + 3 * HOUR_US);
    let now = time::now();
    let monitor = per_entity_monitor_for("Doc", 0.5, 5400); // 1.5h
    let firings = evaluate_monitor(&db, &monitor, now).expect("evaluate");
    assert_eq!(
        firings.len(),
        1,
        "as-of(tx now-window)=A vs current=B must fire (old earliest-in-window would not)"
    );
    assert_eq!(firings[0].entity, Some(node));
    assert!((firings[0].measured_distance - 1.0).abs() < 1e-6);
}

/// New literal rule does NOT fire where earliest-in-window WOULD.
///
/// Versions A@t0, B@t0+1h, A@t0+2h (current == A). With window 2.5h,
/// `now - window` = t0+0.5h lands in the first A's tx interval, so `e_past`
/// (as-of tx) = A == current => distance 0 => no fire. The old
/// earliest-in-window rule (tx-window [t0+0.5h, t0+3h] holds B@t0+1h and
/// A@t0+2h) compares earliest B to latest A => distance 1 => it WOULD fire,
/// so it would FAIL this `assert!(is_empty)`.
#[test]
fn literal_asof_does_not_fire_where_earliest_in_window_would() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = AletheiaDB::new().expect("db");
    let node = make_node(&db, "Doc", &a);
    clock.jump_to(T0 + HOUR_US);
    update_vec(&db, node, &b);
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, node, &a);
    clock.jump_to(T0 + 3 * HOUR_US);
    let now = time::now();
    let monitor = per_entity_monitor_for("Doc", 0.5, 9000); // 2.5h
    let firings = evaluate_monitor(&db, &monitor, now).expect("evaluate");
    assert!(
        firings.is_empty(),
        "as-of(tx now-window)=A == current=A must NOT fire (old earliest-in-window would)"
    );
}

/// A single, static version: `e_past` (as-of tx) == `e_now` => no fire.
#[test]
fn single_static_version_does_not_fire() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = AletheiaDB::new().expect("db");
    let _node = make_node(&db, "Doc", &a);
    clock.jump_to(T0 + 3 * HOUR_US);
    let now = time::now();
    let monitor = per_entity_monitor_for("Doc", 0.5, 5400);
    let firings = evaluate_monitor(&db, &monitor, now).expect("evaluate");
    assert!(firings.is_empty(), "a single static version has no drift");
}

/// Design case 5: nothing on record `window` ago (entity created after
/// `now - window`) => `e_past` MISSING via a real point-in-time
/// reconstruction => no fire, even though the current embedding differs.
#[test]
fn no_record_at_now_minus_window_does_not_fire() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = AletheiaDB::new().expect("db");
    // Created only at t0+2h; `now - 1.5h` = t0+1.5h precedes its existence.
    clock.jump_to(T0 + 2 * HOUR_US);
    let node = make_node(&db, "Doc", &a);
    clock.jump_to(T0 + 2 * HOUR_US + HOUR_US / 4);
    update_vec(&db, node, &b);
    clock.jump_to(T0 + 3 * HOUR_US);
    let now = time::now();
    let monitor = per_entity_monitor_for("Doc", 0.5, 5400);
    let firings = evaluate_monitor(&db, &monitor, now).expect("evaluate");
    assert!(
        firings.is_empty(),
        "nothing on record at now-window => missing past endpoint => no fire"
    );
}

/// MAJOR-3: the current embedding was removed, though older versions carry
/// one. `e_now` is the CURRENT embedding (absent) => no fire. Window 3.5h so
/// the old "latest vector-bearing vs earliest vector-bearing" reading would
/// see A@t0 and B@t0+2h and FIRE, so it would FAIL this `assert!(is_empty)`.
#[test]
fn removed_current_embedding_does_not_fire() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = AletheiaDB::new().expect("db");
    let node = make_node(&db, "Doc", &a);
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, node, &b);
    clock.jump_to(T0 + 2 * HOUR_US + HOUR_US / 2);
    db.remove_node_property(node, "embedding")
        .expect("remove embedding");
    clock.jump_to(T0 + 3 * HOUR_US);
    let now = time::now();
    let monitor = per_entity_monitor_for("Doc", 0.5, 12600); // 3.5h
    let firings = evaluate_monitor(&db, &monitor, now).expect("evaluate");
    assert!(
        firings.is_empty(),
        "no CURRENT embedding => no fire (old latest-vector-bearing reading would fire)"
    );
}

/// BLOCKER-2: multi-entity exact fired-set. One PerEntity monitor over four
/// nodes: two genuine crossers, one sub-threshold jitter, one with no past
/// endpoint. The fired set must equal EXACTLY the two crossers.
#[test]
fn multi_entity_exact_fired_set() {
    use std::collections::HashSet;
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let c = [0.0f32, 0.0, 1.0, 0.0];
    let jitter = [1.0f32, 0.02, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = AletheiaDB::new().expect("db");
    let crosser1 = make_node(&db, "Doc", &a);
    let crosser2 = make_node(&db, "Doc", &a);
    let jittery = make_node(&db, "Doc", &a);
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, crosser1, &b);
    update_vec(&db, crosser2, &c);
    update_vec(&db, jittery, &jitter);
    // No past endpoint: created after now-window (t0+1.5h).
    clock.jump_to(T0 + 2 * HOUR_US + HOUR_US / 2);
    let no_past = make_node(&db, "Doc", &b);
    let _ = no_past;
    clock.jump_to(T0 + 3 * HOUR_US);
    let now = time::now();
    let monitor = per_entity_monitor_for("Doc", 0.5, 5400);
    let firings = evaluate_monitor(&db, &monitor, now).expect("evaluate");
    let fired: HashSet<NodeId> = firings.iter().filter_map(|f| f.entity).collect();
    let expected: HashSet<NodeId> = [crosser1, crosser2].into_iter().collect();
    assert_eq!(
        fired, expected,
        "exactly the two crossers fire; jitter and no-past entities do not"
    );
}

/// BLOCKER-3: label-centroid aggregate drift with NO single entity over θ.
/// e1 keeps direction but grows in magnitude (per-entity cosine distance 0);
/// e2 is static (distance 0). The non-renormalized component-wise mean
/// nonetheless rotates enough to cross θ. A co-registered PerEntity monitor
/// fires ZERO; the centroid fires once with the hand-computed distance. The
/// old centroid (only members with two in-window versions) would EXCLUDE the
/// single-version e2 (and the tx-windowed e1) and see no drift => it FAILS.
#[test]
fn label_centroid_aggregate_drift_no_single_entity_over_threshold() {
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = AletheiaDB::new().expect("db");
    let e1 = make_node(&db, "Pop", &[1.0, 0.0]);
    let _e2 = make_node(&db, "Pop", &[0.0, 1.0]);
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, e1, &[5.0, 0.0]); // same direction, larger magnitude
    clock.jump_to(T0 + 3 * HOUR_US);
    let now = time::now();
    let window = 5400u64;

    let per_entity = per_entity_monitor_for("Pop", 0.1, window);
    let per_firings = evaluate_monitor(&db, &per_entity, now).expect("evaluate");
    assert!(
        per_firings.is_empty(),
        "no single entity crosses θ (each per-entity cosine distance is 0)"
    );

    // past centroid (0.5,0.5), now centroid (2.5,0.5); cosine distance ~0.1679.
    let centroid_monitor = label_centroid_monitor_for("Pop", 0.1, window);
    let centroid_firings = evaluate_monitor(&db, &centroid_monitor, now).expect("evaluate");
    assert_eq!(
        centroid_firings.len(),
        1,
        "the population centroid crosses θ even though no single entity does"
    );
    assert!(centroid_firings[0].entity.is_none());
    assert_eq!(centroid_firings[0].label.as_deref(), Some("Pop"));
    let expected = 0.167_949_7f32;
    assert!(
        (centroid_firings[0].measured_distance - expected).abs() < 2e-3,
        "hand-computed centroid distance ~{expected}, got {}",
        centroid_firings[0].measured_distance
    );
}

/// An empty-label centroid monitor never fires and never panics.
#[test]
fn empty_label_centroid_does_not_fire() {
    let db = AletheiaDB::new().expect("db");
    let now = time::now();
    let monitor = label_centroid_monitor_for("NoSuchLabel", 0.1, 3600);
    let firings = evaluate_monitor(&db, &monitor, now).expect("evaluate");
    assert!(firings.is_empty(), "no members => no centroid => no fire");
}

/// A zero-magnitude centroid (opposed unit members cancelling) must NOT
/// false-positive under cosine: treated as no comparison => no fire.
#[test]
fn zero_magnitude_centroid_does_not_fire() {
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = AletheiaDB::new().expect("db");
    // now-centroid mean((1,0),(-1,0)) = (0,0); past unchanged.
    let e1 = make_node(&db, "Zero", &[1.0, 0.0]);
    let e2 = make_node(&db, "Zero", &[0.0, 1.0]);
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, e1, &[1.0, 0.0]);
    update_vec(&db, e2, &[-1.0, 0.0]);
    clock.jump_to(T0 + 3 * HOUR_US);
    let now = time::now();
    let monitor = label_centroid_monitor_for("Zero", 0.1, 5400);
    let firings = evaluate_monitor(&db, &monitor, now).expect("evaluate");
    assert!(
        firings.is_empty(),
        "a zero-magnitude centroid is no comparison, never a spurious max-drift fire"
    );
}

// ---- Persistence-path fixtures (evaluate_drift_monitor_now + registry) ---

#[test]
fn above_threshold_write_produces_queryable_alarm() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index(4);
    let node = make_node(&db, "Doc", &a);
    let monitor = db
        .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
        .expect("create monitor");
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, node, &b);
    clock.jump_to(T0 + 3 * HOUR_US);
    let fired = db
        .evaluate_drift_monitor_now(monitor.id)
        .expect("evaluate now");
    assert_eq!(fired.len(), 1, "exactly one alarm expected");
    let alarm = &fired[0];
    assert_eq!(alarm.entity, Some(node));
    assert_eq!(alarm.monitor_id, monitor.id);
    assert!(!alarm.resolved);
    assert!((alarm.threshold - 0.5).abs() < 1e-6);
    assert!(alarm.measured_distance > 0.5);
    assert!(alarm.to_version.is_some() && alarm.from_version.is_some());
    assert_ne!(
        alarm.from_version, alarm.to_version,
        "from/to version refs name distinct versions"
    );
    // Version-ref correctness (review lens 4 #19): the refs name the ACTUAL
    // endpoint versions, not just "some" version. `to_version` is the node's
    // current version; `from_version` is the version current at the exact
    // reconstructed past coordinate `(compared_now valid, compared_past tx)`.
    let current_v = db.get_node(node).expect("get current").current_version;
    assert_eq!(
        alarm.to_version,
        Some(current_v),
        "to_version names the current (drifted) version"
    );
    let past_node = db
        .get_node_at_time(node, alarm.compared_now, alarm.compared_past)
        .expect("reconstruct past endpoint");
    assert_eq!(
        alarm.from_version,
        Some(past_node.current_version),
        "from_version names the past endpoint version"
    );
    let queried = db
        .query_drift_alarms(&DriftAlarmFilter::for_monitor(monitor.id))
        .expect("query alarms");
    assert_eq!(queried.len(), 1);
    assert_eq!(queried[0].alarm_id, alarm.alarm_id);
}

#[test]
fn sub_threshold_jitter_never_fires() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index(4);
    let node = make_node(&db, "Doc", &a);
    let monitor = db
        .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
        .expect("create monitor");
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, node, &[1.0, 0.02, 0.0, 0.0]);
    clock.jump_to(T0 + 3 * HOUR_US);
    let fired = db.evaluate_drift_monitor_now(monitor.id).expect("evaluate");
    assert!(fired.is_empty(), "sub-threshold jitter must not fire");
}

#[test]
fn re_crossing_fires_only_after_resolution() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let c = [0.0f32, 0.0, 1.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index(4);
    let node = make_node(&db, "Doc", &a);
    let monitor = db
        .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
        .expect("create monitor");
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, node, &b);
    clock.jump_to(T0 + 3 * HOUR_US);
    let first = db.evaluate_drift_monitor_now(monitor.id).expect("eval");
    assert_eq!(first.len(), 1, "first crossing fires");
    let again = db.evaluate_drift_monitor_now(monitor.id).expect("eval");
    assert!(again.is_empty(), "no re-fire while unresolved");
    db.resolve_drift_alarm(first[0].alarm_id).expect("resolve");
    clock.jump_to(T0 + 4 * HOUR_US);
    update_vec(&db, node, &c);
    clock.jump_to(T0 + 5 * HOUR_US);
    let third = db.evaluate_drift_monitor_now(monitor.id).expect("eval");
    assert_eq!(third.len(), 1, "re-arms only after resolution");
}

#[test]
fn resolve_is_recorded_and_as_of_stable() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index(4);
    let node = make_node(&db, "Doc", &a);
    let monitor = db
        .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
        .expect("create monitor");
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, node, &b);
    clock.jump_to(T0 + 3 * HOUR_US);
    let before_fire = time::now();
    let fired = db.evaluate_drift_monitor_now(monitor.id).expect("eval");
    let alarm_id = fired[0].alarm_id;
    clock.jump_to(T0 + 4 * HOUR_US);
    let before_resolution = time::now();
    clock.jump_to(T0 + 5 * HOUR_US);
    let resolved = db.resolve_drift_alarm(alarm_id).expect("resolve");
    assert!(resolved.resolved, "resolve marks resolved");
    let unresolved = db
        .query_drift_alarms(&DriftAlarmFilter {
            resolved: Some(false),
            ..DriftAlarmFilter::for_monitor(monitor.id)
        })
        .expect("query");
    assert!(
        unresolved.iter().all(|x| x.alarm_id != alarm_id),
        "resolved alarm excluded from unresolved filter"
    );
    // AS OF within [before_fire, before_resolution): fired, not yet resolved.
    let historical = db
        .query_drift_alarms(&DriftAlarmFilter {
            resolved: None,
            time_range: Some((before_fire, before_resolution)),
            ..DriftAlarmFilter::for_monitor(monitor.id)
        })
        .expect("query as of");
    assert!(
        historical
            .iter()
            .any(|x| x.alarm_id == alarm_id && !x.resolved),
        "AS OF before resolution shows the alarm unresolved"
    );
}

/// MAJOR-4: `query_drift_alarms` honors `time_range.start` — alarms fired
/// before `start` are excluded.
#[test]
fn query_drift_alarms_honors_time_range_start() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index(4);
    let node = make_node(&db, "Doc", &a);
    let monitor = db
        .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
        .expect("create monitor");
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, node, &b);
    clock.jump_to(T0 + 3 * HOUR_US);
    let before_fire = time::now();
    let fired = db.evaluate_drift_monitor_now(monitor.id).expect("eval");
    let alarm_id = fired[0].alarm_id;
    let fired_at = fired[0].fired_at;
    let far_future = Timestamp::new(T0 + 10 * HOUR_US, 0).expect("ts");
    // start before the fire => included.
    let included = db
        .query_drift_alarms(&DriftAlarmFilter {
            resolved: None,
            time_range: Some((before_fire, far_future)),
            ..DriftAlarmFilter::for_monitor(monitor.id)
        })
        .expect("query");
    assert!(
        included.iter().any(|x| x.alarm_id == alarm_id),
        "alarm fired within [before_fire, far_future) is included"
    );
    // start strictly after the fire => excluded.
    let after_fire = Timestamp::new(fired_at.wallclock() + 1_000_000, 0).expect("ts");
    let excluded = db
        .query_drift_alarms(&DriftAlarmFilter {
            resolved: None,
            time_range: Some((after_fire, far_future)),
            ..DriftAlarmFilter::for_monitor(monitor.id)
        })
        .expect("query");
    assert!(
        excluded.iter().all(|x| x.alarm_id != alarm_id),
        "alarm fired before `start` must be excluded (time_range.start honored)"
    );
}

#[test]
fn alarm_not_retroactively_deleted_by_later_writes() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index(4);
    let node = make_node(&db, "Doc", &a);
    let monitor = db
        .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
        .expect("create monitor");
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, node, &b);
    clock.jump_to(T0 + 3 * HOUR_US);
    let fired = db.evaluate_drift_monitor_now(monitor.id).expect("eval");
    let alarm_id = fired[0].alarm_id;
    clock.jump_to(T0 + 4 * HOUR_US);
    update_vec(&db, node, &b);
    let still = db
        .query_drift_alarms(&DriftAlarmFilter::for_monitor(monitor.id))
        .expect("query");
    assert!(
        still.iter().any(|x| x.alarm_id == alarm_id),
        "alarm survives later entity writes"
    );
}

#[test]
fn changefeed_delivers_alarm_created_event() {
    use crate::core::changefeed::ChangeType;
    use crate::core::changefeed_subscription::ChangeFilter;
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index(4);
    let node = make_node(&db, "Doc", &a);
    let monitor = db
        .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
        .expect("create monitor");
    let sub = db
        .subscribe_changes(ChangeFilter::all().with_node_labels([DRIFT_ALARM_LABEL]))
        .expect("subscribe");
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, node, &b);
    clock.jump_to(T0 + 3 * HOUR_US);
    db.evaluate_drift_monitor_now(monitor.id).expect("eval");
    let records = sub.poll();
    assert!(
        records
            .iter()
            .any(|r| r.label == DRIFT_ALARM_LABEL && r.change_type == ChangeType::Created),
        "changefeed delivers a Created event for the materialized alarm node"
    );
}

#[test]
fn label_centroid_fires_on_population_shift() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index(4);
    let mut nodes = Vec::new();
    for _ in 0..4 {
        nodes.push(make_node(&db, "Doc", &a));
    }
    let monitor = db
        .create_drift_monitor(label_centroid_monitor_for("Doc", 0.4, 5400).spec)
        .expect("create monitor");
    clock.jump_to(T0 + 2 * HOUR_US);
    for &n in &nodes {
        update_vec(&db, n, &b);
    }
    clock.jump_to(T0 + 3 * HOUR_US);
    let fired = db.evaluate_drift_monitor_now(monitor.id).expect("eval");
    assert_eq!(fired.len(), 1, "exactly one label-level alarm");
    assert_eq!(fired[0].label.as_deref(), Some("Doc"));
    assert!(
        fired[0].entity.is_none(),
        "label alarm has no single entity"
    );
}

// ---- AC8 validation specificity (robustness review, #18) ----------------

/// A label-centroid monitor with no label is rejected with the `label`
/// parameter (would otherwise re-fire unbounded — robustness MAJOR-1).
#[test]
fn label_centroid_without_label_is_invalid_argument_label() {
    let db = db_with_index(4);
    let spec = DriftMonitorSpec {
        property_key: "embedding".to_string(),
        label: None,
        entities: Some(vec![nid(1)]),
        metric: DriftMetric::Cosine,
        threshold: 0.5,
        window: Duration::from_secs(3600),
        target: DriftTarget::LabelCentroid,
        mode: EvalMode::OnWrite,
    };
    match db.create_drift_monitor(spec) {
        Err(Error::Query(QueryError::InvalidParameter { parameter, .. })) => {
            assert_eq!(
                parameter, "label",
                "label-centroid requires the `label` param"
            );
        }
        other => panic!("expected InvalidParameter(label), got {other:?}"),
    }
}

/// An explicit but empty entity set is rejected with the `entities` param.
#[test]
fn empty_entities_is_invalid_argument_entities() {
    let db = db_with_index(4);
    let spec = DriftMonitorSpec {
        property_key: "embedding".to_string(),
        label: Some("Doc".to_string()),
        entities: Some(vec![]),
        metric: DriftMetric::Cosine,
        threshold: 0.5,
        window: Duration::from_secs(3600),
        target: DriftTarget::PerEntity,
        mode: EvalMode::OnWrite,
    };
    match db.create_drift_monitor(spec) {
        Err(Error::Query(QueryError::InvalidParameter { parameter, .. })) => {
            assert_eq!(
                parameter, "entities",
                "empty entity set rejected on `entities`"
            );
        }
        other => panic!("expected InvalidParameter(entities), got {other:?}"),
    }
}

/// A window whose microseconds exceed `i64::MAX` is rejected with the
/// `window` param (AC8 overflow guard).
#[test]
fn window_overflow_is_invalid_argument_window() {
    let db = db_with_index(4);
    let mut spec = per_entity_monitor_for("Doc", 0.5, 3600).spec;
    // `Duration::from_secs(u64::MAX).as_micros()` far exceeds `i64::MAX`.
    spec.window = Duration::from_secs(u64::MAX);
    match db.create_drift_monitor(spec) {
        Err(Error::Query(QueryError::InvalidParameter { parameter, .. })) => {
            assert_eq!(
                parameter, "window",
                "overflowing window rejected on `window`"
            );
        }
        other => panic!("expected InvalidParameter(window), got {other:?}"),
    }
}

/// A deleted monitor no longer evaluates: the cadence entry point errors
/// `NOT_FOUND` rather than silently firing (#20).
#[test]
fn deleted_monitor_does_not_evaluate() {
    let db = db_with_index(4);
    let monitor = db
        .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
        .expect("create");
    db.delete_drift_monitor(monitor.id).expect("delete");
    let err = db
        .evaluate_drift_monitor_now(monitor.id)
        .expect_err("deleted monitor must not evaluate");
    assert!(
        matches!(err, Error::Storage(_)),
        "evaluating a deleted monitor is NOT_FOUND, got {err:?}"
    );
}

// ---- Concurrency: TOCTOU double-fire guard (concurrency MAJOR-1, #16) ----

/// N threads evaluate the SAME above-threshold monitor at the same simulated
/// instant. Without the per-monitor eval lock two could both pass the
/// unresolved-alarm check and double-fire; with it, exactly ONE alarm exists.
#[test]
fn concurrent_evaluate_fires_exactly_one_alarm() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = Arc::new(db_with_index(4));
    let node = make_node(&db, "Doc", &a);
    let monitor = db
        .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
        .expect("create");
    clock.jump_to(T0 + 2 * HOUR_US);
    update_vec(&db, node, &b);
    let id = monitor.id;

    const THREADS: usize = 8;
    let mut handles = Vec::new();
    for _ in 0..THREADS {
        let db = Arc::clone(&db);
        handles.push(std::thread::spawn(move || {
            // Each worker thread injects its OWN simulated clock (the clock is
            // thread-local) at the same evaluation instant, so all see the
            // same above-threshold drift.
            let clock = SimulatedClock::new(T0 + 3 * HOUR_US);
            let _g = clock.inject();
            let _ = db.evaluate_drift_monitor_now(id);
        }));
    }
    for h in handles {
        h.join().expect("evaluation thread");
    }
    let alarms = db
        .query_drift_alarms(&DriftAlarmFilter::for_monitor(id))
        .expect("query");
    assert_eq!(
        alarms.len(),
        1,
        "exactly one alarm despite {THREADS} concurrent evaluations"
    );
}

// ---- Suppression is complete beyond the query cap (MAJOR-2, #17) --------

/// The unresolved-alarm suppression scan must be COMPLETE, not truncated at
/// `MAX_ALARM_QUERY_LIMIT`. Populate more outstanding alarms than the cap and
/// assert every one appears in the suppression set (so none would re-fire),
/// while the capped public query clamps — proving the two paths differ.
#[test]
fn suppression_is_complete_beyond_query_cap() {
    let db = AletheiaDB::new().expect("db");
    let monitor_id = 1u64;
    let count = MAX_ALARM_QUERY_LIMIT + 5;
    for e in 0..count as u64 {
        insert_raw_alarm(&db, monitor_id, e + 1);
    }
    let (entities, _labels) = db
        .unresolved_suppression_sets(MonitorId::new(monitor_id))
        .expect("suppression scan");
    assert_eq!(
        entities.len(),
        count,
        "suppression scan is uncapped (not truncated at MAX_ALARM_QUERY_LIMIT)"
    );
    let capped = db
        .query_drift_alarms(&DriftAlarmFilter {
            resolved: Some(false),
            limit: MAX_ALARM_QUERY_LIMIT,
            ..DriftAlarmFilter::for_monitor(MonitorId::new(monitor_id))
        })
        .expect("capped query");
    assert_eq!(
        capped.len(),
        MAX_ALARM_QUERY_LIMIT,
        "the public query clamps to the cap (distinct from the suppression scan)"
    );
}

// ---- Durability across restart (AC4/AC5, #14) ---------------------------

/// Monitors reload from the sidecar and fired alarm nodes persist + remain
/// queryable/resolvable across a durable reopen from the same data dir.
#[test]
fn monitors_and_alarms_survive_restart() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().to_path_buf();
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();

    let (monitor_id, alarm_id) = {
        let db = AletheiaDB::open(&path).expect("open durable db");
        enable_index(&db, 4);
        let node = make_node(&db, "Doc", &a);
        let monitor = db
            .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
            .expect("create monitor");
        clock.jump_to(T0 + 2 * HOUR_US);
        update_vec(&db, node, &b);
        clock.jump_to(T0 + 3 * HOUR_US);
        let fired = db.evaluate_drift_monitor_now(monitor.id).expect("eval");
        assert_eq!(fired.len(), 1, "one alarm fires before restart");
        (monitor.id, fired[0].alarm_id)
    }; // `db` dropped here, releasing WAL/index locks.

    let db2 = AletheiaDB::open(&path).expect("reopen durable db");
    let reloaded = db2.get_drift_monitor(monitor_id).expect("monitor reloads");
    assert_eq!(
        reloaded.id, monitor_id,
        "monitor id preserved across restart"
    );
    assert!((reloaded.spec.threshold - 0.5).abs() < 1e-6);
    assert_eq!(reloaded.spec.target, DriftTarget::PerEntity);
    assert_eq!(reloaded.spec.property_key, "embedding");

    let alarms = db2
        .query_drift_alarms(&DriftAlarmFilter::for_monitor(monitor_id))
        .expect("query reloaded alarms");
    assert!(
        alarms.iter().any(|x| x.alarm_id == alarm_id && !x.resolved),
        "the unresolved alarm node persists and is queryable after restart"
    );
    let resolved = db2
        .resolve_drift_alarm(alarm_id)
        .expect("resolve after restart");
    assert!(
        resolved.resolved,
        "persisted alarm is resolvable after restart"
    );
}

// ---- Corrupt-sidecar quarantine + next_id reseed (MINOR-4, #15) ---------

/// A garbage sidecar is quarantined (`*.corrupt`) with an empty registry on
/// reopen, and `next_id` is reseeded above any orphaned alarm's `monitor_id`
/// so a fresh monitor cannot reuse an id that still labels orphaned alarms.
#[test]
fn corrupt_sidecar_quarantine_reseeds_next_id() {
    let a = [1.0f32, 0.0, 0.0, 0.0];
    let b = [0.0f32, 1.0, 0.0, 0.0];
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().to_path_buf();
    let orphan_monitor_id;
    {
        let mut clock = SimulatedClock::new(T0);
        let _g = clock.inject();
        let db = AletheiaDB::open(&path).expect("open durable db");
        enable_index(&db, 4);
        let node = make_node(&db, "Doc", &a);
        let monitor = db
            .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
            .expect("create monitor");
        orphan_monitor_id = monitor.id.get();
        clock.jump_to(T0 + 2 * HOUR_US);
        update_vec(&db, node, &b);
        clock.jump_to(T0 + 3 * HOUR_US);
        let fired = db.evaluate_drift_monitor_now(monitor.id).expect("eval");
        assert_eq!(fired.len(), 1, "one orphaned alarm exists");
    } // `db` dropped.

    // Corrupt the sidecar the first session wrote.
    let sidecar = path.join("indexes").join("drift_monitors.json");
    std::fs::write(&sidecar, b"{ not valid json ]").expect("write garbage sidecar");

    let db2 = AletheiaDB::open(&path).expect("reopen despite corrupt sidecar");
    assert!(
        db2.list_drift_monitors().is_empty(),
        "corrupt sidecar => empty registry (startup not bricked)"
    );
    assert!(
        path.join("indexes")
            .join("drift_monitors.json.corrupt")
            .exists(),
        "corrupt sidecar quarantined aside"
    );

    // A newly created monitor must get an id ABOVE the orphaned alarm's id.
    enable_index(&db2, 4);
    let fresh = db2
        .create_drift_monitor(per_entity_monitor_for("Doc", 0.5, 5400).spec)
        .expect("create fresh monitor");
    assert!(
        fresh.id.get() > orphan_monitor_id,
        "reseeded next_id avoids colliding with orphaned alarm's monitor_id \
             (orphan={orphan_monitor_id}, fresh={})",
        fresh.id.get()
    );
}

// ---- Scheduled cadence smoke + lifecycle (#20) --------------------------

/// An engine with only a scheduled monitor spawns the ticker (no dispatcher)
/// and starts/stops cleanly, including an idempotent restart.
#[test]
fn scheduled_monitor_engine_starts_and_stops_cleanly() {
    let db = Arc::new(db_with_index(4));
    let mut spec = per_entity_monitor_for("Doc", 0.5, 5400).spec;
    spec.mode = EvalMode::Scheduled {
        interval: Duration::from_millis(10),
    };
    db.create_drift_monitor(spec)
        .expect("create scheduled monitor");
    let engine = DriftAlarmEngine::new(Arc::clone(&db));
    engine.start().expect("start engine (ticker only)");
    engine.stop();
    // Idempotent restart works.
    engine.start().expect("restart engine");
    engine.stop();
}

// ---- SM4: 12-week demo scenario (docs/guides/drift-alarms-demo.md) -------

/// Success Metric SM4 (#3367): a concept whose embedding is rewritten over 12
/// simulated weeks triggers EXACTLY one entity-level alarm and EXACTLY one
/// label-level alarm, each at the documented crossing week. This is the
/// deterministic backing test for `docs/guides/drift-alarms-demo.md`; keep the
/// vectors, thresholds, and crossing weeks in that guide in lock-step with the
/// constants here.
///
/// Cohort: a `Concept` node `concept` plus three sibling `Concept` nodes that
/// drift mildly in the same direction (a genuine population shift, not a static
/// backdrop). Both monitors use `Cosine` distance and a **4-week trailing
/// window**: each weekly evaluation compares the current embedding to the one
/// on record as of transaction-time `now - 4 weeks` (the tx-time reconstruction
/// rule documented on `evaluate_monitor`), so a full window of history must
/// exist before any fire is possible (weeks 1-3 have no past endpoint).
///
/// Documented crossing points (unit 2-D embeddings; distances are the literal
/// `metric_distance` outputs):
///
/// - **LabelCentroid** monitor on label `Concept`, threshold **0.03** (the
///   smaller, early-warning threshold): the cohort centroid's 4-week drift is
///   0.0248 at week 5 (below) and 0.0366 at week 6 (above), so it first crosses
///   at **week 6** -> one label alarm.
/// - **PerEntity** monitor on `concept` only, threshold **0.40**: the concept's
///   own 4-week drift is 0.331 at week 8 (below) and 0.441 at week 9 (above), so
///   it first crosses at **week 9** -> one entity alarm.
///
/// Because an unresolved alarm suppresses re-firing (and this scenario never
/// resolves), each monitor fires at most once even though both distances keep
/// growing through week 11 -- hence exactly one of each.
#[test]
fn twelve_week_demo_fires_one_entity_and_one_label_alarm() {
    // One simulated week in microseconds (HOUR_US = 3600 * 1_000_000).
    const WEEK_US: i64 = 7 * 24 * HOUR_US;
    // 12 weekly concept embeddings: unit vectors at accelerating rotation
    // (angles 0,4,9,15,22,31,42,55,70,87,106,127 degrees).
    let concept: [[f32; 2]; 12] = [
        [1.000000, 0.000000],
        [0.997564, 0.069756],
        [0.987688, 0.156434],
        [0.965926, 0.258819],
        [0.927184, 0.374607],
        [0.857167, 0.515038],
        [0.743145, 0.669131],
        [0.573576, 0.819152],
        [0.342020, 0.939693],
        [0.052336, 0.998630],
        [-0.275637, 0.961262],
        [-0.601815, 0.798635],
    ];
    // 12 weekly sibling embeddings: the same schedule scaled to 30% of the
    // concept's angle -- the cohort drifts, but far less than the concept.
    let sib: [[f32; 2]; 12] = [
        [1.000000, 0.000000],
        [0.999781, 0.020942],
        [0.998890, 0.047106],
        [0.996917, 0.078459],
        [0.993373, 0.114937],
        [0.986856, 0.161604],
        [0.975917, 0.218143],
        [0.958820, 0.284015],
        [0.933580, 0.358368],
        [0.898028, 0.439939],
        [0.849893, 0.526956],
        [0.786935, 0.617036],
    ];

    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index(2);

    // Week 0: create the concept and three sibling concepts.
    let concept_id = make_node(&db, "Concept", &concept[0]);
    let siblings: Vec<NodeId> = (0..3).map(|_| make_node(&db, "Concept", &sib[0])).collect();

    // Per-entity monitor watches the concept ONLY (so a sibling's drift can
    // never produce an entity alarm); label-centroid monitor watches the whole
    // `Concept` cohort. Same metric + window; deliberately different thresholds.
    let window = Duration::from_micros(4 * WEEK_US as u64);
    let entity_monitor = db
        .create_drift_monitor(DriftMonitorSpec {
            property_key: "embedding".to_string(),
            label: None,
            entities: Some(vec![concept_id]),
            metric: DriftMetric::Cosine,
            threshold: 0.40,
            window,
            target: DriftTarget::PerEntity,
            mode: EvalMode::OnWrite,
        })
        .expect("create per-entity monitor");
    let centroid_monitor = db
        .create_drift_monitor(DriftMonitorSpec {
            property_key: "embedding".to_string(),
            label: Some("Concept".to_string()),
            entities: None,
            metric: DriftMetric::Cosine,
            threshold: 0.03,
            window,
            target: DriftTarget::LabelCentroid,
            mode: EvalMode::OnWrite,
        })
        .expect("create label-centroid monitor");

    let mut entity_weeks: Vec<usize> = Vec::new();
    let mut label_weeks: Vec<usize> = Vec::new();
    let mut entity_alarm: Option<DriftAlarm> = None;
    let mut label_alarm: Option<DriftAlarm> = None;

    for week in 1..12usize {
        // Rewrite the concept and its cohort at the start of the week.
        clock.jump_to(T0 + week as i64 * WEEK_US);
        update_vec(&db, concept_id, &concept[week]);
        for &s in &siblings {
            update_vec(&db, s, &sib[week]);
        }
        // Evaluate MID-week so `now - 4 weeks` lands strictly inside the
        // week-(week-4) transaction interval -- an unambiguous as-of endpoint.
        clock.jump_to(T0 + week as i64 * WEEK_US + WEEK_US / 2);
        for alarm in db
            .evaluate_drift_monitor_now(entity_monitor.id)
            .expect("evaluate entity monitor")
        {
            entity_weeks.push(week);
            entity_alarm = Some(alarm);
        }
        for alarm in db
            .evaluate_drift_monitor_now(centroid_monitor.id)
            .expect("evaluate centroid monitor")
        {
            label_weeks.push(week);
            label_alarm = Some(alarm);
        }
    }

    // Exactly one entity alarm, at the documented crossing week 9.
    assert_eq!(
        entity_weeks,
        vec![9],
        "entity alarm fires exactly once, at the documented crossing week 9"
    );
    // Exactly one label alarm, at the documented crossing week 6.
    assert_eq!(
        label_weeks,
        vec![6],
        "label alarm fires exactly once, at the documented crossing week 6"
    );

    let entity_alarm = entity_alarm.expect("entity alarm present");
    assert_eq!(entity_alarm.entity, Some(concept_id));
    assert!(
        entity_alarm.label.is_none(),
        "a per-entity alarm carries no label"
    );
    assert!((entity_alarm.threshold - 0.40).abs() < 1e-6);
    assert!(
        entity_alarm.measured_distance > 0.40,
        "entity distance must exceed its threshold, got {}",
        entity_alarm.measured_distance
    );
    assert!(
        (entity_alarm.measured_distance - 0.4408).abs() < 1e-2,
        "entity distance ~0.441 at week 9, got {}",
        entity_alarm.measured_distance
    );
    assert!(
        entity_alarm.from_version.is_some() && entity_alarm.to_version.is_some(),
        "entity alarm carries both compared version refs"
    );

    let label_alarm = label_alarm.expect("label alarm present");
    assert!(
        label_alarm.entity.is_none(),
        "a label-centroid alarm names no single entity"
    );
    assert_eq!(label_alarm.label.as_deref(), Some("Concept"));
    assert!((label_alarm.threshold - 0.03).abs() < 1e-6);
    assert!(
        label_alarm.measured_distance > 0.03,
        "centroid distance must exceed its threshold, got {}",
        label_alarm.measured_distance
    );
    assert!(
        (label_alarm.measured_distance - 0.0366).abs() < 1e-2,
        "centroid distance ~0.037 at week 6, got {}",
        label_alarm.measured_distance
    );

    // Exactly one durable alarm node per monitor across the whole run.
    let entity_alarms = db
        .query_drift_alarms(&DriftAlarmFilter::for_monitor(entity_monitor.id))
        .expect("query entity alarms");
    let label_alarms = db
        .query_drift_alarms(&DriftAlarmFilter::for_monitor(centroid_monitor.id))
        .expect("query label alarms");
    assert_eq!(entity_alarms.len(), 1, "one durable entity alarm node");
    assert_eq!(label_alarms.len(), 1, "one durable label alarm node");
    assert_eq!(entity_alarms[0].alarm_id, entity_alarm.alarm_id);
    assert_eq!(label_alarms[0].alarm_id, label_alarm.alarm_id);
}

/// Characterization of the sidecar load (clone class "registry sidecar
/// load", shared with the snapshot, namespace, tenant and trust-policy
/// registries): a missing file starts empty and is not a quarantine; a
/// future version and an unreadable path are quarantined to `*.corrupt` and
/// set the quarantine flag that reseeds `next_id`.
#[cfg(feature = "serde")]
#[test]
fn open_sidecar_load_outcomes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("drift_monitors.json");
    let corrupt = dir.path().join("drift_monitors.json.corrupt");

    let reg = DriftMonitorRegistry::open(Some(path.clone())).expect("open missing");
    assert!(reg.list().is_empty());
    assert!(
        !reg.was_quarantined(),
        "a missing sidecar is not a quarantine"
    );
    assert!(!corrupt.exists());

    let future = format!(
        r#"{{ "version": {}, "monitors": [] }}"#,
        PERSIST_FORMAT_VERSION + 1
    );
    std::fs::write(&path, future.as_bytes()).expect("write future sidecar");
    let reg = DriftMonitorRegistry::open(Some(path.clone())).expect("open future");
    assert!(reg.list().is_empty());
    assert!(reg.was_quarantined(), "a future version is quarantined");
    assert!(!path.exists());
    assert!(corrupt.is_file());
    std::fs::remove_file(&corrupt).expect("clear quarantine");

    std::fs::create_dir(&path).expect("directory at the sidecar path");
    let reg = DriftMonitorRegistry::open(Some(path.clone())).expect("open unreadable");
    assert!(reg.list().is_empty());
    assert!(
        reg.was_quarantined(),
        "an unreadable sidecar is quarantined"
    );
    assert!(!path.exists());
    assert!(corrupt.is_dir());
}

/// Characterization of the sidecar write (clone class "registry sidecar
/// write", shared with snapshot, namespace, trust-policy and tenant
/// registries): a missing parent directory is created, a stale `*.tmp`
/// sibling from a crashed save is replaced and gone afterwards, and a second
/// save overwrites the first.
#[cfg(feature = "serde")]
#[test]
fn sidecar_save_creates_parent_and_replaces_stale_tmp() {
    let dir = tempfile::tempdir().expect("tempdir");
    let parent = dir.path().join("missing").join("nested");
    let path = parent.join("drift_monitors.json");
    let reg = DriftMonitorRegistry::open(Some(path.clone())).expect("open registry");

    reg.register(per_entity_monitor_for("Doc", 0.5, 60).spec, ts(1))
        .expect("register first monitor");
    assert!(path.is_file(), "save creates the missing parent directory");

    let stale_tmp = parent.join("drift_monitors.tmp");
    std::fs::write(&stale_tmp, b"left by a crashed save").expect("write stale tmp");
    reg.register(per_entity_monitor_for("Doc", 0.5, 60).spec, ts(2))
        .expect("register second monitor");
    assert!(!stale_tmp.exists(), "no temp file is left after a save");

    let on_disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read sidecar")).expect("json");
    assert_eq!(on_disk["version"], PERSIST_FORMAT_VERSION);
    assert_eq!(on_disk["monitors"].as_array().map(Vec::len), Some(2));
}
