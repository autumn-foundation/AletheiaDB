//! Namespace scope: every half-life read answers from a scope as if the rest of
//! the database did not exist.
use proptest::prelude::*;

use super::loose_ends::tests::{World, day, days, props};
use super::*;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::error::StorageError;
use crate::core::namespace::{Namespace, NamespaceError};

const PLANNER: &str = "agent:planner";
const SCOUT: &str = "agent:scout";

// ---- fixtures ----------------------------------------------------------

fn ns(name: &str) -> Namespace {
    Namespace::new(name).unwrap()
}

fn only(name: &str) -> NamespaceScope {
    NamespaceScope::single(ns(name))
}

fn within(scope: NamespaceScope) -> HalfLifeOptions {
    HalfLifeOptions::new().with_min_events(1).with_scope(scope)
}

fn person() -> Cohort {
    Cohort::NodeLabel("Person".into())
}

impl World {
    /// A world with a namespace for each of the two agents.
    fn shared() -> Self {
        let w = Self::new();
        for name in [PLANNER, SCOUT] {
            w.db.create_namespace(name, None).unwrap();
        }
        w
    }

    fn node_in(&mut self, name: &str, label: &str, d: i64, values: &[(&str, i64)]) -> NodeId {
        self.at(d);
        let options = WriteRequestOptions::new()
            .with_valid_from(day(d))
            .with_namespace(ns(name));
        self.db
            .write(|tx| tx.create_node_with_options(label, props(values), options))
            .unwrap()
    }

    fn edge_in(&mut self, name: &str, kind: &str, d: i64, (from, to): (NodeId, NodeId)) -> EdgeId {
        self.at(d);
        let options = WriteRequestOptions::new()
            .with_valid_from(day(d))
            .with_namespace(ns(name));
        self.db
            .write(|tx| tx.create_edge_with_options(from, to, kind, props(&[]), options))
            .unwrap()
    }

    /// Four people of `name`, created on day 0, each with a new email every
    /// `every` days up to day 100.
    fn people_of(&mut self, name: &str, every: usize) -> Vec<NodeId> {
        let ids: Vec<_> = (0..4)
            .map(|_| self.node_in(name, "Person", 0, &[("email", 0)]))
            .collect();
        for d in (0..=100).step_by(every).skip(1) {
            for &id in &ids {
                self.set(id, d, &[("email", d)]);
            }
        }
        ids
    }

    fn half_life(&self, cohort: Cohort, scope: NamespaceScope) -> VolatilityStats {
        self.db.knowledge_half_life(cohort, &within(scope)).unwrap()
    }
}

// ---- the answer --------------------------------------------------------

#[test]
fn an_agent_learns_from_the_namespaces_it_can_see() {
    let mut w = World::shared();
    // Each agent's clock starts over, so interleave by day.
    let mine: Vec<_> = (0..4)
        .map(|_| w.node_in(PLANNER, "Person", 0, &[("email", 0)]))
        .collect();
    let theirs: Vec<_> = (0..4)
        .map(|_| w.node_in(SCOUT, "Person", 0, &[("email", 0)]))
        .collect();
    for d in (10..=100).step_by(10) {
        for &id in &mine {
            w.set(id, d, &[("email", d)]);
        }
        if d % 50 == 0 {
            for &id in &theirs {
                w.set(id, d, &[("email", d)]);
            }
        }
    }

    let planner = w.half_life(person(), only(PLANNER));
    assert_eq!(planner.half_life, Some(days(10)));
    assert_eq!((planner.event_count, planner.censored_count), (40, 4));
    let scout = w.half_life(person(), only(SCOUT));
    assert_eq!(scout.half_life, Some(days(50)));
    assert_eq!((scout.event_count, scout.censored_count), (8, 4));

    // A list is a union, and nobody lives in `default`.
    let both = NamespaceScope::list(vec![ns(PLANNER), ns(SCOUT)]).unwrap();
    let all = w.half_life(person(), NamespaceScope::All);
    assert_eq!(all.event_count, 48);
    assert_eq!(w.half_life(person(), both), all);
    assert_eq!(w.half_life(person(), only("default")).observation_count, 0);
    let unset = HalfLifeOptions::new().with_min_events(1);
    assert_eq!(w.db.knowledge_half_life(person(), &unset).unwrap(), all);
}

