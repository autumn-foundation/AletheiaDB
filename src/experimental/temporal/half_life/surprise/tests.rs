//! Surprising changes: the chance against its definition, `db.surprising_changes`
//! over the real write path on a simulated clock, and a day-by-day model of the
//! same writes.
use std::collections::BTreeSet;

use proptest::prelude::*;

use super::super::loose_ends::tests::{World, day, days};
use super::*;
use crate::api::transaction::WriteOps;
use crate::core::error::{Error, QueryError};
use crate::core::id::NodeId;

// ---- fixtures ----------------------------------------------------------

fn person() -> Cohort {
    Cohort::NodeLabel("Person".into())
}

fn email() -> Cohort {
    Cohort::NodeProperty {
        label: "Person".into(),
        key: "email".into(),
    }
}

/// An hour into day `d`: later than what was written at its start.
fn after(d: i64) -> Timestamp {
    Timestamp::new(day(d).wallclock() + 3_600_000_000, 0).unwrap()
}

fn close(got: f64, want: f64) -> bool {
    (got - want).abs() < 1e-9
}

impl World {
    /// Forty people whose email changes on day 100, all from day 0. Nothing
    /// younger than 100 days ever changed.
    fn steady(&mut self) -> Vec<NodeId> {
        let ids: Vec<_> = (0..40)
            .map(|_| self.node_from("Person", (0, 0), &[("email", 0), ("born", 1980)]))
            .collect();
        for &id in &ids {
            self.set(id, 100, &[("email", 1)]);
        }
        ids
    }

    fn surprises(&self, query: &SurpriseQuery) -> Surprises {
        self.db.surprising_changes(query).unwrap()
    }
}

/// `(entity, property, days it lasted)` of each item.
fn listed(r: &Surprises) -> Vec<(EntityId, &str, u64)> {
    r.items
        .iter()
        .map(|s| {
            assert_eq!(s.stated_by.entity, s.changed_by.entity);
            let lasted = s.lasted.as_secs() / 86_400;
            (s.stated_by.entity, s.property.as_str(), lasted)
        })
        .collect()
}

// ---- the chance --------------------------------------------------------

/// Earlier values given as `(entry age, exit age, whether it changed)`.
fn precedents(facts: &[(i64, i64, bool)]) -> Precedents {
    Precedents::new(Side {
        entries: facts.iter().map(|f| f.0).collect(),
        exits: facts.iter().map(|f| f.1).collect(),
        changes: facts.iter().filter(|f| f.2).map(|f| f.1).collect(),
        ..Side::default()
    })
}

/// With every past value seen to its end, the chance is a rank: how many lasted no
/// longer, counting the new one, out of all.
#[test]
fn the_chance_is_a_rank_when_every_end_was_seen() {
    let past: Vec<_> = [3, 5, 5, 8, 13].map(|t| (0, t, true)).into();
    let p = precedents(&past);
    for (age, rank) in [(1, 1), (3, 2), (4, 2), (5, 4), (8, 5), (12, 5), (99, 6)] {
        let c = p.chance(age);
        assert!(close(c.by_then, f64::from(rank) / 6.0), "{age}: {c:?}");
    }
    assert_eq!(p.chance(5).watched, 4);
    assert!(close(p.chance(5).sooner, 1.0 / 6.0));
}

/// The promise of `max_chance`: take any one of twenty values as the new one, and
/// exactly one in twenty is in the lowest twentieth.
#[test]
fn ordinary_changes_alarm_as_often_as_asked() {
    let all: Vec<i64> = (1..=20).map(|k| k * k).collect();
    for (percent, expected) in [(5, 1), (10, 2), (25, 5), (50, 10), (95, 19)] {
        let max_chance = f64::from(percent) / 100.0;
        let alarms = all.iter().filter(|&&new| {
            let others = all.iter().filter(|&&t| t != new);
            let past: Vec<_> = others.map(|&t| (0, t, true)).collect();
            precedents(&past).chance(new).by_then <= max_chance + ROUNDING
        });
        assert_eq!(alarms.count(), expected, "{percent}%");
    }
}

/// A value first seen at age 50 says nothing about how often younger ones change.
#[test]
fn only_values_watched_to_that_age_are_precedents() {
    let p = precedents(&[(50, 60, true), (0, 20, false), (0, 70, false)]);
    assert_eq!(p.chance(10).watched, 2);
    assert!(close(p.chance(10).by_then, 1.0 / 3.0));
    assert_eq!(p.chance(30).watched, 1);
    assert!(close(p.chance(30).by_then, 1.0 / 2.0));
    assert!(close(precedents(&[]).chance(30).by_then, 1.0));
}

