use super::*;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::error::{Error, QueryError};
use crate::core::id::{EdgeId, EntityId, NodeId};
use crate::core::lineage::LineageRef;
use crate::core::property::PropertyMap;
use crate::core::provenance::Provenance;
use crate::core::temporal::time;
use crate::experimental::reasoning::trust_propagation::{MissingConfidencePolicy, TrustPolicy};
use proptest::prelude::*;

fn approx(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "expected {b}, got {a}");
}

fn opts(confidence: f64) -> WriteRequestOptions {
    WriteRequestOptions::new().with_provenance(
        Provenance::builder()
            .confidence(confidence)
            .build()
            .unwrap(),
    )
}

/// Create a node with a declared confidence (or none), derived from `sources`.
fn mk(db: &AletheiaDB, label: &str, confidence: Option<f64>, sources: &[LineageRef]) -> LineageRef {
    let options = confidence.map_or_else(WriteRequestOptions::new, opts);
    let (node_id, version) = db
        .create_node_with_options_and_lineage(label, PropertyMap::new(), options, sources)
        .unwrap();
    LineageRef::new(node_id, version)
}

fn node(reference: LineageRef) -> NodeId {
    match reference.entity {
        EntityId::Node(id) => id,
        EntityId::Edge(_) => panic!("fixture creates nodes only"),
    }
}

fn preview(db: &AletheiaDB, targets: &[LineageRef]) -> RetractionPreview {
    db.preview_retraction(&RetractionPreviewQuery::new(
        targets.iter().map(|r| r.entity),
    ))
    .unwrap()
}

fn impact_for(report: &RetractionPreview, reference: LineageRef) -> &ConclusionImpact {
    report
        .impacts
        .iter()
        .find(|i| i.fact == reference.entity)
        .unwrap_or_else(|| panic!("no impact for {:?} in {report:#?}", reference.entity))
}

fn has_impact(report: &RetractionPreview, reference: LineageRef) -> bool {
    report.impacts.iter().any(|i| i.fact == reference.entity)
}

/// Retract every target for real, then check that each previewed `after`
/// equals the computed confidence the database now reports.
fn assert_preview_matches_real_retraction(db: &AletheiaDB, targets: &[LineageRef]) {
    let report = preview(db, targets);
    for target in targets {
        db.retract_node(node(*target), time::now()).unwrap();
    }
    for impact in &report.impacts {
        assert!(!impact.truncated);
        let real = db.computed_confidence(impact.head).unwrap();
        approx(impact.after, real.computed);
    }
}

// ---- happy path ----

#[test]
fn weakest_link_summary_loses_all_trust() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, "Fact", Some(0.9), &[]);
    let summary = mk(&db, "Fact", None, &[source]);

    let report = preview(&db, &[source]);

    let impact = impact_for(&report, summary);
    approx(impact.before, 0.9);
    approx(impact.after, 0.0);
    approx(impact.drop(), 0.9);
    assert!(impact.loses_all_trust);
    assert_eq!(impact.depth, 1);
    assert_eq!(impact.head, summary);
    assert!(!impact.crosses_threshold, "no threshold was set");
    assert!(!report.truncated);
    assert_eq!(report.unchanged, 0);
}

#[test]
fn noisy_or_keeps_trust_from_independent_evidence() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    let s1 = mk(&db, "Fact", Some(0.5), &[]);
    let s2 = mk(&db, "Fact", Some(0.6), &[]);
    let d1 = mk(&db, "Fact", None, &[s1]);
    let d2 = mk(&db, "Fact", None, &[s2]);
    let top = mk(&db, "Fact", None, &[d1, d2]);

    let report = preview(&db, &[s1]);

    // d1 cites the retracted fact directly: dominated to 0.
    let d1_impact = impact_for(&report, d1);
    approx(d1_impact.after, 0.0);
    assert!(d1_impact.loses_all_trust);
    // top = 1 - (1 - 0.5)(1 - 0.6) = 0.8 before; 1 - (1 - 0)(1 - 0.6) = 0.6 after.
    let top_impact = impact_for(&report, top);
    approx(top_impact.before, 0.8);
    approx(top_impact.after, 0.6);
    assert!(!top_impact.loses_all_trust);
    assert_eq!(top_impact.depth, 2);
    assert!(!has_impact(&report, d2), "d2 does not depend on s1");

    assert_preview_matches_real_retraction(&db, &[s1]);
}