#[test]
fn a_record_that_is_gone_keeps_its_namespace() {
    let mut w = World::shared();
    let mine = w.people_of(PLANNER, 25);
    let theirs = w.node_in(SCOUT, "Person", 100, &[("email", 0)]);
    w.at(110);
    w.db.write(|tx| tx.delete_node(mine[0])).unwrap();
    w.db.retract_node(mine[1], day(110)).unwrap();
    w.db.write(|tx| tx.delete_node(theirs)).unwrap();

    let stats = w.half_life(person(), only(PLANNER));
    assert_eq!((stats.event_count, stats.censored_count), (18, 2));
    let stats = w.half_life(person(), only(SCOUT));
    assert_eq!((stats.event_count, stats.censored_count), (1, 0));
    // The other scan: the schedule sees the same lifespans.
    let query = RecheckQuery::new(person()).with_options(within(only(PLANNER)));
    let schedule = w.db.recheck_schedule(&query).unwrap();
    assert_eq!(schedule.stats.event_count, 18);
}

/// The cap keeps the lowest ids. Applied before the scope, the agent that came
/// first would use it up.
#[test]
fn the_entity_cap_counts_only_what_is_in_scope() {
    let mut w = World::shared();
    w.people_of(SCOUT, 50);
    for _ in 0..3 {
        w.node_in(PLANNER, "Person", 100, &[("email", 1)]);
    }
    w.at(120);
    let options = within(only(PLANNER)).with_max_entities(3);
    let stats = w.db.knowledge_half_life(person(), &options).unwrap();
    assert_eq!((stats.observation_count, stats.sampled), (3, false));
    let query = RecheckQuery::new(person()).with_options(options.clone());
    let schedule = w.db.recheck_schedule(&query).unwrap();
    assert_eq!(schedule.stats.observation_count, 3);
    assert!(!schedule.stats.sampled);

    let options = options.with_max_entities(2);
    let stats = w.db.knowledge_half_life(person(), &options).unwrap();
    assert_eq!((stats.observation_count, stats.sampled), (2, true));
}

#[test]
fn an_edge_is_in_scope_by_its_own_namespace() {
    let mut w = World::shared();
    let a = w.node_in(PLANNER, "Person", 0, &[]);
    let b = w.node_in(SCOUT, "Person", 0, &[]);
    let mine = w.edge_in(PLANNER, "KNOWS", 0, (a, b));
    let theirs = w.edge_in(SCOUT, "KNOWS", 0, (a, b));
    w.at(30);
    w.db.write(|tx| tx.delete_edge(theirs)).unwrap();

    let knows = || Cohort::EdgeType("KNOWS".into());
    let stats = w.half_life(knows(), only(PLANNER));
    assert_eq!((stats.event_count, stats.censored_count), (0, 1));
    let stats = w.half_life(knows(), only(SCOUT));
    assert_eq!((stats.event_count, stats.censored_count), (1, 0));

    let page =
        w.db.staleness_inventory(
            knows(),
            StalenessThreshold::AbsoluteAge(days(1)),
            0,
            10,
            &within(only(PLANNER)),
        )
        .unwrap();
    let listed: Vec<_> = page.entries.iter().map(|e| e.entity).collect();
    assert_eq!(listed, [EntityId::Edge(mine)]);
}

/// Outside the scope reads like missing, so the error says nothing about it.
#[test]
fn a_fact_outside_the_scope_is_not_found() {
    let mut w = World::shared();
    let mine = w.people_of(PLANNER, 25)[0];
    let theirs = w.node_in(SCOUT, "Person", 100, &[]);
    let edge = w.edge_in(SCOUT, "KNOWS", 100, (mine, theirs));
    w.at(110);
    let fresh = |entity, scope| w.db.fact_freshness(entity, &within(scope));

    let score = fresh(EntityId::Node(mine), only(PLANNER)).unwrap();
    assert_eq!(score.age_in_half_lives, Some(10.0 / 25.0));
    assert!(fresh(EntityId::Edge(edge), only(SCOUT)).is_ok());

    let gone = NodeId::new(9_999).unwrap();
    for id in [theirs, gone] {
        let err = fresh(EntityId::Node(id), only(PLANNER)).unwrap_err();
        assert!(
            matches!(err, Error::Storage(StorageError::NodeNotFound(found)) if found == id),
            "{err:?}"
        );
    }
    let gone = EdgeId::new(9_999).unwrap();
    for id in [edge, gone] {
        let err = fresh(EntityId::Edge(id), only(PLANNER)).unwrap_err();
        assert!(
            matches!(err, Error::Storage(StorageError::EdgeNotFound(found)) if found == id),
            "{err:?}"
        );
    }
}

