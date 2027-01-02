//! Blank spots: the shares against the survival curve, `db.blank_spots` over the
//! real write path on a simulated clock, and a day-by-day model of the same
//! writes.
use proptest::prelude::*;

use super::super::loose_ends::tests::{World, day, days, props};
use super::super::{Observation, kaplan_meier};
use super::*;
use crate::api::transaction::WriteOps;
use crate::core::PropertyMapBuilder;
use crate::core::error::{Error, QueryError};
use crate::core::id::NodeId;
use crate::core::property::PropertyValue;

// ---- fixtures ----------------------------------------------------------

fn person() -> Cohort {
    Cohort::NodeLabel("Person".into())
}

fn people() -> BlankSpotQuery {
    BlankSpotQuery::new(person()).with_options(HalfLifeOptions::new().with_min_events(10))
}

fn close(got: f64, want: f64) -> bool {
    (got - want).abs() < 1e-9
}

impl World {
    fn add(&mut self, d: i64, values: &[(&str, i64)]) -> NodeId {
        self.node_from("Person", (d, d), values)
    }

    /// `all` people added on day 0 with a name. The first `mailed` of them get an
    /// email two days later.
    fn crowd(&mut self, all: usize, mailed: usize) -> Vec<NodeId> {
        let ids: Vec<_> = (0..all).map(|_| self.add(0, &[("name", 1)])).collect();
        for &id in &ids[..mailed] {
            self.set(id, 2, &[("email", 1)]);
        }
        ids
    }

    fn blanks(&self, query: &BlankSpotQuery) -> BlankSpots {
        self.db.blank_spots(query).unwrap()
    }
}

fn listed(r: &BlankSpots) -> Vec<(EntityId, &str)> {
    r.items
        .iter()
        .map(|i| (i.entity, i.property.as_str()))
        .collect()
}

fn names(r: &BlankSpots) -> Vec<&str> {
    r.expected.iter().map(|e| e.property.as_str()).collect()
}

// ---- the answer --------------------------------------------------------

#[test]
fn a_person_without_an_email_is_a_blank_spot() {
    let mut w = World::new();
    let ids = w.crowd(20, 19);
    w.at(30);
    let r = w.blanks(&people());
    let blank = EntityId::Node(ids[19]);
    assert_eq!(listed(&r), [(blank, "email")]);
    let item = &r.items[0];
    assert_eq!(item.recorded_at.wallclock(), day(0).wallclock());
    assert_eq!(item.due_at, day(2));
    assert!(close(item.share, 0.95), "{item:?}");

    assert_eq!(names(&r), ["email", "name"]);
    let (email, name) = (&r.expected[0], &r.expected[1]);
    assert_eq!((email.recorded, email.missing), (19, 1));
    assert_eq!(email.within, days(2));
    assert!(close(email.share, 0.95));
    assert_eq!((name.recorded, name.missing), (20, 0));
    assert_eq!(name.within, Duration::ZERO);
    assert!(close(name.share, 1.0));
    assert_eq!((r.total, r.records), (1, 20));
    assert_eq!((r.sampled, r.entities_skipped), (false, 0));
    assert_eq!(r.coverage, CoverageScope::all_tiers());
}

/// A person added yesterday is not late, and is no evidence that people go
/// without an email.
#[test]
fn a_young_record_is_neither_blamed_nor_counted_against() {
    let mut w = World::new();
    w.crowd(20, 19);
    let young: Vec<_> = (0..20).map(|_| w.add(30, &[("name", 1)])).collect();
    w.at(31);
    let r = w.blanks(&people());
    assert_eq!((r.total, r.records), (1, 40));
    assert!(close(r.expected[0].share, 0.95), "{:?}", r.expected);
    // On the second day they are due. Eighteen get theirs then.
    for &id in &young[..18] {
        w.set(id, 32, &[("email", 1)]);
    }
    let r = w.blanks(&people());
    assert_eq!(r.total, 3);
    assert!(close(r.expected[0].share, 37.0 / 40.0));
    // The latest due come first, in the order of their ids.
    let node = EntityId::Node;
    let firsts: Vec<_> = r.items[..2].iter().map(|i| i.entity).collect();
    assert_eq!(firsts, [node(young[18]), node(young[19])]);
    assert_eq!(r.items[2].due_at, day(2));
    // A shorter list, with the same counts.
    let one = w.blanks(&people().with_limit(1));
    assert_eq!((one.items.len(), one.total), (1, 3));
    assert_eq!(one.items[0], r.items[0]);
    assert_eq!(one.expected, r.expected);
}