// ---- the answer --------------------------------------------------------

#[test]
fn a_change_that_comes_too_soon_is_listed() {
    let mut w = World::new();
    let ids = w.steady();
    // Most emails go at their usual age. Two go after 3 and 60 days.
    w.set(ids[0], 103, &[("email", 2)]);
    w.set(ids[1], 160, &[("email", 2)]);
    for &id in &ids[2..] {
        w.set(id, 200, &[("email", 2)]);
    }
    let query = SurpriseQuery::new(person(), after(101));
    let r = w.surprises(&query);
    let node = |k: usize| EntityId::Node(ids[k]);
    // Forty were watched past both ages and none changed, so the chances are the
    // same and the later change comes first.
    assert_eq!(listed(&r), [(node(1), "email", 60), (node(0), "email", 3)]);
    assert_eq!((r.surprising, r.changes, r.unjudged), (2, 40, 0));
    assert_eq!((r.sampled, r.entities_skipped, r.erased), (false, 0, 0));
    assert_eq!(r.coverage, CoverageScope::all_tiers());

    let first = &r.items[1];
    assert!(close(first.chance, 1.0 / 41.0), "{first:?}");
    assert_eq!(first.watched, 40);
    assert_eq!(first.held_from, day(100));
    assert_eq!(first.recorded_at.wallclock(), day(103).wallclock());
    let history = w.db.get_node_history(ids[0]).unwrap();
    let value = |fact: LineageRef| {
        let v = history
            .versions
            .iter()
            .find(|v| v.version_id == fact.version);
        v.unwrap().properties.get("email").cloned()
    };
    assert_eq!(value(first.stated_by), Some(PropertyValue::Int(1)));
    assert_eq!(value(first.changed_by), Some(PropertyValue::Int(2)));

    // The property alone, a shorter list, and a stricter line.
    let alone = SurpriseQuery::new(email(), after(101));
    assert_eq!(w.surprises(&alone), r);
    let one = w.surprises(&query.clone().with_limit(1));
    assert_eq!((one.items.len(), one.surprising), (1, 2));
    assert_eq!(one.items[0], r.items[0]);
    let exactly = w.surprises(&query.clone().with_max_chance(1.0 / 41.0));
    assert_eq!(exactly, r);
    let strict = w.surprises(&query.with_max_chance(0.02));
    assert_eq!((strict.surprising, strict.unjudged), (0, 0));
}

/// A mood that changes daily is no reason to shrug at an email.
#[test]
fn each_property_is_judged_by_its_own_past() {
    let mut w = World::new();
    let start = [("email", 0), ("mood", 0)];
    let mut ids: Vec<_> = (0..30)
        .map(|_| w.node_from("Person", (0, 0), &start))
        .collect();
    for d in 1..10 {
        if d == 5 {
            ids.push(w.node_from("Person", (5, 5), &start));
        }
        for &id in &ids {
            w.set(id, d, &[("mood", d)]);
        }
    }
    w.set(ids[30], 10, &[("email", 1), ("mood", 10)]);
    let r = w.surprises(&SurpriseQuery::new(person(), after(9)));
    assert_eq!((r.changes, r.unjudged), (2, 0));
    assert_eq!(listed(&r), [(EntityId::Node(ids[30]), "email", 5)]);
}

/// Nothing that is judged helps to judge itself.
#[test]
fn a_burst_of_new_changes_does_not_excuse_itself() {
    let mut w = World::new();
    let ids = w.steady();
    for &id in &ids {
        w.set(id, 103, &[("email", 2)]);
    }
    let r = w.surprises(&SurpriseQuery::new(email(), after(101)));
    assert_eq!((r.surprising, r.changes), (40, 40));
    // To those who saw it, it is part of the past.
    w.set(ids[0], 106, &[("email", 3)]);
    let r = w.surprises(&SurpriseQuery::new(email(), after(104)));
    assert_eq!((r.surprising, r.changes), (0, 1));
}