/// Two scopes never share cached statistics; two ways to write one scope do.
#[test]
fn the_cache_tells_scopes_apart() {
    let mut w = World::shared();
    w.people_of(PLANNER, 25);
    w.at(110);
    let list = |names: &[&str]| NamespaceScope::list(names.iter().map(|n| ns(n)).collect());
    for (scope, entries) in [
        (NamespaceScope::All, 1),
        (only(PLANNER), 2),
        (only(SCOUT), 3),
        (list(&[SCOUT]).unwrap(), 3),
        (list(&[PLANNER, SCOUT]).unwrap(), 4),
        (list(&[SCOUT, PLANNER, SCOUT]).unwrap(), 4),
    ] {
        let expected = if entries == 3 { 0 } else { 20 };
        let stats = w.half_life(person(), scope);
        assert_eq!(stats.observation_count, expected);
        assert_eq!(w.db.half_life_cache.entry_count(), entries);
    }
}

/// Every read, asked over `options`.
fn ask_all(w: &World, options: &HalfLifeOptions) -> Vec<Result<String>> {
    let db = &w.db;
    let anything = StalenessThreshold::AbsoluteAge(Duration::ZERO);
    let recheck = RecheckQuery::new(person()).with_options(options.clone());
    let nowcast = NowcastQuery::new(person(), day(0), day(5)).with_options(options.clone());
    let shift = VolatilityShiftQuery::new(person(), day(4)).with_options(options.clone());
    let surprise = SurpriseQuery::new(person(), day(12))
        .with_max_chance(0.5)
        .with_options(options.clone());
    let blank = BlankSpotQuery::new(person())
        .with_min_share(0.2)
        .with_options(options.clone());
    let loose = LooseEndsQuery::new(person())
        .within(days(2))
        .with_min_share(0.2)
        .with_min_lift(1.0)
        .with_options(options.clone());
    let knock = KnockOnQuery::new("Company", "WORKS_AT", "Person")
        .within(days(2))
        .with_min_share(0.2)
        .with_min_lift(1.0)
        .with_options(options.clone());
    vec![
        db.knowledge_half_life(person(), options)
            .map(|r| format!("{r:?}")),
        db.staleness_inventory(person(), anything, 0, 99, options)
            .map(|r| format!("{r:?}")),
        db.recheck_schedule(&recheck).map(|r| format!("{r:?}")),
        db.nowcast(&nowcast).map(|r| format!("{r:?}")),
        db.volatility_shift(&shift).map(|r| format!("{r:?}")),
        db.surprising_changes(&surprise).map(|r| format!("{r:?}")),
        db.blank_spots(&blank).map(|r| format!("{r:?}")),
        db.loose_ends(&loose).map(|r| format!("{r:?}")),
        db.knock_ons(&knock).map(|r| format!("{r:?}")),
    ]
}

#[test]
fn every_read_refuses_a_bad_scope() {
    let mut w = World::shared();
    let id = w.people_of(PLANNER, 25)[0];
    w.at(110);
    let check = |scope: &NamespaceScope, is_expected: fn(&NamespaceError) -> bool| {
        let options = within(scope.clone());
        let freshness = w.db.fact_freshness(EntityId::Node(id), &options);
        let mut answers = ask_all(&w, &options);
        answers.push(freshness.map(|r| format!("{r:?}")));
        for (read, answer) in answers.into_iter().enumerate() {
            assert!(
                matches!(&answer, Err(Error::Namespace(e)) if is_expected(e)),
                "read {read} of {scope:?}: {answer:?}"
            );
        }
    };
    check(&only("agent:nobody"), |e| {
        matches!(e, NamespaceError::NotFound { .. })
    });
    check(&NamespaceScope::List(vec![]), |e| {
        matches!(e, NamespaceError::InvalidName { .. })
    });

    // Also once an answer for it is in the cache.
    w.half_life(person(), only(SCOUT));
    w.db.delete_namespace(SCOUT).unwrap();
    let again = w.db.knowledge_half_life(person(), &within(only(SCOUT)));
    assert!(matches!(
        again,
        Err(Error::Namespace(NamespaceError::NotFound { .. }))
    ));
}

