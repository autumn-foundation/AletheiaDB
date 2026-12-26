//! Nowcast: `db.nowcast` over the real write path on a simulated clock, and
//! proptests against the patches as issued, past answers, and the
//! inverse-probability form of the estimator.
use proptest::prelude::*;

use super::*;
use crate::AletheiaDB;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::PropertyMapBuilder;
use crate::core::error::{Error, QueryError};
use crate::core::id::NodeId;
use crate::core::property::PropertyMap;
use crate::simulation::clock::SimulatedClock;

const DAY: i64 = 86_400_000_000;
const T0: i64 = 1_000_000_000_000_000;

// ---- fixtures ----------------------------------------------------------

fn day(d: i64) -> Timestamp {
    Timestamp::new(T0 + d * DAY, 0).unwrap()
}

fn props(pairs: &[(&str, i64)]) -> PropertyMap {
    pairs
        .iter()
        .fold(PropertyMapBuilder::new(), |b, (k, v)| b.insert(k, *v))
        .build()
}

fn from(d: i64) -> WriteRequestOptions {
    WriteRequestOptions::new().with_valid_from(day(d))
}

fn create(db: &AletheiaDB, d: i64) -> NodeId {
    db.write(|tx| tx.create_node_with_options("Incident", props(&[("sev", 1)]), from(d)))
        .unwrap()
}

fn patch(db: &AletheiaDB, id: NodeId, pairs: &[(&str, i64)], d: i64) {
    db.write(|tx| tx.update_node_with_options(id, props(pairs), from(d)))
        .unwrap();
}

/// Record facts given as `(day it began, days until it was recorded)`, up to
/// the end of day `today`, where the clock stays.
fn record(db: &AletheiaDB, clock: &mut SimulatedClock, facts: &[(i64, i64)], today: i64) {
    let mut writes: Vec<_> = facts.iter().map(|&(d, lag)| (d + lag, d)).collect();
    writes.sort_unstable();
    for (at, began) in writes {
        if at <= today {
            clock.jump_to(day(at).wallclock());
            create(db, began);
        }
    }
    clock.jump_to(day(today).wallclock());
}

/// Ten facts a day: four recorded at once, three the next day, two after three
/// days and one after six.
fn ten_a_day(days: i64) -> Vec<(i64, i64)> {
    (0..days)
        .flat_map(|d| [0, 0, 0, 0, 1, 1, 1, 3, 3, 6].map(|lag| (d, lag)))
        .collect()
}

fn label() -> Cohort {
    Cohort::NodeLabel("Incident".into())
}

fn sev() -> Cohort {
    Cohort::NodeProperty {
        label: "Incident".into(),
        key: "sev".into(),
    }
}

/// The facts of `cohort` that began on days `first` up to but not `end`.
fn window(cohort: Cohort, first: i64, end: i64) -> NowcastQuery {
    NowcastQuery::new(cohort, day(first), day(end))
        .with_options(HalfLifeOptions::new().with_min_events(5))
}

fn run(db: &AletheiaDB, query: &NowcastQuery) -> Nowcast {
    db.nowcast(query).unwrap()
}

fn assert_close(got: f64, want: f64) {
    assert!((got - want).abs() < 1e-9, "got {got}, want {want}");
}

// ---- the estimate ------------------------------------------------------

#[test]
fn a_recent_count_is_corrected_for_what_is_on_its_way() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    record(&db, &mut clock, &ten_a_day(40), 39);

    // Days 36 to 38: 9 + 7 + 7 of 30 recorded by day 39.
    let r = run(&db, &window(label(), 36, 39));
    assert_eq!(r.recorded, 23);
    let estimate = r.estimate.unwrap();
    assert_close(estimate.expected, 30.0);
    assert_eq!(estimate.measured_to, day(39));
    let variance = 9.0 * 0.1 / 0.81 + 14.0 * 0.3 / 0.49;
    assert_close(estimate.std_error, f64::sqrt(variance));

    let lags = r.lags.unwrap();
    let days: Vec<i64> = lags.steps.iter().map(|s| s.0 / DAY).collect();
    assert_eq!(days, [0, 1, 3, 6]);
    for (step, share) in lags.steps.iter().zip([0.4, 0.7, 0.9, 1.0]) {
        assert_close(step.1, share);
    }
    // 95% takes six days.
    assert_eq!(r.settled_at, Some(day(45)));
    assert_eq!((r.predating, r.beyond_horizon, r.sampled), (0, 0, false));
    assert_eq!((r.entities_skipped, r.erased), (0, 0));

    let later = run(&db, &window(label(), 36, 39).with_settled_share(0.7));
    assert_eq!(later.settled_at, Some(day(40)));
}