#[test]
fn threshold_flags_conclusions_that_fall_below_the_line() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    let s1 = mk(&db, "Fact", Some(0.5), &[]);
    let s2 = mk(&db, "Fact", Some(0.6), &[]);
    let d1 = mk(&db, "Fact", None, &[s1]);
    let d2 = mk(&db, "Fact", None, &[s2]);
    let top = mk(&db, "Fact", None, &[d1, d2]);

    let at = |threshold| {
        db.preview_retraction(&RetractionPreviewQuery::new([s1.entity]).with_threshold(threshold))
            .unwrap()
    };

    // 0.8 -> 0.6 crosses 0.7 but not 0.5.
    assert!(impact_for(&at(0.7), top).crosses_threshold);
    assert!(!impact_for(&at(0.5), top).crosses_threshold);
    // d1 0.5 -> 0.0 crosses 0.5 (equality counts as at or above).
    assert!(impact_for(&at(0.5), d1).crosses_threshold);
}

#[test]
fn impacts_are_ordered_largest_drop_first() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    let s1 = mk(&db, "Fact", Some(0.5), &[]);
    let s2 = mk(&db, "Fact", Some(0.6), &[]);
    let d1 = mk(&db, "Fact", None, &[s1]);
    let d2 = mk(&db, "Fact", None, &[s2]);
    let top = mk(&db, "Fact", None, &[d1, d2]);

    let report = preview(&db, &[s1]);

    // d1 drops 0.5, top drops 0.2.
    let order: Vec<EntityId> = report.impacts.iter().map(|i| i.fact).collect();
    assert_eq!(order, vec![d1.entity, top.entity]);
}

#[test]
fn equal_drops_order_by_depth_then_entity() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, "Fact", Some(0.7), &[]);
    let b = mk(&db, "Fact", None, &[source]);
    let a = mk(&db, "Fact", None, &[source]);
    let deep = mk(&db, "Fact", None, &[a]);

    let report = preview(&db, &[source]);

    let order: Vec<EntityId> = report.impacts.iter().map(|i| i.fact).collect();
    let mut shallow = [b.entity, a.entity];
    shallow.sort();
    assert_eq!(order, vec![shallow[0], shallow[1], deep.entity]);
}

// ---- candidates ----

#[test]
fn a_conclusion_citing_an_old_version_still_moves() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, "Fact", Some(0.9), &[]);
    let summary = mk(&db, "Fact", None, &[source]);
    db.update_node_with_options(node(source), PropertyMap::new(), opts(0.8))
        .unwrap();

    let report = preview(&db, &[source]);

    let impact = impact_for(&report, summary);
    approx(impact.before, 0.8);
    approx(impact.after, 0.0);
}

#[test]
fn several_targets_keep_the_minimum_depth() {
    let db = AletheiaDB::new().unwrap();
    let s1 = mk(&db, "Fact", Some(0.9), &[]);
    let s2 = mk(&db, "Fact", Some(0.8), &[]);
    let mid = mk(&db, "Fact", None, &[s1]);
    let top = mk(&db, "Fact", None, &[mid, s2]);

    let report = db
        .preview_retraction(&RetractionPreviewQuery::new([
            s1.entity, s2.entity, s1.entity,
        ]))
        .unwrap();

    assert_eq!(impact_for(&report, top).depth, 1, "top cites s2 directly");
    assert_eq!(impact_for(&report, mid).depth, 1);
    approx(impact_for(&report, top).after, 0.0);
}

#[test]
fn targets_are_not_reported_as_their_own_conclusions() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, "Fact", Some(0.9), &[]);
    let mid = mk(&db, "Fact", None, &[source]);
    let top = mk(&db, "Fact", None, &[mid]);

    let report = preview(&db, &[source, mid]);

    assert!(!has_impact(&report, mid));
    approx(impact_for(&report, top).after, 0.0);
}

