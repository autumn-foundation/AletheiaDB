//! Knock-ons: `db.knock_ons` over the real write path on a simulated clock, and
//! a day-by-day model of the same writes.
use proptest::prelude::*;

use super::super::loose_ends::tests::{KEYS, Model, World, day, days, props};
use super::*;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::error::{Error, QueryError};
use crate::core::id::EdgeId;

// ---- fixtures ----------------------------------------------------------

impl World {
    fn company(&mut self, d: i64) -> NodeId {
        self.node_from("Company", (d, d), &[("city", 1), ("size", 9)])
    }

    fn worker(&mut self, d: i64, company: NodeId) -> NodeId {
        let person = self.node_from("Person", (d, d), &[("office", 1), ("born", 1980)]);
        self.link((d, d), person, company);
        person
    }

    /// Record on day `d` that `person` has worked at `company` since `began`.
    fn link(&mut self, (d, began): (i64, i64), person: NodeId, company: NodeId) -> EdgeId {
        self.at(d);
        let from = WriteRequestOptions::new().with_valid_from(day(began));
        self.db
            .write(|tx| tx.create_edge_with_options(person, company, "WORKS_AT", props(&[]), from))
            .unwrap()
    }

    /// `companies` with five people each, all created on day 0. Each company
    /// moves on day 50, and the office of the first `movers` of its people three
    /// days later.
    fn town(&mut self, companies: usize, movers: usize) -> Vec<(NodeId, Vec<NodeId>)> {
        let town: Vec<_> = (0..companies)
            .map(|_| {
                let company = self.company(0);
                let people: Vec<_> = (0..5).map(|_| self.worker(0, company)).collect();
                (company, people)
            })
            .collect();
        for (company, _) in &town {
            self.set(*company, 50, &[("city", 2)]);
        }
        for (_, people) in &town {
            for &person in &people[..movers] {
                self.set(person, 53, &[("office", 2)]);
            }
        }
        town
    }

    fn ask(&self, query: &KnockOnQuery) -> KnockOns {
        self.db.knock_ons(query).unwrap()
    }
}

/// A window of ten days, and pairs learned from ten changes.
fn query() -> KnockOnQuery {
    KnockOnQuery::new("Company", "WORKS_AT", "Person")
        .within(days(10))
        .with_options(HalfLifeOptions::new().with_min_events(10))
}

fn pairs(r: &KnockOns) -> Vec<(&str, &str, usize)> {
    r.pairs
        .iter()
        .map(|p| (p.changed.as_str(), p.follower.as_str(), p.changes))
        .collect()
}

fn left(r: &KnockOns) -> Vec<(NodeId, &str)> {
    r.items
        .iter()
        .map(|i| (i.node, i.property.as_str()))
        .collect()
}

