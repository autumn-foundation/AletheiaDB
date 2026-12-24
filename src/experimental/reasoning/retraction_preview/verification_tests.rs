//! Tests for [`AletheiaDB::verification_priority`].

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::api::transaction::WriteRequestOptions;
use crate::core::error::{Error, QueryError};
use crate::core::id::NodeId;
use crate::core::lineage::LineageRef;
use crate::core::property::PropertyMap;
use crate::core::provenance::Provenance;
use crate::core::temporal::time;
use crate::experimental::reasoning::trust_propagation::{MissingConfidencePolicy, TrustPolicy};
use proptest::prelude::*;

const SCRAPER: &str = "scraper";
const REGISTRY: &str = "registry";

fn approx(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "expected {b}, got {a}");
}

fn opts(source: Option<&str>, confidence: Option<f64>) -> WriteRequestOptions {
    if source.is_none() && confidence.is_none() {
        return WriteRequestOptions::new();
    }
    let mut builder = Provenance::builder();
    if let Some(source) = source {
        builder = builder.source(source);
    }
    if let Some(confidence) = confidence {
        builder = builder.confidence(confidence);
    }
    WriteRequestOptions::new().with_provenance(builder.build().unwrap())
}

/// A node from `source` with a declared confidence (or none), derived from
/// `sources`.
fn mk(
    db: &AletheiaDB,
    source: Option<&str>,
    confidence: Option<f64>,
    sources: &[LineageRef],
) -> LineageRef {
    let (node_id, version) = db
        .create_node_with_options_and_lineage(
            "Fact",
            PropertyMap::new(),
            opts(source, confidence),
            sources,
        )
        .unwrap();
    LineageRef::new(node_id, version)
}

fn node(reference: LineageRef) -> NodeId {
    match reference.entity {
        EntityId::Node(id) => id,
        EntityId::Edge(_) => panic!("fixture creates nodes only"),
    }
}

fn plan(db: &AletheiaDB, conclusion: LineageRef) -> VerificationPlan {
    db.verification_priority(&VerificationQuery::new(conclusion.entity))
        .unwrap()
}

fn check_for(plan: &VerificationPlan, premise: LineageRef) -> &PremiseCheck {
    plan.checks
        .iter()
        .find(|c| c.fact == premise.entity)
        .unwrap_or_else(|| panic!("no check for {:?} in {plan:#?}", premise.entity))
}

fn premises(plan: &VerificationPlan) -> Vec<EntityId> {
    plan.checks.iter().map(|c| c.fact).collect()
}

fn weakest_link(db: &AletheiaDB) {
    db.set_trust_policy(TrustPolicy::weakest_link(MissingConfidencePolicy::Zero))
        .unwrap();
}

fn noisy_or(db: &AletheiaDB) {
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
}

// ---- happy path ----

#[test]
fn the_weakest_premise_ranks_first_under_weakest_link() {
    let db = AletheiaDB::new().unwrap();
    weakest_link(&db);
    let strong = mk(&db, Some(REGISTRY), Some(0.9), &[]);
    let weak = mk(&db, Some(SCRAPER), Some(0.4), &[]);
    let middle = mk(&db, Some(REGISTRY), Some(0.7), &[]);
    let conclusion = mk(&db, None, None, &[strong, weak, middle]);

    let plan = plan(&db, conclusion);

    assert_eq!(plan.conclusion, conclusion.entity);
    assert_eq!(plan.head, Some(conclusion));
    approx(plan.confidence, 0.4);
    assert!(!plan.truncated);
    // `middle` and `strong` tie on swing and depth: entity order.
    assert_eq!(
        premises(&plan),
        vec![weak.entity, strong.entity, middle.entity]
    );
    // Confirming the weakest lifts the minimum to the next one; refuting any
    // premise zeroes the conclusion.
    let first = check_for(&plan, weak);
    approx(first.if_confirmed, 0.7);
    approx(first.if_refuted, 0.0);
    approx(first.swing(), 0.7);
    assert_eq!(first.depth, 1);
    assert_eq!(first.head, weak);
    assert_eq!(first.declared, Some(0.4));
    assert_eq!(first.source.as_deref(), Some(SCRAPER));
    assert!(!first.decisive, "no threshold set");
    assert!(!first.truncated);
    for other in [middle, strong] {
        approx(check_for(&plan, other).if_confirmed, 0.4);
        approx(check_for(&plan, other).if_refuted, 0.0);
    }
}