#[test]
fn what_only_some_have_is_not_expected() {
    let mut w = World::new();
    w.crowd(20, 18);
    w.at(30);
    // The line is inclusive.
    assert_eq!(w.blanks(&people()).total, 2);
    let strict = w.blanks(&people().with_min_share(0.91));
    assert_eq!((strict.total, names(&strict)), (0, vec!["name"]));
}

/// The property is due at the first age by which enough have it. Those who get it
/// later make the case stronger for records of their age.
#[test]
fn stragglers_raise_the_share_but_not_the_due_date() {
    let mut w = World::new();
    let ids = w.crowd(20, 18);
    w.set(ids[18], 20, &[("email", 1)]);
    let late = w.add(44, &[("name", 1)]);
    w.at(49);
    // 18 of 21 have one by day two. Of the 2 older ones without, 1 got it later.
    let options = HalfLifeOptions::new().with_min_events(2);
    let r = w.blanks(&people().with_min_share(0.8).with_options(options));
    assert_eq!(r.expected[0].within, days(2));
    let node = EntityId::Node;
    assert_eq!(
        listed(&r),
        [(node(ids[19]), "email"), (node(late), "email")]
    );
    let by_two = 18.0 / 21.0;
    assert!(close(r.items[1].share, by_two), "{r:?}");
    assert!(close(r.items[0].share, by_two + (1.0 - by_two) / 2.0));
    assert!(close(r.expected[0].share, r.items[0].share));
    // Two are too few to learn from by default.
    let r = w.blanks(&people().with_min_share(0.8));
    assert!(close(r.expected[0].share, by_two));
}

#[test]
fn a_record_that_is_gone_is_not_listed() {
    let mut w = World::new();
    let ids = w.crowd(23, 20);
    w.at(10);
    w.db.write(|tx| tx.delete_node(ids[20])).unwrap();
    w.db.retract_node(ids[21], day(10)).unwrap();
    w.at(30);
    let r = w.blanks(&people().with_min_share(0.8));
    assert_eq!(listed(&r), [(EntityId::Node(ids[22]), "email")]);
    // They went without for long enough to count.
    assert!(close(r.items[0].share, 20.0 / 23.0), "{r:?}");
    assert_eq!(r.records, 23);
}

/// One deleted before the email was due might have got it.
#[test]
fn a_record_that_went_early_is_no_evidence() {
    let mut w = World::new();
    let ids: Vec<_> = (0..25).map(|_| w.add(0, &[("name", 1)])).collect();
    w.at(1);
    for &id in &ids[20..] {
        w.db.write(|tx| tx.delete_node(id)).unwrap();
    }
    for &id in &ids[..19] {
        w.set(id, 2, &[("email", 1)]);
    }
    w.at(30);
    let r = w.blanks(&people());
    assert_eq!(r.total, 1);
    assert!(close(r.items[0].share, 0.95), "{r:?}");
}

// ---- what counts as recorded -------------------------------------------

#[test]
fn a_null_says_that_someone_looked() {
    let mut w = World::new();
    let ids = w.crowd(20, 19);
    w.at(30);
    assert_eq!(w.blanks(&people()).total, 1);
    let none = PropertyMapBuilder::new().insert("email", PropertyValue::Null);
    w.db.write(|tx| tx.update_node(ids[19], none.build()))
        .unwrap();
    let r = w.blanks(&people());
    assert_eq!((r.total, r.expected[0].recorded), (0, 20));
}

#[test]
fn a_property_that_was_removed_was_not_forgotten() {
    let mut w = World::new();
    let ids = w.crowd(20, 19);
    w.at(5);
    w.db.write(|tx| tx.remove_node_property(ids[0], "email"))
        .unwrap();
    w.at(30);
    let email = w.db.get_node(ids[0]).unwrap();
    assert_eq!(email.properties.get("email"), None);
    let r = w.blanks(&people());
    assert_eq!(listed(&r), [(EntityId::Node(ids[19]), "email")]);
}