/// Asked about a node it cannot see, an agent gets the empty list it would get
/// for one that does not exist.
#[test]
fn asking_about_a_hidden_node_lists_nothing() {
    let mut w = World::shared();
    let mut firms = Vec::new();
    for name in [PLANNER, SCOUT] {
        let firm = w.node_in(name, "Company", 0, &[("city", 1)]);
        let staff = [(); 2].map(|()| w.node_in(name, "Person", 0, &[("office", 1), ("desk", 1)]));
        for id in staff {
            w.edge_in(name, "WORKS_AT", 0, (id, firm));
        }
        firms.push((firm, staff));
    }
    // In each firm one of two follows with the office, and nobody with the desk
    // but the first.
    for &(firm, [first, second]) in &firms {
        w.set(firm, 50, &[("city", 2)]);
        w.set(first, 50, &[("office", 2), ("desk", 2)]);
        w.set(second, 50, &[("office", 2)]);
    }
    w.at(100);
    let (planner, scout) = (firms[0], firms[1]);

    let knock = |firm| {
        let query = KnockOnQuery::new("Company", "WORKS_AT", "Person")
            .for_changed(firm)
            .within(days(5))
            .with_min_share(0.5)
            .with_options(within(only(PLANNER)));
        let found = w.db.knock_ons(&query).unwrap();
        found.items.iter().map(|i| i.node).collect::<Vec<_>>()
    };
    assert_eq!(knock(planner.0), [planner.1[1]]);
    assert_eq!(knock(scout.0), []);

    let loose = |id| {
        let query = LooseEndsQuery::new(person())
            .for_entity(EntityId::Node(id))
            .within(days(5))
            .with_min_share(0.5)
            .with_options(within(only(PLANNER)));
        w.db.loose_ends(&query).unwrap().total
    };
    assert_eq!(loose(planner.1[1]), 1);
    assert_eq!(loose(scout.1[1]), 0);
}

// ---- model -------------------------------------------------------------

/// What one step of a history does.
type Op = (usize, i64, usize, i64);

/// Two companies and four people linked to them, half of each and of the links
/// in either namespace, then `ops`. With `renamed`, the scout's records are the
/// same but have labels that no query asks about.
fn play(owners: &[bool], ops: &[Op], renamed: bool) -> World {
    let mut w = World::shared();
    let at_home = |k: usize| if owners[k] { PLANNER } else { SCOUT };
    let label = |k: usize, name: &'static str| {
        if renamed && !owners[k] {
            "Hidden"
        } else {
            name
        }
    };
    let nodes: Vec<_> = (0..6)
        .map(|k| {
            let name = if k < 2 { "Company" } else { "Person" };
            w.node_in(at_home(k), label(k, name), 0, &[("a", 0), ("b", 0)])
        })
        .collect();
    let edges: Vec<_> = (6..14)
        .map(|k| {
            let ends = (nodes[2 + (k - 6) / 2], nodes[k % 2]);
            w.edge_in(at_home(k), label(k, "WORKS_AT"), 0, ends)
        })
        .collect();
    let mut gone = [false; 14];
    for (i, &(target, late, action, value)) in ops.iter().enumerate() {
        let today = i64::try_from(i).unwrap() + 4;
        w.at(today);
        if gone[target] {
            continue;
        }
        if target >= 6 {
            w.db.write(|tx| tx.delete_edge(edges[target - 6])).unwrap();
            gone[target] = true;
        } else if action == 0 {
            w.db.write(|tx| tx.delete_node(nodes[target])).unwrap();
            gone[target] = true;
        } else {
            // Nobody starts with "c".
            let key = ["a", "b", "c"][action % 3];
            w.set_from(nodes[target], (today, today - late), &[(key, value)]);
        }
    }
    w.at(40);
    w
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// The answer in a scope is the answer of a database in which the other
    /// records are something else: same ids, same times, same everything.
    #[test]
    fn a_scope_reads_as_if_the_rest_were_not_there(
        owners in prop::collection::vec(any::<bool>(), 14),
        ops in prop::collection::vec((0..14usize, 0..4i64, 0..9usize, 0..3i64), 0..30),
        as_of in prop::option::of(1..40i64),
    ) {
        let ask = |renamed: bool| {
            let w = play(&owners, &ops, renamed);
            let scope = if renamed { NamespaceScope::All } else { only(PLANNER) };
            let mut options = within(scope);
            options.as_of_transaction_time = as_of.map(day);
            let answers = ask_all(&w, &options);
            answers.into_iter().map(|a| a.map_err(|e| e.to_string())).collect::<Vec<_>>()
        };
        prop_assert_eq!(ask(false), ask(true));
    }
}