#[test]
fn a_corroborated_premise_swings_less_under_noisy_or() {
    let db = AletheiaDB::new().unwrap();
    noisy_or(&db);
    let lone = mk(&db, Some(SCRAPER), Some(0.6), &[]);
    let witness_a = mk(&db, Some(REGISTRY), Some(0.5), &[]);
    let witness_b = mk(&db, Some(REGISTRY), Some(0.5), &[]);
    let corroborated = mk(&db, None, None, &[witness_a, witness_b]);
    let conclusion = mk(&db, None, None, &[lone, corroborated]);

    let plan = plan(&db, conclusion);

    // corroborated = 1 - 0.5 * 0.5 = 0.75; conclusion = 1 - 0.4 * 0.25 = 0.9.
    approx(plan.confidence, 0.9);
    // lone: confirmed 1.0, refuted 0.0 (a retraction dominates its direct
    // dependent).
    let lone_check = check_for(&plan, lone);
    approx(lone_check.if_confirmed, 1.0);
    approx(lone_check.if_refuted, 0.0);
    assert_eq!(lone_check.depth, 1);
    // witness_a: refuting zeroes `corroborated`, which only removes its
    // contribution: the conclusion keeps 0.6. Confirming gives 1.0.
    let witness_check = check_for(&plan, witness_a);
    approx(witness_check.if_confirmed, 1.0);
    approx(witness_check.if_refuted, 0.6);
    assert_eq!(witness_check.depth, 2);
    assert_eq!(plan.checks[0].fact, lone.entity);
    assert!(lone_check.swing() > witness_check.swing());
}

#[test]
fn a_check_is_decisive_when_its_answer_picks_the_side_of_the_line() {
    let db = AletheiaDB::new().unwrap();
    noisy_or(&db);
    let lone = mk(&db, Some(SCRAPER), Some(0.6), &[]);
    let witness_a = mk(&db, Some(REGISTRY), Some(0.5), &[]);
    let witness_b = mk(&db, Some(REGISTRY), Some(0.5), &[]);
    let corroborated = mk(&db, None, None, &[witness_a, witness_b]);
    let conclusion = mk(&db, None, None, &[lone, corroborated]);

    let at = |threshold: f64| {
        db.verification_priority(
            &VerificationQuery::new(conclusion.entity).with_threshold(threshold),
        )
        .unwrap()
    };

    // At 0.5 the conclusion survives the loss of a witness (0.6) but not the
    // loss of `lone` (0.0).
    let plan = at(0.5);
    assert!(check_for(&plan, lone).decisive);
    assert!(!check_for(&plan, witness_a).decisive);
    // At 0.7 either refutation drops it below the line.
    let plan = at(0.7);
    assert!(check_for(&plan, lone).decisive);
    assert!(check_for(&plan, witness_a).decisive);
    // A confirmed premise reaching the line exactly is on the line.
    let plan = at(1.0);
    assert!(check_for(&plan, lone).decisive);
}

#[test]
fn checks_are_ordered_by_swing_then_depth_then_entity() {
    let db = AletheiaDB::new().unwrap();
    weakest_link(&db);
    let deep = mk(&db, Some(SCRAPER), Some(0.3), &[]);
    let mid = mk(&db, None, None, &[deep]);
    let near = mk(&db, Some(SCRAPER), Some(0.3), &[]);
    let near_too = mk(&db, Some(SCRAPER), Some(0.3), &[]);
    let conclusion = mk(&db, None, None, &[mid, near_too, near]);

    let plan = plan(&db, conclusion);

    // Each premise swings 0.0 -> 0.3 (confirming one still leaves 0.3).
    assert_eq!(
        premises(&plan),
        vec![near.entity, near_too.entity, deep.entity]
    );
    for pair in plan.checks.windows(2) {
        assert!(pair[0].swing() >= pair[1].swing());
    }
}

// ---- which facts are premises ----

