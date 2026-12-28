//! Recheck schedule: `db.recheck_schedule` over the real write path, and
//! proptests against point-in-time reads and the patches as issued.
//!
//! Transaction time is the real clock, so a test plants the age of a fact by
//! backdating its `valid_from`, and moves time forward with a future `as_of`.
use std::time::Duration;

use proptest::prelude::*;

use super::*;
use crate::AletheiaDB;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::PropertyMapBuilder;
use crate::core::error::{Error, QueryError};
use crate::core::id::NodeId;
use crate::core::property::PropertyMap;
use crate::core::temporal::time;

const DAY: i64 = 86_400_000_000;

// ---- fixtures ----------------------------------------------------------

/// `days` after `origin`.
fn day(origin: Timestamp, days: i64) -> Timestamp {
    Timestamp::new(origin.wallclock() + days * DAY, 0).unwrap()
}

fn props(pairs: &[(&str, i64)]) -> PropertyMap {
    pairs
        .iter()
        .fold(PropertyMapBuilder::new(), |b, (k, v)| b.insert(k, *v))
        .build()
}

fn from(valid_from: Timestamp) -> WriteRequestOptions {
    WriteRequestOptions::new().with_valid_from(valid_from)
}

fn create(db: &AletheiaDB, pairs: &[(&str, i64)], valid_from: Timestamp) -> NodeId {
    db.write(|tx| tx.create_node_with_options("City", props(pairs), from(valid_from)))
        .unwrap()
}

fn patch(db: &AletheiaDB, id: NodeId, pairs: &[(&str, i64)], valid_from: Timestamp) {
    db.write(|tx| tx.update_node_with_options(id, props(pairs), from(valid_from)))
        .unwrap();
}

/// Ten cities that lasted 10, 20, ... 100 days, all gone now.
fn ten_lifespans(db: &AletheiaDB, now: Timestamp) {
    for k in 1..=10 {
        let start = day(now, -500);
        let id = create(db, &[("pop", 1)], start);
        db.retract_node(id, day(start, k * 10)).unwrap();
    }
}

fn cities() -> RecheckQuery {
    RecheckQuery::new(Cohort::NodeLabel("City".into()))
        .with_floor(0.55)
        .with_options(HalfLifeOptions::new().with_min_events(5))
}

fn pops() -> RecheckQuery {
    RecheckQuery {
        cohort: Cohort::NodeProperty {
            label: "City".into(),
            key: "pop".into(),
        },
        ..cities()
    }
}

/// `query` as it will read at `at`.
fn seen_at(mut query: RecheckQuery, at: Timestamp) -> RecheckQuery {
    query.options.as_of_transaction_time = Some(at);
    query
}

fn run(db: &AletheiaDB, query: &RecheckQuery) -> RecheckSchedule {
    db.recheck_schedule(query).unwrap()
}

fn last_write(db: &AletheiaDB, id: NodeId) -> (LineageRef, Timestamp) {
    let history = db.get_node_history(id).unwrap();
    let last = history.versions.last().unwrap();
    (
        LineageRef::new(id, last.version_id),
        last.temporal.transaction_time().start(),
    )
}

// ---- dates -------------------------------------------------------------

#[test]
fn a_fact_is_due_when_its_chance_of_lasting_reaches_the_floor() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    ten_lifespans(&db, now);
    let id = create(&db, &[("pop", 1)], day(now, -35));

    let r = run(&db, &cities());
    // Confirmed at age 35. Of the 7 lifespans longer than that, 3 pass 70 days,
    // and 3/7 is the first share at or below the floor.
    let (fact, confirmed_at) = last_write(&db, id);
    assert_eq!(
        r.items,
        [RecheckItem {
            fact,
            since: day(now, -35),
            confirmed_at,
            still_true: 1.0,
            due_at: day(now, 35),
        }]
    );
    assert_eq!((r.scheduled, r.overdue, r.unscheduled), (1, 0, 0));
    assert_eq!((r.stats.event_count, r.stats.censored_count), (10, 1));
    assert_eq!(r.stats.half_life, Some(Duration::from_hours(60 * 24)));
    assert_eq!((r.entities_skipped, r.erased), (0, 0));
    assert!(!r.stats.sampled);
}

