//! Tests for [`AletheiaDB::preview_source_rating`].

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

fn rate(db: &AletheiaDB, source: &str, confidence: f64) -> SourceRatingPreview {
    db.preview_source_rating(&SourceRatingQuery::new(source, confidence))
        .unwrap()
}

fn impact_for(report: &SourceRatingPreview, reference: LineageRef) -> &RatingImpact {
    report
        .impacts
        .iter()
        .find(|i| i.fact == reference.entity)
        .unwrap_or_else(|| panic!("no impact for {:?} in {report:#?}", reference.entity))
}

fn rated_facts(report: &SourceRatingPreview) -> Vec<EntityId> {
    report.rated.iter().map(|r| r.fact).collect()
}

/// Rewrite every rated fact for real with the new confidence (same source),
/// then check each previewed `after` against what the database now reports.
fn assert_preview_matches_real_rerating(db: &AletheiaDB, source: &str, confidence: f64) {
    let report = rate(db, source, confidence);
    for rated in &report.rated {
        db.update_node_with_options(
            node(rated.head),
            PropertyMap::new(),
            opts(Some(source), Some(confidence)),
        )
        .unwrap();
    }
    for impact in &report.impacts {
        let real = db.computed_confidence(impact.head).unwrap();
        approx(impact.after, real.computed);
    }
}

// ---- happy path ----

#[test]
fn downgrading_a_source_lowers_its_conclusions() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let summary = mk(&db, None, None, &[claim]);

    let report = db
        .preview_source_rating(&SourceRatingQuery::new(SCRAPER, 0.3).with_threshold(0.5))
        .unwrap();

    assert_eq!(
        report.rated,
        vec![RatedFact {
            fact: claim.entity,
            head: claim,
            declared: Some(0.9),
        }]
    );
    let impact = impact_for(&report, summary);
    approx(impact.before, 0.9);
    approx(impact.after, 0.3);
    approx(impact.change(), -0.6);
    assert_eq!(impact.depth, 1);
    assert_eq!(impact.head, summary);
    assert_eq!(impact.crossing, Some(CrossingDirection::Falling));
    assert!(!impact.truncated);
    assert_eq!(report.unchanged, 0);
    assert!(!report.truncated);

    assert_preview_matches_real_rerating(&db, SCRAPER, 0.3);
}

#[test]
fn vindicating_a_source_raises_its_conclusions() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.4), &[]);
    let summary = mk(&db, None, None, &[claim]);

    let report = db
        .preview_source_rating(&SourceRatingQuery::new(SCRAPER, 0.95).with_threshold(0.7))
        .unwrap();

    let impact = impact_for(&report, summary);
    approx(impact.after, 0.95);
    assert!(impact.change() > 0.0);
    assert_eq!(impact.crossing, Some(CrossingDirection::Rising));
    assert_preview_matches_real_rerating(&db, SCRAPER, 0.95);
}

#[test]
fn other_sources_keep_their_weight_under_noisy_or() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    let scraped = mk(&db, Some(SCRAPER), Some(0.5), &[]);
    let registered = mk(&db, Some(REGISTRY), Some(0.6), &[]);
    let only_registry = mk(&db, None, None, &[registered]);
    let both = mk(&db, None, None, &[scraped, registered]);

    let report = rate(&db, SCRAPER, 0.0);

    assert_eq!(rated_facts(&report), vec![scraped.entity]);
    // 1 - (1 - 0.5)(1 - 0.6) = 0.8 before; 1 - (1 - 0)(1 - 0.6) = 0.6 after.
    let impact = impact_for(&report, both);
    approx(impact.before, 0.8);
    approx(impact.after, 0.6);
    assert!(
        report
            .impacts
            .iter()
            .all(|i| i.fact != only_registry.entity),
        "a conclusion that reads no scraper claim does not move"
    );
    assert_preview_matches_real_rerating(&db, SCRAPER, 0.0);
}

