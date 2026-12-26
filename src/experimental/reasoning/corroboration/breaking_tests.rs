//! Tests for [`AletheiaDB::breaking_sets`].

use super::tests::{close, dag_strategy, mk, mk_unsure, node, noisy_or_db};
use super::*;
use crate::api::transaction::WriteRequestOptions;
use crate::core::property::PropertyMap;
use crate::core::provenance::Provenance;
use crate::experimental::reasoning::trust_propagation::{MissingConfidencePolicy, TrustPolicy};
use proptest::prelude::*;

fn sets_of(found: &BreakingSets) -> Vec<Vec<EntityId>> {
    found
        .sets
        .iter()
        .map(|set| set.premises.iter().map(|p| p.entity).collect())
        .collect()
}

fn breaking(db: &AletheiaDB, conclusion: LineageRef, threshold: f64) -> BreakingSets {
    db.breaking_sets(&BreakingSetQuery::new(conclusion.entity, threshold))
        .unwrap()
}

/// Rewrite a fact with declared confidence `0.0`.
fn discredit(db: &AletheiaDB, fact: LineageRef) {
    let worthless = WriteRequestOptions::new()
        .with_provenance(Provenance::builder().confidence(0.0).build().unwrap());
    db.update_node_with_options_and_lineage(node(fact), PropertyMap::new(), worthless, &[])
        .unwrap();
}

// ---- happy path ----

#[test]
fn three_summaries_of_one_source_fall_with_that_source() {
    let db = noisy_or_db();
    let release = mk(&db, 0.6, &[]);
    let summaries: Vec<LineageRef> = (0..3).map(|_| mk(&db, 0.1, &[release])).collect();
    let conclusion = mk(&db, 0.1, &summaries);

    let found = breaking(&db, conclusion, 0.5);

    assert!(close(found.confidence, 0.936), "{found:#?}");
    assert_eq!(found.premises, vec![release]);
    assert_eq!(sets_of(&found), vec![vec![release.entity]]);
    assert!(close(found.sets[0].confidence, 0.0));
    assert_eq!(found.resilience(), Some(1));
}

#[test]
fn three_independent_sources_need_two_failures() {
    // One left alone is 0.6, below 0.7; two left are 0.84.
    let db = noisy_or_db();
    let s: Vec<LineageRef> = (0..3).map(|_| mk(&db, 0.6, &[])).collect();
    let conclusion = mk(&db, 0.1, &s);

    let found = breaking(&db, conclusion, 0.7);

    assert_eq!(
        sets_of(&found),
        vec![
            vec![s[0].entity, s[1].entity],
            vec![s[0].entity, s[2].entity],
            vec![s[1].entity, s[2].entity],
        ]
    );
    assert!(found.sets.iter().all(|set| close(set.confidence, 0.6)));
    assert_eq!(found.resilience(), Some(2));
    assert_eq!(found.searched_size, DEFAULT_BREAKING_SIZE);
    assert!(!found.truncated);
}

#[test]
fn sets_of_different_sizes_are_all_minimal() {
    // `shared` feeds both lines; `a` and `b` each feed one of them.
    let db = AletheiaDB::new().unwrap(); // "Fact" is weakest-link
    db.set_trust_policy_for_label(
        "Verdict",
        TrustPolicy::noisy_or(MissingConfidencePolicy::Zero),
    )
    .unwrap();
    let shared = mk(&db, 0.9, &[]);
    let a = mk(&db, 0.9, &[]);
    let b = mk(&db, 0.9, &[]);
    let left = mk(&db, 0.1, &[shared, a]);
    let right = mk(&db, 0.1, &[shared, b]);
    let (id, version) = db
        .create_node_with_options_and_lineage(
            "Verdict",
            PropertyMap::new(),
            WriteRequestOptions::new(),
            &[left, right],
        )
        .unwrap();

    let found = breaking(&db, LineageRef::new(id, version), 0.5);

    assert_eq!(
        sets_of(&found),
        vec![vec![shared.entity], vec![a.entity, b.entity]]
    );
    assert_eq!(found.resilience(), Some(1));
}