#[test]
fn a_future_as_of_forecasts_what_will_be_overdue() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    ten_lifespans(&db, now);
    create(&db, &[("pop", 1)], day(now, -35));

    // The fact outlives 70 days here, so it counts among the survivors: 4 of
    // the 8 that passed 35 days pass 70.
    let before = run(&db, &seen_at(cities(), day(now, 34)));
    assert_eq!(before.overdue, 0);
    let after = run(&db, &seen_at(cities(), day(now, 36)));
    assert_eq!(after.overdue, 1);
    assert_eq!(after.items[0].due_at, day(now, 35));
    assert!((after.items[0].still_true - 0.5).abs() < 1e-9);
}

#[test]
fn an_old_fact_checked_today_is_not_overdue() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    ten_lifespans(&db, now);
    let id = create(&db, &[("pop", 1)], day(now, -95));

    // By age alone it is well past the cohort's half-life.
    let options = cities().options;
    let freshness = db.fact_freshness(id.into(), &options).unwrap();
    assert!(freshness.age_in_half_lives.unwrap() > 1.5);

    let r = run(&db, &cities());
    assert_eq!((r.scheduled, r.overdue), (1, 0));
    assert_eq!(r.items[0].still_true, 1.0);
    assert_eq!(r.items[0].due_at, day(now, 5));
}

#[test]
fn a_fact_older_than_every_known_lifespan_has_no_date() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    ten_lifespans(&db, now);
    create(&db, &[("pop", 1)], day(now, -400));
    let r = run(&db, &cities());
    assert_eq!((r.items.len(), r.scheduled, r.unscheduled), (0, 0, 1));
}

#[test]
fn too_little_data_schedules_nothing() {
    let db = AletheiaDB::new().unwrap();
    create(&db, &[("pop", 1)], day(time::now(), -35));
    let r = run(&db, &cities());
    assert!(r.stats.insufficient_data);
    assert_eq!((r.scheduled, r.unscheduled), (0, 1));
}

#[test]
fn earliest_due_come_first_and_the_limit_keeps_the_counts() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    ten_lifespans(&db, now);
    let young = create(&db, &[("pop", 1)], day(now, -5));
    let old = create(&db, &[("pop", 1)], day(now, -85));
    let twin = create(&db, &[("pop", 1)], day(now, -85));
    let facts =
        |r: &RecheckSchedule| -> Vec<EntityId> { r.items.iter().map(|i| i.fact.entity).collect() };
    let all = run(&db, &cities());
    assert_eq!(facts(&all), [old.into(), twin.into(), young.into()]);
    let one = run(&db, &cities().with_limit(1));
    assert_eq!((facts(&one), one.scheduled), (vec![old.into()], 3));
}

// ---- confirmation ------------------------------------------------------

#[test]
fn stating_a_value_again_confirms_it_and_ends_no_lifespan() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    ten_lifespans(&db, now);
    let id = create(&db, &[("pop", 1), ("area", 9)], day(now, -35));
    let first = last_write(&db, id);
    for query in [cities(), pops()] {
        assert_eq!(run(&db, &query).items[0].confirmed_at, first.1);
    }

    patch(&db, id, &[("pop", 1)], day(now, -5));
    let second = last_write(&db, id);
    assert_ne!(first, second);
    for query in [cities(), pops()] {
        let r = run(&db, &query);
        assert_eq!((r.items[0].fact, r.items[0].confirmed_at), second);
        assert_eq!(r.items[0].since, day(now, -35));
        assert_eq!((r.stats.event_count, r.stats.censored_count), (10, 1));
    }
}