#[test]
fn impacts_are_ordered_by_absolute_change_then_depth() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    let scraped = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let other = mk(&db, Some(REGISTRY), Some(0.5), &[]);
    let direct = mk(&db, None, None, &[scraped]);
    let diluted = mk(&db, None, None, &[scraped, other]);
    let chained = mk(&db, None, None, &[direct]);

    let report = rate(&db, SCRAPER, 0.1);

    let order: Vec<EntityId> = report.impacts.iter().map(|i| i.fact).collect();
    // direct and chained both drop 0.8 (depth 1 before depth 2); diluted drops
    // from 0.95 to 0.55, 0.4.
    assert_eq!(order, vec![direct.entity, chained.entity, diluted.entity]);
    for pair in report.impacts.windows(2) {
        assert!(pair[0].change().abs() >= pair[1].change().abs());
    }
}

// ---- which facts are rated ----

#[test]
fn a_derived_fact_from_the_source_is_not_rated() {
    let db = AletheiaDB::new().unwrap();
    let evidence = mk(&db, Some(REGISTRY), Some(0.8), &[]);
    // The scraper wrote a derived fact; its own declared 0.2 is never read.
    let derived = mk(&db, Some(SCRAPER), Some(0.2), &[evidence]);
    let top = mk(&db, None, None, &[derived]);

    let report = rate(&db, SCRAPER, 0.0);

    assert!(report.rated.is_empty(), "{report:#?}");
    assert!(report.impacts.is_empty());
    approx(db.computed_confidence(top).unwrap().computed, 0.8);
}

#[test]
fn an_uncited_claim_is_not_rated() {
    let db = AletheiaDB::new().unwrap();
    let _lonely = mk(&db, Some(SCRAPER), Some(0.9), &[]);

    assert_eq!(rate(&db, SCRAPER, 0.1), SourceRatingPreview::default());
}

#[test]
fn a_retracted_claim_is_not_rated() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let _summary = mk(&db, None, None, &[claim]);
    db.retract_node(node(claim), time::now()).unwrap();

    assert_eq!(rate(&db, SCRAPER, 0.1), SourceRatingPreview::default());
}

#[test]
fn a_claim_with_no_declared_confidence_is_rated() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::weakest_link(MissingConfidencePolicy::Neutral))
        .unwrap();
    let claim = mk(&db, Some(SCRAPER), None, &[]);
    let summary = mk(&db, None, None, &[claim]);

    let report = rate(&db, SCRAPER, 0.2);

    assert_eq!(report.rated[0].declared, None);
    let impact = impact_for(&report, summary);
    approx(impact.before, 0.5);
    approx(impact.after, 0.2);
    assert_preview_matches_real_rerating(&db, SCRAPER, 0.2);
}

#[test]
fn the_head_decides_the_source() {
    let db = AletheiaDB::new().unwrap();
    // Written by the scraper, then confirmed by the registry.
    let confirmed = mk(&db, Some(SCRAPER), Some(0.4), &[]);
    let summary = mk(&db, None, None, &[confirmed]);
    db.update_node_with_options(
        node(confirmed),
        PropertyMap::new(),
        opts(Some(REGISTRY), Some(0.9)),
    )
    .unwrap();

    assert!(rate(&db, SCRAPER, 0.0).rated.is_empty());
    let report = rate(&db, REGISTRY, 0.1);
    assert_eq!(rated_facts(&report), vec![confirmed.entity]);
    assert_ne!(
        report.rated[0].head, confirmed,
        "the head, not the cited version"
    );
    approx(impact_for(&report, summary).before, 0.9);
    approx(impact_for(&report, summary).after, 0.1);
}

#[test]
fn a_conclusion_citing_an_old_version_follows_the_head() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let summary = mk(&db, None, None, &[claim]);
    db.update_node_with_options(
        node(claim),
        PropertyMap::new(),
        opts(Some(SCRAPER), Some(0.7)),
    )
    .unwrap();

    let report = rate(&db, SCRAPER, 0.2);

    assert_eq!(report.rated[0].declared, Some(0.7));
    let impact = impact_for(&report, summary);
    approx(impact.before, 0.7);
    approx(impact.after, 0.2);
    assert_preview_matches_real_rerating(&db, SCRAPER, 0.2);
}

