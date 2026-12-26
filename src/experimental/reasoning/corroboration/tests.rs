use super::*;
use crate::api::transaction::WriteRequestOptions;
use crate::core::error::{Error, QueryError};
use crate::core::id::{EntityId, NodeId};
use crate::core::lineage::LineageRef;
use crate::core::property::PropertyMap;
use crate::core::provenance::Provenance;
use crate::core::temporal::time;
use crate::experimental::reasoning::trust_propagation::{MissingConfidencePolicy, TrustPolicy};
use proptest::prelude::*;

pub(super) const EPS: f64 = 1e-12;

fn opts(confidence: f64) -> WriteRequestOptions {
    WriteRequestOptions::new().with_provenance(
        Provenance::builder()
            .confidence(confidence)
            .build()
            .unwrap(),
    )
}

/// A fact with a declared confidence, derived from `sources`.
pub(super) fn mk(db: &AletheiaDB, confidence: f64, sources: &[LineageRef]) -> LineageRef {
    let (node_id, version) = db
        .create_node_with_options_and_lineage("Fact", PropertyMap::new(), opts(confidence), sources)
        .unwrap();
    LineageRef::new(node_id, version)
}

/// A fact written with no confidence at all.
pub(super) fn mk_unsure(db: &AletheiaDB, sources: &[LineageRef]) -> LineageRef {
    let (node_id, version) = db
        .create_node_with_options_and_lineage(
            "Fact",
            PropertyMap::new(),
            WriteRequestOptions::new(),
            sources,
        )
        .unwrap();
    LineageRef::new(node_id, version)
}

pub(super) fn node(reference: LineageRef) -> NodeId {
    match reference.entity {
        EntityId::Node(id) => id,
        EntityId::Edge(_) => panic!("fixture creates nodes only"),
    }
}

pub(super) fn noisy_or_db() -> AletheiaDB {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    db
}

fn corroboration(db: &AletheiaDB, fact: LineageRef) -> Corroboration {
    db.corroboration(fact.entity)
        .unwrap()
        .unwrap_or_else(|| panic!("{:?} has no combination", fact.entity))
}

fn group_members(found: &Corroboration) -> Vec<Vec<EntityId>> {
    found
        .groups
        .iter()
        .map(|g| g.premises.iter().map(|p| p.premise.entity).collect())
        .collect()
}

pub(super) fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

// ---- happy path ----

#[test]
fn two_summaries_of_one_source_are_one_line_of_evidence() {
    // The trust guide's own example: noisy_or{b = 0.6, c = 0.6} from a shared
    // r = 0.6 computes 0.84, but the evidence is one 0.6 source.
    let db = noisy_or_db();
    let r = mk(&db, 0.6, &[]);
    let b = mk(&db, 0.1, &[r]);
    let c = mk(&db, 0.1, &[r]);
    let f = mk(&db, 0.1, &[b, c]);

    let found = corroboration(&db, f);

    assert_eq!(found.fact, f);
    assert_eq!(found.combinator, TrustCombinator::NoisyOr);
    assert!(close(found.computed, 0.84), "{found:#?}");
    assert!(close(found.adjusted, 0.6), "{found:#?}");
    assert!(close(found.inflation, 0.24), "{found:#?}");
    assert_eq!(group_members(&found), vec![vec![b.entity, c.entity]]);
    assert_eq!(found.groups[0].shared_evidence, vec![r.entity]);
    assert_eq!(found.groups[0].strongest, Some(0.6));
    assert_eq!(found.independent_lines(), 1);
    assert_eq!(found.contributing_premises(), 2);
}

#[test]
fn independent_sources_corroborate_with_no_inflation() {
    let db = noisy_or_db();
    let r1 = mk(&db, 0.6, &[]);
    let r2 = mk(&db, 0.6, &[]);
    let b = mk(&db, 0.1, &[r1]);
    let c = mk(&db, 0.1, &[r2]);
    let f = mk(&db, 0.1, &[b, c]);

    let found = corroboration(&db, f);

    assert!(close(found.computed, 0.84));
    assert!(close(found.adjusted, 0.84));
    assert!(found.inflation.abs() < EPS);
    assert_eq!(group_members(&found), vec![vec![b.entity], vec![c.entity]]);
    assert!(found.groups.iter().all(|g| g.shared_evidence.is_empty()));
    assert_eq!(found.independent_lines(), 2);
}