#[test]
fn the_walk_follows_each_premise_to_its_head() {
    let db = AletheiaDB::new().unwrap();
    weakest_link(&db);
    let claim = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let conclusion = mk(&db, None, None, &[claim]);
    // The claim is corrected after the conclusion cited it.
    db.update_node_with_options(
        node(claim),
        PropertyMap::new(),
        opts(Some(REGISTRY), Some(0.3)),
    )
    .unwrap();

    let plan = plan(&db, conclusion);

    let check = check_for(&plan, claim);
    assert_ne!(check.head, claim, "the head, not the cited version");
    assert_eq!(check.declared, Some(0.3));
    assert_eq!(check.source.as_deref(), Some(REGISTRY));
    approx(plan.confidence, 0.3);
}

#[test]
fn intermediate_conclusions_are_walked_through_not_listed() {
    let db = AletheiaDB::new().unwrap();
    let evidence = mk(&db, Some(SCRAPER), Some(0.8), &[]);
    // A derived fact's own declared confidence is never read.
    let derived = mk(&db, Some(SCRAPER), Some(0.1), &[evidence]);
    let conclusion = mk(&db, None, None, &[derived]);

    let plan = plan(&db, conclusion);

    assert_eq!(premises(&plan), vec![evidence.entity]);
    assert_eq!(plan.checks[0].depth, 2);
}

#[test]
fn a_premise_reached_twice_is_listed_once_at_its_smallest_depth() {
    let db = AletheiaDB::new().unwrap();
    let shared = mk(&db, Some(SCRAPER), Some(0.8), &[]);
    let via = mk(&db, None, None, &[shared]);
    let conclusion = mk(&db, None, None, &[via, shared]);

    let plan = plan(&db, conclusion);

    assert_eq!(premises(&plan), vec![shared.entity]);
    assert_eq!(plan.checks[0].depth, 1);
}

#[test]
fn a_retracted_premise_is_not_listed() {
    let db = AletheiaDB::new().unwrap();
    noisy_or(&db);
    let gone = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let kept = mk(&db, Some(REGISTRY), Some(0.5), &[]);
    let conclusion = mk(&db, None, None, &[gone, kept]);
    db.retract_node(node(gone), time::now()).unwrap();

    let plan = plan(&db, conclusion);

    assert_eq!(premises(&plan), vec![kept.entity]);
    approx(plan.confidence, 0.0);
}

#[test]
fn a_leaf_conclusion_is_its_own_premise() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.6), &[]);

    let plan = plan(&db, claim);

    assert_eq!(plan.head, Some(claim));
    approx(plan.confidence, 0.6);
    assert_eq!(premises(&plan), vec![claim.entity]);
    let check = &plan.checks[0];
    assert_eq!(check.depth, 0);
    approx(check.if_confirmed, 1.0);
    approx(check.if_refuted, 0.0);
}

#[test]
fn a_retracted_conclusion_has_an_empty_plan() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.6), &[]);
    let conclusion = mk(&db, None, None, &[claim]);
    db.retract_node(node(conclusion), time::now()).unwrap();

    let plan = plan(&db, conclusion);

    assert_eq!(
        plan,
        VerificationPlan {
            conclusion: conclusion.entity,
            head: None,
            confidence: 0.0,
            checks: Vec::new(),
            truncated: false,
        }
    );
}

#[test]
fn an_edge_premise_can_be_checked() {
    let db = AletheiaDB::new().unwrap();
    let a = db.create_node("Person", PropertyMap::new()).unwrap();
    let b = db.create_node("Person", PropertyMap::new()).unwrap();
    let (edge, version) = db
        .create_edge_with_options_and_lineage(
            a,
            b,
            "KNOWS",
            PropertyMap::new(),
            opts(Some(SCRAPER), Some(0.7)),
            &[],
        )
        .unwrap();
    let edge_ref = LineageRef::new(edge, version);
    let conclusion = mk(&db, None, None, &[edge_ref]);

    let plan = plan(&db, conclusion);

    assert_eq!(premises(&plan), vec![EntityId::Edge(edge)]);
    approx(plan.checks[0].if_confirmed, 1.0);
    approx(plan.checks[0].if_refuted, 0.0);
}