fn suggest(value: i64, basis: SuggestionBasis, reliability: f64) -> Option<Suggestion> {
    Some(Suggestion {
        value: PropertyValue::Int(value),
        basis,
        reliability,
    })
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

// ---- the answer --------------------------------------------------------

#[test]
fn an_office_that_did_not_move_with_the_company_is_listed() {
    let mut w = World::new();
    // Ten times 4/5 is 0.8, whatever the rounding.
    let town = w.town(10, 4);
    w.at(100);
    let r = w.ask(&query());
    assert_eq!(pairs(&r), [("city", "office", 10)]);
    assert!(close(r.pairs[0].share, 0.8));
    // Four of five are within ten days of a move on days 43 to 63, of the 90
    // days with a full window.
    assert!(close(r.pairs[0].background, 0.8 * 20.0 / 90.0));
    let behind: Vec<_> = town.iter().map(|(_, p)| (p[4], "office")).collect();
    assert_eq!(left(&r), behind);
    let share = r.items[0].share;
    assert_eq!(
        r.items[0],
        KnockOn {
            node: town[0].1[4],
            property: "office".into(),
            held_since: day(0),
            cause: town[0].0,
            because: "city".into(),
            changed_at: day(50),
            share,
            due_by: day(60),
            suggestion: suggest(2, SuggestionBasis::Cause, 1.0),
        }
    );
    assert!(close(share, 0.8));
    assert_eq!((r.total, r.overdue), (10, 10));
    assert_eq!((r.sampled, r.entities_skipped, r.erased), (false, 0, 0));
}

#[test]
fn a_fresh_move_says_whom_to_ask_before_it_is_overdue() {
    let mut w = World::new();
    w.town(10, 5);
    let (acme, bolt) = (w.company(70), w.company(70));
    let [ann, bob, cy] = [acme, acme, bolt].map(|c| w.worker(70, c));
    w.set(acme, 100, &[("city", 2)]);
    w.set(bolt, 101, &[("city", 2)]);

    let r = w.ask(&query());
    // Too new to teach, not too new to ask about. Latest move first.
    assert_eq!(pairs(&r), [("city", "office", 10)]);
    let office = |n| (n, "office");
    assert_eq!(left(&r), [cy, ann, bob].map(office));
    assert_eq!((r.total, r.overdue), (3, 0));

    let one = w.ask(&query().for_changed(acme));
    assert_eq!((left(&one), one.total), ([ann, bob].map(office).into(), 2));
    assert_eq!(one.pairs, r.pairs);
    let first = w.ask(&query().with_limit(1));
    assert_eq!((left(&first), first.total), (vec![office(cy)], 3));

    // The last day of the window is still in it.
    w.at(110);
    assert_eq!(w.ask(&query()).overdue, 0);
    w.at(111);
    assert_eq!(w.ask(&query()).overdue, 2);
}

#[test]
fn a_change_or_a_restated_value_settles_it() {
    let mut w = World::new();
    w.town(10, 5);
    let acme = w.company(60);
    let [early, before, late, restated, other] = [(); 5].map(|()| w.worker(60, acme));
    w.set(before, 89, &[("office", 2)]);
    w.set(early, 90, &[("office", 2)]);
    w.set(acme, 100, &[("city", 2)]);
    let all = |ids: &[NodeId]| ids.iter().map(|&n| (n, "office")).collect::<Vec<_>>();
    // Eleven days before is no answer to this move.
    let open = [before, late, restated, other];
    assert_eq!(left(&w.ask(&query())), all(&open));

    w.set(late, 130, &[("office", 2)]);
    w.set(restated, 130, &[("office", 1)]);
    // Says nothing about the office.
    w.set(other, 130, &[("born", 1970)]);
    assert_eq!(left(&w.ask(&query())), all(&[before, other]));
}

/// The change is the unit: one large company does not make a rule.
#[test]
fn each_change_counts_once_whatever_the_number_of_people() {
    let mut w = World::new();
    let big = w.company(0);
    let crowd: Vec<_> = (0..40).map(|_| w.worker(0, big)).collect();
    let small = w.company(0);
    let two = [w.worker(0, small), w.worker(0, small)];
    w.set(big, 50, &[("city", 2)]);
    w.set(small, 50, &[("city", 2)]);
    for id in crowd {
        w.set(id, 50, &[("office", 2)]);
    }
    w.set(two[0], 50, &[("office", 2)]);
    w.at(100);
    assert_eq!(w.ask(&query()).pairs, []);
    let mut of_two = query().with_min_share(0.75);
    of_two.options.min_events = 2;
    let r = w.ask(&of_two);
    assert_eq!(pairs(&r), [("city", "office", 2)]);
    // All of forty, and one of two.
    assert!(close(r.pairs[0].share, 0.75), "{}", r.pairs[0].share);
    assert_eq!(left(&r), [(two[1], "office")]);
    assert_eq!(w.ask(&of_two.with_min_share(0.76)).pairs, []);
}

#[test]
fn a_property_that_changes_all_the_time_does_not_follow() {
    let mut w = World::new();
    let town = w.town(10, 5);
    for d in (54..=99).step_by(5) {
        for (company, people) in &town {
            for &id in people {
                w.set(id, d, &[("seen", d)]);
            }
            if d == 79 {
                w.set(*company, d, &[("size", 10)]);
            }
        }
    }
    w.at(100);
    assert_eq!(pairs(&w.ask(&query())), [("city", "office", 10)]);
    // It does change after the size does. It would have anyway.
    let any = w.ask(&query().with_min_lift(1.0));
    assert_eq!(
        pairs(&any),
        [("city", "office", 10), ("size", "seen", 10)],
        "nobody was `seen` yet when the city changed"
    );
    assert!(close(any.pairs[1].background, 1.0));
}

// ---- the new value -----------------------------------------------------

impl World {
    /// Ten companies that move on day 50. The `n`th moves to `100 + n`, and the
    /// offices of its people follow three days later, to `office(n, person)`.
    fn moves<const PEOPLE: usize>(&mut self, office: impl Fn(i64, usize) -> i64) {
        let town: Vec<_> = (0..10)
            .map(|_| {
                let company = self.company(0);
                (company, [(); PEOPLE].map(|()| self.worker(0, company)))
            })
            .collect();
        for (n, (company, _)) in (0..).zip(&town) {
            self.set(*company, 50, &[("city", 100 + n)]);
        }
        for (n, (_, people)) in (0..).zip(&town) {
            for (i, &person) in people.iter().enumerate() {
                self.set(person, 53, &[("office", office(n, i))]);
            }
        }
    }

    /// The one entry of [`query`] about `person`.
    fn suggestion(&self, person: NodeId) -> Option<Suggestion> {
        let mut items = self.ask(&query()).items;
        items.retain(|i| i.node == person);
        assert_eq!(items.len(), 1);
        items.remove(0).suggestion
    }
}

#[test]
fn a_value_that_was_copied_before_is_suggested_again() {
    let mut w = World::new();
    // One of five goes elsewhere each time.
    w.moves::<5>(|n, person| if person == 4 { 7 } else { 100 + n });
    let acme = w.company(60);
    let ann = w.worker(60, acme);
    w.set(acme, 100, &[("city", 555)]);
    let r = w.ask(&query());
    let (copied, agreed) = (r.pairs[0].copied.unwrap(), r.pairs[0].agreed.unwrap());
    assert!(
        close(copied, 0.8) && close(agreed, 0.8),
        "{copied} {agreed}"
    );
    assert_eq!(
        w.suggestion(ann),
        suggest(555, SuggestionBasis::Cause, copied)
    );
    // Nobody is expected to follow a rule that is right less often than asked.
    let strict = w.ask(&query().with_min_share(0.81));
    assert_eq!(
        (strict.total, strict.items[0].suggestion.clone()),
        (1, None)
    );

    // Writing it settles the matter.
    w.set(ann, 101, &[("office", 555)]);
    assert_eq!(w.ask(&query()).total, 0);
}

#[test]
fn what_colleagues_changed_to_is_suggested_if_they_used_to_agree() {
    let mut w = World::new();
    // The office is a building, never the city itself.
    w.moves::<3>(|n, _| 900 - n);
    let acme = w.company(60);
    let [ann, bob, cy, dee, early] = [(); 5].map(|()| w.worker(60, acme));
    // Eleven days before the move: no part of it.
    w.set(early, 89, &[("office", 4)]);
    w.set(acme, 100, &[("city", 555)]);
    let pair = w.ask(&query()).pairs.remove(0);
    assert_eq!((pair.copied, pair.agreed), (Some(0.0), Some(1.0)));
    // Nobody to go by yet.
    assert_eq!(w.suggestion(ann), None);
    w.set(bob, 101, &[("office", 31)]);
    assert_eq!(w.suggestion(ann), suggest(31, SuggestionBasis::Peers, 1.0));
    // One against one, then two against one.
    w.set(cy, 102, &[("office", 32)]);
    assert_eq!(w.suggestion(ann), None);
    w.set(dee, 103, &[("office", 32)]);
    assert_eq!(w.suggestion(ann), suggest(32, SuggestionBasis::Peers, 1.0));
    // What they had when the window closed, not what they went on to. This move
    // is a past case itself by now, and those three did not agree.
    for id in [bob, cy, dee] {
        w.set(id, 150, &[("office", 77)]);
    }
    let agreed = 10.0 / 11.0;
    assert_eq!(
        w.suggestion(ann),
        suggest(32, SuggestionBasis::Peers, agreed)
    );
}

#[test]
fn colleagues_who_never_agreed_are_not_followed() {
    let mut w = World::new();
    // Two and two: whoever is asked about, most of the others say otherwise.
    w.moves::<4>(|n, person| 900 - n + i64::try_from(person % 2).unwrap() * 100);
    let acme = w.company(60);
    let [ann, bob] = [(); 2].map(|()| w.worker(60, acme));
    w.set(acme, 100, &[("city", 555)]);
    w.set(bob, 100, &[("office", 31)]);
    let pair = w.ask(&query()).pairs.remove(0);
    assert_eq!((pair.copied, pair.agreed), (Some(0.0), Some(0.0)));
    assert_eq!(w.suggestion(ann), None);
}

#[test]
fn the_rule_that_was_right_more_often_is_used() {
    let mut w = World::new();
    // Everyone goes to one place, which is the new city nine times in ten.
    w.moves::<3>(|n, _| if n == 0 { 7 } else { 100 + n });
    let acme = w.company(60);
    let [ann, bob] = [(); 2].map(|()| w.worker(60, acme));
    w.set(acme, 100, &[("city", 555)]);
    let copied = w.ask(&query()).pairs[0].copied.unwrap();
    assert!(close(copied, 0.9));
    // The better rule has no answer yet.
    assert_eq!(
        w.suggestion(ann),
        suggest(555, SuggestionBasis::Cause, copied)
    );
    w.set(bob, 101, &[("office", 31)]);
    assert_eq!(w.suggestion(ann), suggest(31, SuggestionBasis::Peers, 1.0));
}

#[test]
fn a_rule_needs_enough_changes_that_someone_followed() {
    let mut w = World::new();
    // One person each: nobody to agree with.
    w.moves::<1>(|n, _| 100 + n);
    let idle = w.company(60);
    let stayed = w.worker(60, idle);
    w.set(idle, 70, &[("city", 555)]);
    w.at(100);
    let r = w.ask(&query());
    assert_eq!((r.pairs[0].changes, r.pairs[0].copied), (11, Some(1.0)));
    assert_eq!(r.pairs[0].agreed, None);
    assert_eq!(
        w.suggestion(stayed),
        suggest(555, SuggestionBasis::Cause, 1.0)
    );
    let eleven = query().with_options(HalfLifeOptions::new().with_min_events(11));
    let r = w.ask(&eleven);
    assert_eq!((r.pairs[0].changes, r.pairs[0].copied), (11, None));
    assert_eq!((r.total, r.items[0].suggestion.clone()), (1, None));
}

/// A cause that moves twice in one window: its people end where it does.
#[test]
fn the_values_compared_are_those_at_the_end_of_the_window() {
    let mut w = World::new();
    let town: Vec<_> = (0..10)
        .map(|_| {
            let company = w.company(0);
            (company, w.worker(0, company))
        })
        .collect();
    for (d, city) in [(50, 2), (55, 3)] {
        for &(company, _) in &town {
            w.set(company, d, &[("city", city)]);
        }
    }
    // On the last day of the first window.
    for &(_, person) in &town {
        w.set(person, 60, &[("office", 3)]);
    }
    w.at(65);
    let pair = w.ask(&query()).pairs.remove(0);
    assert_eq!((pair.changes, pair.copied), (20, Some(1.0)));
}

/// The company has no city any more, so there is none to copy.
#[test]
fn a_removed_value_is_neither_copied_nor_agreed_on() {
    let mut w = World::new();
    let town: Vec<_> = (0..10)
        .map(|_| {
            let company = w.company(0);
            (company, [(); 3].map(|()| w.worker(0, company)))
        })
        .collect();
    for &(company, _) in &town {
        w.at(50);
        w.db.remove_node_property(company, "city").unwrap();
    }
    // On the last day of the window.
    for person in town.iter().flat_map(|(_, people)| people) {
        w.at(60);
        w.db.remove_node_property(*person, "office").unwrap();
    }
    w.at(100);
    let pair = w.ask(&query()).pairs.remove(0);
    assert_eq!(pair.changes, 10);
    assert_eq!((pair.copied, pair.agreed), (None, Some(0.0)));
}

#[test]
fn a_majority_is_more_than_half() {
    let values = [1, 2, 3].map(PropertyValue::Int);
    let [a, b, c] = [0, 1, 2].map(|i| Some(&values[i]));
    let found = |of: &[Option<&PropertyValue>]| majority(of).map(|(v, n)| (v.clone(), n));
    let is = |n: i64, count| Some((PropertyValue::Int(n), count));
    assert_eq!(found(&[]), None);
    assert_eq!(found(&[None]), None);
    assert_eq!(found(&[a]), is(1, 1));
    assert_eq!(found(&[a, b]), None);
    assert_eq!(found(&[a, None]), None);
    assert_eq!(found(&[a, None, a]), is(1, 2));
    assert_eq!(found(&[a, b, c, b, b]), is(2, 3));
    assert_eq!(found(&[a, b, c, b]), None);
    assert_eq!(found(&[a, a, b, b, c]), None);
}

// ---- the edge ----------------------------------------------------------

#[test]
fn only_those_linked_then_and_now_are_expected_to_follow() {
    let mut w = World::new();
    w.town(10, 5);
    let (acme, bolt) = (w.company(60), w.company(60));
    let stayed = w.worker(60, acme);
    let [left_since, joined_since, came_back, moved_in] =
        [(); 4].map(|()| w.node_from("Person", (60, 60), &[("office", 1)]));
    let old_job = w.link((60, 60), left_since, acme);
    let first = w.link((60, 60), came_back, acme);
    w.link((60, 60), moved_in, bolt);
    w.at(61);
    w.db.retract_edge(first, day(61)).unwrap();
    w.set(acme, 100, &[("city", 2)]);
    w.at(105);
    w.db.retract_edge(old_job, day(105)).unwrap();
    w.link((105, 105), joined_since, acme);
    w.link((105, 105), came_back, acme);
    // Started on the day of the move, at the new address.
    w.link((106, 100), moved_in, acme);
    assert_eq!(left(&w.ask(&query())), [(stayed, "office")]);

    // Two edges, one of them ended: still linked. The gap was never one.
    let again = w.link((107, 90), stayed, acme);
    w.at(108);
    w.db.retract_edge(again, day(108)).unwrap();
    assert_eq!(left(&w.ask(&query())), [(stayed, "office")]);
}

#[test]
fn someone_who_left_inside_the_window_teaches_nothing() {
    let mut w = World::new();
    let mut leavers = Vec::new();
    for _ in 0..10 {
        let company = w.company(0);
        let stays = w.worker(0, company);
        let leaves = w.node_from("Person", (0, 0), &[("office", 1)]);
        let gone = w.worker(0, company);
        leavers.push((company, stays, w.link((0, 0), leaves, company), gone));
    }
    for &(company, stays, ..) in &leavers {
        w.set(company, 50, &[("city", 2)]);
        w.set(stays, 50, &[("office", 2)]);
    }
    // The last day of the window.
    w.at(60);
    for &(_, _, edge, gone) in &leavers {
        w.db.retract_edge(edge, day(59)).unwrap();
        w.db.retract_node_detach(gone, day(59)).unwrap();
    }
    w.at(100);
    let r = w.ask(&query());
    assert!(close(r.pairs[0].share, 1.0), "{}", r.pairs[0].share);
    assert_eq!(r.total, 0);
}

#[test]
fn a_person_first_recorded_after_the_move_teaches_nothing() {
    let mut w = World::new();
    let town = w.town(10, 5);
    for (company, _) in &town {
        // On record since day 55, employed since day 0.
        let id = w.node_from("Person", (55, 0), &[("office", 1)]);
        w.link((55, 0), id, *company);
    }
    w.at(100);
    let r = w.ask(&query());
    assert!(close(r.pairs[0].share, 1.0));
    // Recorded after the move was: that office is news, not a leftover.
    assert_eq!(r.total, 0);
}

#[test]
fn deleted_nodes_leave_nothing_behind() {
    let mut w = World::new();
    let town = w.town(10, 4);
    w.at(70);
    let (company, people) = &town[0];
    w.db.write(|tx| tx.delete_node(*company)).unwrap();
    w.db.write(|tx| tx.delete_node(town[1].1[4])).unwrap();
    w.at(100);
    let r = w.ask(&query());
    assert_eq!(pairs(&r), [("city", "office", 10)]);
    assert_eq!(r.total, 8);
    assert!(!r.items.iter().any(|i| i.node == people[4]));
}

#[test]
fn a_value_that_is_new_or_missing_is_not_expected_to_follow() {
    let mut w = World::new();
    w.town(10, 5);
    let acme = w.node_from("Company", (60, 60), &[("size", 9)]);
    let ann = w.worker(60, acme);
    // Its first city replaced nothing.
    w.set(acme, 100, &[("city", 1)]);
    assert_eq!(w.ask(&query()).total, 0);
    let without = w.node_from("Person", (110, 110), &[("born", 1980)]);
    w.link((110, 110), without, acme);
    w.set(acme, 120, &[("city", 2)]);
    assert_eq!(left(&w.ask(&query())), [(ann, "office")]);
}

/// A move recorded late: what happened to the office since, in valid time, was
/// on record already.
#[test]
fn an_office_that_is_newer_than_the_move_is_not_left_behind() {
    let mut w = World::new();
    w.town(10, 5);
    let acme = w.company(60);
    let moved = w.worker(60, acme);
    let first = w.node_from("Person", (60, 60), &[("born", 1980)]);
    w.link((60, 60), first, acme);
    let still = w.worker(60, acme);
    w.set(first, 102, &[("office", 7)]);
    w.set(moved, 120, &[("office", 2)]);
    w.set_from(acme, (130, 100), &[("city", 2)]);
    assert_eq!(left(&w.ask(&query())), [(still, "office")]);
}

/// Deleting a node keeps its edges, so the link alone does not say that a node
/// was there until the window closed.
#[test]
fn a_node_deleted_inside_the_window_teaches_nothing() {
    let mut w = World::new();
    let town = w.town(11, 4);
    w.at(55);
    for (_, people) in &town {
        w.db.write(|tx| tx.delete_node(people[4])).unwrap();
    }
    w.db.write(|tx| tx.delete_node(town[10].0)).unwrap();
    w.at(100);
    let r = w.ask(&query());
    assert_eq!(pairs(&r), [("city", "office", 10)]);
    assert!(close(r.pairs[0].share, 1.0));
    // Full windows: ten companies for 90 days, of which the first 45 with a
    // fifth person, and one for the first 45. A change is near on days 43 to 63.
    let near = 10.0 * (2.0 * 0.8 + 18.0) + 2.0 * 0.8;
    let background = near / (10.0 * 90.0 + 45.0);
    assert!(close(r.pairs[0].background, background));
}

#[test]
fn a_change_with_nobody_linked_is_no_evidence() {
    let mut w = World::new();
    w.town(9, 5);
    let empty = w.company(60);
    w.set(empty, 70, &[("city", 2)]);
    w.at(100);
    assert_eq!(w.ask(&query()).pairs, []);
    let nine = query().with_options(HalfLifeOptions::new().with_min_events(9));
    assert_eq!(pairs(&w.ask(&nine)), [("city", "office", 9)]);
}

#[test]
fn the_background_starts_when_both_ends_are_on_record() {
    // The person, then the company, recorded on day 40 with a past.
    for late in 0..2 {
        let mut w = World::new();
        let mut town = Vec::new();
        for _ in 0..10 {
            let early = [("city", 1), ("office", 1)];
            let labels = ["Person", "Company"];
            town.push((w.node_from(labels[1 - late], (0, 0), &early), None));
        }
        for (_, other) in &mut town {
            let label = ["Person", "Company"][late];
            *other = Some(w.node_from(label, (40, 0), &[("city", 1), ("office", 1)]));
        }
        for &(early, late_one) in &town {
            let late_one = late_one.unwrap();
            let (person, company) = if late == 0 {
                (late_one, early)
            } else {
                (early, late_one)
            };
            w.link((40, 0), person, company);
        }
        for &(early, late_one) in &town {
            for id in [early, late_one.unwrap()] {
                w.set(id, 60, &[("city", 2), ("office", 2)]);
            }
        }
        w.at(100);
        let r = w.ask(&query());
        // Watched on days 40 to 90, with a change near on days 50 to 70.
        assert!(close(r.pairs[0].background, 20.0 / 50.0), "{late}");
    }
}

#[test]
fn several_causes_give_one_entry() {
    let mut w = World::new();
    w.town(10, 5);
    let (acme, bolt) = (w.company(60), w.company(60));
    let ann = w.worker(60, acme);
    w.link((60, 60), ann, bolt);
    w.set(acme, 90, &[("city", 2)]);
    w.set(bolt, 95, &[("city", 2)]);
    let r = w.ask(&query());
    // Equal shares: the latest.
    assert_eq!((r.total, r.items[0].cause), (1, bolt));
    assert_eq!(r.items[0].changed_at, day(95));
    let other = w.ask(&query().for_changed(acme));
    assert_eq!((other.total, other.items[0].cause), (1, acme));
}

#[test]
fn averages_that_differ_by_rounding_are_equal() {
    let (sum, share) = (0.1 + 0.2, 0.3);
    assert!(sum > share);
    assert!(close(rounded(sum), rounded(share)));
    assert!(rounded(0.3 + 2e-9) > rounded(share));
}

#[test]
fn between_nodes_of_one_label_the_direction_matters() {
    let mut w = World::new();
    let mut reports = Vec::new();
    for _ in 0..10 {
        let [boss, report] = [(); 2].map(|()| w.node_from("Person", (0, 0), &[("office", 1)]));
        w.link((0, 0), report, boss);
        // Everyone is their own colleague.
        w.link((0, 0), boss, boss);
        reports.push((boss, report));
    }
    for &(boss, report) in &reports[..9] {
        w.set(boss, 50, &[("office", 2)]);
        w.set(report, 50, &[("office", 2)]);
    }
    let (boss, report) = reports[9];
    w.set(boss, 50, &[("office", 2)]);
    w.at(100);
    let same = |direction| {
        let mut q = KnockOnQuery::new("Person", "WORKS_AT", "Person").with_direction(direction);
        q.window = days(10);
        q.options.min_events = 9;
        w.ask(&q)
    };
    let down = same(Direction::Incoming);
    assert_eq!(pairs(&down), [("office", "office", 10)]);
    assert!(close(down.pairs[0].share, 0.9));
    assert_eq!(left(&down), [(report, "office")]);
    assert_eq!(down.items[0].cause, boss);
    let up = same(Direction::Outgoing);
    assert_eq!((pairs(&up), up.total), (vec![("office", "office", 9)], 0));
    let both = same(Direction::Both);
    assert_eq!(pairs(&both), [("office", "office", 19)]);
    assert_eq!(left(&both), [(report, "office")]);

    let none = KnockOnQuery::new("Company", "WORKS_AT", "Person");
    assert_eq!(w.ask(&none).pairs, []);
}

// ---- scope and bounds --------------------------------------------------

#[test]
fn a_capped_scan_and_cold_history_are_reported() {
    let mut w = World::new();
    let town = w.town(10, 4);
    w.at(100);
    let mut capped = query();
    capped.options.max_entities = 10;
    assert!(w.ask(&capped).sampled);

    let first = w.db.get_node_history(town[0].1[0]).unwrap().versions[0].version_id;
    w.db.historical.write().__test_remove_node_version(first);
    let r = w.ask(&query().with_min_share(0.7));
    assert_eq!((r.sampled, r.entities_skipped), (false, 1));
    assert!(close(r.pairs[0].share, (9.0 * 0.8 + 0.75) / 10.0));
}

#[test]
fn an_erased_property_is_left_out() {
    let mut w = World::new();
    let town = w.town(10, 4);
    w.at(100);
    let q = query();
    let mut finder = Finder::new(&q, day(100).wallclock()).unwrap();
    for (company, people) in &town {
        for (id, is_affected) in people.iter().map(|&p| (p, true)).chain([(*company, false)]) {
            // The year of birth is the one value above 1,000.
            let history = w.db.get_node_history(id).unwrap();
            finder.add_node(
                id,
                history,
                is_affected,
                |v| matches!(v, PropertyValue::Int(n) if *n > 1000),
            );
        }
    }
    assert_eq!(finder.finish().unwrap().erased, 50);
}

#[test]
fn bad_arguments_are_refused() {
    let mut w = World::new();
    w.at(9);
    let none = HalfLifeOptions::new().with_min_events(0);
    for (q, name) in [
        (KnockOnQuery::new("", "WORKS_AT", "Person"), "cohort"),
        (KnockOnQuery::new("Company", "", "Person"), "cohort"),
        (KnockOnQuery::new("Company", "WORKS_AT", ""), "cohort"),
        (query().within(Duration::from_nanos(999)), "window"),
        (query().within(Duration::MAX), "window"),
        (query().with_min_share(0.0), "min_share"),
        (query().with_min_lift(0.99), "min_lift"),
        (query().with_limit(0), "limit"),
        (query().with_options(none), "min_events"),
    ] {
        let err = w.db.knock_ons(&q).unwrap_err();
        assert!(
            matches!(&err, Error::Query(QueryError::InvalidParameter { parameter, .. }) if parameter == name),
            "{name}: {err:?}"
        );
    }
}

// ---- model -------------------------------------------------------------

/// The edges between a cause and an affected node as `(start, end, id)`, in days.
type Edges = Vec<(i64, i64, EdgeId)>;

/// Whether the two were linked on every day in `days`, which are not empty.
fn linked(edges: &Edges, mut days: std::ops::RangeInclusive<i64>) -> bool {
    days.all(|d| edges.iter().any(|&(start, end, _)| start <= d && d < end))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(192))]

    /// Counts, shares, background and knock-ons match a day-by-day walk over the
    /// writes as issued, and an answer as of a past time is the one given then.
    #[test]
    fn answers_match_the_writes_and_replay(
        // (what to write, days it is late, which properties to set, value)
        ops in prop::collection::vec(
            (0..10usize, 0..4i64, prop::array::uniform3(any::<bool>()), 0..3i64), 4..32),
        window in 1..4i64,
    ) {
        let mut w = World::new();
        // Two causes, then three affected nodes.
        let mut models: Vec<Model> = Vec::new();
        for k in 0..5 {
            let label = if k < 2 { "Company" } else { "Person" };
            let values = [(KEYS[0], 0), (KEYS[1], 0)];
            let mut model = Model::new(w.node_from(label, (0, 0), &values), 0);
            model.write(0, 0, &[(0, 0), (1, 0)]);
            models.push(model);
        }
        let mut edges: BTreeMap<(usize, usize), Edges> = BTreeMap::new();
        for a in 0..2 {
            for b in 2..5 {
                if a == b % 2 {
                    let id = w.link((0, 0), models[b].id, models[a].id);
                    edges.insert((a, b), vec![(0, i64::MAX, id)]);
                }
            }
        }
        let mut given = Vec::new();
        let mut q = query().within(days(window.unsigned_abs())).with_min_share(0.5).with_min_lift(1.0);
        q.options.min_events = 1;
        for (today, (what, late, set, value)) in (1..).zip(ops) {
            let began = (today - late).max(0);
            if let Some(m) = models.get_mut(what) {
                let patch: Vec<_> = (0..3).filter(|&k| set[k]).map(|k| (k, value)).collect();
                let named: Vec<_> = patch.iter().map(|&(k, v)| (KEYS[k], v)).collect();
                w.set_from(m.id, (today, began), &named);
                m.write(today, began, &patch);
            } else {
                // End the link that stands, or start another next to it.
                let (a, b) = (what % 2, 2 + usize::try_from(value).unwrap());
                let list = edges.entry((a, b)).or_default();
                w.at(today);
                match list.iter_mut().find(|e| e.1 == i64::MAX && e.0 < began) {
                    Some(open) if set[0] => {
                        w.db.retract_edge(open.2, day(began)).unwrap();
                        open.1 = began;
                    }
                    _ => {
                        let id = w.link((today, began), models[b].id, models[a].id);
                        list.push((began, i64::MAX, id));
                    }
                }
            }
            let answer = w.ask(&q);

            let changes: Vec<_> = models
                .iter()
                .map(|m| [0, 1, 2].map(|k| m.changes(k, today)))
                .collect();
            // (changes, shares) per pair and (days, shares) per property.
            let mut counts: BTreeMap<(usize, usize), (usize, f64)> = BTreeMap::new();
            // The same per rule: the new value of the cause, that of the others.
            let mut rules: BTreeMap<(usize, usize, usize), (usize, f64)> = BTreeMap::new();
            // What those that followed the change of `a` on day `t` had in the end.
            let took = |a: usize, f: usize, t: i64| -> Vec<Option<i64>> {
                let closes = (t + window).min(today);
                (2..5)
                    .filter(|&b| models[b].value(f, t - 1).is_some())
                    .filter(|&b| {
                        let last = (closes - 1).max(t - 1);
                        edges.get(&(a, b)).is_some_and(|e| linked(e, t - 1..=last))
                    })
                    .filter(|&b| changes[b][f].iter().any(|&c| t - window <= c && c <= closes))
                    .map(|b| models[b].value(f, closes))
                    .collect()
            };
            let most = |of: &[Option<i64>]| {
                let count = |v| of.iter().filter(|&&o| o == v).count();
                of.iter().copied().find(|&v| 2 * count(v) > of.len()).flatten()
            };
            let mut moments = [(0.0, 0.0); 3];
            for a in 0..2 {
                let links = |b: usize| edges.get(&(a, b));
                for f in 0..3 {
                    let share = |had: &dyn Fn(usize) -> bool, near: &dyn Fn(i64) -> bool| {
                        let had: Vec<_> = (2..5).filter(|&b| had(b)).collect();
                        let near = |&&b: &&usize| changes[b][f].iter().any(|&c| near(c));
                        let followed = had.iter().filter(near).count();
                        (!had.is_empty()).then(|| followed as f64 / had.len() as f64)
                    };
                    for d in 0..today - window {
                        // From `d` to `d + 1`.
                        let day = share(
                            &|b| models[b].value(f, d).is_some()
                                && links(b).is_some_and(|e| linked(e, d..=d + window)),
                            &|c| d >= c - window && d < c + window,
                        );
                        if let Some(share) = day {
                            moments[f].0 += 1.0;
                            moments[f].1 += share;
                        }
                    }
                    for (l, changed) in changes[a].iter().enumerate() {
                        for &t in changed.iter().filter(|&&t| t + window <= today) {
                            let one = share(
                                &|b| models[b].value(f, t - 1).is_some()
                                    && links(b).is_some_and(|e| linked(e, t - 1..=t + window - 1)),
                                &|c| (c - t).abs() <= window,
                            );
                            if let Some(share) = one {
                                let c = counts.entry((l, f)).or_default();
                                c.0 += 1;
                                c.1 += share;
                            }
                            let took = took(a, f, t);
                            let city = models[a].value(l, t + window);
                            let mut score = |rule, right: usize| {
                                let r = rules.entry((l, f, rule)).or_default();
                                r.0 += 1;
                                r.1 += right as f64 / took.len() as f64;
                            };
                            // A backfill can leave a gap: a value removed, not replaced.
                            // Nothing to copy, and nobody is right about it.
                            if !took.is_empty() && city.is_some() {
                                score(0, took.iter().filter(|&&v| v == city).count());
                            }
                            if took.len() > 1 {
                                let right = (0..took.len()).filter(|&i| {
                                    let mut others = took.clone();
                                    let own = others.remove(i);
                                    own.is_some() && most(&others) == own
                                });
                                score(1, right.count());
                            }
                        }
                    }
                }
            }
            let mut want = BTreeMap::new();
            for (&(l, f), &(n, shares)) in &counts {
                let share = shares / n as f64;
                let background: f64 = moments[f].1 / moments[f].0;
                if share + 1e-9 >= 0.5 && share + 1e-9 >= background {
                    want.insert((l, f), (n, share, background));
                }
            }
            prop_assert_eq!(answer.pairs.len(), want.len());
            for (got, (&(l, f), want)) in answer.pairs.iter().zip(&want) {
                prop_assert_eq!((got.changed.as_str(), got.follower.as_str()), (KEYS[l], KEYS[f]));
                prop_assert_eq!(got.changes, want.0);
                prop_assert!(close(got.share, want.1) && close(got.background, want.2));
                for (rule, got) in [got.copied, got.agreed].into_iter().enumerate() {
                    let want = rules.get(&(l, f, rule)).map(|(n, shares)| shares / *n as f64);
                    prop_assert_eq!(got.is_some(), want.is_some());
                    prop_assert!(got.zip(want).is_none_or(|(g, w)| close(g, w)));
                }
            }

            let mut open = Vec::new();
            for b in 2..5 {
                for f in 0..3 {
                    // The latest change with the largest share, by node if equal.
                    let mut best: Option<(f64, i64, usize, Option<i64>)> = None;
                    for a in 0..2 {
                        for (&(l, _), &(_, share, _)) in want.iter().filter(|(p, _)| p.1 == f) {
                            let Some(&t) = changes[a][l].last() else { continue };
                            let stated = models[b].timeline[f].range(..=today).next_back();
                            let left = models[a].value(l, t).is_some()
                                && edges.get(&(a, b)).is_some_and(|e| linked(e, t - 1..=today))
                                && models[b].value(f, t - 1).is_some()
                                && changes[b][f].iter().all(|&c| c < t - window)
                                && stated.is_some_and(|(_, v)| v.2 <= models[a].timeline[l][&t].1);
                            let stronger = best.is_none_or(|(s, at, ..)| {
                                share > s + 1e-9 || (close(share, s) && t > at)
                            });
                            if left && stronger {
                                let right = |rule| {
                                    let r = rules.get(&(l, f, rule));
                                    r.map(|(n, shares)| shares / *n as f64).filter(|r| r + 1e-9 >= 0.5)
                                };
                                let by_cause = right(0).zip(models[a].value(l, t));
                                let by_peers = right(1).zip(most(&took(a, f, t)));
                                let suggested = match (by_cause, by_peers) {
                                    (Some(c), Some(p)) => Some(if p.0 > c.0 + 1e-9 { p } else { c }),
                                    (c, p) => c.or(p),
                                };
                                best = Some((share, t, a, suggested.map(|s| s.1)));
                            }
                        }
                    }
                    if let Some((_, t, a, suggested)) = best {
                        open.push((models[b].id, KEYS[f], day(t), models[a].id, suggested));
                    }
                }
            }
            let mut got: Vec<_> = answer
                .items
                .iter()
                .map(|i| {
                    let value = i.suggestion.as_ref().map(|s| match s.value {
                        PropertyValue::Int(v) => v,
                        _ => i64::MIN,
                    });
                    (i.node, i.property.as_str(), i.changed_at, i.cause, value)
                })
                .collect();
            got.sort_unstable();
            prop_assert_eq!(got, open);

            // Past every write of this instant.
            let read = Timestamp::new(day(today).wallclock(), 1_000).unwrap();
            q.options.as_of_transaction_time = Some(read);
            given.push((q.clone(), answer));
            q.options.as_of_transaction_time = None;
        }
        for (q, answer) in given {
            prop_assert_eq!(w.ask(&q), answer);
        }
    }
}
