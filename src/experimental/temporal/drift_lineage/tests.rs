use super::*;

use std::time::Duration;

use proptest::prelude::*;

use crate::PropertyMapBuilder;
use crate::core::error::{Error, QueryError};
use crate::core::lineage::LineageRef;
use crate::experimental::temporal::drift_alarm::{
    DRIFT_ALARM_LABEL, DriftAlarm, DriftMonitorSpec, DriftTarget, EvalMode,
};
use crate::index::vector::temporal::DriftMetric;
use crate::simulation::clock::SimulatedClock;

const HOUR_US: i64 = 3600 * 1_000_000;
const T0: i64 = 1_000_000_000_000;

const A: [f32; 4] = [1.0, 0.0, 0.0, 0.0];
const B: [f32; 4] = [0.0, 1.0, 0.0, 0.0];

// ---- fixtures -------------------------------------------------------------

fn db_with_index() -> AletheiaDB {
    use crate::index::vector::temporal::{RetentionPolicy, SnapshotStrategy, TemporalVectorConfig};
    use crate::index::vector::{DistanceMetric, HnswConfig};
    let db = AletheiaDB::new().expect("db");
    let config = TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
        retention_policy: RetentionPolicy::KeepAll,
        max_snapshots: 200,
        full_snapshot_interval: 10,
        hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
    };
    db.enable_temporal_vector_index("embedding", config)
        .expect("enable temporal vector index");
    db
}

fn spec(target: DriftTarget) -> DriftMonitorSpec {
    DriftMonitorSpec {
        property_key: "embedding".to_string(),
        label: Some("Summary".to_string()),
        entities: None,
        metric: DriftMetric::Cosine,
        threshold: 0.5,
        window: Duration::from_secs(5400),
        target,
        mode: EvalMode::OnWrite,
    }
}

fn text(body: &str) -> crate::core::property::PropertyMap {
    PropertyMapBuilder::new().insert("body", body).build()
}

fn vector(embedding: &[f32]) -> crate::core::property::PropertyMap {
    PropertyMapBuilder::new()
        .insert_vector("embedding", embedding)
        .build()
}

fn source(db: &AletheiaDB, body: &str) -> NodeId {
    db.create_node("Doc", text(body)).expect("create source")
}

fn revise(db: &AletheiaDB, node: NodeId, body: &str) {
    db.update_node_with_valid_time(node, text(body), None)
        .expect("revise source");
}

fn cite(db: &AletheiaDB, node: NodeId) -> LineageRef {
    db.node_lineage_ref(node)
        .expect("node has a current version")
}

/// The scenario every DB-backed test shares: a `Summary` node whose
/// embedding is `A` and which is derived from `before`, then (two hours
/// later) re-written with embedding `B`. `mutate` runs between the two
/// writes and returns the `derived_from` list for the drifted version
/// (`None` = an update that declares no lineage). Returns the fired alarm.
fn drifted_summary(
    db: &AletheiaDB,
    clock: &mut SimulatedClock,
    before: &[LineageRef],
    mutate: impl FnOnce(&AletheiaDB) -> Option<Vec<LineageRef>>,
) -> (NodeId, DriftAlarm) {
    let summary = db
        .create_node_with_lineage("Summary", vector(&A), before)
        .expect("create summary");
    let monitor = db
        .create_drift_monitor(spec(DriftTarget::PerEntity))
        .expect("create monitor");
    clock.jump_to(T0 + 2 * HOUR_US);
    match mutate(db) {
        Some(after) => {
            db.update_node_with_lineage(summary, vector(&B), &after)
                .expect("re-derive summary");
        }
        None => {
            db.update_node_with_valid_time(summary, vector(&B), None)
                .expect("update summary");
        }
    }
    clock.jump_to(T0 + 3 * HOUR_US);
    let fired = db
        .evaluate_drift_monitor_now(monitor.id)
        .expect("evaluate monitor");
    assert_eq!(fired.len(), 1, "fixture must fire exactly one alarm");
    (summary, fired.into_iter().next().expect("one alarm"))
}

