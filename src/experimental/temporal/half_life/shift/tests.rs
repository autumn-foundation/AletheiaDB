//! Volatility shift: the comparison against a published trial, a brute-force
//! model and planted rates, and `db.volatility_shift` over the real write path
//! on a simulated clock.
use std::collections::BTreeMap;

use proptest::prelude::*;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

use super::super::Observation;
use super::*;
use crate::AletheiaDB;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::PropertyMapBuilder;
use crate::core::error::{Error, QueryError};
use crate::core::id::NodeId;
use crate::core::property::PropertyMap;
use crate::simulation::clock::SimulatedClock;

const T0: i64 = 1_000_000_000_000_000;

// ---- fixtures ----------------------------------------------------------

fn day(d: i64) -> Timestamp {
    Timestamp::new(T0 + d * DAY_MICROS, 0).unwrap()
}

fn days(d: u64) -> Duration {
    Duration::from_hours(24 * d)
}

fn props(v: i64) -> PropertyMap {
    PropertyMapBuilder::new().insert("price", v).build()
}

fn from(d: i64) -> WriteRequestOptions {
    WriteRequestOptions::new().with_valid_from(day(d))
}

/// Move the clock to day `at` and set the price as of day `began`.
fn set(
    db: &AletheiaDB,
    clock: &mut SimulatedClock,
    id: Option<NodeId>,
    at: i64,
    (began, v): (i64, i64),
) -> NodeId {
    clock.jump_to(day(at).wallclock());
    db.write(|tx| match id {
        None => tx.create_node_with_options("Product", props(v), from(began)),
        Some(id) => tx
            .update_node_with_options(id, props(v), from(began))
            .map(|()| id),
    })
    .unwrap()
}

/// Ten products whose price changes on each of `changes`, all from day 0.
fn ten_products(db: &AletheiaDB, clock: &mut SimulatedClock, changes: &[i64]) -> Vec<NodeId> {
    let ids: Vec<_> = (0..10).map(|_| set(db, clock, None, 0, (0, 0))).collect();
    for (v, &d) in (1..).zip(changes) {
        for &id in &ids {
            set(db, clock, Some(id), d, (d, v));
        }
    }
    ids
}

fn price() -> Cohort {
    Cohort::NodeProperty {
        label: "Product".into(),
        key: "price".into(),
    }
}

fn split_on(d: i64) -> VolatilityShiftQuery {
    VolatilityShiftQuery::new(price(), day(d))
}

fn run(db: &AletheiaDB, query: &VolatilityShiftQuery) -> VolatilityShift {
    db.volatility_shift(query).unwrap()
}

fn assert_close(got: f64, want: f64, by: f64) {
    assert!((got - want).abs() < by, "got {got}, want {want}");
}

/// A side of facts given as `(entry age, exit age, whether it changed)`.
fn side(facts: &[(i64, i64, bool)]) -> Side {
    let mut side = Side {
        entries: facts.iter().map(|f| f.0).collect(),
        exits: facts.iter().map(|f| f.1).collect(),
        changes: facts.iter().filter(|f| f.2).map(|f| f.1).collect(),
        ..Side::default()
    };
    side.sort();
    side
}

fn z(c: &Comparison, after: &Side) -> f64 {
    (after.changes.len() as f64 - c.expected_after) / c.variance.sqrt()
}

// ---- the comparison ----------------------------------------------------

/// Freireich et al. (1963), weeks in remission: the usual worked example of the
/// log-rank test. Published: 19.25 and 10.75 expected, chi-square 16.79, medians
/// 23 and 8 weeks.
#[test]
fn a_published_trial_gives_the_published_answer() {
    let drug = [6, 6, 6, 7, 10, 13, 16, 22, 23].map(|t| (0, t, true));
    let still = [6, 9, 10, 11, 17, 19, 20, 25, 32, 32, 34, 35].map(|t| (0, t, false));
    let drug = side(&[&drug[..], &still[..]].concat());
    let placebo = side(
        &[
            1, 1, 2, 2, 3, 4, 4, 5, 5, 8, 8, 8, 8, 11, 11, 12, 12, 15, 17, 22, 23,
        ]
        .map(|t| (0, t, true)),
    );
    let c = compare(&drug, &placebo);
    assert_close(c.expected_before, 19.25, 0.005);
    assert_close(c.expected_after, 10.75, 0.005);
    assert_close(z(&c, &placebo).powi(2), 16.79, 0.005);
    assert_eq!((drug.median(), placebo.median()), (Some(23), Some(8)));
}