#[test]
fn a_breaking_set_is_what_the_evaluator_reports_after_the_writes() {
    let db = noisy_or_db();
    let s: Vec<LineageRef> = (0..3).map(|_| mk(&db, 0.6, &[])).collect();
    let conclusion = mk(&db, 0.1, &s);
    let set = breaking(&db, conclusion, 0.7).sets.remove(0);
    for premise in &set.premises {
        discredit(&db, *premise);
    }
    let now = db.computed_confidence(conclusion).unwrap().computed;
    assert!(close(now, set.confidence));

    // The rewritten facts are still premises, and nothing more has to fail.
    let after = breaking(&db, conclusion, 0.7);
    assert_eq!(after.resilience(), Some(0));
    assert_eq!(sets_of(&after), vec![Vec::<EntityId>::new()]);
    assert!(close(after.sets[0].confidence, after.confidence));
    assert_eq!(after.premises.len(), 3);
    assert_ne!(after.premises[0].version, s[0].version, "reports the head");
}

// ---- edge cases ----

#[test]
fn the_threshold_is_strict() {
    let db = AletheiaDB::new().unwrap();
    let leaf = mk(&db, 0.5, &[]);
    assert_eq!(breaking(&db, leaf, 0.5).resilience(), Some(1));
    assert_eq!(breaking(&db, leaf, 0.500_001).resilience(), Some(0));
}

#[test]
fn a_fact_with_no_lineage_is_its_own_premise() {
    let db = AletheiaDB::new().unwrap();
    let leaf = mk(&db, 0.9, &[]);
    let found = breaking(&db, leaf, 0.5);
    assert_eq!(found.premises, vec![leaf]);
    assert_eq!(sets_of(&found), vec![vec![leaf.entity]]);
}

#[test]
fn an_edge_can_be_a_premise() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, 0.9, &[]);
    let b = mk(&db, 0.9, &[]);
    let (edge, _) = db
        .create_edge_with_options_and_lineage(
            node(a),
            node(b),
            "CITES",
            PropertyMap::new(),
            WriteRequestOptions::new()
                .with_provenance(Provenance::builder().confidence(0.8).build().unwrap()),
            &[],
        )
        .unwrap();
    let conclusion = mk(&db, 0.1, &[db.edge_lineage_ref(edge).unwrap()]);

    let found = breaking(&db, conclusion, 0.5);

    assert_eq!(sets_of(&found), vec![vec![EntityId::Edge(edge)]]);
    // An edge can be the conclusion too.
    let own = db
        .breaking_sets(&BreakingSetQuery::new(EntityId::Edge(edge), 0.5))
        .unwrap();
    assert_eq!(sets_of(&own), vec![vec![EntityId::Edge(edge)]]);
}

#[test]
fn a_retracted_conclusion_is_already_broken() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, 0.9, &[]);
    let conclusion = mk(&db, 0.1, &[source]);
    db.retract_node(node(conclusion), time::now()).unwrap();

    let found = breaking(&db, conclusion, 0.5);

    assert_eq!(found.resilience(), Some(0));
    assert!(close(found.confidence, 0.0));
    assert!(found.premises.is_empty());
}

#[test]
fn an_unrated_premise_can_be_discredited() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::weakest_link(MissingConfidencePolicy::Ignore))
        .unwrap();
    let rated = mk(&db, 0.9, &[]);
    let unrated = mk_unsure(&db, &[]);
    let conclusion = mk(&db, 0.1, &[rated, unrated]);

    let found = breaking(&db, conclusion, 0.5);

    assert_eq!(
        sets_of(&found),
        vec![vec![rated.entity], vec![unrated.entity]]
    );
}

