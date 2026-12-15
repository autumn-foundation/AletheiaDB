use super::*;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::error::{Error, QueryError};
use crate::core::id::{EntityId, NodeId};
use crate::core::lineage::LineageRef;
use crate::core::property::PropertyMap;
use crate::core::provenance::Provenance;
use crate::core::temporal::{Timestamp, time};
use proptest::prelude::*;

fn approx(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "expected {b}, got {a}");
}

fn opts(confidence: f64) -> WriteRequestOptions {
    WriteRequestOptions::new().with_provenance(
        Provenance::builder()
            .confidence(confidence)
            .build()
            .unwrap(),
    )
}

/// Create a node with a declared confidence (or none), derived from `sources`.
fn mk(db: &AletheiaDB, confidence: Option<f64>, sources: &[LineageRef]) -> LineageRef {
    let options = confidence.map_or_else(WriteRequestOptions::new, opts);
    let (node_id, version) = db
        .create_node_with_options_and_lineage("Fact", PropertyMap::new(), options, sources)
        .unwrap();
    LineageRef::new(node_id, version)
}

fn node(reference: LineageRef) -> NodeId {
    match reference.entity {
        EntityId::Node(id) => id,
        EntityId::Edge(_) => panic!("fixture creates nodes only"),
    }
}

/// Supersede a root fact's declared confidence.
fn set_confidence(db: &AletheiaDB, reference: LineageRef, confidence: f64) {
    db.update_node_with_options(node(reference), PropertyMap::new(), opts(confidence))
        .unwrap();
}

fn whole_history(threshold: f64) -> TripwireQuery {
    TripwireQuery::new(
        threshold,
        Timestamp::new_unchecked(0, 0),
        Timestamp::new_unchecked(i64::MAX / 2, 0),
    )
}

fn crossing_for(report: &TripwireReport, reference: LineageRef) -> &ConfidenceCrossing {
    report
        .crossings
        .iter()
        .find(|c| c.fact == reference.entity)
        .unwrap_or_else(|| panic!("no crossing for {:?} in {report:#?}", reference.entity))
}

fn has_crossing(report: &TripwireReport, reference: LineageRef) -> bool {
    report.crossings.iter().any(|c| c.fact == reference.entity)
}

// ---- happy path: an upstream drop trips the derived fact ----

#[test]
fn falling_crossing_names_the_upstream_change() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, Some(0.9), &[]);
    let summary = mk(&db, None, &[source]);
    set_confidence(&db, source, 0.3);

    let report = db.confidence_tripwire(&whole_history(0.5)).unwrap();

    let c = crossing_for(&report, summary);
    assert_eq!(c.direction, CrossingDirection::Falling);
    approx(c.before, 0.9);
    approx(c.after, 0.3);
    approx(c.threshold, 0.5);
    assert_eq!(c.causes.len(), 1);
    assert_eq!(c.causes[0].change.entity_id, node(source).as_u64());
    assert_eq!(c.causes[0].depth, 1);
    assert_eq!(c.at, c.causes[0].change.transaction_time());

    // The source's own computed confidence also crossed: it is a depth-0 cause.
    let own = crossing_for(&report, source);
    assert_eq!(own.causes[0].depth, 0);
    assert_eq!(report.crossings.len(), 2);
    assert!(!report.truncated);
    assert!(report.next_cursor.is_none());
}

#[test]
fn retraction_drops_derived_fact_to_zero() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, Some(0.9), &[]);
    let b = mk(&db, Some(0.8), &[]);
    let merged = mk(&db, None, &[a, b]);
    db.retract_node(node(a), time::now()).unwrap();

    let report = db.confidence_tripwire(&whole_history(0.5)).unwrap();

    let c = crossing_for(&report, merged);
    assert_eq!(c.direction, CrossingDirection::Falling);
    approx(c.before, 0.8);
    approx(c.after, 0.0);
    assert!(c.has_retracted_inputs);
}

#[test]
fn deleted_upstream_drops_derived_fact_and_skips_itself() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, Some(0.9), &[]);
    let derived = mk(&db, None, &[a]);
    db.write(|tx| tx.delete_node(node(a))).unwrap();

    let report = db.confidence_tripwire(&whole_history(0.5)).unwrap();

    approx(crossing_for(&report, derived).after, 0.0);
    // A deleted fact is not a candidate for its own crossing.
    assert!(!has_crossing(&report, a));
}