#[test]
fn the_median_is_where_exactly_half_have_changed() {
    let median = |facts: &[_]| side(facts).median();
    assert_eq!(median(&[(0, 3, true), (0, 9, true)]), Some(3));
    assert_eq!(median(&[(0, 3, true), (0, 9, false), (0, 9, false)]), None);
}

/// How often facts of an age change: often while new, then hardly ever.
fn settling(age: i64) -> f64 {
    if age < 10 { 0.08 } else { 0.004 }
}

/// Fifty facts replaced as they change, over 400 days split at 200. Rates after
/// the split are `factor` times those before.
fn simulate(rng: &mut SmallRng, factor: f64) -> (Side, Side) {
    let (mut before, mut after) = (Side::default(), Side::default());
    for _ in 0..50 {
        let mut since = 0;
        for t in 1..=400 {
            let rate = settling(t - since - 1) * if t > 200 { factor } else { 1.0 };
            let changed = rng.random_bool(rate);
            if changed || t == 400 {
                let lasted = (t - since) * DAY_MICROS;
                let lifespan = Lifespan {
                    since: day(since),
                    recorded: day(since),
                    observed: if changed {
                        Observation::event(lasted)
                    } else {
                        Observation::censored(lasted)
                    },
                    stated_by: 0,
                    changed_by: None,
                };
                before.add(&lifespan, i64::MIN, day(200).wallclock());
                after.add(&lifespan, day(200).wallclock(), day(400).wallclock());
                since = t;
            }
        }
    }
    before.sort();
    after.sort();
    (before, after)
}

#[test]
fn a_steady_kind_rarely_alarms_though_its_facts_settle() {
    let mut rng = SmallRng::seed_from_u64(7);
    let (mut alarms, mut fewer) = (0, 0);
    for _ in 0..1000 {
        let (before, after) = simulate(&mut rng, 1.0);
        let c = compare(&before, &after);
        alarms += usize::from(z(&c, &after).abs() >= DEFAULT_MIN_Z);
        fewer += usize::from(after.changes.len() < before.changes.len());
    }
    // One in a hundred by design. Changes per day fall in most of these runs,
    // because every fact starts out new.
    assert!(alarms <= 20, "{alarms} alarms");
    assert!(fewer >= 900, "{fewer} fell");
}

#[test]
fn a_planted_shift_is_found_and_measured() {
    let mut rng = SmallRng::seed_from_u64(7);
    let (mut found, mut ratios) = (0, 0.0);
    for _ in 0..200 {
        let (before, after) = simulate(&mut rng, 3.0);
        let c = compare(&before, &after);
        found += usize::from(z(&c, &after) >= DEFAULT_MIN_Z);
        ratios += c.more_after / c.more_before;
    }
    assert!(found >= 195, "{found} found");
    assert_close(ratios / 200.0, 3.0, 0.2);
}

// ---- the answer --------------------------------------------------------

#[test]
fn prices_that_change_more_often_are_faster() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    // Every ten days up to the split on day 100, then every two.
    let changes: Vec<_> = (1..=10)
        .map(|k| k * 10)
        .chain((1..=20).map(|k| 100 + k * 2))
        .collect();
    ten_products(&db, &mut clock, &changes);

    let r = run(&db, &split_on(100));
    assert_eq!(r.verdict, ShiftVerdict::Faster);
    assert_eq!((r.before.changes, r.after.changes), (100, 200));
    // 200 changes at age 2, with 100 and 200 facts at risk, then 100 at age 10,
    // which nothing reaches after the split.
    assert_close(r.before.expected, 100.0 + 200.0 / 3.0, 1e-9);
    assert_close(r.after.expected, 400.0 / 3.0, 1e-9);
    let variance: f64 = 200.0 * 2.0 / 9.0 * 100.0 / 299.0;
    assert_close(r.z.unwrap(), (200.0 / 3.0) / variance.sqrt(), 1e-9);
    // No price as young as two days changed before.
    assert_eq!(r.rate_ratio, None);
    assert_eq!((r.before.watched, r.after.watched), (days(1000), days(400)));
    assert_eq!(
        (r.before.half_life, r.after.half_life),
        (Some(days(10)), Some(days(2)))
    );
    // Ten at once is the most in a day: a change exactly a day later is another.
    assert_eq!((r.before.busiest_day, r.after.busiest_day), (10, 10));
    assert_eq!((r.sampled, r.entities_skipped, r.erased), (false, 0, 0));

    let strict = run(&db, &split_on(100).with_min_z(100.0));
    assert_eq!((strict.verdict, strict.z), (ShiftVerdict::NotShown, r.z));

    // Every change is a change of the record too.
    let whole = VolatilityShiftQuery::new(Cohort::NodeLabel("Product".into()), day(100));
    assert_eq!(run(&db, &whole), r);
}