// ---- truncation, read-only ----

#[test]
fn max_depth_bounds_the_walk_and_sets_truncated() {
    let db = AletheiaDB::new().unwrap();
    let deep = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let mid = mk(&db, None, None, &[deep]);
    let near = mk(&db, Some(REGISTRY), Some(0.8), &[]);
    let conclusion = mk(&db, None, None, &[mid, near]);

    let plan = db
        .verification_priority(&VerificationQuery::new(conclusion.entity).with_max_depth(1))
        .unwrap();

    assert!(plan.truncated);
    assert_eq!(premises(&plan), vec![near.entity]);

    let plan = db
        .verification_priority(&VerificationQuery::new(conclusion.entity).with_max_depth(2))
        .unwrap();
    assert!(!plan.truncated);
    assert_eq!(premises(&plan).len(), 2);
}

#[test]
fn verification_priority_writes_nothing() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let conclusion = mk(&db, None, None, &[claim]);

    let _ = plan(&db, conclusion);

    approx(db.computed_confidence(conclusion).unwrap().computed, 0.9);
    assert_eq!(db.get_node_history(node(claim)).unwrap().versions.len(), 1);
    assert_eq!(
        db.get_node_history(node(conclusion))
            .unwrap()
            .versions
            .len(),
        1
    );
}

// ---- errors ----

fn invalid_parameter(result: Result<VerificationPlan>) -> String {
    match result {
        Err(Error::Query(QueryError::InvalidParameter { parameter, .. })) => parameter,
        other => panic!("expected InvalidParameter, got {other:?}"),
    }
}

#[test]
fn bad_queries_are_invalid_arguments() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let query = VerificationQuery::new(claim.entity);
    for threshold in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
        assert_eq!(
            invalid_parameter(db.verification_priority(&query.clone().with_threshold(threshold))),
            "threshold"
        );
    }
    assert_eq!(
        invalid_parameter(db.verification_priority(&query.clone().with_max_depth(0))),
        "max_depth"
    );
    assert!(
        db.verification_priority(&query.clone().with_threshold(0.0))
            .is_ok()
    );
    assert!(db.verification_priority(&query.with_threshold(1.0)).is_ok());
}

#[test]
fn an_unknown_conclusion_is_not_found() {
    let db = AletheiaDB::new().unwrap();
    let missing = NodeId::new(999_999).unwrap();
    assert!(
        db.verification_priority(&VerificationQuery::new(EntityId::Node(missing)))
            .is_err()
    );
}

// ---- agreement with real writes ----

/// A random lineage DAG: node `i` is derived from a subset of nodes `< i`,
/// with a declared confidence or none. The last node is the conclusion.
#[derive(Debug, Clone)]
struct Dag {
    noisy: bool,
    missing: MissingConfidencePolicy,
    /// `(declared confidence, sources)` per node.
    nodes: Vec<(Option<f64>, Vec<usize>)>,
    threshold: f64,
}

fn arb_dag() -> impl Strategy<Value = Dag> {
    let policy = prop_oneof![
        Just(MissingConfidencePolicy::Zero),
        Just(MissingConfidencePolicy::Neutral),
        Just(MissingConfidencePolicy::Ignore),
    ];
    (1usize..8, any::<bool>(), policy).prop_flat_map(|(n, noisy, missing)| {
        let node = (
            prop::option::of(0.0f64..=1.0),
            prop::collection::vec(any::<prop::sample::Index>(), 0..3),
        );
        (prop::collection::vec(node, n), 0.0f64..=1.0).prop_map(move |(raw, threshold)| {
            let nodes = raw
                .into_iter()
                .enumerate()
                .map(|(i, (declared, picks))| {
                    let mut sources: Vec<usize> = if i == 0 {
                        Vec::new()
                    } else {
                        picks.iter().map(|s| s.index(i)).collect()
                    };
                    sources.sort_unstable();
                    sources.dedup();
                    (declared, sources)
                })
                .collect();
            Dag {
                noisy,
                missing,
                nodes,
                threshold,
            }
        })
    })
}