#[test]
fn a_window_everything_has_arrived_for_is_left_alone() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    record(&db, &mut clock, &ten_a_day(40), 39);
    let r = run(&db, &window(label(), 10, 20));
    let estimate = r.estimate.unwrap();
    assert_eq!((r.recorded, estimate.expected), (100, 100.0));
    assert_eq!(estimate.std_error, 0.0);
    assert!(r.settled_at.unwrap() < day(39));
}

#[test]
fn an_empty_window_is_zero_only_once_it_has_settled() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    let mut facts = ten_a_day(40);
    facts.retain(|&(d, _)| d != 20 && d != 33 && d != 37);
    record(&db, &mut clock, &facts, 39);

    let old = run(&db, &window(label(), 20, 21));
    assert_eq!((old.recorded, old.estimate.unwrap().expected), (0, 0.0));
    let recent = run(&db, &window(label(), 37, 38));
    assert_eq!((recent.recorded, recent.estimate), (0, None));
    assert_eq!(recent.settled_at, Some(day(44)));
    // The longest lag is six days, and the end is excluded: this window has
    // settled on day 39 to the microsecond, and one a microsecond longer has not.
    let ending = |micros| {
        let mut query = window(label(), 32, 33);
        query.from = Timestamp::new(day(33).wallclock() - 1, 0).unwrap();
        query.to = Timestamp::new(day(33).wallclock() + micros, 0).unwrap();
        run(&db, &query).estimate.map(|e| e.expected)
    };
    assert_eq!((ending(1), ending(2)), (Some(0.0), None));
}

#[test]
fn the_estimate_stops_where_nothing_is_ever_on_record() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    // Two a day, two or four days late. The first record is on day 2.
    let facts: Vec<_> = (0..30).flat_map(|d| [(d, 2), (d, 4)]).collect();
    record(&db, &mut clock, &facts, 29);

    let r = run(&db, &window(label(), 20, 29));
    // Days 20 to 25 are all in, and 26 and 27 are half in.
    assert_eq!((r.recorded, r.predating), (14, 4));
    let estimate = r.estimate.unwrap();
    assert_close(estimate.expected, 16.0);
    assert_eq!(estimate.measured_to.wallclock(), day(27).wallclock() + 1);

    let blind = run(&db, &window(label(), 28, 29));
    assert_eq!((blind.recorded, blind.estimate), (0, None));
}

#[test]
fn too_few_facts_give_a_count_and_no_estimate() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    record(&db, &mut clock, &[(0, 0), (1, 0), (2, 1), (3, 0)], 5);
    let r = run(&db, &window(label(), 0, 5));
    assert_eq!((r.recorded, r.learned_from), (4, 4));
    assert_eq!((r.estimate, r.settled_at), (None, None));
    assert_eq!((r.lags, r.horizon), (None, None));
}

#[test]
fn lags_too_long_to_measure_are_counted_and_left_out() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    // One very late fact among the first. Only four others are as old.
    let mut facts = vec![(0, 0), (0, 0), (0, 0), (0, 0), (0, 30)];
    facts.extend((1..31).map(|d| (d, 0)));
    record(&db, &mut clock, &facts, 30);
    let with = |min_events| {
        let mut query = window(label(), 0, 30);
        query.options.min_events = min_events;
        run(&db, &query)
    };

    let short = with(6);
    assert_eq!((short.learned_from, short.beyond_horizon), (35, 1));
    assert_eq!(short.horizon, Some(Duration::from_hours(29 * 24)));
    assert_eq!(short.lags.unwrap().steps, [(0, 1.0)]);
    assert_eq!(
        (short.recorded, short.estimate.unwrap().expected),
        (34, 34.0)
    );

    let long = with(5);
    assert_eq!((long.beyond_horizon, long.recorded), (0, 34));
    assert_close(long.lags.unwrap().steps[0].1, 0.8);
}