#[test]
fn too_few_precedents_are_no_verdict() {
    let mut w = World::new();
    let ids = w.steady();
    w.set(ids[0], 103, &[("email", 2)]);
    let with = |n| {
        let options = HalfLifeOptions::new().with_min_events(n);
        SurpriseQuery::new(email(), after(101)).with_options(options)
    };
    let r = w.surprises(&with(40));
    assert_eq!((r.surprising, r.unjudged), (1, 0));
    let r = w.surprises(&with(41));
    assert_eq!((r.surprising, r.changes, r.unjudged), (0, 1, 1));
    // No earlier email got to 150 days, but half would be gone by 100. That is
    // enough to call this one ordinary.
    w.set(ids[1], 250, &[("email", 2)]);
    let r = w.surprises(&with(40));
    assert_eq!((r.surprising, r.changes, r.unjudged), (1, 2, 0));
}

/// An import of old records proves nothing about young ones.
#[test]
fn a_loaded_history_is_no_precedent() {
    let mut w = World::new();
    let ids: Vec<_> = (0..40)
        .map(|_| w.node_from("Person", (200, 0), &[("email", 0)]))
        .collect();
    w.set(ids[0], 210, &[("email", 1)]);
    w.set(ids[0], 213, &[("email", 2)]);
    let r = w.surprises(&SurpriseQuery::new(email(), after(211)));
    assert_eq!((r.surprising, r.changes, r.unjudged), (0, 1, 1));
}

// ---- what counts as a new change ---------------------------------------

#[test]
fn a_change_that_was_known_is_not_new() {
    let mut w = World::new();
    let ids = w.steady();
    // On record before day 105, one of them for day 110.
    w.set(ids[0], 103, &[("email", 2)]);
    w.set_from(ids[1], (104, 110), &[("email", 2)]);
    // The change on day 103 was right, the value was not.
    w.set_from(ids[0], (106, 103), &[("email", 3)]);
    // Said again, which changes nothing.
    w.set(ids[2], 107, &[("email", 1)]);
    w.at(120);
    let r = w.surprises(&SurpriseQuery::new(person(), after(104)));
    assert_eq!((r.changes, listed(&r)), (0, vec![]));
    // To someone who left on day 101, both changes are.
    let r = w.surprises(&SurpriseQuery::new(person(), after(101)));
    assert_eq!(r.changes, 2);
    assert_eq!(r.items[0].changed_by.entity, EntityId::Node(ids[0]));
    // A change that is planned for later has not happened.
    w.set_from(ids[3], (121, 130), &[("email", 2)]);
    let r = w.surprises(&SurpriseQuery::new(person(), after(104)));
    assert_eq!(r.changes, 0);
}

/// The time of the last write an agent has seen is a `since` that leaves it out.
#[test]
fn a_change_recorded_at_since_is_known() {
    let mut w = World::new();
    let ids = w.steady();
    w.set(ids[0], 103, &[("email", 2)]);
    w.set(ids[1], 104, &[("email", 2)]);
    let all = w.surprises(&SurpriseQuery::new(person(), after(101)));
    let seen = all.items[1].recorded_at;
    let r = w.surprises(&SurpriseQuery::new(person(), seen));
    assert_eq!(listed(&r), [(EntityId::Node(ids[1]), "email", 4)]);
    // It is a precedent instead: one of eighty went at age 3.
    let chance = 1.0 / 81.0 + 80.0 / 81.0 / 41.0;
    assert!(close(r.items[0].chance, chance), "{:?}", r.items[0]);
}

/// The write that says so was on record. What it replaced was learned later.
#[test]
fn a_correction_of_the_value_before_is_not_a_change() {
    let mut w = World::new();
    let ids = w.steady();
    w.set(ids[0], 103, &[("email", 1)]);
    w.set_from(ids[0], (110, 100), &[("email", 2)]);
    let r = w.surprises(&SurpriseQuery::new(person(), after(105)));
    assert_eq!(r.changes, 0);
    let r = w.surprises(&SurpriseQuery::new(person(), after(101)));
    assert_eq!(listed(&r), [(EntityId::Node(ids[0]), "email", 3)]);
}

#[test]
fn a_change_that_is_recorded_late_is_new() {
    let mut w = World::new();
    let ids = w.steady();
    // Learned on day 150: the email of day 100 held for five days only.
    w.set_from(ids[0], (150, 105), &[("email", 2)]);
    let r = w.surprises(&SurpriseQuery::new(person(), after(140)));
    assert_eq!(listed(&r), [(EntityId::Node(ids[0]), "email", 5)]);
}