#[test]
fn prices_that_stop_changing_are_slower() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    // Product `k` changes every `5 + k` days until the split, then never again.
    let mut writes: Vec<_> = (0..10)
        .flat_map(|k| (0..=100).step_by(5 + k).map(move |d| (d, k)))
        .collect();
    writes.sort_unstable();
    let mut ids = [None; 10];
    for (d, k) in writes {
        ids[k] = Some(set(&db, &mut clock, ids[k], d, (d, d)));
    }
    clock.jump_to(day(130).wallclock());

    let r = run(&db, &split_on(100));
    assert_eq!((r.verdict, r.after.changes), (ShiftVerdict::Slower, 0));
    assert_close(
        r.before.expected + r.after.expected,
        r.before.changes as f64,
        1e-9,
    );
    assert_eq!((r.rate_ratio, r.after.half_life), (Some(0.0), None));
    // The same difference, held to a stricter line.
    let strict = run(&db, &split_on(100).with_min_z(100.0));
    assert_eq!((strict.verdict, strict.z), (ShiftVerdict::NotShown, r.z));
}

#[test]
fn nothing_is_said_without_enough_to_compare() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    ten_products(&db, &mut clock, &[5, 10, 12]);
    clock.jump_to(day(13).wallclock());

    // 20 changes at age 5 before; ten facts reach age 2 after, and none age 5.
    let r = run(&db, &split_on(10));
    assert_eq!(r.verdict, ShiftVerdict::InsufficientData);
    assert_eq!((r.z, r.rate_ratio), (None, None));
    assert_eq!((r.before.changes, r.after.changes), (20, 10));
    assert_eq!(r.before.half_life, Some(days(5)));
    assert_eq!(r.after.half_life, None);
    // Ten changes at age 2, 20 against 10 at risk: a variance of 10 * 2/9 * 20/29.
    let with = |n| split_on(10).with_options(HalfLifeOptions::new().with_min_events(n));
    assert_eq!(run(&db, &with(6)).verdict, ShiftVerdict::Faster);
    assert_eq!(run(&db, &with(7)).verdict, ShiftVerdict::InsufficientData);

    let none = VolatilityShiftQuery::new(Cohort::EdgeType("NOPE".into()), day(10));
    assert_eq!(run(&db, &none).verdict, ShiftVerdict::InsufficientData);
}

#[test]
fn the_periods_can_be_cut_at_both_ends() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    ten_products(&db, &mut clock, &[10, 20, 30, 40]);
    clock.jump_to(day(50).wallclock());
    // The change on day 10 is at the start, which is excluded; the one on day 30
    // is at the end, which is included.
    let r = run(&db, &split_on(20).starting(day(10)).ending(day(30)));
    assert_eq!((r.before.changes, r.after.changes), (10, 10));
    assert_eq!((r.before.watched, r.after.watched), (days(100), days(100)));
}

// ---- what counts as watched --------------------------------------------

#[test]
fn a_loaded_fact_is_watched_from_when_it_was_recorded() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    // True since day 0 and loaded on day 90: that it had not changed by then is
    // why it was loaded, not a sign of a calm period.
    let id = set(&db, &mut clock, None, 90, (0, 1));
    set(&db, &mut clock, Some(id), 110, (110, 2));
    // Corrected later: still watched from its first record.
    set(&db, &mut clock, Some(id), 115, (110, 3));
    clock.jump_to(day(120).wallclock());
    let r = run(&db, &split_on(100));
    assert_eq!((r.before.watched, r.after.watched), (days(10), days(20)));
    assert_eq!((r.before.changes, r.after.changes), (0, 1));
    // Only now is it known that the price that ended on day 110 began on day 50.
    // Nobody watched that fact, so it says nothing about how long facts last.
    set(&db, &mut clock, Some(id), 121, (50, 4));
    let r = run(&db, &split_on(100));
    assert_eq!((r.before.watched, r.after.watched), (days(0), days(11)));
    assert_eq!((r.before.changes, r.after.changes), (0, 0));
}

#[test]
fn a_retraction_ends_a_fact_and_a_restated_value_does_not() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    let id = set(&db, &mut clock, None, 0, (0, 1));
    set(&db, &mut clock, Some(id), 4, (4, 1));
    clock.jump_to(day(9).wallclock());
    db.retract_node(id, day(8)).unwrap();
    let r = run(&db, &split_on(5));
    assert_eq!((r.before.changes, r.after.changes), (0, 1));
    assert_eq!((r.before.watched, r.after.watched), (days(5), days(3)));
}