/// Nobody should be asked again for what a subject had erased.
#[cfg(feature = "audit-export")]
#[test]
fn an_erased_value_is_not_missing() {
    use crate::config::AletheiaDBConfig;
    use crate::db::crypto_shred::DesignationTarget;
    use crate::encryption::{FileKeyProvider, config::EncryptionConfig};
    use crate::storage::index_persistence::PersistenceConfig;

    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("mek.key");
    FileKeyProvider::generate_key_file(&key).unwrap();
    let wal = crate::config::WalConfigBuilder::new().wal_dir(dir.path().join("wal"));
    let config = AletheiaDBConfig::builder()
        .wal(wal.build())
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: dir.path().join("data"),
            ..Default::default()
        })
        .encryption(EncryptionConfig::file_based(&key))
        .build();
    let db = crate::AletheiaDB::with_unified_config(config).unwrap();

    for _ in 0..18 {
        db.create_node("Person", props(&[("email", 1)])).unwrap();
    }
    let blank = db.create_node("Person", props(&[("name", 1)])).unwrap();
    let erased = db.create_node("Person", props(&[("name", 1)])).unwrap();
    let whole = DesignationTarget::WholeNode(erased.as_u64());
    db.designate_subject("s", vec![whole]).unwrap();
    db.write(|tx| tx.update_node(erased, props(&[("email", 1)])))
        .unwrap();
    db.erase_subject("s").unwrap();

    let r = db.blank_spots(&people().with_min_share(0.8)).unwrap();
    assert_eq!(listed(&r), [(EntityId::Node(blank), "email")]);
    assert_eq!(r.expected[0].recorded, 19);
}

/// Ages are in transaction time. When the email was true from does not matter,
/// and filling in the past does not end a record.
#[test]
fn a_backdated_value_arrives_when_it_is_written() {
    let mut w = World::new();
    let ids: Vec<_> = (0..20)
        .map(|_| w.node_from("Person", (10, 0), &[("name", 1)]))
        .collect();
    for &id in &ids[..18] {
        w.set_from(id, (13, 1), &[("email", 1)]);
    }
    // Two values, the older one recorded last: a closed interval.
    w.set(ids[18], 20, &[("name", 2)]);
    w.set_from(ids[18], (21, 5), &[("name", 3)]);
    w.at(30);
    let r = w.blanks(&people());
    assert_eq!(r.expected[0].within, days(3));
    let node = EntityId::Node;
    assert_eq!(
        listed(&r),
        [(node(ids[18]), "email"), (node(ids[19]), "email")]
    );
    assert_eq!(r.items[0].due_at, day(13));
}

#[test]
fn bookkeeping_is_not_expected() {
    let mut w = World::new();
    w.db.create_namespace("agent:planner", None).unwrap();
    let ns = crate::core::namespace::Namespace::new("agent:planner").unwrap();
    w.at(0);
    for _ in 0..19 {
        let options =
            crate::api::transaction::WriteRequestOptions::new().with_namespace(ns.clone());
        w.db.write(|tx| tx.create_node_with_options("Person", props(&[("name", 1)]), options))
            .unwrap();
    }
    w.add(0, &[("name", 1)]);
    w.at(30);
    let r = w.blanks(&people());
    assert_eq!((names(&r), r.total), (vec!["name"], 0));
}

// ---- the query ---------------------------------------------------------

/// People used to have a fax number. New ones have an email instead.
#[test]
fn since_starts_over_when_the_properties_change() {
    let mut w = World::new();
    for _ in 0..200 {
        w.add(0, &[("fax", 1)]);
    }
    for _ in 0..19 {
        w.add(50, &[("email", 1)]);
    }
    let blank = w.add(50, &[("name", 1)]);
    w.at(60);
    let r = w.blanks(&people());
    assert_eq!((names(&r), r.total), (vec!["fax"], 20));
    let r = w.blanks(&people().with_since(day(50)));
    assert_eq!(listed(&r), [(EntityId::Node(blank), "email")]);
    assert_eq!((names(&r), r.records), (vec!["email"], 20));
    // Both moments count the record that was written then. It is the last one.
    let moment = r.items[0].recorded_at;
    assert_eq!(w.blanks(&people().with_since(moment)).records, 1);
    let then = HalfLifeOptions::new().with_as_of_transaction_time(moment);
    assert_eq!(w.blanks(&people().with_options(then)).records, 220);
}

#[test]
fn equal_cases_are_listed_by_name() {
    let mut w = World::new();
    for _ in 0..19 {
        w.add(0, &[("phone", 1), ("email", 1), ("name", 1)]);
    }
    let blank = EntityId::Node(w.add(0, &[("name", 1)]));
    w.at(30);
    let r = w.blanks(&people());
    assert_eq!(listed(&r), [(blank, "email"), (blank, "phone")]);
}