#[test]
fn a_value_that_goes_with_its_node_has_not_changed() {
    let mut w = World::new();
    let ids = w.steady();
    w.at(103);
    w.db.write(|tx| tx.delete_node(ids[0])).unwrap();
    w.db.retract_node(ids[1], day(103)).unwrap();
    let r = w.surprises(&SurpriseQuery::new(person(), after(101)));
    assert_eq!((r.changes, r.surprising), (0, 0));

    // Nor do nodes that were deleted young show that emails change young.
    for &id in &ids[2..20] {
        w.db.write(|tx| tx.delete_node(id)).unwrap();
    }
    w.set(ids[30], 104, &[("email", 2)]);
    let r = w.surprises(&SurpriseQuery::new(person(), after(103)));
    assert_eq!(r.surprising, 1);
    // Twenty of the emails of day 100 were gone by then, and the first forty count.
    assert_eq!(r.items[0].watched, 40 + 20 - 20);
}

// ---- what the scan leaves out ------------------------------------------

#[test]
fn what_cannot_be_read_is_counted() {
    let mut w = World::new();
    let ids = w.steady();
    w.set(ids[39], 103, &[("email", 2)]);
    let query = SurpriseQuery::new(email(), after(101));
    let mut capped = query.clone();
    capped.options.max_entities = 39;
    let r = w.surprises(&capped);
    assert_eq!((r.sampled, r.changes), (true, 0));

    let history = w.db.get_node_history(ids[39]).unwrap();
    for (cohort, erased) in [(email(), 1), (person(), 2)] {
        let query = SurpriseQuery::new(cohort, after(101));
        let mut judge = Judge::new(&query, day(110).wallclock()).unwrap();
        judge.add(EntityId::Node(ids[39]), history.clone(), |_| true);
        let r = judge.finish();
        assert_eq!((r.erased, r.changes), (erased, 0));
    }

    let first = history.versions[0].version_id;
    w.db.historical.write().__test_remove_node_version(first);
    let r = w.surprises(&query);
    assert_eq!((r.sampled, r.entities_skipped, r.changes), (false, 1, 0));
}

#[test]
fn bad_arguments_are_refused() {
    let mut w = World::new();
    w.at(9);
    let ok = || SurpriseQuery::new(email(), day(5));
    let with = |options| ok().with_options(options);
    for (query, name) in [
        (SurpriseQuery::new(email(), day(10)), "since"),
        (
            with(HalfLifeOptions::new().with_as_of_transaction_time(day(4))),
            "since",
        ),
        (ok().with_max_chance(0.0), "max_chance"),
        (ok().with_max_chance(1.0), "max_chance"),
        (ok().with_max_chance(f64::NAN), "max_chance"),
        (ok().with_limit(0), "limit"),
        (
            with(HalfLifeOptions::new().with_min_events(0)),
            "min_events",
        ),
        (
            SurpriseQuery::new(Cohort::NodeLabel(String::new()), day(5)),
            "cohort",
        ),
    ] {
        let err = w.db.surprising_changes(&query).unwrap_err();
        assert!(
            matches!(&err, Error::Query(QueryError::InvalidParameter { parameter, .. }) if parameter == name),
            "{name}: {err:?}"
        );
    }
    // Nothing is new since now.
    let r = w.surprises(&SurpriseQuery::new(email(), day(9)));
    assert_eq!((r.changes, r.surprising), (0, 0));
}

// ---- model -------------------------------------------------------------

/// One write: who, the day it was recorded, the day it was true from, the value.
type Write = (usize, i64, i64, i64);

/// A run of days with one value: first day, day after the last, whether it ended,
/// and the day its start was first recorded.
type Run = (i64, i64, bool, i64);

/// The runs of `who` up to day `now`, by what was recorded up to day `known`.
fn runs(writes: &[Write], who: usize, known: i64, now: i64) -> Vec<Run> {
    let mine: Vec<_> = writes
        .iter()
        .filter(|w| w.0 == who && w.1 <= known)
        .collect();
    let value = |d: i64| {
        let on = mine.iter().filter(|w| w.2 <= d);
        on.max_by_key(|w| (w.2, w.1)).map(|w| w.3)
    };
    let mut runs: Vec<Run> = Vec::new();
    for d in 0..=now {
        let Some(v) = value(d) else { continue };
        match runs.last_mut() {
            Some(run) if value(d - 1) == Some(v) => run.1 = d,
            last => {
                if let Some(run) = last {
                    (run.1, run.2) = (d, true);
                }
                let dated = mine.iter().filter(|w| w.2 == d).map(|w| w.1);
                runs.push((d, d, false, dated.min().unwrap()));
            }
        }
    }
    runs
}