fn explain(db: &AletheiaDB, alarm: &DriftAlarm) -> DriftExplanation {
    db.explain_drift_alarm(alarm.alarm_id, LineageQueryOptions::new())
        .expect("explain alarm")
}

// ---- DB-backed behaviour ----------------------------------------------------

#[test]
fn revised_source_is_named_with_both_versions() {
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index();
    let doc = source(&db, "design v1");
    let v1 = cite(&db, doc);
    let mut v2 = None;
    let (summary, alarm) = drifted_summary(&db, &mut clock, &[v1], |db| {
        revise(db, doc, "design v2");
        let r = cite(db, doc);
        v2 = Some(r);
        Some(vec![r])
    });
    let v2 = v2.expect("revised version");

    let ex = explain(&db, &alarm);
    assert_eq!(ex.alarm_id, alarm.alarm_id);
    assert_eq!(ex.entity, summary);
    assert_eq!(ex.from_version, alarm.from_version);
    assert_eq!(ex.to_version, alarm.to_version);
    assert!(ex.past_declares_lineage && ex.now_declares_lineage);
    assert_eq!(ex.unchanged_sources, 0);
    assert!(!ex.has_more);
    assert_eq!(ex.causes.len(), 1, "{:?}", ex.causes);
    let cause = &ex.causes[0];
    assert_eq!(cause.entity, EntityId::Node(doc));
    assert_eq!(cause.kind, DriftCauseKind::Revised);
    assert_eq!(cause.before_versions, vec![v1.version]);
    assert_eq!(cause.after_versions, vec![v2.version]);
    assert_eq!(cause.depth, 1);
    assert_eq!(cause.status, FactStatus::Current);
}

#[test]
fn replaced_source_is_added_and_dropped() {
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index();
    let old = source(&db, "old memo");
    let new = source(&db, "new memo");
    let old_ref = cite(&db, old);
    let new_ref = cite(&db, new);
    let (_, alarm) = drifted_summary(&db, &mut clock, &[old_ref], |_| Some(vec![new_ref]));

    let ex = explain(&db, &alarm);
    let kinds: Vec<_> = ex.causes.iter().map(|c| (c.entity, c.kind)).collect();
    assert_eq!(
        kinds,
        vec![
            (EntityId::Node(old), DriftCauseKind::Dropped),
            (EntityId::Node(new), DriftCauseKind::Added),
        ],
        "same depth: ordered by entity id"
    );
    assert_eq!(ex.causes[0].before_versions, vec![old_ref.version]);
    assert!(ex.causes[0].after_versions.is_empty());
    assert!(ex.causes[1].before_versions.is_empty());
    assert_eq!(ex.causes[1].after_versions, vec![new_ref.version]);
}

#[test]
fn transitive_revision_is_reported_at_its_depth() {
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index();
    let doc = source(&db, "raw v1");
    let notes = db
        .create_node_with_lineage("Notes", text("notes v1"), &[cite(&db, doc)])
        .expect("create notes");
    let notes_v1 = cite(&db, notes);
    let (_, alarm) = drifted_summary(&db, &mut clock, &[notes_v1], |db| {
        revise(db, doc, "raw v2");
        db.update_node_with_lineage(notes, text("notes v2"), &[cite(db, doc)])
            .expect("re-derive notes");
        Some(vec![cite(db, notes)])
    });

    let ex = explain(&db, &alarm);
    let shape: Vec<_> = ex
        .causes
        .iter()
        .map(|c| (c.entity, c.kind, c.depth))
        .collect();
    assert_eq!(
        shape,
        vec![
            (EntityId::Node(notes), DriftCauseKind::Revised, 1),
            (EntityId::Node(doc), DriftCauseKind::Revised, 2),
        ],
        "nearest cause first"
    );
}

#[test]
fn unchanged_sources_are_counted_not_reported() {
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index();
    let stable = source(&db, "glossary");
    let moving = source(&db, "roadmap v1");
    let stable_ref = cite(&db, stable);
    let before = [stable_ref, cite(&db, moving)];
    let (_, alarm) = drifted_summary(&db, &mut clock, &before, |db| {
        revise(db, moving, "roadmap v2");
        Some(vec![stable_ref, cite(db, moving)])
    });

    let ex = explain(&db, &alarm);
    assert_eq!(ex.unchanged_sources, 1);
    assert_eq!(ex.causes.len(), 1);
    assert_eq!(ex.causes[0].entity, EntityId::Node(moving));
}