// ---- boundaries ----

#[test]
fn a_move_that_stays_on_one_side_does_not_fire() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, Some(0.9), &[]);
    let _summary = mk(&db, None, &[source]);
    set_confidence(&db, source, 0.7);

    let report = db.confidence_tripwire(&whole_history(0.5)).unwrap();
    assert!(report.crossings.is_empty(), "{report:#?}");
    assert_eq!(report.changes_scanned, 3);
}

#[test]
fn landing_exactly_on_the_threshold_is_not_a_fall() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, Some(0.9), &[]);
    let summary = mk(&db, None, &[source]);
    set_confidence(&db, source, 0.5);

    let report = db.confidence_tripwire(&whole_history(0.5)).unwrap();
    assert!(!has_crossing(&report, summary));
}

#[test]
fn watch_selects_rising_falling_or_both() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, Some(0.3), &[]);
    let summary = mk(&db, None, &[source]);
    set_confidence(&db, source, 0.9);

    let falling = db
        .confidence_tripwire(&whole_history(0.5).with_watch(TripwireWatch::Falling))
        .unwrap();
    assert!(falling.crossings.is_empty());

    let rising = db
        .confidence_tripwire(&whole_history(0.5).with_watch(TripwireWatch::Rising))
        .unwrap();
    assert_eq!(
        crossing_for(&rising, summary).direction,
        CrossingDirection::Rising
    );

    let both = db
        .confidence_tripwire(&whole_history(0.5).with_watch(TripwireWatch::Both))
        .unwrap();
    assert!(has_crossing(&both, summary));
}

#[test]
fn transitive_descendant_reports_its_hop_depth() {
    let db = AletheiaDB::new().unwrap();
    let root = mk(&db, Some(0.9), &[]);
    let mid = mk(&db, None, &[root]);
    let top = mk(&db, None, &[mid]);
    set_confidence(&db, root, 0.1);

    let report = db.confidence_tripwire(&whole_history(0.5)).unwrap();
    assert_eq!(crossing_for(&report, mid).causes[0].depth, 1);
    assert_eq!(crossing_for(&report, top).causes[0].depth, 2);

    // max_depth bounds the walk and says so.
    let shallow = db
        .confidence_tripwire(&whole_history(0.5).with_max_depth(1))
        .unwrap();
    assert!(has_crossing(&shallow, mid));
    assert!(!has_crossing(&shallow, top));
    assert!(shallow.truncated);
}

#[test]
fn a_fact_citing_an_old_version_still_trips_on_a_later_change() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, Some(0.9), &[]);
    let summary = mk(&db, None, &[source]); // cites version 1
    set_confidence(&db, source, 0.8); // version 2: no crossing
    set_confidence(&db, source, 0.2); // version 3: crossing

    let report = db.confidence_tripwire(&whole_history(0.5)).unwrap();
    let c = crossing_for(&report, summary);
    approx(c.before, 0.8);
    approx(c.after, 0.2);
    let source_history = db.get_node_history(node(source)).unwrap();
    let v3 = source_history.versions.last().unwrap().version_id;
    assert_eq!(c.causes[0].change.version_id, v3.as_u64());
}

#[test]
fn a_fact_derived_after_the_change_does_not_trip() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, Some(0.9), &[]);
    let old_ref = source;
    set_confidence(&db, source, 0.2);
    // Derived from the old version, but only after the drop: it never held
    // a confidence above the line, so it did not cross.
    let late = mk(&db, None, &[old_ref]);

    let report = db.confidence_tripwire(&whole_history(0.5)).unwrap();
    assert!(!has_crossing(&report, late), "{report:#?}");
}

#[test]
fn a_fact_created_in_the_changing_transaction_does_not_trip() {
    let db = AletheiaDB::new().unwrap();
    // Created at 0.1 and raised to 0.9 in one transaction: there was no
    // "before", so it must not be reported as rising from an absent 0.0.
    db.write(|tx| {
        let id = tx.create_node_with_options("Fact", PropertyMap::new(), opts(0.1))?;
        tx.update_node_with_options(id, PropertyMap::new(), opts(0.9))
    })
    .unwrap();

    let report = db
        .confidence_tripwire(&whole_history(0.5).with_watch(TripwireWatch::Both))
        .unwrap();
    assert_eq!(report.changes_scanned, 2, "{report:#?}");
    assert!(report.crossings.is_empty(), "{report:#?}");
}