#[test]
fn already_retracted_conclusions_are_skipped() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, "Fact", Some(0.9), &[]);
    let summary = mk(&db, "Fact", None, &[source]);
    db.write(|tx| tx.delete_node(node(summary))).unwrap();

    let report = preview(&db, &[source]);

    assert!(report.impacts.is_empty());
    assert_eq!(report.unchanged, 0);
}

#[test]
fn conclusions_already_at_zero_count_as_unchanged() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, "Fact", Some(0.9), &[]);
    let zero = mk(&db, "Fact", Some(0.0), &[]);
    let summary = mk(&db, "Fact", None, &[source, zero]);

    let report = preview(&db, &[source]);

    assert!(!has_impact(&report, summary));
    assert_eq!(report.unchanged, 1);
}

#[test]
fn a_fact_with_nothing_downstream_has_an_empty_preview() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, "Fact", Some(0.9), &[]);

    let report = preview(&db, &[source]);

    assert_eq!(report, RetractionPreview::default());
}

#[test]
fn max_depth_bounds_the_closure_and_sets_truncated() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, "Fact", Some(0.9), &[]);
    let mid = mk(&db, "Fact", None, &[source]);
    let top = mk(&db, "Fact", None, &[mid]);

    let report = db
        .preview_retraction(&RetractionPreviewQuery::new([source.entity]).with_max_depth(1))
        .unwrap();

    assert!(has_impact(&report, mid));
    assert!(!has_impact(&report, top));
    assert!(report.truncated);
}

#[test]
fn an_edge_can_be_a_target() {
    let db = AletheiaDB::new().unwrap();
    let a = db.create_node("Person", PropertyMap::new()).unwrap();
    let b = db.create_node("Person", PropertyMap::new()).unwrap();
    let (edge, version) = db
        .create_edge_with_options_and_lineage(a, b, "KNOWS", PropertyMap::new(), opts(0.7), &[])
        .unwrap();
    let edge_ref = LineageRef::new(edge, version);
    let summary = mk(&db, "Fact", None, &[edge_ref]);

    let report = db
        .preview_retraction(&RetractionPreviewQuery::new([EntityId::Edge(edge)]))
        .unwrap();

    let impact = impact_for(&report, summary);
    approx(impact.before, 0.7);
    approx(impact.after, 0.0);

    db.write(|tx| tx.delete_edge(edge)).unwrap();
    approx(db.computed_confidence(impact.head).unwrap().computed, 0.0);
}

#[test]
fn an_edge_conclusion_is_previewed() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, "Fact", Some(0.6), &[]);
    let a = db.create_node("Person", PropertyMap::new()).unwrap();
    let b = db.create_node("Person", PropertyMap::new()).unwrap();
    let (edge, _) = db
        .create_edge_with_options_and_lineage(
            a,
            b,
            "KNOWS",
            PropertyMap::new(),
            WriteRequestOptions::new(),
            &[source],
        )
        .unwrap();

    let report = preview(&db, &[source]);

    let impact = report
        .impacts
        .iter()
        .find(|i| i.fact == EntityId::Edge(edge))
        .unwrap();
    approx(impact.before, 0.6);
    approx(impact.after, 0.0);
}

// ---- agreement with a real retraction ----

#[test]
fn diamond_agrees_with_real_retraction_under_both_combinators() {
    for policy in [
        TrustPolicy::weakest_link(MissingConfidencePolicy::Zero),
        TrustPolicy::noisy_or(MissingConfidencePolicy::Neutral),
    ] {
        let db = AletheiaDB::new().unwrap();
        db.set_trust_policy(policy).unwrap();
        let root = mk(&db, "Fact", Some(0.9), &[]);
        let other = mk(&db, "Fact", Some(0.4), &[]);
        let left = mk(&db, "Fact", None, &[root]);
        let right = mk(&db, "Fact", None, &[other]);
        let middle = mk(&db, "Fact", None, &[left, right]);
        let _top = mk(&db, "Fact", None, &[middle, right, other]);

        assert_preview_matches_real_retraction(&db, &[root]);
    }
}