#[test]
fn facts_older_than_the_first_record_are_not_late() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    let mut facts: Vec<_> = (1..50).map(|d| (-d, d)).collect();
    facts.extend(ten_a_day(40));
    record(&db, &mut clock, &facts, 39);
    let r = run(&db, &window(label(), 36, 39));
    assert_eq!((r.predating, r.recorded), (49, 23));
    assert_close(r.estimate.unwrap().expected, 30.0);
    // They still count in a window of their own.
    assert_eq!(run(&db, &window(label(), -10, 0)).recorded, 10);
}

#[test]
fn a_lag_with_no_known_share_is_not_the_shortest() {
    // Both facts old enough to tell took two days, so the one recorded at once
    // stands for nothing.
    let curve = lag_curve(&[(0, 0), (2, 3), (2, 3)]);
    assert_eq!(curve.steps, [(0, 0.0), (2, 1.0)]);
    assert_eq!(curve.shortest(), Some(2));
}

// ---- what a fact is ----------------------------------------------------

#[test]
fn a_property_fact_is_a_change_dated_by_its_first_record() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    let id = create(&db, 0);
    let mut write = |at: i64, pairs: &[(&str, i64)], d: i64| {
        clock.jump_to(day(at).wallclock());
        patch(&db, id, pairs, d);
    };
    write(10, &[("sev", 2)], 8); // a change, two days late
    write(11, &[("sev", 3)], 8); // corrected: still first heard on day 10
    write(12, &[("sev", 3)], 12); // restated
    write(13, &[("owner", 7)], 13); // another property
    write(14, &[("sev", 9)], 4); // a change nobody had noticed, ten days late

    let history = db.get_node_history(id).unwrap();
    let said = |began, recorded| (day(began), day(recorded).wallclock());
    let found = |key, as_of| -> Vec<(Timestamp, i64)> {
        arrivals(&history, key, as_of)
            .iter()
            .map(|a| (a.began, a.recorded.wallclock()))
            .collect()
    };
    let changes = [said(0, 0), said(4, 14), said(8, 10)];
    assert_eq!(found(Some("sev"), None), changes);
    assert_eq!(found(Some("owner"), None), [said(13, 13)]);
    assert_eq!(found(None, None), [said(0, 0)]);
    assert_eq!(found(Some("sev"), Some(day(13))), [changes[0], changes[2]]);
}

#[test]
fn a_fact_that_ended_still_began_and_one_taken_back_did_not() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    record(&db, &mut clock, &[(0, 0), (1, 0), (2, 0), (3, 0)], 5);
    let nodes = db.get_nodes_by_label("Incident");
    let began_on = |d: i64| {
        nodes
            .iter()
            .map(|node| node.id)
            .find(|&id| {
                let first = &db.get_node_history(id).unwrap().versions[0];
                first.temporal.valid_time().start() == day(d)
            })
            .unwrap()
    };
    db.write(|tx| tx.delete_node(began_on(1))).unwrap();
    db.retract_node(began_on(2), day(4)).unwrap();
    db.retract_node(began_on(3), day(3)).unwrap();
    for cohort in [label(), sev()] {
        assert_eq!(run(&db, &window(cohort, 0, 5)).recorded, 3);
    }
}

#[test]
fn edges_are_counted_by_type() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    let (a, b) = (create(&db, 0), create(&db, 0));
    for (kind, d) in [("HIT", 1), ("HIT", 2), ("MISS", 2)] {
        clock.jump_to(day(d).wallclock());
        db.write(|tx| tx.create_edge_with_options(a, b, kind, props(&[]), from(d)))
            .unwrap();
    }
    clock.jump_to(day(3).wallclock());
    let r = run(&db, &window(Cohort::EdgeType("HIT".into()), 0, 3));
    assert_eq!(r.recorded, 2);
}

#[test]
fn a_planned_fact_is_no_evidence_until_it_begins() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    create(&db, 0);
    create(&db, 2);
    clock.jump_to(day(1).wallclock());
    assert_eq!(run(&db, &window(label(), 0, 1)).learned_from, 1);
    clock.jump_to(day(3).wallclock());
    let mut query = window(label(), 0, 3);
    query.options.min_events = 2;
    let r = run(&db, &query);
    assert_eq!((r.recorded, r.learned_from), (2, 2));
    // Recorded ahead of time reads as no lag at all.
    assert_eq!(r.lags.unwrap().steps, [(0, 1.0)]);
}