fn build(dag: &Dag) -> (AletheiaDB, Vec<LineageRef>) {
    let db = AletheiaDB::new().unwrap();
    let policy = if dag.noisy {
        TrustPolicy::noisy_or(dag.missing)
    } else {
        TrustPolicy::weakest_link(dag.missing)
    };
    db.set_trust_policy(policy).unwrap();
    let mut refs: Vec<LineageRef> = Vec::with_capacity(dag.nodes.len());
    for (declared, sources) in &dag.nodes {
        let sources: Vec<LineageRef> = sources.iter().map(|&s| refs[s]).collect();
        refs.push(mk(&db, Some(SCRAPER), *declared, &sources));
    }
    (db, refs)
}

/// Every leaf above node `i`, with its minimum hop count, by breadth-first
/// search over the DAG itself.
fn oracle_premises(dag: &Dag, i: usize) -> BTreeMap<usize, usize> {
    let mut depth: BTreeMap<usize, usize> = BTreeMap::from([(i, 0)]);
    let mut frontier = vec![i];
    let mut hops = 0;
    while !frontier.is_empty() {
        hops += 1;
        let mut next = Vec::new();
        for j in frontier {
            for &s in &dag.nodes[j].1 {
                if let std::collections::btree_map::Entry::Vacant(e) = depth.entry(s) {
                    e.insert(hops);
                    next.push(s);
                }
            }
        }
        frontier = next;
    }
    depth
        .into_iter()
        .filter(|(j, _)| dag.nodes[*j].1.is_empty())
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// The premise set is every leaf above the conclusion at its minimum
    /// depth; each `if_confirmed` is what the database reports once that
    /// premise is rewritten with confidence 1.0, and each `if_refuted` what
    /// it reports once that premise is retracted.
    #[test]
    fn prop_checks_agree_with_real_writes(dag in arb_dag()) {
        let (db, refs) = build(&dag);
        let last = dag.nodes.len() - 1;
        let conclusion = refs[last];
        let plan = db
            .verification_priority(
                &VerificationQuery::new(conclusion.entity).with_threshold(dag.threshold),
            )
            .unwrap();

        let expected: BTreeMap<EntityId, usize> = oracle_premises(&dag, last)
            .into_iter()
            .map(|(j, d)| (refs[j].entity, d))
            .collect();
        let got: BTreeMap<EntityId, usize> =
            plan.checks.iter().map(|c| (c.fact, c.depth)).collect();
        prop_assert_eq!(got, expected);
        prop_assert!(!plan.truncated);
        let now = db.computed_confidence(conclusion).unwrap().computed;
        prop_assert!((plan.confidence - now).abs() < 1e-12);

        let listed: BTreeSet<EntityId> = plan.checks.iter().map(|c| c.fact).collect();
        prop_assert_eq!(listed.len(), plan.checks.len(), "a premise is listed once");
        for pair in plan.checks.windows(2) {
            prop_assert!(pair[0].swing() >= pair[1].swing());
        }

        for check in &plan.checks {
            prop_assert_eq!(
                check.decisive,
                check.if_refuted < dag.threshold && dag.threshold <= check.if_confirmed
            );

            let (confirmed_db, confirmed_refs) = build(&dag);
            let premise = confirmed_refs[refs.iter().position(|r| r.entity == check.fact).unwrap()];
            confirmed_db
                .update_node_with_options(node(premise), PropertyMap::new(), opts(Some(SCRAPER), Some(1.0)))
                .unwrap();
            let real = confirmed_db.computed_confidence(confirmed_refs[last]).unwrap().computed;
            prop_assert!((check.if_confirmed - real).abs() < 1e-12,
                "confirmed {:?}: preview {} real {}", check.fact, check.if_confirmed, real);

            let (refuted_db, refuted_refs) = build(&dag);
            let premise = refuted_refs[refs.iter().position(|r| r.entity == check.fact).unwrap()];
            refuted_db.retract_node(node(premise), time::now()).unwrap();
            let real = refuted_db.computed_confidence(refuted_refs[last]).unwrap().computed;
            prop_assert!((check.if_refuted - real).abs() < 1e-12,
                "refuted {:?}: preview {} real {}", check.fact, check.if_refuted, real);
        }
    }
}