#[test]
fn a_bulk_edit_shows_as_one_busy_day() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    let ids = ten_products(&db, &mut clock, &[]);
    for (k, id) in (0..).zip(ids) {
        // Eight within a day, one exactly a day after the first, one long after.
        let micros = match k {
            8 => DAY_MICROS,
            9 => 5 * DAY_MICROS,
            k => k,
        };
        let at = day(10).wallclock() + micros;
        clock.jump_to(at);
        let options = WriteRequestOptions::new().with_valid_from(Timestamp::new(at, 0).unwrap());
        db.write(|tx| tx.update_node_with_options(id, props(9), options))
            .unwrap();
    }
    clock.jump_to(day(20).wallclock());
    let after = run(&db, &split_on(5)).after;
    assert_eq!((after.changes, after.busiest_day), (10, 8));
}

// ---- scope and bounds --------------------------------------------------

#[test]
fn a_capped_scan_and_cold_history_are_reported() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    let ids = ten_products(&db, &mut clock, &[5]);
    clock.jump_to(day(9).wallclock());
    let mut query = split_on(3);
    query.options.max_entities = 4;
    let r = run(&db, &query);
    assert_eq!((r.sampled, r.after.changes), (true, 4));

    let first = db.get_node_history(ids[0]).unwrap().versions[0].version_id;
    db.historical.write().__test_remove_node_version(first);
    let r = run(&db, &split_on(3));
    assert_eq!(
        (r.sampled, r.after.changes, r.entities_skipped),
        (false, 9, 1)
    );
}

#[test]
fn an_erased_value_is_left_out() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    let id = ten_products(&db, &mut clock, &[5])[0];
    let history = db.get_node_history(id).unwrap();
    let query = split_on(3);
    let mut comparer = Comparer::new(&query, day(9).wallclock()).unwrap();
    comparer.add(history, |_| true);
    let r = comparer.finish();
    assert_eq!((r.erased, r.before.watched), (1, Duration::ZERO));
}

#[test]
fn bad_arguments_are_refused() {
    let mut clock = SimulatedClock::new(T0);
    let _guard = clock.inject();
    let db = AletheiaDB::new().unwrap();
    clock.jump_to(day(9).wallclock());
    let with = |options| split_on(5).with_options(options);
    for (query, name) in [
        (split_on(9), "split"),
        (split_on(5).ending(day(5)), "split"),
        (split_on(5).ending(day(10)), "to"),
        (split_on(5).starting(day(5)), "from"),
        (split_on(5).with_min_z(0.0), "min_z"),
        (split_on(5).with_min_z(f64::NAN), "min_z"),
        (split_on(5).with_min_z(f64::INFINITY), "min_z"),
        (
            with(HalfLifeOptions::new().with_as_of_transaction_time(day(4))),
            "split",
        ),
        (
            with(HalfLifeOptions::new().with_min_events(0)),
            "min_events",
        ),
    ] {
        let err = db.volatility_shift(&query).unwrap_err();
        assert!(
            matches!(&err, Error::Query(QueryError::InvalidParameter { parameter, .. }) if parameter == name),
            "{name}: {err:?}"
        );
    }
    let later = with(HalfLifeOptions::new().with_as_of_transaction_time(day(100)));
    assert_eq!(run(&db, &later), run(&db, &split_on(5)));
}

// ---- models ------------------------------------------------------------