#[test]
fn no_set_within_the_size_bound_is_a_lower_bound() {
    let db = noisy_or_db();
    let s: Vec<LineageRef> = (0..5).map(|_| mk(&db, 0.9, &[])).collect();
    let conclusion = mk(&db, 0.1, &s);
    let query = BreakingSetQuery::new(conclusion.entity, 0.5);

    let short = db.breaking_sets(&query).unwrap();
    assert_eq!(short.resilience(), None);
    assert_eq!(short.searched_size, 3);

    let full = db.breaking_sets(&query.with_max_size(5)).unwrap();
    assert_eq!(full.resilience(), Some(5));
}

#[test]
fn a_spent_budget_reports_the_last_complete_size() {
    // 3 singles, then 3 pairs; every pair breaks.
    let db = noisy_or_db();
    let s: Vec<LineageRef> = (0..3).map(|_| mk(&db, 0.6, &[])).collect();
    let conclusion = mk(&db, 0.1, &s);
    let query = BreakingSetQuery::new(conclusion.entity, 0.7);

    let cases = [(2, 0, 0), (3, 1, 0), (4, 1, 1), (6, 3, 3)];
    for (budget, searched, sets) in cases {
        let found = db
            .breaking_sets(&query.with_max_evaluations(budget))
            .unwrap();
        assert_eq!(found.searched_size, searched, "budget {budget}");
        assert_eq!(found.sets.len(), sets, "budget {budget}");
    }
}

#[test]
fn bad_queries_are_refused() {
    let db = AletheiaDB::new().unwrap();
    let leaf = mk(&db, 0.9, &[]);
    let query = BreakingSetQuery::new(leaf.entity, 0.5);
    let bad = [
        BreakingSetQuery::new(leaf.entity, 0.0),
        BreakingSetQuery::new(leaf.entity, 1.1),
        BreakingSetQuery::new(leaf.entity, f64::NAN),
        query.with_max_size(0),
        query.with_max_size(MAX_BREAKING_SIZE + 1),
        query.with_max_evaluations(0),
        query.with_max_evaluations(MAX_BREAKING_EVALUATIONS + 1),
    ];
    for query in bad {
        let err = db.breaking_sets(&query).unwrap_err();
        assert!(
            matches!(err, Error::Query(QueryError::InvalidParameter { .. })),
            "{query:?} -> {err:?}"
        );
    }
    let widest = BreakingSetQuery::new(leaf.entity, 1.0)
        .with_max_size(MAX_BREAKING_SIZE)
        .with_max_evaluations(MAX_BREAKING_EVALUATIONS);
    assert!(db.breaking_sets(&widest).is_ok());
    let missing = EntityId::Node(crate::core::id::NodeId::new(9_999).unwrap());
    assert!(matches!(
        db.breaking_sets(&BreakingSetQuery::new(missing, 0.5)),
        Err(Error::Storage(_))
    ));
}

// ---- pure search ----

/// Minimal breaking subsets of `0..n` by checking every subset, as bit masks.
fn oracle_minimal(n: usize, breaks: impl Fn(u32) -> bool) -> BTreeSet<u32> {
    (1u32..1 << n)
        .filter(|&mask| breaks(mask))
        .filter(|&mask| {
            (0..n)
                .filter(|i| mask & (1 << i) != 0)
                .all(|i| !breaks(mask & !(1 << i)))
        })
        .collect()
}

fn mask(members: &[usize]) -> u32 {
    members.iter().fold(0, |m, i| m | 1 << i)
}

proptest! {
    #[test]
    fn the_search_finds_every_minimal_set_once(
        n in 0usize..8,
        max_size in 1usize..9,
        generators in prop::collection::vec(1u32..256, 0..6),
    ) {
        // Any monotone predicate is "contains one of these sets".
        let generators: Vec<u32> = generators.into_iter().filter(|g| g >> n == 0).collect();
        let breaks = |m: u32| generators.iter().any(|g| m & g == *g);
        let mut calls = 0;
        let (found, searched) = minimal_breaking_sets(n, max_size, usize::MAX, |members| {
            calls += 1;
            Ok(breaks(mask(members)).then_some(0.0))
        }).unwrap();
        prop_assert_eq!(searched, max_size);
        prop_assert!(calls < 1 << n);
        let ordered = found.windows(2).all(|w| {
            (w[0].0.len(), &w[0].0) < (w[1].0.len(), &w[1].0)
        });
        prop_assert!(ordered, "{:?}", found);
        let found: Vec<u32> = found.iter().map(|(set, _)| mask(set)).collect();
        let expected: BTreeSet<u32> = oracle_minimal(n, breaks)
            .into_iter()
            .filter(|m| m.count_ones() as usize <= max_size)
            .collect();
        prop_assert_eq!(found.len(), expected.len());
        prop_assert_eq!(found.into_iter().collect::<BTreeSet<u32>>(), expected);
    }
}