#[test]
fn an_edge_claim_can_be_rated() {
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
    let summary = mk(&db, None, None, &[edge_ref]);

    let report = rate(&db, SCRAPER, 0.25);

    assert_eq!(rated_facts(&report), vec![EntityId::Edge(edge)]);
    approx(impact_for(&report, summary).after, 0.25);
    db.update_edge_with_options(edge, PropertyMap::new(), opts(Some(SCRAPER), Some(0.25)))
        .unwrap();
    approx(db.computed_confidence(summary).unwrap().computed, 0.25);
}

// ---- unchanged, truncation, read-only ----

#[test]
fn rating_to_the_declared_value_moves_nothing() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.6), &[]);
    let _summary = mk(&db, None, None, &[claim]);

    let report = rate(&db, SCRAPER, 0.6);

    assert_eq!(report.rated.len(), 1);
    assert!(report.impacts.is_empty());
    assert_eq!(report.unchanged, 1);
}

#[test]
fn max_depth_bounds_the_walk_and_sets_truncated() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let one = mk(&db, None, None, &[claim]);
    let two = mk(&db, None, None, &[one]);

    let report = db
        .preview_source_rating(&SourceRatingQuery::new(SCRAPER, 0.1).with_max_depth(1))
        .unwrap();

    assert!(report.truncated);
    assert_eq!(report.impacts.len(), 1);
    assert_eq!(report.impacts[0].fact, one.entity);
    assert!(report.impacts.iter().all(|i| i.fact != two.entity));
}

#[test]
fn preview_writes_nothing() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let summary = mk(&db, None, None, &[claim]);

    let _ = rate(&db, SCRAPER, 0.1);

    approx(db.computed_confidence(summary).unwrap().computed, 0.9);
    assert_eq!(db.get_node_history(node(claim)).unwrap().versions.len(), 1);
}

#[test]
fn an_unknown_source_has_an_empty_preview() {
    let db = AletheiaDB::new().unwrap();
    let claim = mk(&db, Some(SCRAPER), Some(0.9), &[]);
    let _summary = mk(&db, None, None, &[claim]);

    assert_eq!(rate(&db, "nobody", 0.1), SourceRatingPreview::default());
}

// ---- errors ----

fn invalid_parameter(result: Result<SourceRatingPreview>) -> String {
    match result {
        Err(Error::Query(QueryError::InvalidParameter { parameter, .. })) => parameter,
        other => panic!("expected InvalidParameter, got {other:?}"),
    }
}

#[test]
fn bad_queries_are_invalid_arguments() {
    let db = AletheiaDB::new().unwrap();
    let preview = |query: SourceRatingQuery| db.preview_source_rating(&query);

    assert_eq!(
        invalid_parameter(preview(SourceRatingQuery::new("", 0.5))),
        "source"
    );
    for bad in [f64::NAN, -0.1, 1.5, f64::INFINITY] {
        assert_eq!(
            invalid_parameter(preview(SourceRatingQuery::new(SCRAPER, bad))),
            "confidence"
        );
        assert_eq!(
            invalid_parameter(preview(
                SourceRatingQuery::new(SCRAPER, 0.5).with_threshold(bad)
            )),
            "threshold"
        );
    }
    assert_eq!(
        invalid_parameter(preview(
            SourceRatingQuery::new(SCRAPER, 0.5).with_max_depth(0)
        )),
        "max_depth"
    );
    // The bounds themselves are accepted.
    assert!(preview(SourceRatingQuery::new(SCRAPER, 0.0).with_threshold(1.0)).is_ok());
}

// ---- agreement with real re-rating ----