/// Mean and variance of how many of `drawn` changes fall on `marked` facts, when
/// each of `all` facts is as likely to change: summed over the outcomes.
fn draw(all: u32, marked: u32, drawn: u32) -> (f64, f64) {
    let choose = |n: u32, k: u32| (0..k).fold(1.0, |c, i| c * f64::from(n - i) / f64::from(i + 1));
    let chance = |k: u32| {
        if k > marked || drawn - k > all - marked {
            return 0.0;
        }
        choose(marked, k) * choose(all - marked, drawn - k) / choose(all, drawn)
    };
    let mean = (0..=drawn).map(|k| f64::from(k) * chance(k)).sum::<f64>();
    let spread = (0..=drawn).map(|k| (f64::from(k) - mean).powi(2) * chance(k));
    (mean, spread.sum())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// The comparison is the sum, over ages, of the changes there drawn blindly
    /// from the facts at risk. Swapping the sides mirrors it.
    #[test]
    fn the_comparison_matches_counting_facts_one_by_one(
        raw in prop::collection::vec((0..8i64, 1..8i64, any::<bool>(), any::<bool>()), 1..24),
    ) {
        let facts = |after: bool| -> Vec<_> {
            raw.iter().filter(|f| f.3 == after).map(|f| (f.0, f.0 + f.1, f.2)).collect()
        };
        let (old, new) = (facts(false), facts(true));
        let got = compare(&side(&old), &side(&new));

        let mut want = Comparison::default();
        for age in 0..16 {
            let count = |facts: &[(i64, i64, bool)], changed: bool| {
                let hit = |f: &&(i64, i64, bool)| {
                    if changed { f.2 && f.1 == age } else { f.0 < age && age <= f.1 }
                };
                u32::try_from(facts.iter().filter(hit).count()).unwrap()
            };
            let (n0, n1) = (count(&old, false), count(&new, false));
            let (d0, d1) = (count(&old, true), count(&new, true));
            if d0 + d1 == 0 {
                continue;
            }
            let (mean, variance) = draw(n0 + n1, n1, d0 + d1);
            want.expected_after += mean;
            want.expected_before += f64::from(d0 + d1) - mean;
            want.variance += variance;
            want.more_after += f64::from(d1 * n0) / f64::from(n0 + n1);
            want.more_before += f64::from(d0 * n1) / f64::from(n0 + n1);
        }
        let mirrored = compare(&side(&new), &side(&old));
        for (got, mirrored, want) in [
            (got.expected_before, mirrored.expected_after, want.expected_before),
            (got.expected_after, mirrored.expected_before, want.expected_after),
            (got.variance, mirrored.variance, want.variance),
            (got.more_after, mirrored.more_before, want.more_after),
            (got.more_before, mirrored.more_after, want.more_before),
        ] {
            prop_assert!((got - want).abs() < 1e-9, "{} {}", got, want);
            prop_assert!((mirrored - want).abs() < 1e-9, "{} {}", mirrored, want);
        }
    }

    /// Changes and watched time match a day-by-day walk over the writes as
    /// issued, and an answer as of a past time is the one that was given then.
    #[test]
    fn periods_match_the_writes_and_past_answers_replay(
        // (entity, days the write is late, value)
        ops in prop::collection::vec((0..3usize, 0..6i64, 0..3i64), 4..30),
        cut in 1..29i64,
    ) {
        let mut clock = SimulatedClock::new(T0);
        let _guard = clock.inject();
        let db = AletheiaDB::new().unwrap();
        // Per entity, by valid day: the day first recorded and the value now.
        type Timeline = BTreeMap<i64, (i64, i64)>;
        let mut models: [Option<(NodeId, i64, Timeline)>; 3] = Default::default();
        let mut given = Vec::new();
        for (today, (who, late, value)) in (1..).zip(ops) {
            let began = today - late;
            match &mut models[who] {
                None => {
                    let id = set(&db, &mut clock, None, today, (began, value));
                    models[who] = Some((id, began, BTreeMap::from([(began, (today, value))])));
                }
                Some((_, created, _)) if began < *created => {
                    clock.jump_to(day(today).wallclock());
                }
                Some((id, _, timeline)) => {
                    set(&db, &mut clock, Some(*id), today, (began, value));
                    timeline.entry(began).or_insert((today, value)).1 = value;
                }
            }
            if cut >= today {
                continue;
            }
            let mut query = split_on(cut);
            query.options.min_events = 2;
            let answer = run(&db, &query);

            let mut want = [(0, 0); 2];
            for (_, created, timeline) in models.iter().flatten() {
                // The fact standing: its value, and when it was first recorded.
                let mut fact: Option<(i64, i64)> = None;
                for d in *created..=today {
                    let side = usize::from(d > cut);
                    if let Some(&(recorded, value)) = timeline.get(&d)
                        && fact.is_none_or(|f| f.0 != value)
                    {
                        if fact.is_some_and(|f| f.1 < d) {
                            want[side].0 += 1;
                        }
                        fact = Some((value, recorded));
                    }
                    if d < today && fact.is_some_and(|f| f.1 <= d) {
                        want[usize::from(d >= cut)].1 += 1;
                    }
                }
            }
            let got = [&answer.before, &answer.after].map(|p| (p.changes, p.watched));
            prop_assert_eq!(got, want.map(|(changes, watched)| (changes, days(watched))));

            // Past every write of this instant.
            let read = Timestamp::new(day(today).wallclock(), 1_000).unwrap();
            query.options.as_of_transaction_time = Some(read);
            given.push((query, answer));
        }
        for (query, answer) in given {
            prop_assert_eq!(run(&db, &query), answer);
        }
    }
}
