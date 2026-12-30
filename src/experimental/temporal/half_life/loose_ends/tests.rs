//! Loose ends: `db.loose_ends` over the real write path on a simulated clock,
//! and a day-by-day model of the same writes.
use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;
use crate::AletheiaDB;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::PropertyMapBuilder;
use crate::core::error::{Error, QueryError};
use crate::core::id::NodeId;
use crate::core::property::PropertyMap;
use crate::simulation::clock::{ClockInjectionGuard, SimulatedClock};

pub const T0: i64 = 1_000_000_000_000_000;
const DAY_MICROS: i64 = 86_400_000_000;

// ---- fixtures ----------------------------------------------------------

pub fn day(d: i64) -> Timestamp {
    Timestamp::new(T0 + d * DAY_MICROS, 0).unwrap()
}

pub fn days(d: u64) -> Duration {
    Duration::from_hours(24 * d)
}

pub fn props(values: &[(&str, i64)]) -> PropertyMap {
    let build = |b: PropertyMapBuilder, &(k, v): &(&str, i64)| b.insert(k, v);
    values.iter().fold(PropertyMapBuilder::new(), build).build()
}

/// A database whose clock the test moves by the day.
pub struct World {
    clock: SimulatedClock,
    _guard: ClockInjectionGuard,
    pub db: AletheiaDB,
}

impl World {
    pub fn new() -> Self {
        let clock = SimulatedClock::new(T0);
        let guard = clock.inject();
        Self {
            clock,
            _guard: guard,
            db: AletheiaDB::new().unwrap(),
        }
    }

    pub fn at(&mut self, d: i64) -> &mut Self {
        self.clock.jump_to(day(d).wallclock());
        self
    }

    fn person(&mut self, d: i64, values: &[(&str, i64)]) -> NodeId {
        self.person_from((d, d), values)
    }

    /// Record a person on day `d` who has had `values` since day `began`.
    fn person_from(&mut self, when: (i64, i64), values: &[(&str, i64)]) -> NodeId {
        self.node_from("Person", when, values)
    }

    pub fn node_from(
        &mut self,
        label: &str,
        (d, began): (i64, i64),
        values: &[(&str, i64)],
    ) -> NodeId {
        self.at(d);
        let from = WriteRequestOptions::new().with_valid_from(day(began));
        self.db
            .write(|tx| tx.create_node_with_options(label, props(values), from))
            .unwrap()
    }

    /// Write `values` on day `d`, true from day `began`.
    pub fn set_from(&mut self, id: NodeId, (d, began): (i64, i64), values: &[(&str, i64)]) {
        self.at(d);
        let from = WriteRequestOptions::new().with_valid_from(day(began));
        self.db
            .write(|tx| tx.update_node_with_options(id, props(values), from))
            .unwrap();
    }

    pub fn set(&mut self, id: NodeId, d: i64, values: &[(&str, i64)]) {
        self.set_from(id, (d, d), values);
    }

    /// `all` people created on day 0. On day 50 each changes employer, and
    /// `movers` of them their email three days later.
    fn staff(&mut self, all: usize, movers: usize) -> Vec<NodeId> {
        let start = [("employer", 1), ("email", 1), ("born", 1980)];
        let ids: Vec<_> = (0..all).map(|_| self.person(0, &start)).collect();
        for &id in &ids {
            self.set(id, 50, &[("employer", 2)]);
        }
        for &id in &ids[..movers] {
            self.set(id, 53, &[("email", 2)]);
        }
        ids
    }

    fn run(&self, query: &LooseEndsQuery) -> LooseEnds {
        self.db.loose_ends(query).unwrap()
    }
}

/// People, a window of ten days, and pairs learned from ten changes.
fn people() -> LooseEndsQuery {
    LooseEndsQuery::new(Cohort::NodeLabel("Person".into()))
        .within(days(10))
        .with_options(HalfLifeOptions::new().with_min_events(10))
}

fn pairs(r: &LooseEnds) -> Vec<(&str, &str, usize, usize)> {
    r.companions
        .iter()
        .map(|c| {
            (
                c.changed.as_str(),
                c.companion.as_str(),
                c.together,
                c.chances,
            )
        })
        .collect()
}