// ---- end to end ----

/// The evaluator's rule on the plain DAG, leaves in `out` worth `0.0`.
fn model_value(
    dag: &[(f64, Vec<usize>)],
    fact: usize,
    out: &BTreeSet<usize>,
    combinator: TrustCombinator,
) -> f64 {
    let (declared, sources) = &dag[fact];
    if sources.is_empty() {
        return if out.contains(&fact) { 0.0 } else { *declared };
    }
    let values: Vec<Option<f64>> = sources
        .iter()
        .map(|&s| Some(model_value(dag, s, out, combinator)))
        .collect();
    combine_values(&values, combinator).0
}

fn model_leaves(dag: &[(f64, Vec<usize>)], fact: usize) -> BTreeSet<usize> {
    if dag[fact].1.is_empty() {
        return BTreeSet::from([fact]);
    }
    dag[fact]
        .1
        .iter()
        .flat_map(|&s| model_leaves(dag, s))
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn breaking_sets_match_an_exhaustive_model_and_real_writes(
        dag in dag_strategy(),
        threshold in 0.05f64..1.0,
        noisy in any::<bool>(),
    ) {
        let (db, combinator) = if noisy {
            (noisy_or_db(), TrustCombinator::NoisyOr)
        } else {
            (AletheiaDB::new().unwrap(), TrustCombinator::WeakestLink)
        };
        let mut refs: Vec<LineageRef> = Vec::new();
        for (confidence, sources) in &dag {
            let cited: Vec<LineageRef> = sources.iter().map(|&s| refs[s]).collect();
            refs.push(mk(&db, *confidence, &cited));
        }
        let last = dag.len() - 1;
        let leaves: Vec<usize> = model_leaves(&dag, last).into_iter().collect();
        prop_assume!(leaves.len() <= MAX_BREAKING_SIZE);

        let query = BreakingSetQuery::new(refs[last].entity, threshold)
            .with_max_size(MAX_BREAKING_SIZE);
        let found = db.breaking_sets(&query).unwrap();

        let expected_premises: Vec<LineageRef> = leaves.iter().map(|&l| refs[l]).collect();
        prop_assert_eq!(&found.premises, &expected_premises);
        let value = |m: u32| {
            let out = leaves
                .iter()
                .enumerate()
                .filter(|(i, _)| m & (1 << i) != 0)
                .map(|(_, &l)| l)
                .collect();
            model_value(&dag, last, &out, combinator)
        };
        let expected: BTreeSet<Vec<EntityId>> = if value(0) < threshold {
            BTreeSet::from([Vec::new()])
        } else {
            oracle_minimal(leaves.len(), |m| value(m) < threshold)
                .into_iter()
                .map(|m| {
                    (0..leaves.len())
                        .filter(|i| m & (1 << i) != 0)
                        .map(|i| refs[leaves[i]].entity)
                        .collect()
                })
                .collect()
        };
        prop_assert_eq!(sets_of(&found).into_iter().collect::<BTreeSet<_>>(), expected);

        // Write one of them for real.
        let set = &found.sets[0];
        for premise in &set.premises {
            discredit(&db, *premise);
        }
        let after = db.computed_confidence(refs[last]).unwrap().computed;
        prop_assert!((after - set.confidence).abs() < 1e-12);
        prop_assert!(after < threshold);
    }
}