#[test]
fn one_transaction_moving_two_sources_is_one_crossing_with_two_causes() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, Some(0.9), &[]);
    let b = mk(&db, Some(0.9), &[]);
    let merged = mk(&db, None, &[a, b]);
    db.write(|tx| {
        tx.update_node_with_options(node(a), PropertyMap::new(), opts(0.1))?;
        tx.update_node_with_options(node(b), PropertyMap::new(), opts(0.2))
    })
    .unwrap();

    let report = db.confidence_tripwire(&whole_history(0.5)).unwrap();
    let merged_crossings: Vec<_> = report
        .crossings
        .iter()
        .filter(|c| c.fact == merged.entity)
        .collect();
    assert_eq!(merged_crossings.len(), 1, "{report:#?}");
    approx(merged_crossings[0].after, 0.1);
    let mut cause_ids: Vec<u64> = merged_crossings[0]
        .causes
        .iter()
        .map(|c| c.change.entity_id)
        .collect();
    cause_ids.sort_unstable();
    let mut expected = vec![node(a).as_u64(), node(b).as_u64()];
    expected.sort_unstable();
    assert_eq!(cause_ids, expected);
}

#[test]
fn the_window_excludes_changes_outside_it() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, Some(0.9), &[]);
    let _summary = mk(&db, None, &[source]);
    set_confidence(&db, source, 0.1);
    let after_drop = time::now();

    let query = TripwireQuery::new(0.5, after_drop, Timestamp::new_unchecked(i64::MAX / 2, 0));
    let report = db.confidence_tripwire(&query).unwrap();
    assert!(report.crossings.is_empty());
    assert_eq!(report.changes_scanned, 0);
}

#[test]
fn cursor_pages_add_up_to_one_full_scan() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, Some(0.9), &[]);
    let b = mk(&db, Some(0.9), &[]);
    let _da = mk(&db, None, &[a]);
    let _db_ = mk(&db, None, &[b]);
    set_confidence(&db, a, 0.1);
    set_confidence(&db, b, 0.1);

    let full = db.confidence_tripwire(&whole_history(0.5)).unwrap();

    let mut paged = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let mut query = whole_history(0.5).with_limit(1);
        if let Some(token) = cursor.take() {
            query = query.with_cursor(token);
        }
        let page = db.confidence_tripwire(&query).unwrap();
        assert!(page.changes_scanned <= 1);
        paged.extend(page.crossings);
        pages += 1;
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(pages, 6);
    assert_eq!(paged, full.crossings);
}

// ---- error surface ----

#[test]
fn threshold_outside_unit_interval_is_invalid_argument() {
    let db = AletheiaDB::new().unwrap();
    for bad in [f64::NAN, f64::INFINITY, -0.01, 1.01] {
        let err = db.confidence_tripwire(&whole_history(bad)).unwrap_err();
        assert!(
            matches!(err, Error::Query(QueryError::InvalidParameter { ref parameter, .. }) if parameter == "threshold"),
            "{bad}: {err:?}"
        );
    }
}

#[test]
fn inverted_window_is_rejected() {
    let db = AletheiaDB::new().unwrap();
    let query = TripwireQuery::new(
        0.5,
        Timestamp::new_unchecked(10, 0),
        Timestamp::new_unchecked(5, 0),
    );
    assert!(db.confidence_tripwire(&query).is_err());
}

#[test]
fn limit_is_clamped() {
    let query = whole_history(0.5).with_limit(0);
    assert_eq!(query.effective_limit(), 1);
    let query = whole_history(0.5).with_limit(usize::MAX);
    assert_eq!(query.effective_limit(), MAX_TRIPWIRE_SCAN_LIMIT);
    assert_eq!(whole_history(0.5).limit, DEFAULT_TRIPWIRE_SCAN_LIMIT);
}

// ---- the crossing rule, as a pure function ----