#[test]
fn changing_another_property_does_not_confirm_this_one() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    ten_lifespans(&db, now);
    let id = create(&db, &[("pop", 1), ("area", 9)], day(now, -35));
    let first = last_write(&db, id);
    patch(&db, id, &[("area", 8)], day(now, -5));

    let pop = run(&db, &pops());
    assert_eq!((pop.items[0].fact, pop.items[0].confirmed_at), first);
    assert_eq!(pop.items[0].since, day(now, -35));
    // The whole record did change.
    let record = run(&db, &cities());
    assert_eq!(record.items[0].since, day(now, -5));
    assert_eq!(record.stats.event_count, 11);
}

#[test]
fn a_record_without_the_property_is_not_scheduled() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    ten_lifespans(&db, now);
    create(&db, &[("area", 9)], day(now, -35));
    let r = run(&db, &pops());
    assert_eq!((r.scheduled, r.unscheduled), (0, 0));
    assert_eq!(r.stats.observation_count, 10);
}

#[test]
fn removing_a_property_ends_its_lifespan() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    let id = create(&db, &[("pop", 1), ("area", 9)], day(now, -35));
    patch(&db, id, &[("area", 8)], day(now, -5));
    let mut versions = db.get_node_history(id).unwrap().versions;
    versions[1].properties = props(&[("area", 8)]);
    let tracked = Tracked {
        key: Some("pop"),
        skip: HashSet::new(),
    };
    let (found, standing) = lifespans(&versions, &tracked, now.wallclock());
    assert_eq!((found.len(), standing), (1, None));
    assert_eq!(found[0].observed, Observation::event(30 * DAY));
}

// ---- scope and bounds --------------------------------------------------

#[test]
fn edges_are_scheduled_by_type() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    let (a, b) = (
        create(&db, &[], day(now, -900)),
        create(&db, &[], day(now, -900)),
    );
    let road = |valid_from| {
        db.write(|tx| tx.create_edge_with_options(a, b, "ROAD", props(&[]), from(valid_from)))
            .unwrap()
    };
    for k in 1..=10 {
        let id = road(day(now, -500));
        db.retract_edge(id, day(now, k * 10 - 500)).unwrap();
    }
    let id = road(day(now, -35));
    let r = run(
        &db,
        &RecheckQuery {
            cohort: Cohort::EdgeType("ROAD".into()),
            ..cities()
        },
    );
    assert_eq!(r.scheduled, 1);
    assert_eq!(r.items[0].fact.entity, EntityId::Edge(id));
    assert_eq!(r.items[0].due_at, day(now, 35));
}

#[test]
fn the_entity_cap_counts_only_the_cohort() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    db.create_node("River", props(&[])).unwrap();
    create(&db, &[("pop", 1)], now);
    create(&db, &[("pop", 1)], now);
    let capped = |cap| {
        let mut query = cities();
        query.options.max_entities = cap;
        run(&db, &query).stats
    };
    assert_eq!((capped(1).sampled, capped(1).observation_count), (true, 1));
    assert_eq!((capped(2).sampled, capped(2).observation_count), (false, 2));
}

#[test]
fn an_entity_with_cold_history_is_skipped_and_counted() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    let id = create(&db, &[("pop", 1)], day(now, -35));
    patch(&db, id, &[("pop", 2)], day(now, -5));
    let first = db.get_node_history(id).unwrap().versions[0].version_id;
    db.historical.write().__test_remove_node_version(first);
    let r = run(&db, &cities());
    assert_eq!((r.entities_skipped, r.stats.observation_count), (1, 0));
}

#[test]
fn bad_arguments_are_refused() {
    let db = AletheiaDB::new().unwrap();
    let label = |l: &str| RecheckQuery::new(Cohort::NodeLabel(l.into()));
    let mut no_entities = cities();
    no_entities.options.max_entities = 0;
    let mut no_events = cities();
    no_events.options.min_events = 0;
    for (query, name) in [
        (cities().with_floor(0.0), "floor"),
        (cities().with_floor(1.0), "floor"),
        (cities().with_floor(f64::NAN), "floor"),
        (cities().with_limit(0), "limit"),
        (label(""), "cohort"),
        (no_entities, "max_entities"),
        (no_events, "min_events"),
    ] {
        let err = db.recheck_schedule(&query).unwrap_err();
        assert!(
            matches!(&err, Error::Query(QueryError::InvalidParameter { parameter, .. }) if parameter == name),
            "{name}: {err:?}"
        );
    }
    assert_eq!(label("City").floor, DEFAULT_RECHECK_FLOOR);
}