fn left(r: &LooseEnds) -> Vec<(EntityId, &str)> {
    r.items
        .iter()
        .map(|i| (i.entity, i.property.as_str()))
        .collect()
}

// ---- the answer --------------------------------------------------------

#[test]
fn an_email_that_did_not_follow_the_employer_is_a_loose_end() {
    let mut w = World::new();
    let ids = w.staff(10, 9);
    w.at(100);
    let r = w.run(&people());
    // Nine emails changed: too few to say what comes with those.
    assert_eq!(pairs(&r), [("employer", "email", 9, 10)]);
    // An email change is within ten days on days 43 to 63, on nine records of
    // ten; days 0 to 90 have a full window.
    let background = r.companions[0].background;
    assert!(
        (background - 9.0 * 20.0 / 900.0).abs() < 1e-9,
        "{background}"
    );
    assert_eq!(
        r.items,
        [LooseEnd {
            entity: EntityId::Node(ids[9]),
            property: "email".into(),
            held_since: day(0),
            because: "employer".into(),
            changed_at: day(50),
            share: 0.9,
            due_by: day(60),
        }]
    );
    assert_eq!((r.total, r.overdue), (1, 1));
    assert_eq!((r.sampled, r.entities_skipped, r.erased), (false, 0, 0));
}

#[test]
fn a_fresh_change_says_what_to_check_before_it_is_overdue() {
    let mut w = World::new();
    w.staff(10, 10);
    let alice = w.person(80, &[("employer", 1), ("email", 1)]);
    let bob = w.person(80, &[("employer", 1), ("email", 1)]);
    w.set(alice, 100, &[("employer", 2)]);
    w.set(bob, 101, &[("employer", 2)]);

    // Too new to teach, not too new to ask about.
    let r = w.run(&people());
    assert_eq!(pairs(&r)[1], ("employer", "email", 10, 10));
    let (a, b) = (EntityId::Node(alice), EntityId::Node(bob));
    assert_eq!(left(&r), [(b, "email"), (a, "email")]);
    assert_eq!((r.total, r.overdue), (2, 0));

    let hers = w.run(&people().for_entity(a));
    assert_eq!((left(&hers), hers.total), (vec![(a, "email")], 1));
    assert_eq!(hers.companions, r.companions);
    let one = w.run(&people().with_limit(1));
    assert_eq!((left(&one), one.total), (vec![(b, "email")], 2));

    // The last day of the window is still in it.
    w.at(110);
    assert_eq!(w.run(&people()).overdue, 0);
    w.at(111);
    assert_eq!(w.run(&people()).overdue, 1);
}

#[test]
fn a_change_or_a_restated_value_settles_it() {
    let mut w = World::new();
    w.staff(30, 30);
    let start = [("employer", 1), ("email", 1)];
    let [changed, restated, early, patched] = [(); 4].map(|()| w.person(60, &start));
    w.set(restated, 88, &[("email", 1)]);
    w.set(early, 90, &[("email", 2)]);
    for id in [changed, restated, early, patched] {
        w.set(id, 100, &[("employer", 2)]);
    }
    let open = |r: &LooseEnds| {
        let mut ids: Vec<_> = r.items.iter().map(|i| i.entity).collect();
        ids.sort_unstable();
        ids
    };
    let node = EntityId::Node;
    // An email restated before the employer changed went with the old one. An
    // email that changed inside the window came with the new one.
    let three = [changed, restated, patched].map(node);
    assert_eq!(open(&w.run(&people())), three);

    w.set(changed, 130, &[("email", 2)]);
    w.set(restated, 130, &[("email", 1)]);
    // Says nothing about the email.
    w.set(patched, 130, &[("born", 1970)]);
    let r = w.run(&people());
    assert_eq!(open(&r), [node(patched)]);
}

/// An email that catches up long after the employer changed does not ask for
/// another employer.
#[test]
fn catching_up_late_leaves_nothing_behind() {
    let mut w = World::new();
    w.staff(30, 30);
    let id = w.person(60, &[("employer", 1), ("email", 1)]);
    w.set(id, 100, &[("employer", 2)]);
    w.set(id, 130, &[("email", 2)]);
    let r = w.run(&people());
    assert_eq!(pairs(&r).len(), 2, "each goes with the other");
    assert_eq!(r.items, []);
    // The next change starts over, for the email of the second employer.
    w.set(id, 200, &[("employer", 3)]);
    assert_eq!(left(&w.run(&people())), [(EntityId::Node(id), "email")]);
}