#[test]
fn one_property_or_the_edges() {
    let mut w = World::new();
    let ids = w.crowd(20, 19);
    w.at(3);
    let knows: Vec<_> = (0..20)
        .map(|k| {
            let p = if k == 0 {
                props(&[])
            } else {
                props(&[("met", 1)])
            };
            w.db.write(|tx| tx.create_edge(ids[k], ids[(k + 1) % 20], "KNOWS", p))
                .unwrap()
        })
        .collect();
    w.at(30);
    let all = w.blanks(&people());
    let mut query = people();
    query.cohort = Cohort::NodeProperty {
        label: "Person".into(),
        key: "email".into(),
    };
    let email = w.blanks(&query);
    assert_eq!((names(&email), &email.items), (vec!["email"], &all.items));
    query.cohort = Cohort::EdgeType("KNOWS".into());
    let edges = w.blanks(&query);
    assert_eq!(listed(&edges), [(EntityId::Edge(knows[0]), "met")]);
}

#[test]
fn too_few_records_are_no_rule() {
    let mut w = World::new();
    w.crowd(20, 19);
    w.at(30);
    let with = |n| people().with_options(HalfLifeOptions::new().with_min_events(n));
    assert_eq!(w.blanks(&with(20)).total, 1);
    let r = w.blanks(&with(21));
    assert_eq!((r.total, r.expected.len(), r.records), (0, 0, 20));
}

#[test]
fn bad_queries_are_refused() {
    let w = World::new();
    let with = |options| people().with_options(options);
    for (query, name) in [
        (people().with_min_share(0.0), "min_share"),
        (people().with_min_share(1.0), "min_share"),
        (people().with_min_share(f64::NAN), "min_share"),
        (people().with_limit(0), "limit"),
        (
            with(HalfLifeOptions::new().with_min_events(0)),
            "min_events",
        ),
        (
            with(HalfLifeOptions::new().with_max_entities(0)),
            "max_entities",
        ),
        (
            BlankSpotQuery::new(Cohort::NodeLabel(String::new())),
            "cohort",
        ),
    ] {
        let err = w.db.blank_spots(&query).unwrap_err();
        assert!(
            matches!(&err, Error::Query(QueryError::InvalidParameter { parameter, .. }) if parameter == name),
            "{name}: {err:?}"
        );
    }
    // Nothing on record, nothing missing.
    let r = w.blanks(&people());
    assert_eq!((r.total, r.expected.len(), r.records), (0, 0, 0));
}

// ---- model -------------------------------------------------------------

/// What one person of the model is given on each day.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    Email,
    Other,
    Backfill,
    Delete,
}

/// The day a person was added, the day they got an email, the day they went.
type Life = (i64, Option<i64>, Option<i64>);