/// The chance that one of `past` and a new value is replaced by `age`, day by day.
fn chance_by(past: &[Run], age: i64) -> (f64, usize) {
    let (mut lasts, mut watched) = (1.0, 0);
    for t in 1..=age {
        let at = past
            .iter()
            .filter(|r| r.3.max(r.0) - r.0 < t && t <= r.1 - r.0);
        watched = at.clone().count();
        let changed = at.filter(|r| r.2 && r.1 - r.0 == t).count() + usize::from(t == age);
        lasts *= 1.0 - changed as f64 / (watched + 1) as f64;
    }
    (1.0 - lasts, watched)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(192))]

    #[test]
    fn the_answer_matches_a_walk_over_the_days(
        born in prop::collection::vec((0..6i64, 0..3i64), 1..6),
        ops in prop::collection::vec((0..6usize, 0..5i64, 0..3i64), 0..30),
        since in 5..36i64,
    ) {
        // `max_chance` is no fraction of small counts, so rounding decides nothing.
        const MAX_CHANCE: f64 = 0.300_07;
        let mut w = World::new();
        let mut writes: Vec<Write> = Vec::new();
        let ids: Vec<_> = (0..)
            .zip(&born)
            .map(|(who, &(from, v))| {
                writes.push((who, 5, from.min(5), v));
                w.node_from("Person", (5, from.min(5)), &[("email", v)])
            })
            .collect();
        for (today, &(who, late, v)) in (6..).zip(&ops) {
            let Some(&id) = ids.get(who) else { continue };
            let began = (today - late).max(born[who].0.min(5));
            writes.push((who, today, began, v));
            w.set_from(id, (today, began), &[("email", v)]);
        }
        let now = 40;
        w.at(now);

        let past: Vec<_> = (0..ids.len())
            .flat_map(|who| runs(&writes, who, since, since))
            .collect();
        let (mut changes, mut expected) = (0, Vec::new());
        for (who, &id) in ids.iter().enumerate() {
            let known: BTreeSet<_> = runs(&writes, who, since, now)
                .iter()
                .filter(|r| r.2)
                .map(|r| r.1)
                .collect();
            for run in runs(&writes, who, now, now).iter().filter(|r| r.2) {
                let by = writes.iter().filter(|w| w.0 == who && w.2 == run.1);
                let recorded = by.map(|w| w.1).max().unwrap();
                if known.contains(&run.1) || recorded <= since {
                    continue;
                }
                changes += 1;
                let (chance, watched) = chance_by(&past, run.1 - run.0);
                if chance <= MAX_CHANCE && watched >= 1 {
                    expected.push((id, run.0, run.1 - run.0, recorded, watched, chance));
                }
            }
        }

        let options = HalfLifeOptions::new().with_min_events(1);
        let query = SurpriseQuery::new(email(), after(since))
            .with_max_chance(MAX_CHANCE)
            .with_options(options.clone());
        let r = w.surprises(&query);
        prop_assert_eq!(r.changes, changes);
        prop_assert_eq!(r.surprising, expected.len());
        for (id, from, lasted, recorded, watched, chance) in expected {
            let found = r.items.iter().find(|s| {
                s.stated_by.entity == EntityId::Node(id) && s.held_from == day(from)
            });
            let found = found.unwrap();
            prop_assert_eq!(found.lasted, days(lasted.unsigned_abs()));
            prop_assert_eq!(found.recorded_at.wallclock(), day(recorded).wallclock());
            prop_assert_eq!(found.watched, watched);
            prop_assert!(close(found.chance, chance), "{} {}", found.chance, chance);
        }
        prop_assert!(r.items.is_sorted_by(|a, b| a.chance <= b.chance + ROUNDING));

        // Asked later about today, the answer is the same.
        w.at(60);
        for &id in &ids {
            w.set_from(id, (60, 39), &[("email", 9)]);
        }
        let then = query.with_options(options.with_as_of_transaction_time(after(now)));
        prop_assert_eq!(w.surprises(&then), r);
    }
}