#[test]
fn ignored_missing_confidence_agrees_with_real_retraction() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    db.set_trust_policy_for_label(
        "Rumor",
        TrustPolicy::noisy_or(MissingConfidencePolicy::Ignore),
    )
    .unwrap();
    let source = mk(&db, "Fact", Some(0.7), &[]);
    let rumor = mk(&db, "Rumor", None, &[]);
    let d1 = mk(&db, "Fact", None, &[source]);
    let top = mk(&db, "Fact", None, &[d1, rumor]);

    let report = preview(&db, &[source]);
    // The rumor is excluded, so top = d1 = 0.7 before and 0 after.
    let impact = impact_for(&report, top);
    approx(impact.before, 0.7);
    approx(impact.after, 0.0);

    assert_preview_matches_real_retraction(&db, &[source]);
}

#[test]
fn preview_writes_nothing() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, "Fact", Some(0.9), &[]);
    let summary = mk(&db, "Fact", None, &[source]);

    let _ = preview(&db, &[source]);

    approx(db.computed_confidence(summary).unwrap().computed, 0.9);
    assert_eq!(db.get_node_history(node(source)).unwrap().versions.len(), 1);
}

// ---- errors ----

fn invalid_parameter(result: Result<RetractionPreview>) -> String {
    match result {
        Err(Error::Query(QueryError::InvalidParameter { parameter, .. })) => parameter,
        other => panic!("expected InvalidParameter, got {other:?}"),
    }
}

#[test]
fn bad_queries_are_invalid_arguments() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, "Fact", Some(0.9), &[]);

    let empty = RetractionPreviewQuery::new(std::iter::empty());
    assert_eq!(invalid_parameter(db.preview_retraction(&empty)), "targets");

    for threshold in [f64::NAN, -0.1, 1.5, f64::INFINITY] {
        let query = RetractionPreviewQuery::new([source.entity]).with_threshold(threshold);
        assert_eq!(
            invalid_parameter(db.preview_retraction(&query)),
            "threshold"
        );
    }

    let query = RetractionPreviewQuery::new([source.entity]).with_max_depth(0);
    assert_eq!(
        invalid_parameter(db.preview_retraction(&query)),
        "max_depth"
    );
}

#[test]
fn unknown_targets_are_errors() {
    let db = AletheiaDB::new().unwrap();
    let node = EntityId::Node(NodeId::new(4242).unwrap());
    assert!(
        db.preview_retraction(&RetractionPreviewQuery::new([node]))
            .is_err()
    );
    let edge = EntityId::Edge(EdgeId::new(4242).unwrap());
    assert!(
        db.preview_retraction(&RetractionPreviewQuery::new([edge]))
            .is_err()
    );
}

// ---- pure core ----

#[test]
fn falls_below_is_the_tripwire_falling_rule() {
    assert!(falls_below(0.5, 0.4, 0.5));
    assert!(!falls_below(0.4, 0.3, 0.5));
    assert!(!falls_below(0.6, 0.5, 0.5));
}

/// A random lineage DAG: node `i` is derived from a subset of nodes `< i`.
#[derive(Debug, Clone)]
struct Dag {
    noisy: bool,
    missing: MissingConfidencePolicy,
    /// `(declared confidence, sources)` per node.
    nodes: Vec<(Option<f64>, Vec<usize>)>,
    targets: Vec<usize>,
}