/// The share with an email by each age, worked out one day at a time.
fn shares_by_day(lives: &[Life], now: i64, min_records: usize) -> Vec<f64> {
    let mut share = 0.0;
    let mut open = true;
    (0..=now)
        .map(|age| {
            let without = lives.iter().filter(|l| {
                let reaches = l.2.unwrap_or(now) - l.0 >= age;
                reaches && l.1.is_none_or(|got| got - l.0 >= age)
            });
            let without = without.count();
            let got = lives.iter().filter(|l| l.1 == Some(l.0 + age)).count();
            if got > 0 {
                open &= without >= min_records;
                if open {
                    share += (1.0 - share) * got as f64 / without as f64;
                }
            }
            share
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// One less the survival curve of "still without it".
    #[test]
    fn the_shares_are_one_less_the_survival_curve(
        facts in prop::collection::vec((0..12i64, any::<bool>()), 1..30),
    ) {
        let (mut ages, mut arrived, mut watched, mut observed) = (vec![], vec![], vec![], vec![]);
        for (k, &(age, came)) in facts.iter().enumerate() {
            // One that arrived is watched on for a while.
            let extra = if came { i64::try_from(k % 4).unwrap() } else { 0 };
            watched.push(age + extra);
            if came {
                ages.push(age);
                arrived.push(age + extra);
                observed.push(Observation::event(age));
            } else {
                observed.push(Observation::censored(age));
            }
        }
        for list in [&mut ages, &mut arrived, &mut watched] {
            list.sort_unstable();
        }
        let steps = shares(&ages, &arrived, &watched, 1);
        let curve = kaplan_meier(&observed);
        let mut distinct = ages.clone();
        distinct.dedup();
        prop_assert_eq!(steps.iter().map(|s| s.0).collect::<Vec<_>>(), distinct);
        for (age, share) in steps {
            prop_assert!(close(share, 1.0 - curve.survival_at(age)), "{age}: {share}");
        }
    }

    #[test]
    fn the_answer_matches_a_walk_over_the_days(
        born in prop::collection::vec((0..10i64, any::<bool>()), 1..9),
        ops in prop::collection::vec(
            (0..9usize, prop_oneof![
                4 => Just(Step::Email), 1 => Just(Step::Other),
                1 => Just(Step::Backfill), 1 => Just(Step::Delete),
            ]), 0..24),
        min_records in 1..4usize,
        asked in 9..35i64,
    ) {
        // No fraction of small counts, so rounding decides nothing.
        const MIN_SHARE: f64 = 0.400_07;
        let mut born = born;
        born.sort_unstable();
        let mut w = World::new();
        let mut lives: Vec<Life> = Vec::new();
        let ids: Vec<_> = born
            .iter()
            .map(|&(d, mailed)| {
                lives.push((d, mailed.then_some(d), None));
                // True from ten days before it is recorded.
                let start = [("name", 1), ("email", 1)];
                let values = if mailed { &start[..] } else { &start[..1] };
                w.node_from("Person", (d, d - 10), values)
            })
            .collect();
        let query = BlankSpotQuery::new(Cohort::NodeProperty {
            label: "Person".into(),
            key: "email".into(),
        })
        .with_min_share(MIN_SHARE)
        .with_options(HalfLifeOptions::new().with_min_events(min_records));

        let mut then = None;
        for d in 10..36i64 {
            if d == asked + 1 {
                // Late on the day before.
                let now = Timestamp::new(day(d).wallclock() - 1, 0).unwrap();
                then = Some((now, lives.clone()));
            }
            let Some(&(who, step)) = ops.get(usize::try_from(d - 10).unwrap()) else { continue };
            let Some(&id) = ids.get(who) else { continue };
            if lives[who].2.is_some() {
                continue;
            }
            match step {
                Step::Email => w.set(id, d, &[("email", d)]),
                Step::Other => w.set(id, d, &[("name", d)]),
                Step::Backfill => w.set_from(id, (d, born[who].0 - 5), &[("name", d)]),
                Step::Delete => {
                    w.at(d);
                    w.db.write(|tx| tx.delete_node(id)).unwrap();
                    lives[who].2 = Some(d);
                }
            }
            if step == Step::Email {
                lives[who].1 = lives[who].1.or(Some(d));
            }
        }
        w.at(40);

        let check = |r: &BlankSpots, lives: &[Life], now: i64| -> std::result::Result<(), TestCaseError> {
            let by_day = shares_by_day(lives, now, min_records);
            let due = by_day.iter().position(|&s| s >= MIN_SHARE);
            let mut expected = Vec::new();
            if let Some(due) = due.map(|d| i64::try_from(d).unwrap()) {
                for (life, &id) in lives.iter().zip(&ids) {
                    if life.1.is_none() && life.2.is_none() && now - life.0 >= due {
                        let share = by_day[usize::try_from(now - life.0).unwrap()];
                        expected.push((EntityId::Node(id), day(life.0 + due), share));
                    }
                }
            }
            prop_assert_eq!(r.expected.len(), usize::from(due.is_some()));
            prop_assert_eq!(r.total, expected.len());
            for (entity, due_at, share) in expected {
                let item = r.items.iter().find(|i| i.entity == entity).unwrap();
                prop_assert_eq!(item.due_at, due_at);
                prop_assert!(close(item.share, share), "{} {}", item.share, share);
            }
            let sorted = r.items.is_sorted_by(|a, b| {
                a.share > b.share || (a.share == b.share && a.due_at >= b.due_at)
            });
            prop_assert!(sorted, "{:?}", r.items);
            Ok(())
        };
        check(&w.blanks(&query), &lives, 40)?;
        // As of an earlier moment, what came later is not known.
        let (moment, lives) = then.unwrap();
        let mut past = query;
        past.options.as_of_transaction_time = Some(moment);
        check(&w.blanks(&past), &lives, asked)?;
    }
}