#[test]
fn computed_matches_the_trust_evaluator() {
    let db = noisy_or_db();
    let r = mk(&db, 0.7, &[]);
    let s = mk(&db, 0.2, &[]);
    let b = mk(&db, 0.1, &[r, s]);
    let c = mk(&db, 0.1, &[r]);
    let f = mk(&db, 0.1, &[b, c, s]);

    let found = corroboration(&db, f);
    let evaluator = db.computed_confidence(f).unwrap();

    assert!(close(found.computed, evaluator.computed));
}

#[test]
fn a_premise_cited_at_two_versions_is_one_line() {
    // Lineage deduplicates by version, but trust resolves both citations to
    // the same head: the fact is counted twice. The update carries no
    // confidence, so the head reads as Neutral (0.5).
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Neutral))
        .unwrap();
    let x1 = mk(&db, 0.6, &[]);
    let x2_version = db
        .update_node_with_lineage(node(x1), PropertyMap::new(), &[])
        .unwrap();
    let x2 = LineageRef::new(x1.entity, x2_version);
    let f = mk(&db, 0.1, &[x1, x2]);

    let found = corroboration(&db, f);

    assert_eq!(found.groups.len(), 1);
    assert_eq!(found.groups[0].premises.len(), 2);
    assert!(close(found.computed, 0.75), "{found:#?}");
    assert!(close(found.adjusted, 0.5), "{found:#?}");
}

#[test]
fn a_premise_that_is_itself_the_source_of_another_shares_with_it() {
    let db = noisy_or_db();
    let r = mk(&db, 0.5, &[]);
    let b = mk(&db, 0.1, &[r]);
    let f = mk(&db, 0.1, &[r, b]);

    let found = corroboration(&db, f);

    assert_eq!(group_members(&found), vec![vec![r.entity, b.entity]]);
    assert_eq!(found.groups[0].shared_evidence, vec![r.entity]);
    assert!(close(found.computed, 0.75));
    assert!(close(found.adjusted, 0.5));
}

#[test]
fn overlap_is_transitive_across_a_bridge_premise() {
    // a and c share nothing, but each shares with b: one group.
    let db = noisy_or_db();
    let r1 = mk(&db, 0.3, &[]);
    let r2 = mk(&db, 0.4, &[]);
    let a = mk(&db, 0.1, &[r1]);
    let b = mk(&db, 0.1, &[r1, r2]);
    let c = mk(&db, 0.1, &[r2]);
    let f = mk(&db, 0.1, &[a, b, c]);

    let found = corroboration(&db, f);

    assert_eq!(
        group_members(&found),
        vec![vec![a.entity, b.entity, c.entity]]
    );
    assert_eq!(found.groups[0].shared_evidence, vec![r1.entity, r2.entity]);
    assert_eq!(found.independent_lines(), 1);
    // b = noisy_or{0.3, 0.4} = 0.58 is the strongest member.
    assert!(close(found.adjusted, 0.58));
}

// ---- combinators and edge cases ----

#[test]
fn weakest_link_never_inflates() {
    let db = AletheiaDB::new().unwrap(); // default policy: weakest-link
    let r = mk(&db, 0.6, &[]);
    let b = mk(&db, 0.1, &[r]);
    let c = mk(&db, 0.1, &[r]);
    let f = mk(&db, 0.1, &[b, c]);

    let found = corroboration(&db, f);

    assert_eq!(found.combinator, TrustCombinator::WeakestLink);
    assert!(close(found.computed, 0.6));
    assert!(close(found.adjusted, found.computed));
    assert!(found.inflation.abs() < EPS);
    // The grouping is still reported.
    assert_eq!(found.independent_lines(), 1);
}

#[test]
fn a_per_label_policy_decides_the_combinator() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy_for_label("Fact", TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    let r = mk(&db, 0.6, &[]);
    let b = mk(&db, 0.1, &[r]);
    let c = mk(&db, 0.1, &[r]);
    let f = mk(&db, 0.1, &[b, c]);

    assert_eq!(corroboration(&db, f).combinator, TrustCombinator::NoisyOr);
}

#[test]
fn a_retracted_premise_zeroes_both_values() {
    let db = noisy_or_db();
    let r = mk(&db, 0.6, &[]);
    let b = mk(&db, 0.1, &[r]);
    let c = mk(&db, 0.1, &[r]);
    let f = mk(&db, 0.1, &[b, c]);
    db.retract_node(node(c), time::now()).unwrap();

    let found = corroboration(&db, f);

    assert!(found.computed.abs() < EPS);
    assert!(found.adjusted.abs() < EPS);
    assert!(found.inflation.abs() < EPS);
}