fn arb_dag() -> impl Strategy<Value = Dag> {
    let policy = prop_oneof![
        Just(MissingConfidencePolicy::Zero),
        Just(MissingConfidencePolicy::Neutral),
        Just(MissingConfidencePolicy::Ignore),
    ];
    (2usize..9, any::<bool>(), policy).prop_flat_map(|(n, noisy, missing)| {
        let node = (
            prop::option::of(0.0f64..=1.0),
            prop::collection::vec(any::<prop::sample::Index>(), 0..3),
        );
        (
            prop::collection::vec(node, n),
            prop::collection::vec(any::<prop::sample::Index>(), 1..3),
        )
            .prop_map(move |(raw, picks)| {
                let nodes = raw
                    .into_iter()
                    .enumerate()
                    .map(|(i, (confidence, sources))| {
                        let mut sources: Vec<usize> = if i == 0 {
                            Vec::new()
                        } else {
                            sources.iter().map(|s| s.index(i)).collect()
                        };
                        sources.sort_unstable();
                        sources.dedup();
                        (confidence, sources)
                    })
                    .collect();
                let mut targets: Vec<usize> = picks.iter().map(|p| p.index(n)).collect();
                targets.sort_unstable();
                targets.dedup();
                Dag {
                    noisy,
                    missing,
                    nodes,
                    targets,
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
    for (confidence, sources) in &dag.nodes {
        let sources: Vec<LineageRef> = sources.iter().map(|&s| refs[s]).collect();
        refs.push(mk(&db, "Fact", *confidence, &sources));
    }
    (db, refs)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// The preview's `after` is what the database reports once the targets
    /// are retracted for real; it never exceeds `before`; and every live
    /// conclusion downstream is either reported or counted unchanged.
    #[test]
    fn prop_preview_agrees_with_real_retraction(dag in arb_dag()) {
        let (db, refs) = build(&dag);
        let targets: Vec<LineageRef> = dag.targets.iter().map(|&t| refs[t]).collect();
        let report = preview(&db, &targets);

        let downstream: std::collections::BTreeSet<EntityId> = targets
            .iter()
            .flat_map(|t| {
                db.downstream_lineage(*t, crate::core::lineage::LineageQueryOptions::new())
                    .entries
                    .into_iter()
                    .map(|e| e.reference.entity)
            })
            .filter(|e| !targets.iter().any(|t| t.entity == *e))
            .collect();
        prop_assert_eq!(report.impacts.len() + report.unchanged, downstream.len());

        let before: Vec<(LineageRef, f64)> = refs
            .iter()
            .map(|r| (*r, db.computed_confidence(*r).unwrap().computed))
            .collect();
        for target in &targets {
            db.retract_node(node(*target), time::now()).unwrap();
        }
        for (reference, old) in before {
            if targets.contains(&reference) {
                continue;
            }
            let now = db.computed_confidence(reference).unwrap().computed;
            match report.impacts.iter().find(|i| i.fact == reference.entity) {
                Some(impact) => {
                    prop_assert!((impact.before - old).abs() < 1e-12);
                    prop_assert!((impact.after - now).abs() < 1e-12);
                    prop_assert!(impact.after < impact.before);
                }
                None => prop_assert!((now - old).abs() < 1e-12, "unreported fact moved"),
            }
        }
        for pair in report.impacts.windows(2) {
            prop_assert!(pair[0].drop() >= pair[1].drop());
        }
    }
}

// ---- Issue #4042: a conclusion behind a correction ----

/// `C` cites `B@v1`; `B` is corrected with `A` as its justification. Trust
/// runs `C -> B@v2 -> A`, so retracting `A` zeroes `C` too.
#[test]
fn a_conclusion_citing_an_old_version_of_a_corrected_intermediate_moves() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, "Fact", Some(0.9), &[]);
    let b = mk(&db, "Fact", Some(0.8), &[]);
    let c = mk(&db, "Fact", None, &[b]);
    db.update_node_with_lineage(node(b), PropertyMap::new(), &[a])
        .unwrap();

    let report = preview(&db, &[a]);

    let impact = impact_for(&report, c);
    approx(impact.before, 0.9);
    approx(impact.after, 0.0);
    assert_eq!(impact.depth, 2);
    assert!(has_impact(&report, b));
    assert_preview_matches_real_retraction(&db, &[a]);
}

/// `B@v1` was derived from `A`, but `B`'s head is not: the evaluator no
/// longer reads `A` for `B`, so `B` is neither an impact nor "unchanged".
#[test]
fn a_superseded_justification_is_not_a_candidate() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, "Fact", Some(0.9), &[]);
    let other = mk(&db, "Fact", Some(0.7), &[]);
    let b = mk(&db, "Fact", None, &[a]);
    db.update_node_with_lineage(node(b), PropertyMap::new(), &[other])
        .unwrap();

    let report = preview(&db, &[a]);

    assert_eq!(report, RetractionPreview::default());
}