#[test]
fn classify_crossing_table() {
    use CrossingDirection::{Falling, Rising};
    let w = TripwireWatch::Both;
    assert_eq!(classify_crossing(0.9, 0.3, 0.5, w), Some(Falling));
    assert_eq!(classify_crossing(0.5, 0.49, 0.5, w), Some(Falling));
    assert_eq!(classify_crossing(0.3, 0.9, 0.5, w), Some(Rising));
    assert_eq!(classify_crossing(0.49, 0.5, 0.5, w), Some(Rising));
    assert_eq!(classify_crossing(0.9, 0.5, 0.5, w), None);
    assert_eq!(classify_crossing(0.1, 0.2, 0.5, w), None);
    assert_eq!(
        classify_crossing(0.9, 0.3, 0.5, TripwireWatch::Rising),
        None
    );
    assert_eq!(
        classify_crossing(0.3, 0.9, 0.5, TripwireWatch::Falling),
        None
    );
}

#[test]
fn hlc_predecessor_is_the_instant_just_before() {
    let t = Timestamp::new_unchecked(100, 3);
    assert_eq!(just_before(t), Timestamp::new_unchecked(100, 2));
    let t = Timestamp::new_unchecked(100, 0);
    assert_eq!(just_before(t), Timestamp::new_unchecked(99, u32::MAX));
    let t = Timestamp::new_unchecked(0, 0);
    assert_eq!(just_before(t), t);
}

#[test]
fn direction_strings_are_stable() {
    assert_eq!(CrossingDirection::Falling.as_str(), "falling");
    assert_eq!(CrossingDirection::Rising.as_str(), "rising");
}

proptest! {
    /// Spec: a reported crossing always straddles the line, in its direction,
    /// and never fires when both values sit on the same side.
    #[test]
    fn crossing_always_straddles_the_threshold(
        before in 0.0f64..=1.0,
        after in 0.0f64..=1.0,
        threshold in 0.0f64..=1.0,
    ) {
        match classify_crossing(before, after, threshold, TripwireWatch::Both) {
            Some(CrossingDirection::Falling) => {
                prop_assert!(before >= threshold && after < threshold);
                prop_assert!(before > after);
            }
            Some(CrossingDirection::Rising) => {
                prop_assert!(before < threshold && after >= threshold);
                prop_assert!(before < after);
            }
            None => prop_assert_eq!(before >= threshold, after >= threshold),
        }
    }

    /// Spec: `Both` is exactly the union of `Falling` and `Rising`.
    #[test]
    fn both_is_the_union_of_the_two_watches(
        before in 0.0f64..=1.0,
        after in 0.0f64..=1.0,
        threshold in 0.0f64..=1.0,
    ) {
        let both = classify_crossing(before, after, threshold, TripwireWatch::Both);
        let falling = classify_crossing(before, after, threshold, TripwireWatch::Falling);
        let rising = classify_crossing(before, after, threshold, TripwireWatch::Rising);
        prop_assert_eq!(both, falling.or(rising));
        prop_assert!(falling.is_none() || rising.is_none());
    }
}

// ---- Issue #4042: a fact behind a correction ----

/// `C` cites `B@v1`; `B` is corrected with `A` as its justification, then `A`
/// is retracted. `C` crosses with `A`'s retraction as the cause, two hops
/// away.
#[test]
fn a_fact_citing_an_old_version_of_a_corrected_intermediate_trips() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, Some(0.9), &[]);
    let b = mk(&db, Some(0.8), &[]);
    let c = mk(&db, None, &[b]);
    db.update_node_with_lineage(node(b), PropertyMap::new(), &[a])
        .unwrap();
    let since = time::now();
    db.retract_node(node(a), time::now()).unwrap();

    let report = db
        .confidence_tripwire(&TripwireQuery::new(0.5, since, time::now()))
        .unwrap();

    let crossing = crossing_for(&report, c);
    approx(crossing.before, 0.9);
    approx(crossing.after, 0.0);
    assert_eq!(crossing.causes.len(), 1);
    assert_eq!(crossing.causes[0].change.entity_id, node(a).as_u64());
    assert_eq!(crossing.causes[0].depth, 2);
    assert!(has_crossing(&report, b));
}