#[test]
fn a_property_that_changes_all_the_time_is_no_companion() {
    let mut w = World::new();
    let start = [("employer", 1), ("email", 1), ("seen", 0)];
    let ids: Vec<_> = (0..10).map(|_| w.person(0, &start)).collect();
    for d in (4..=96).step_by(4) {
        for &id in &ids {
            w.set(id, d, &[("seen", d)]);
            if d == 48 {
                w.set(id, d, &[("employer", 2), ("email", 2)]);
            }
        }
    }
    w.at(100);
    let names = |r: &LooseEnds| -> Vec<_> {
        let named = |c: &Companion| (c.changed.clone(), c.companion.clone());
        r.companions.iter().map(named).collect()
    };
    let both = [("email", "employer"), ("employer", "email")];
    let both = both.map(|(a, b)| (a.to_string(), b.to_string()));
    assert_eq!(names(&w.run(&people())), both);
    // It does change after every change of employer; it would have anyway.
    let any = w.run(&people().with_min_lift(1.0));
    let seen = any
        .companions
        .iter()
        .find(|c| c.changed == "employer" && c.companion == "seen")
        .unwrap();
    assert_eq!((seen.together, seen.chances), (10, 10));
    assert!((seen.background - 1.0).abs() < 1e-9);
}

/// A record loaded late says nothing of the time before its first known change.
#[test]
fn an_imported_history_teaches_from_its_first_change() {
    let mut w = World::new();
    let start = [("employer", 1), ("email", 1)];
    for _ in 0..10 {
        let id = w.person_from((100, 0), &start);
        w.set_from(id, (100, 50), &[("employer", 2)]);
        w.set_from(id, (100, 53), &[("email", 2)]);
    }
    let r = w.run(&people());
    assert_eq!(pairs(&r)[1], ("employer", "email", 10, 10));
    // Watched on days 50 to 90, with the change near until day 63.
    let background = r.companions[1].background;
    assert!((background - 13.0 / 40.0).abs() < 1e-9, "{background}");
}

#[test]
fn the_thresholds_are_inclusive() {
    let mut w = World::new();
    w.staff(10, 8);
    w.at(100);
    assert_eq!(w.run(&people()).total, 2);
    assert_eq!(w.run(&people().with_min_share(0.81)).companions, []);
    let eleven = HalfLifeOptions::new().with_min_events(11);
    assert_eq!(w.run(&people().with_options(eleven)).companions, []);
    // The background is 8 * 20 / 900.
    assert_eq!(w.run(&people().with_min_lift(4.4)).total, 2);
    assert_eq!(w.run(&people().with_min_lift(4.6)).total, 0);
    // Emails changed three days after.
    assert_eq!(w.run(&people().within(days(3))).total, 2);
    assert_eq!(w.run(&people().within(days(2))).companions, []);
}

#[test]
fn deleting_a_record_is_not_a_change_of_everything_on_it() {
    let mut w = World::new();
    let ids = w.staff(10, 0);
    w.at(55);
    for &id in &ids[..5] {
        w.db.retract_node(id, day(55)).unwrap();
    }
    // The last day of the window.
    w.at(60);
    for &id in &ids[5..] {
        w.db.write(|tx| tx.delete_node(id)).unwrap();
    }
    w.at(100);
    let mut query = people().with_min_share(0.01).with_min_lift(1.0);
    query.options.min_events = 1;
    let r = w.run(&query);
    assert_eq!((r.companions, r.total), (vec![], 0));
}

#[test]
fn a_record_that_ended_inside_the_window_teaches_nothing() {
    let mut w = World::new();
    let ids = w.staff(10, 9);
    w.at(55);
    w.db.retract_node(ids[0], day(55)).unwrap();
    w.db.retract_node(ids[9], day(55)).unwrap();
    w.at(100);
    let mut query = people();
    query.options.min_events = 8;
    let r = w.run(&query);
    assert_eq!(pairs(&r)[1], ("employer", "email", 8, 8));
    assert_eq!(r.total, 0);
}