// ---- scope and bounds --------------------------------------------------

#[test]
fn a_future_as_of_reads_as_now() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    record(&db, &mut clock, &ten_a_day(20), 19);
    let mut query = window(label(), 15, 19);
    let now = run(&db, &query);
    query.options.as_of_transaction_time = Some(day(100));
    assert_eq!(run(&db, &query), now);
}

#[test]
fn a_capped_scan_and_cold_history_are_reported() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    record(&db, &mut clock, &[(0, 0), (1, 0)], 5);
    let mut query = window(label(), 0, 5);
    query.options.max_entities = 1;
    let r = run(&db, &query);
    assert_eq!((r.sampled, r.recorded), (true, 1));

    let id = db.get_nodes_by_label("Incident")[0].id;
    patch(&db, id, &[("sev", 2)], 5);
    let first = db.get_node_history(id).unwrap().versions[0].version_id;
    db.historical.write().__test_remove_node_version(first);
    let r = run(&db, &window(label(), 0, 5));
    assert_eq!((r.sampled, r.recorded, r.entities_skipped), (false, 1, 1));
}

#[test]
fn an_erased_value_hides_only_its_own_changes() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    let id = create(&db, 0);
    let history = db.get_node_history(id).unwrap();
    clock.jump_to(day(1).wallclock());
    let count = |cohort| {
        let query = window(cohort, 0, 1);
        let mut caster = Caster::new(&query, day(1).wallclock());
        caster.add(&history, |_| true);
        let r = caster.finish().unwrap();
        (r.erased, r.recorded)
    };
    assert_eq!(count(sev()), (1, 0));
    assert_eq!(count(label()), (0, 1));
}

#[test]
fn bad_arguments_are_refused() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    clock.jump_to(day(9).wallclock());
    let with = |options| window(label(), 0, 9).with_options(options);
    for (query, name) in [
        (window(label(), 5, 5), "from"),
        (window(label(), 0, 10), "to"),
        (
            with(HalfLifeOptions::new().with_as_of_transaction_time(day(8))),
            "to",
        ),
        (
            window(label(), 0, 9).with_settled_share(0.0),
            "settled_share",
        ),
        (
            window(label(), 0, 9).with_settled_share(1.1),
            "settled_share",
        ),
        (
            window(label(), 0, 9).with_settled_share(f64::NAN),
            "settled_share",
        ),
        (window(Cohort::NodeLabel(String::new()), 0, 9), "cohort"),
        (
            with(HalfLifeOptions::new().with_max_entities(0)),
            "max_entities",
        ),
        (
            with(HalfLifeOptions::new().with_min_events(0)),
            "min_events",
        ),
    ] {
        let err = db.nowcast(&query).unwrap_err();
        assert!(
            matches!(&err, Error::Query(QueryError::InvalidParameter { parameter, .. }) if parameter == name),
            "{name}: {err:?}"
        );
    }
    let default = NowcastQuery::new(label(), day(0), day(9));
    assert_eq!(default.settled_share, DEFAULT_SETTLED_SHARE);
    assert_eq!(run(&db, &default.with_settled_share(1.0)).recorded, 0);
}