#[test]
fn an_erased_value_is_left_out() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now();
    let id = create(&db, &[("pop", 1), ("area", 9)], day(now, -35));
    patch(&db, id, &[("pop", 2)], day(now, -5));
    let history = db.get_node_history(id).unwrap();
    let erased = |value: &PropertyValue| value.as_int().is_some_and(|v| v < 9);
    let collect = |query: &RecheckQuery| {
        let mut scheduler = Scheduler::new(query, now.wallclock());
        scheduler.add(id.into(), history.clone(), erased);
        let r = scheduler.finish();
        (r.erased, r.stats.event_count, r.stats.censored_count)
    };
    // The record is one lifespan long once `pop` cannot be compared.
    assert_eq!(collect(&cities()), (1, 0, 1));
    assert_eq!(collect(&pops()), (1, 0, 0));
    let mut area = pops();
    area.cohort = Cohort::NodeProperty {
        label: "City".into(),
        key: "area".into(),
    };
    assert_eq!(collect(&area), (0, 0, 1));
}

// ---- model -------------------------------------------------------------

const KEYS: [&str; 2] = ["p", "q"];
/// The day the histories below are read at. Writes run past it.
const TODAY: i64 = 8;
const LAST_DAY: i64 = 12;

/// Lifespans of a fact given its value on each day from 0 through [`TODAY`],
/// and whether the last one still stands, with the day it began.
fn model(
    value_on: impl Fn(i64) -> Option<Vec<Option<i64>>>,
    alive: bool,
) -> (Vec<Observation>, Option<i64>) {
    let mut observations = Vec::new();
    let mut began = 0;
    for d in 0..TODAY {
        if value_on(d) != value_on(d + 1) {
            if value_on(d).is_some() {
                observations.push(Observation::event((d + 1 - began) * DAY));
            }
            began = d + 1;
        }
    }
    if value_on(TODAY).is_none() {
        return (observations, None);
    }
    observations.push(Observation::censored((TODAY - began) * DAY));
    (observations, alive.then_some(began))
}

type Patch = (i64, [Option<i64>; 2]);

fn patches() -> impl Strategy<Value = Vec<Patch>> {
    prop::collection::vec(
        (
            0..LAST_DAY,
            prop::array::uniform2(prop::option::of(0..2i64)),
        ),
        0..12,
    )
}

/// Apply `patches` to a node created with both keys 0 on day 0, then end it on
/// day `end` if that is allowed. Returns what each write stated, as
/// `(day, key, value)`, and whether the node is still there.
fn apply(
    db: &AletheiaDB,
    origin: Timestamp,
    patches: &[Patch],
    end: Option<i64>,
) -> (NodeId, Vec<(i64, usize, i64)>, bool) {
    let id = create(db, &[("p", 0), ("q", 0)], origin);
    let mut said = vec![(0, 0, 0), (0, 1, 0)];
    for (start, values) in patches {
        let current = db.get_node(id).unwrap().properties;
        let old = KEYS.map(|k| current.get(k).and_then(PropertyValue::as_int).unwrap());
        let new = [0, 1].map(|k| values[k].unwrap_or(old[k]));
        let pairs: Vec<_> = (0..2).filter_map(|k| Some((KEYS[k], values[k]?))).collect();
        patch(db, id, &pairs, day(origin, *start));
        for k in 0..2 {
            if new[k] != old[k] || new == old {
                said.push((*start, k, new[k]));
            }
        }
    }
    let ended = end.is_some_and(|d| db.retract_node(id, day(origin, d)).is_ok());
    (id, said, !ended)
}