#[test]
fn superseded_status_is_reported_for_a_stale_new_source() {
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index();
    let a = source(&db, "a");
    let b = source(&db, "b v1");
    let a_ref = cite(&db, a);
    let (_, alarm) = drifted_summary(&db, &mut clock, &[a_ref], |db| Some(vec![cite(db, b)]));
    // `b` moves on after the summary cited it.
    revise(&db, b, "b v2");

    let ex = explain(&db, &alarm);
    let added = ex
        .causes
        .iter()
        .find(|c| c.kind == DriftCauseKind::Added)
        .expect("added cause");
    assert_eq!(added.status, FactStatus::Superseded);
}

#[test]
fn drift_without_lineage_has_no_causes() {
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index();
    let (_, alarm) = drifted_summary(&db, &mut clock, &[], |_| None);

    let ex = explain(&db, &alarm);
    assert!(!ex.past_declares_lineage);
    assert!(!ex.now_declares_lineage);
    assert!(ex.causes.is_empty());
    assert_eq!(ex.unchanged_sources, 0);
}

#[test]
fn undeclared_update_drops_every_past_source_and_says_so() {
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index();
    let doc = source(&db, "spec");
    let (_, alarm) = drifted_summary(&db, &mut clock, &[cite(&db, doc)], |_| None);

    let ex = explain(&db, &alarm);
    assert!(ex.past_declares_lineage);
    assert!(!ex.now_declares_lineage, "the flag separates 'no lineage'");
    assert_eq!(ex.causes.len(), 1);
    assert_eq!(ex.causes[0].kind, DriftCauseKind::Dropped);
}

#[test]
fn has_more_propagates_from_a_truncated_closure() {
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index();
    let x = source(&db, "x");
    let y = source(&db, "y");
    let before = [cite(&db, x), cite(&db, y)];
    let (_, alarm) = drifted_summary(&db, &mut clock, &before, |db| {
        revise(db, x, "x2");
        Some(vec![cite(db, x), cite(db, y)])
    });

    let ex = db
        .explain_drift_alarm(alarm.alarm_id, LineageQueryOptions::new().with_limit(1))
        .expect("explain");
    assert!(ex.has_more);
}

#[test]
fn label_centroid_alarm_is_invalid_argument() {
    let mut clock = SimulatedClock::new(T0);
    let _g = clock.inject();
    let db = db_with_index();
    let summary = db
        .create_node("Summary", vector(&A))
        .expect("create summary");
    let monitor = db
        .create_drift_monitor(spec(DriftTarget::LabelCentroid))
        .expect("create monitor");
    clock.jump_to(T0 + 2 * HOUR_US);
    db.update_node_with_valid_time(summary, vector(&B), None)
        .expect("update");
    clock.jump_to(T0 + 3 * HOUR_US);
    let fired = db.evaluate_drift_monitor_now(monitor.id).expect("eval");
    assert_eq!(fired.len(), 1);

    let err = db
        .explain_drift_alarm(fired[0].alarm_id, LineageQueryOptions::new())
        .expect_err("centroid alarm has no single entity");
    assert!(
        matches!(
            err,
            Error::Query(QueryError::InvalidParameter { ref parameter, .. }) if parameter == "alarm_id"
        ),
        "got {err:?}"
    );
}

#[test]
fn non_alarm_node_is_not_found() {
    let db = AletheiaDB::new().expect("db");
    let plain = db.create_node("Doc", text("x")).expect("node");
    let err = db
        .explain_drift_alarm(plain, LineageQueryOptions::new())
        .expect_err("not an alarm");
    assert_eq!(err.classify().0.as_str(), "NOT_FOUND", "got {err:?}");
    assert!(db.scan_nodes_by_label(DRIFT_ALARM_LABEL).next().is_none());
}

// ---- pure core ----------------------------------------------------------------

fn nid(n: u64) -> NodeId {
    NodeId::new(n).expect("valid node id")
}