#[test]
fn an_ignored_missing_confidence_contributes_nothing() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Ignore))
        .unwrap();
    let r = mk(&db, 0.6, &[]);
    let unsure = mk_unsure(&db, &[]);
    let f = mk(&db, 0.1, &[r, unsure]);

    let found = corroboration(&db, f);

    let unsure_support = found
        .groups
        .iter()
        .flat_map(|g| &g.premises)
        .find(|p| p.premise == unsure)
        .unwrap();
    assert_eq!(unsure_support.contribution, None);
    assert_eq!(found.independent_lines(), 1);
    assert_eq!(found.contributing_premises(), 1);
    assert!(close(found.computed, 0.6));
    assert!(close(found.adjusted, 0.6));
}

#[test]
fn a_leaf_has_nothing_to_audit() {
    let db = noisy_or_db();
    let r = mk(&db, 0.6, &[]);
    assert_eq!(db.corroboration(r.entity).unwrap(), None);
}

#[test]
fn a_retracted_conclusion_has_nothing_to_audit() {
    let db = noisy_or_db();
    let r = mk(&db, 0.6, &[]);
    let f = mk(&db, 0.1, &[r, r]);
    db.retract_node(node(f), time::now()).unwrap();
    assert_eq!(db.corroboration(f.entity).unwrap(), None);
}

#[test]
fn an_unknown_fact_is_an_error() {
    let db = noisy_or_db();
    let missing = EntityId::Node(NodeId::new(9_999_999).unwrap());
    assert!(db.corroboration(missing).is_err());
}

#[test]
fn a_corrected_premise_is_read_through_its_new_justification() {
    // b is corrected to cite r instead of s: f's premises b and c now share r,
    // although no version-pinned walk from f reaches r through b@v1.
    let db = noisy_or_db();
    let r = mk(&db, 0.6, &[]);
    let s = mk(&db, 0.6, &[]);
    let b = mk(&db, 0.1, &[s]);
    let c = mk(&db, 0.1, &[r]);
    let f = mk(&db, 0.1, &[b, c]);
    assert_eq!(corroboration(&db, f).independent_lines(), 2);

    db.update_node_with_lineage(node(b), PropertyMap::new(), &[r])
        .unwrap();

    let found = corroboration(&db, f);
    assert_eq!(found.independent_lines(), 1);
    assert_eq!(found.groups[0].shared_evidence, vec![r.entity]);
}

// ---- audit ----

#[test]
fn the_audit_lists_echoes_largest_inflation_first() {
    let db = noisy_or_db();
    // Mild echo: two copies of a 0.3 source (0.51 vs 0.3, inflation 0.21).
    let r = mk(&db, 0.3, &[]);
    let mild = mk(&db, 0.1, &[mk(&db, 0.1, &[r]), mk(&db, 0.1, &[r])]);
    // Loud echo: three copies of a 0.6 source (0.936 vs 0.6, inflation 0.336).
    let q = mk(&db, 0.6, &[]);
    let copies: Vec<LineageRef> = (0..3).map(|_| mk(&db, 0.1, &[q])).collect();
    let loud = mk(&db, 0.1, &copies);
    // Independent: not an echo.
    let honest = mk(&db, 0.1, &[mk(&db, 0.5, &[]), mk(&db, 0.5, &[])]);

    let audit = db.corroboration_audit(&CorroborationQuery::new()).unwrap();

    let order: Vec<EntityId> = audit.findings.iter().map(|f| f.fact.entity).collect();
    assert_eq!(order, vec![loud.entity, mild.entity]);
    assert!(close(audit.findings[0].inflation, 0.336));
    assert!(close(audit.findings[1].inflation, 0.21));
    assert!(!order.contains(&honest.entity));
    // mild, loud, honest, the 2 + 3 copies (one premise each, no inflation).
    assert_eq!(audit.facts_checked, 8);
    assert!(!audit.truncated);
}

#[test]
fn the_audit_respects_limit_and_threshold() {
    let db = noisy_or_db();
    let r = mk(&db, 0.3, &[]);
    let mild = mk(&db, 0.1, &[mk(&db, 0.1, &[r]), mk(&db, 0.1, &[r])]);
    let q = mk(&db, 0.6, &[]);
    let loud = mk(&db, 0.1, &[mk(&db, 0.1, &[q]), mk(&db, 0.1, &[q])]);

    let top = db
        .corroboration_audit(&CorroborationQuery::new().with_limit(1))
        .unwrap();
    assert_eq!(top.findings.len(), 1);
    assert_eq!(top.findings[0].fact.entity, loud.entity);
    assert!(top.truncated);

    let loud_only = db
        .corroboration_audit(&CorroborationQuery::new().with_min_inflation(0.22))
        .unwrap();
    let order: Vec<EntityId> = loud_only.findings.iter().map(|f| f.fact.entity).collect();
    assert_eq!(order, vec![loud.entity]);
    assert!(!order.contains(&mild.entity));
}