#[test]
fn a_property_that_was_missing_or_removed_is_not_left_behind() {
    let mut w = World::new();
    w.staff(10, 10);
    let without = w.person(60, &[("employer", 1)]);
    // Its first employer replaced nothing.
    let first = w.person(60, &[("email", 1)]);
    w.set(without, 90, &[("employer", 2)]);
    w.set(first, 90, &[("employer", 1)]);
    w.at(120);
    let r = w.run(&people());
    assert_eq!(pairs(&r)[1], ("employer", "email", 10, 10));
    assert_eq!(r.total, 0);
}

#[test]
fn several_causes_give_one_entry_with_the_strongest() {
    let mut w = World::new();
    let start = [("employer", 1), ("title", 1), ("email", 1)];
    let ids: Vec<_> = (0..12).map(|_| w.person(0, &start)).collect();
    for (k, &id) in ids[..11].iter().enumerate() {
        w.set(id, 50, &[("title", 2)]);
        if k > 0 {
            w.set(id, 50, &[("employer", 2), ("email", 2)]);
        }
    }
    w.set(ids[11], 90, &[("title", 2), ("employer", 2)]);
    let r = w.run(&people().for_entity(EntityId::Node(ids[11])));
    // The title moved the email 10 times in 11, the employer 10 in 10.
    let [end] = &r.items[..] else {
        panic!("{:?}", r.items)
    };
    assert_eq!((end.because.as_str(), end.share), ("employer", 1.0));
}

#[test]
fn edges_have_loose_ends_too() {
    let mut w = World::new();
    let (a, b) = (w.person(0, &[]), w.person(0, &[]));
    let start = props(&[("role", 1), ("pay", 1)]);
    let edges: Vec<_> = (0..10)
        .map(|_| {
            w.db.write(|tx| tx.create_edge(a, b, "WORKS_AT", start.clone()))
                .unwrap()
        })
        .collect();
    w.at(50);
    for (k, &edge) in edges.iter().enumerate() {
        let new = [("role", 2), ("pay", 2)];
        let new = if k == 0 { &new[..1] } else { &new };
        w.db.write(|tx| tx.update_edge(edge, props(new))).unwrap();
    }
    w.at(100);
    let mut query = people();
    query.cohort = Cohort::EdgeType("WORKS_AT".into());
    assert_eq!(left(&w.run(&query)), [(EntityId::Edge(edges[0]), "pay")]);
}

// ---- scope and bounds --------------------------------------------------

#[test]
fn a_capped_scan_and_cold_history_are_reported() {
    let mut w = World::new();
    let ids = w.staff(10, 9);
    w.at(100);
    let mut query = people();
    query.options.max_entities = 4;
    query.options.min_events = 4;
    let r = w.run(&query);
    assert_eq!((r.sampled, r.companions[1].chances), (true, 4));

    let first = w.db.get_node_history(ids[0]).unwrap().versions[0].version_id;
    w.db.historical.write().__test_remove_node_version(first);
    query.options.max_entities = 100;
    let r = w.run(&query);
    assert_eq!((r.sampled, r.entities_skipped), (false, 1));
    assert_eq!(pairs(&r)[1], ("employer", "email", 8, 9));
}

#[test]
fn an_erased_property_is_left_out() {
    let mut w = World::new();
    let ids = w.staff(10, 9);
    w.at(100);
    let query = people();
    let mut finder = Finder::new(&query, day(100).wallclock()).unwrap();
    for &id in &ids {
        // The year of birth is the one value above 1,000.
        finder.add(
            EntityId::Node(id),
            w.db.get_node_history(id).unwrap(),
            |v| matches!(v, PropertyValue::Int(n) if *n > 1000),
        );
    }
    let r = finder.finish().unwrap();
    assert_eq!((r.erased, r.total), (10, 1));
}