fn measure(
    db: &AletheiaDB,
    id: NodeId,
    key: Option<&str>,
    today: Timestamp,
) -> (Vec<Observation>, Option<Standing>, EntityHistory) {
    let history = db.get_node_history(id).unwrap();
    let tracked = Tracked {
        key,
        skip: HashSet::new(),
    };
    let (found, standing) = lifespans(&history.versions, &tracked, today.wallclock());
    let observations = found.iter().map(|l| l.observed).collect();
    (observations, standing, history)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// The lifespans of a whole record are the runs of equal point-in-time
    /// reads, and the write that confirms it is the one those reads return.
    #[test]
    fn record_lifespans_match_point_in_time_reads(
        patches in patches(),
        end in prop::option::of(0..LAST_DAY + 2),
    ) {
        let db = AletheiaDB::new().unwrap();
        let origin = day(time::now(), -500);
        let today = day(origin, TODAY);
        let (id, _, alive) = apply(&db, origin, &patches, end);
        let read = time::now();
        let value_on = |d| {
            let node = db.get_node_at_time(id, day(origin, d), read).ok()?;
            Some(KEYS.map(|k| node.properties.get(k).and_then(PropertyValue::as_int)).to_vec())
        };

        let (observations, standing, history) = measure(&db, id, None, today);
        let (want, began) = model(value_on, alive);
        prop_assert_eq!(observations, want);
        prop_assert_eq!(standing.map(|s| s.since), began.map(|d| day(origin, d)));
        if let Some(standing) = standing {
            let visible = db.get_node_at_time(id, today, read).unwrap().current_version;
            prop_assert_eq!(
                Some(history.versions[standing.confirmed_by].version_id),
                db.node_fact_version(visible)
            );
        }
    }

    /// The lifespans of a property follow what the writes stated about it, not
    /// the values they carried along.
    #[test]
    fn property_lifespans_match_the_patches_as_issued(
        patches in patches(),
        end in prop::option::of(0..LAST_DAY + 2),
        key in 0..2usize,
    ) {
        let db = AletheiaDB::new().unwrap();
        let origin = day(time::now(), -500);
        let (id, said, alive) = apply(&db, origin, &patches, end);
        let value_on = |d| {
            if !alive && end.is_some_and(|end| d >= end) {
                return None;
            }
            let day = said.iter().filter(|s| s.1 == key && s.0 <= d).map(|s| s.0).max()?;
            let value = said.iter().rfind(|s| s.1 == key && s.0 == day)?.2;
            Some(vec![Some(value)])
        };

        let (observations, standing, _) = measure(&db, id, Some(KEYS[key]), day(origin, TODAY));
        let (want, began) = model(value_on, alive);
        prop_assert_eq!(observations, want);
        prop_assert_eq!(standing.map(|s| s.since), began.map(|d| day(origin, d)));
    }

    /// The due age is the first age at which the conditional survival is at or
    /// below the floor, and checking a fact later never makes it due sooner.
    #[test]
    fn due_age_is_the_first_age_at_the_floor(
        lives in prop::collection::vec((0..40i64, any::<bool>()), 1..40),
        ages in (0..40i64, 0..40i64),
        floor in 0.05..0.95f64,
    ) {
        let (confirmed, now) = (ages.0.min(ages.1), ages.0.max(ages.1));
        let mut observations: Vec<_> = lives
            .into_iter()
            .map(|(duration_micros, censored)| Observation { duration_micros, censored })
            .collect();
        // The fact itself is in the cohort, alive at `now`.
        observations.push(Observation::censored(now));
        let curve = super::super::kaplan_meier(&observations);
        let survival = |t: i64| {
            curve.steps.iter().take_while(|s| s.0 <= t).last().map_or(1.0, |s| s.1)
        };

        let (due, still_true) = due_age(&curve, confirmed, now, floor);
        let target = survival(confirmed) * floor;
        prop_assert_eq!(due, (0..=40).find(|&t| survival(t) <= target));
        prop_assert_eq!(still_true, survival(now) / survival(confirmed));
        prop_assert!(due.is_none_or(|d| d > confirmed));
        if let (Some(due), (Some(earlier), _)) = (due, due_age(&curve, 0, now, floor)) {
            prop_assert!(earlier <= due);
        }
    }
}