#[test]
fn the_audit_reports_a_nested_echo_on_its_own() {
    // inner echoes r; top cites inner and an independent source. Each noisy-OR
    // combination is judged on its own premises.
    let db = noisy_or_db();
    let r = mk(&db, 0.5, &[]);
    let inner = mk(&db, 0.1, &[mk(&db, 0.1, &[r]), mk(&db, 0.1, &[r])]);
    let other = mk(&db, 0.5, &[]);
    let top = mk(&db, 0.1, &[inner, other]);

    let audit = db.corroboration_audit(&CorroborationQuery::new()).unwrap();

    let order: Vec<EntityId> = audit.findings.iter().map(|f| f.fact.entity).collect();
    assert_eq!(order, vec![inner.entity]);
    assert_eq!(corroboration(&db, top).independent_lines(), 2);
}

#[test]
fn an_empty_store_has_nothing_to_report() {
    let db = noisy_or_db();
    let audit = db
        .corroboration_audit(&CorroborationQuery::default())
        .unwrap();
    assert_eq!(audit, CorroborationAudit::default());
}

#[test]
fn the_audit_rejects_bad_bounds() {
    let db = noisy_or_db();
    let bad = [
        CorroborationQuery::new().with_limit(0),
        CorroborationQuery::new().with_limit(MAX_CORROBORATION_LIMIT + 1),
        CorroborationQuery::new().with_min_inflation(-0.1),
        CorroborationQuery::new().with_min_inflation(1.0),
        CorroborationQuery::new().with_min_inflation(f64::NAN),
    ];
    for query in bad {
        let err = db.corroboration_audit(&query).unwrap_err();
        assert!(
            matches!(err, Error::Query(QueryError::InvalidParameter { .. })),
            "{query:?} -> {err:?}"
        );
    }
}

// ---- pure core ----

fn set(ids: &[u64]) -> BTreeSet<EntityId> {
    ids.iter()
        .map(|&i| EntityId::Node(NodeId::new(i).unwrap()))
        .collect()
}

#[test]
fn groups_of_nothing_are_empty() {
    assert!(evidence_groups(&[]).is_empty());
    assert_eq!(evidence_groups(&[set(&[])]), vec![vec![0]]);
}

#[test]
fn groups_are_ordered_by_first_member() {
    let groups = evidence_groups(&[set(&[1]), set(&[2]), set(&[1]), set(&[3, 2])]);
    assert_eq!(groups, vec![vec![0, 2], vec![1, 3]]);
}

#[test]
fn weakest_link_adjustment_is_the_plain_minimum() {
    let contributions = [Some(0.4), Some(0.9), None];
    let groups = vec![vec![0, 1], vec![2]];
    assert!(close(
        adjusted_confidence(&contributions, &groups, TrustCombinator::WeakestLink),
        0.4
    ));
}

/// Connected components by plain search, for comparison.
fn oracle_groups(evidence: &[BTreeSet<EntityId>]) -> Vec<Vec<usize>> {
    let n = evidence.len();
    let mut assigned = vec![false; n];
    let mut groups = Vec::new();
    for start in 0..n {
        if assigned[start] {
            continue;
        }
        let mut group = vec![start];
        assigned[start] = true;
        let mut i = 0;
        while i < group.len() {
            let current = group[i];
            for other in 0..n {
                if !assigned[other] && !evidence[current].is_disjoint(&evidence[other]) {
                    assigned[other] = true;
                    group.push(other);
                }
            }
            i += 1;
        }
        group.sort_unstable();
        groups.push(group);
    }
    groups
}

fn evidence_strategy() -> impl Strategy<Value = Vec<BTreeSet<EntityId>>> {
    prop::collection::vec(prop::collection::btree_set(1u64..12, 0..4), 0..8).prop_map(|sets| {
        sets.into_iter()
            .map(|s| {
                s.into_iter()
                    .map(|i| EntityId::Node(NodeId::new(i).unwrap()))
                    .collect()
            })
            .collect()
    })
}

fn contribution_strategy(n: usize) -> impl Strategy<Value = Vec<Option<f64>>> {
    prop::collection::vec(prop::option::weighted(0.85, 0.0f64..=1.0), n)
}