#[test]
fn bad_arguments_are_refused() {
    let mut w = World::new();
    w.at(9);
    let price = Cohort::NodeProperty {
        label: "Person".into(),
        key: "email".into(),
    };
    let none = HalfLifeOptions::new().with_min_events(0);
    for (query, name) in [
        (LooseEndsQuery::new(price), "cohort"),
        (
            LooseEndsQuery::new(Cohort::NodeLabel(String::new())),
            "cohort",
        ),
        (people().within(Duration::from_nanos(999)), "window"),
        (people().within(Duration::MAX), "window"),
        (
            people().within(Duration::from_micros(i64::MAX as u64)),
            "window",
        ),
        (people().with_min_share(0.0), "min_share"),
        (people().with_min_share(1.01), "min_share"),
        (people().with_min_share(f64::NAN), "min_share"),
        (people().with_min_lift(0.99), "min_lift"),
        (people().with_min_lift(f64::INFINITY), "min_lift"),
        (people().with_limit(0), "limit"),
        (people().with_options(none), "min_events"),
    ] {
        let err = w.db.loose_ends(&query).unwrap_err();
        assert!(
            matches!(&err, Error::Query(QueryError::InvalidParameter { parameter, .. }) if parameter == name),
            "{name}: {err:?}"
        );
    }
    let strictest = people()
        .within(Duration::from_micros(1))
        .with_min_share(1.0)
        .with_min_lift(1.0);
    assert_eq!(w.run(&strictest).total, 0);
}

#[test]
fn a_future_as_of_reads_as_now() {
    let mut w = World::new();
    w.staff(10, 9);
    w.at(55);
    let mut later = people();
    later.options.as_of_transaction_time = Some(day(100));
    let r = w.run(&later);
    assert_eq!(r, w.run(&people()));
    // No window has closed yet.
    assert_eq!(r.companions, []);
}

// ---- model -------------------------------------------------------------

pub const KEYS: [&str; 3] = ["a", "b", "c"];

/// By valid day: the value, the day it was first dated and the day it was last
/// stated.
pub type Timeline = BTreeMap<i64, (Option<i64>, i64, i64)>;

/// One node as issued.
pub struct Model {
    pub id: NodeId,
    pub created: i64,
    head: (i64, [Option<i64>; 3]),
    pub timeline: [Timeline; 3],
}

impl Model {
    /// A node that begins on day `created`, with nothing set yet.
    pub fn new(id: NodeId, created: i64) -> Self {
        Self {
            id,
            created,
            head: (created, [None; 3]),
            timeline: Default::default(),
        }
    }

    /// The value of `key` on day `d`, and the day it was last stated.
    pub fn value(&self, key: usize, d: i64) -> Option<i64> {
        self.timeline[key].range(..=d).next_back()?.1.0
    }

    pub fn write(&mut self, today: i64, began: i64, patch: &[(usize, i64)]) {
        let mut merged = self.head.1;
        for &(key, value) in patch {
            merged[key] = Some(value);
        }
        // A patch that changes nothing states the whole record again.
        for key in 0..3 {
            if merged == self.head.1 || merged[key] != self.head.1[key] {
                let entry = self.timeline[key]
                    .entry(began)
                    .or_insert((None, today, today));
                (entry.0, entry.2) = (merged[key], today);
            }
        }
        if began >= self.head.0 {
            self.head = (began, merged);
        }
    }