fn vid(n: u64) -> VersionId {
    VersionId::new(n).expect("valid version id")
}

fn entry(node: u64, version: u64, depth: usize) -> LineageViewEntry {
    LineageViewEntry {
        reference: LineageRef::new(nid(node), vid(version)),
        depth,
        status: FactStatus::Current,
    }
}

#[test]
fn compare_lineage_uses_min_depth_and_sorted_versions() {
    let past = [entry(1, 10, 2), entry(1, 11, 1)];
    let now = [entry(1, 13, 3), entry(1, 12, 1), entry(1, 12, 4)];
    let cmp = compare_lineage(&past, &now);
    assert_eq!(cmp.unchanged_sources, 0);
    assert_eq!(cmp.causes.len(), 1);
    let c = &cmp.causes[0];
    assert_eq!(c.kind, DriftCauseKind::Revised);
    assert_eq!(c.before_versions, vec![vid(10), vid(11)]);
    assert_eq!(c.after_versions, vec![vid(12), vid(13)]);
    assert_eq!(c.depth, 1);
}

#[test]
fn compare_lineage_of_equal_closures_is_all_unchanged() {
    let side = [entry(1, 10, 1), entry(2, 20, 2)];
    let cmp = compare_lineage(&side, &side);
    assert!(cmp.causes.is_empty());
    assert_eq!(cmp.unchanged_sources, 2);
}

#[test]
fn cause_kind_tokens_are_stable() {
    assert_eq!(DriftCauseKind::Revised.as_str(), "revised");
    assert_eq!(DriftCauseKind::Added.as_str(), "added");
    assert_eq!(DriftCauseKind::Dropped.as_str(), "dropped");
}

fn arb_side() -> impl Strategy<Value = Vec<LineageViewEntry>> {
    prop::collection::vec((1u64..6, 1u64..5, 1usize..4), 0..10).prop_map(|raw| {
        raw.into_iter()
            .map(|(n, v, d)| entry(n, n * 100 + v, d))
            .collect()
    })
}

fn mirror(kind: DriftCauseKind) -> DriftCauseKind {
    match kind {
        DriftCauseKind::Added => DriftCauseKind::Dropped,
        DriftCauseKind::Dropped => DriftCauseKind::Added,
        DriftCauseKind::Revised => DriftCauseKind::Revised,
    }
}

proptest! {
    /// Swapping the two sides mirrors the comparison: Added <-> Dropped,
    /// before <-> after, Revised and the unchanged count stay.
    #[test]
    fn compare_lineage_is_mirror_symmetric(past in arb_side(), now in arb_side()) {
        let forward = compare_lineage(&past, &now);
        let backward = compare_lineage(&now, &past);
        prop_assert_eq!(forward.unchanged_sources, backward.unchanged_sources);
        prop_assert_eq!(forward.causes.len(), backward.causes.len());
        for f in &forward.causes {
            let b = backward
                .causes
                .iter()
                .find(|b| b.entity == f.entity)
                .expect("same entity on both sides");
            prop_assert_eq!(b.kind, mirror(f.kind));
            prop_assert_eq!(&b.before_versions, &f.after_versions);
            prop_assert_eq!(&b.after_versions, &f.before_versions);
        }
    }

    /// Every entity is reported at most once, is never unchanged, and causes
    /// come out sorted by (depth, entity).
    #[test]
    fn compare_lineage_reports_each_changed_entity_once(past in arb_side(), now in arb_side()) {
        let cmp = compare_lineage(&past, &now);
        let mut seen = std::collections::BTreeSet::new();
        for c in &cmp.causes {
            prop_assert!(seen.insert(c.entity), "entity reported twice");
            prop_assert_ne!(&c.before_versions, &c.after_versions);
        }
        let keys: Vec<_> = cmp.causes.iter().map(|c| (c.depth, c.entity)).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        prop_assert_eq!(keys, sorted);
        let entities: std::collections::BTreeSet<_> = past
            .iter()
            .chain(now.iter())
            .map(|e| e.reference.entity)
            .collect();
        prop_assert_eq!(cmp.causes.len() + cmp.unchanged_sources, entities.len());
    }
}