proptest! {
    #[test]
    fn groups_match_connected_components(evidence in evidence_strategy()) {
        prop_assert_eq!(evidence_groups(&evidence), oracle_groups(&evidence));
    }

    #[test]
    fn adjustment_is_bounded_by_the_strongest_premise_and_the_plain_value(
        (evidence, contributions) in evidence_strategy()
            .prop_flat_map(|e| { let n = e.len(); (Just(e), contribution_strategy(n)) })
    ) {
        let groups = evidence_groups(&evidence);
        let plain = combine_values(&contributions, TrustCombinator::NoisyOr).0;
        let adjusted = adjusted_confidence(&contributions, &groups, TrustCombinator::NoisyOr);
        prop_assert!(adjusted <= plain + EPS, "{adjusted} > {plain}");
        if let Some(best) = contributions.iter().flatten().copied().reduce(f64::max) {
            prop_assert!(adjusted + EPS >= best, "{adjusted} < {best}");
        }
        if groups.iter().all(|g| g.len() == 1) {
            prop_assert!((adjusted - plain).abs() < EPS);
        }
    }
}

// ---- end to end ----

/// A random acyclic store: fact `i` cites a subset of facts `0..i`.
pub(super) fn dag_strategy() -> impl Strategy<Value = Vec<(f64, Vec<usize>)>> {
    prop::collection::vec(
        (
            0.05f64..0.95,
            prop::collection::vec(any::<prop::sample::Index>(), 0..4),
        ),
        1..12,
    )
    .prop_map(|facts| {
        facts
            .into_iter()
            .enumerate()
            .map(|(i, (c, picks))| {
                let mut sources: Vec<usize> = if i == 0 {
                    Vec::new()
                } else {
                    picks.iter().map(|p| p.index(i)).collect()
                };
                sources.sort_unstable();
                sources.dedup();
                (c, sources)
            })
            .collect()
    })
}

/// Every fact that `start` depends on, itself included.
fn oracle_evidence(dag: &[(f64, Vec<usize>)], start: usize) -> BTreeSet<usize> {
    let mut seen = BTreeSet::from([start]);
    let mut stack = vec![start];
    while let Some(i) = stack.pop() {
        for &s in &dag[i].1 {
            if seen.insert(s) {
                stack.push(s);
            }
        }
    }
    seen
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn every_derived_fact_agrees_with_the_evaluator_and_an_oracle(dag in dag_strategy()) {
        let db = noisy_or_db();
        let mut refs: Vec<LineageRef> = Vec::new();
        for (confidence, sources) in &dag {
            let cited: Vec<LineageRef> = sources.iter().map(|&s| refs[s]).collect();
            refs.push(mk(&db, *confidence, &cited));
        }
        let audit = db
            .corroboration_audit(&CorroborationQuery::new().with_limit(MAX_CORROBORATION_LIMIT))
            .unwrap();
        let derived = dag.iter().filter(|(_, s)| !s.is_empty()).count();
        prop_assert_eq!(audit.facts_checked, derived);

        for (i, (_, sources)) in dag.iter().enumerate() {
            let found = db.corroboration(refs[i].entity).unwrap();
            if sources.is_empty() {
                prop_assert!(found.is_none());
                continue;
            }
            let found = found.unwrap();
            let evaluator = db.computed_confidence(refs[i]).unwrap().computed;
            prop_assert!((found.computed - evaluator).abs() < 1e-9);
            prop_assert!(found.adjusted <= found.computed + EPS);
            prop_assert!(found.adjusted >= -EPS);

            // Oracle grouping: premises whose dependency closures intersect.
            let closures: Vec<BTreeSet<usize>> =
                sources.iter().map(|&s| oracle_evidence(&dag, s)).collect();
            let as_entities: Vec<BTreeSet<EntityId>> = closures
                .iter()
                .map(|c| c.iter().map(|&j| refs[j].entity).collect())
                .collect();
            let expected: Vec<Vec<EntityId>> = oracle_groups(&as_entities)
                .into_iter()
                .map(|g| g.into_iter().map(|k| refs[sources[k]].entity).collect())
                .collect();
            prop_assert_eq!(group_members(&found), expected);

            let independent = closures.iter().enumerate().all(|(a, ca)| {
                closures.iter().skip(a + 1).all(|cb| ca.is_disjoint(cb))
            });
            let listed = audit.findings.iter().any(|f| f.fact.entity == refs[i].entity);
            if independent {
                prop_assert!(found.inflation.abs() < EPS);
                prop_assert!(!listed);
            }
            prop_assert_eq!(listed, found.inflation > 0.0);
        }
    }
}