/// A random lineage DAG: node `i` is derived from a subset of nodes `< i`,
/// written by one of two sources or none.
#[derive(Debug, Clone)]
struct Dag {
    noisy: bool,
    missing: MissingConfidencePolicy,
    /// `(source index, declared confidence, sources)` per node.
    nodes: Vec<(Option<usize>, Option<f64>, Vec<usize>)>,
    rated_source: usize,
    confidence: f64,
}

const SOURCES: [&str; 2] = [SCRAPER, REGISTRY];

fn arb_dag() -> impl Strategy<Value = Dag> {
    let policy = prop_oneof![
        Just(MissingConfidencePolicy::Zero),
        Just(MissingConfidencePolicy::Neutral),
        Just(MissingConfidencePolicy::Ignore),
    ];
    (2usize..9, any::<bool>(), policy).prop_flat_map(|(n, noisy, missing)| {
        let node = (
            prop::option::of(0usize..2),
            prop::option::of(0.0f64..=1.0),
            prop::collection::vec(any::<prop::sample::Index>(), 0..3),
        );
        (
            prop::collection::vec(node, n),
            0usize..2,
            prop_oneof![Just(0.0), Just(1.0), 0.0f64..=1.0],
        )
            .prop_map(move |(raw, rated_source, confidence)| {
                let nodes = raw
                    .into_iter()
                    .enumerate()
                    .map(|(i, (source, declared, picks))| {
                        let mut sources: Vec<usize> = if i == 0 {
                            Vec::new()
                        } else {
                            picks.iter().map(|s| s.index(i)).collect()
                        };
                        sources.sort_unstable();
                        sources.dedup();
                        (source, declared, sources)
                    })
                    .collect();
                Dag {
                    noisy,
                    missing,
                    nodes,
                    rated_source,
                    confidence,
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
    for (source, declared, sources) in &dag.nodes {
        let sources: Vec<LineageRef> = sources.iter().map(|&s| refs[s]).collect();
        refs.push(mk(&db, source.map(|s| SOURCES[s]), *declared, &sources));
    }
    (db, refs)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// The rated set is exactly the cited leaves from the source; each
    /// previewed `after` is what the database reports once those facts are
    /// rewritten with the new confidence; every other fact keeps its value.
    #[test]
    fn prop_preview_agrees_with_real_rerating(dag in arb_dag()) {
        let (db, refs) = build(&dag);
        let source = SOURCES[dag.rated_source];
        let report = rate(&db, source, dag.confidence);

        let cited: std::collections::BTreeSet<usize> =
            dag.nodes.iter().flat_map(|(_, _, s)| s.iter().copied()).collect();
        let expected: Vec<EntityId> = dag
            .nodes
            .iter()
            .enumerate()
            .filter(|(i, (s, _, sources))| {
                *s == Some(dag.rated_source) && sources.is_empty() && cited.contains(i)
            })
            .map(|(i, _)| refs[i].entity)
            .collect();
        prop_assert_eq!(rated_facts(&report), expected);

        let before: Vec<(LineageRef, f64)> = refs
            .iter()
            .map(|r| (*r, db.computed_confidence(*r).unwrap().computed))
            .collect();
        for rated in &report.rated {
            db.update_node_with_options(
                node(rated.head),
                PropertyMap::new(),
                opts(Some(source), Some(dag.confidence)),
            )
            .unwrap();
        }
        for (reference, old) in before {
            if report.rated.iter().any(|r| r.fact == reference.entity) {
                continue;
            }
            let now = db.computed_confidence(reference).unwrap().computed;
            match report.impacts.iter().find(|i| i.fact == reference.entity) {
                Some(impact) => {
                    prop_assert!((impact.before - old).abs() < 1e-12);
                    prop_assert!((impact.after - now).abs() < 1e-12);
                    prop_assert!(impact.after != impact.before);
                }
                None => prop_assert!((now - old).abs() < 1e-12, "unreported fact moved"),
            }
        }
        for pair in report.impacts.windows(2) {
            prop_assert!(pair[0].change().abs() >= pair[1].change().abs());
        }
    }
}