// ---- models ------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// The curve and the corrected counts are the two halves of one estimate.
    /// Weight each fact by one over the share heard at its age, and that gives
    /// how old facts are; weight each by one over the share old enough for its
    /// lag, and that must give back the curve and the same total.
    #[test]
    fn the_curve_agrees_with_its_own_corrected_counts(
        raw in prop::collection::vec((0..12i64, 0..12i64), 1..60),
    ) {
        let facts: Vec<_> = raw.iter().map(|&(lag, more)| (lag, lag + more)).collect();
        let curve = lag_curve(&facts);
        prop_assert_eq!(curve.steps.last().unwrap().1, 1.0);
        prop_assert!(curve.steps.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 <= w[1].1));
        // A share of zero means nothing links the short lags to the long ones,
        // and no weight exists.
        prop_assume!(curve.steps[0].1 > 1e-9);
        let by_age: Vec<f64> = facts.iter().map(|f| 1.0 / curve.heard_within(f.1)).collect();
        let total: f64 = by_age.iter().sum();
        let old_enough = |lag: i64| -> f64 {
            let old = facts.iter().zip(&by_age).filter(|(f, _)| f.1 >= lag);
            old.map(|(_, w)| w).sum::<f64>() / total
        };
        let within = |t: i64| -> f64 {
            let soon = facts.iter().filter(|f| f.0 <= t);
            soon.map(|f| 1.0 / old_enough(f.0)).sum()
        };
        prop_assert!((within(12) / total - 1.0).abs() < 1e-9);
        for t in 0..12 {
            prop_assert!((curve.heard_within(t) - within(t) / total).abs() < 1e-9);
        }
    }

    /// With nothing cut off, the curve is the plain share within each lag.
    #[test]
    fn old_facts_give_the_plain_share(lags in prop::collection::vec(0..12i64, 1..60)) {
        let facts: Vec<_> = lags.iter().map(|&lag| (lag, 12)).collect();
        let curve = lag_curve(&facts);
        for t in 0..12 {
            let plain = lags.iter().filter(|&&l| l <= t).count() as f64 / lags.len() as f64;
            prop_assert!((curve.heard_within(t) - plain).abs() < 1e-9);
        }
        for share in [0.3, 0.8] {
            let want = (0..12).find(|&t| curve.heard_within(t) >= share);
            prop_assert_eq!(curve.lag_for(share), want);
        }
    }

    /// Property facts follow the patches as issued, whatever they carried along,
    /// and a nowcast as of a past time is the one that was given then.
    #[test]
    fn facts_match_the_patches_and_past_answers_replay(
        // (entity, valid day behind or ahead of the write, value, end it)
        ops in prop::collection::vec((0..3usize, -6..3i64, 0..3i64, 0..12u8), 1..30),
    ) {
        let mut clock = SimulatedClock::new(T0);
        let _guard = clock.inject();
        let db = AletheiaDB::new().unwrap();
        // Per entity: the head's (day, value), each fact's first record, and
        // where it ended.
        type Model = ((i64, i64), BTreeMap<i64, i64>, Option<i64>);
        let mut models: [Option<(NodeId, Model)>; 3] = Default::default();
        let mut given = Vec::new();
        for (step, (who, offset, value, end)) in ops.into_iter().enumerate() {
            let today = i64::try_from(step).unwrap() + 1;
            clock.jump_to(day(today).wallclock());
            let began = today + offset;
            match &mut models[who] {
                None => {
                    let id = db.write(|tx| tx.create_node_with_options(
                        "Incident", props(&[("sev", value)]), from(began))).unwrap();
                    let facts = BTreeMap::from([(began, today)]);
                    models[who] = Some((id, ((began, value), facts, None)));
                }
                Some((_, (_, _, Some(_)))) => {}
                Some((id, (head, _, ended))) if end == 0 => {
                    if began >= head.0 && db.retract_node(*id, day(began)).is_ok() {
                        *ended = Some(began);
                    }
                }
                Some((id, (head, facts, _))) => {
                    let write = db.write(|tx| tx.update_node_with_options(
                        *id, props(&[("sev", value)]), from(began)));
                    if write.is_ok() {
                        if value != head.1 {
                            facts.entry(began).or_insert(today);
                        }
                        if began >= head.0 {
                            *head = (began, value);
                        }
                    }
                }
            }
            for cohort in [label(), sev()] {
                let mut query = window(cohort, today - 6, today);
                query.options.min_events = 2;
                let answer = run(&db, &query);
                if let Some(estimate) = &answer.estimate {
                    prop_assert!(estimate.expected >= answer.recorded as f64);
                }
                // Past every write of this instant.
                let read = Timestamp::new(day(today).wallclock(), 1_000).unwrap();
                query.options.as_of_transaction_time = Some(read);
                given.push((query, answer));
            }
        }

        for (id, (_, facts, ended)) in models.into_iter().flatten() {
            let history = db.get_node_history(id).unwrap();
            let got: Vec<_> = arrivals(&history, Some("sev"), None)
                .iter()
                .map(|a| (a.began, a.recorded.wallclock()))
                .collect();
            let want: Vec<_> = facts
                .into_iter()
                .filter(|f| ended.is_none_or(|end| f.0 < end))
                .map(|(began, at)| (day(began), day(at).wallclock()))
                .collect();
            prop_assert_eq!(got, want);
        }
        for (query, answer) in given {
            prop_assert_eq!(run(&db, &query), answer);
        }
    }
}