    /// Days up to `today` on which a value was replaced.
    pub fn changes(&self, key: usize, today: i64) -> Vec<i64> {
        (self.created + 1..=today)
            .filter(|&d| {
                let before = self.value(key, d - 1);
                before.is_some() && before != self.value(key, d)
            })
            .collect()
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(192))]

    /// Counts, background and loose ends match a day-by-day walk over the writes
    /// as issued, and an answer as of a past time is the one given then.
    #[test]
    fn answers_match_the_writes_and_replay(
        // (entity, days the write is late, whether to set each property, value)
        ops in prop::collection::vec(
            (0..3usize, 0..5i64, prop::array::uniform3(any::<bool>()), 0..3i64), 4..28),
        window in 1..5i64,
    ) {
        let mut w = World::new();
        let mut models: Vec<Model> = Vec::new();
        let mut given = Vec::new();
        let mut query = people()
            .within(days(window.unsigned_abs()))
            .with_min_share(0.5)
            .with_min_lift(1.0);
        query.options.min_events = 1;
        for (today, (who, late, set, value)) in (1..).zip(ops) {
            let patch: Vec<_> = (0..3).filter(|&k| set[k]).map(|k| (k, value)).collect();
            let named: Vec<_> = patch.iter().map(|&(k, v)| (KEYS[k], v)).collect();
            match models.get_mut(who) {
                None => {
                    let id = w.person(today, &named);
                    let mut model = Model::new(id, today);
                    model.write(today, today, &patch);
                    models.push(model);
                }
                Some(m) if today - late < m.created => {
                    w.at(today);
                }
                Some(m) => {
                    w.set_from(m.id, (today, today - late), &named);
                    m.write(today, today - late, &patch);
                }
            }
            let answer = w.run(&query);

            // (chances, together) per pair and (watched, covered) days per
            // property.
            let mut counts = BTreeMap::new();
            let mut moments = [(0.0, 0.0); 3];
            for m in &models {
                let changes = [0, 1, 2].map(|k| m.changes(k, today));
                let near = |k: usize, d: i64| changes[k].iter().any(|c| (c - d).abs() <= window);
                for f in 0..3 {
                    for d in m.created..today - window {
                        if m.value(f, d).is_some() {
                            moments[f].0 += 1.0;
                            // The day from `d` to `d + 1` is covered if one
                            // change is near both ends.
                            if changes[f].iter().any(|c| d >= c - window && d < c + window) {
                                moments[f].1 += 1.0;
                            }
                        }
                    }
                    for l in (0..3).filter(|&l| l != f) {
                        for &t in changes[l].iter().filter(|&&t| t + window <= today) {
                            if m.value(f, t - 1).is_some() {
                                let c: &mut (usize, usize) = counts.entry((l, f)).or_default();
                                c.0 += 1;
                                c.1 += usize::from(near(f, t));
                            }
                        }
                    }
                }
            }
            let mut want = BTreeMap::new();
            for (&(l, f), &(chances, together)) in &counts {
                let share = together as f64 / chances as f64;
                let background: f64 = moments[f].1 / moments[f].0;
                if share >= 0.5 && share >= background {
                    want.insert((l, f), (chances, together, background));
                }
            }
            prop_assert_eq!(answer.companions.len(), want.len());
            for (got, (&(l, f), want)) in answer.companions.iter().zip(&want) {
                prop_assert_eq!((got.changed.as_str(), got.companion.as_str()), (KEYS[l], KEYS[f]));
                prop_assert_eq!((got.chances, got.together), (want.0, want.1));
                prop_assert!((got.background - want.2).abs() < 1e-9);
            }

            let mut open = Vec::new();
            for m in &models {
                for f in 0..3 {
                    let left = want.keys().filter(|p| p.1 == f).any(|&(l, _)| {
                        let Some(&t) = m.changes(l, today).last() else {
                            return false;
                        };
                        // A removal says nothing new to compare with.
                        if m.value(l, t).is_none() {
                            return false;
                        }
                        // Which property is ahead before day `t`: -1 for `l`, 1
                        // for `f`.
                        let [ls, fs] = [l, f].map(|k| m.changes(k, t - 1));
                        let ahead = (m.created..t).fold(0, |ahead, d| {
                            match (ls.contains(&d), fs.contains(&d), ahead) {
                                (true, true, _) | (true, false, 1) | (false, true, -1) => 0,
                                (true, false, _) => -1,
                                (false, true, _) => 1,
                                (false, false, _) => ahead,
                            }
                        });
                        let dated = m.timeline[l][&t].1;
                        let stated = m.timeline[f].range(..=today).next_back();
                        m.value(f, t - 1).is_some()
                            && m.changes(f, today).iter().all(|&c| c < t - window)
                            && ahead != 1
                            && stated.is_some_and(|(_, v)| v.2 <= dated)
                    });
                    if left {
                        open.push((EntityId::Node(m.id), KEYS[f]));
                    }
                }
            }
            let mut got = left(&answer);
            got.sort_unstable();
            prop_assert_eq!(got, open);

            // Past every write of this instant.
            let read = Timestamp::new(day(today).wallclock(), 1_000).unwrap();
            query.options.as_of_transaction_time = Some(read);
            given.push((query.clone(), answer));
            query.options.as_of_transaction_time = None;
        }
        for (query, answer) in given {
            prop_assert_eq!(w.run(&query), answer);
        }
    }
}
