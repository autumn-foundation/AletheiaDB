use super::*;

fn ts(micros: i64) -> Timestamp {
    Timestamp::new(micros, 0).expect("valid timestamp")
}

fn prov(source: &str) -> Provenance {
    Provenance::builder()
        .source(source)
        .build()
        .expect("valid provenance")
}

#[test]
fn source_predicate_excludes_matching_source() {
    let pred = ExclusionPredicate::source("bad-feed");
    assert!(pred.excludes(Some(&prov("bad-feed")), ts(100)));
    assert!(!pred.excludes(Some(&prov("good-feed")), ts(100)));
}

#[test]
fn unattributed_writes_are_never_excluded() {
    // AC7: a write with no provenance matches no source predicate.
    let pred = ExclusionPredicate::source("bad-feed");
    assert!(!pred.excludes(None, ts(100)));
}

#[test]
fn sources_predicate_matches_any_of() {
    let pred = ExclusionPredicate::sources(["a".into(), "b".into()]);
    assert!(pred.excludes(Some(&prov("a")), ts(100)));
    assert!(pred.excludes(Some(&prov("b")), ts(100)));
    assert!(!pred.excludes(Some(&prov("c")), ts(100)));
}

#[test]
fn transaction_time_bound_gates_exclusion() {
    let pred = ExclusionPredicate::source("bad-feed")
        .within_transaction_time(Some(ts(100)), Some(ts(200)));
    assert!(!pred.excludes(Some(&prov("bad-feed")), ts(50))); // before window
    assert!(pred.excludes(Some(&prov("bad-feed")), ts(150))); // inside window
    assert!(!pred.excludes(Some(&prov("bad-feed")), ts(200))); // upper bound exclusive
    assert!(!pred.excludes(Some(&prov("bad-feed")), ts(250))); // after window
}

#[test]
fn config_default_uses_documented_cap() {
    assert_eq!(
        CounterfactualConfig::default().max_replay_versions,
        DEFAULT_MAX_REPLAY_VERSIONS
    );
}

#[test]
fn divergence_report_defaults_are_zero() {
    let report = DivergenceReport::default();
    assert_eq!(report.excluded_writes(), 0);
    assert_eq!(report.unattributed_writes_encountered(), 0);
    assert_eq!(report.orphaned_updates(), 0);
    assert_eq!(report.entities_changed(), 0);
    assert_eq!(report.entities_removed(), 0);
    assert!(report.changed_entities().is_empty());
    assert!(report.removed_entities().is_empty());
}

#[test]
fn replay_over_empty_db_yields_empty_view() {
    let db = AletheiaDB::new().expect("db");
    let view = db
        .counterfactual_replay(
            "test-view",
            ExclusionPredicate::source("x"),
            CounterfactualConfig::default(),
        )
        .expect("empty replay materializes");
    assert!(view.is_counterfactual());
    assert_eq!(view.handle().name(), "test-view");
    assert_eq!(view.report().excluded_writes(), 0);
    assert_eq!(view.report().entities_changed(), 0);
    assert_eq!(view.report().entities_removed(), 0);
}
