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

fn attributed(valid_from: Timestamp) -> crate::api::transaction::WriteRequestOptions {
    crate::api::transaction::WriteRequestOptions::new()
        .with_provenance(prov("feed"))
        .with_valid_from(valid_from)
}

fn pop(value: i64) -> PropertyMap {
    crate::PropertyMapBuilder::new()
        .insert("pop", value)
        .build()
}

/// Move every closed version to cold storage.
fn migrate_all(db: &AletheiaDB, dir: &std::path::Path) -> usize {
    use crate::storage::migration::{MigrationPolicyBuilder, MigrationService};
    use crate::storage::redb_cold_storage::RedbColdStorage;
    use crate::storage::tiered_storage::TieredStorage;

    let cold = Arc::new(RedbColdStorage::with_default_config(dir.join("cold.redb")).expect("cold"));
    let mut historical = db.historical.write();
    historical.set_tiered_storage(Arc::new(TieredStorage::with_default_config(Arc::clone(
        &cold,
    ))));
    let policy = MigrationPolicyBuilder::new()
        .age_threshold(std::time::Duration::ZERO)
        .build();
    historical
        .migrate_to_cold(&MigrationService::new(cold, policy))
        .expect("migrate")
}

#[test]
fn writes_in_cold_storage_are_replayed() {
    let db = AletheiaDB::new().expect("db");
    let id = db
        .create_node_with_options("City", pop(1), attributed(ts(100)))
        .expect("create");
    let edge = db
        .create_edge_with_options(id, id, "ROAD", pop(1), attributed(ts(100)))
        .expect("create edge");
    for (value, valid_from) in [(3, 500), (2, 100)] {
        db.update_node_with_options(id, pop(value), attributed(ts(valid_from)))
            .expect("update");
        db.update_edge_with_options(edge, pop(value), attributed(ts(valid_from)))
            .expect("update edge");
    }
    // The create and the later value go cold.
    let dir = tempfile::tempdir().expect("dir");
    assert!(migrate_all(&db, dir.path()) >= 2);

    let view = db
        .counterfactual_replay(
            "noop",
            ExclusionPredicate::source("nobody"),
            CounterfactualConfig::default(),
        )
        .expect("view");
    assert_eq!(view.get_node(id).expect("node").properties, pop(3));
    assert_eq!(view.get_edge(edge).expect("edge").properties, pop(3));
    let now = crate::core::temporal::time::now();
    for (valid, value) in [(300, 2), (500, 3)] {
        let node = view.get_node_at_time(id, ts(valid), now).expect("node");
        let edge = view.get_edge_at_time(edge, ts(valid), now).expect("edge");
        assert_eq!((node.properties, edge.properties), (pop(value), pop(value)));
    }
    assert_eq!(view.report().entities_changed(), 0);
    assert_eq!(view.report().entities_removed(), 0);

    // The cap counts the versions on disk too.
    let config = CounterfactualConfig {
        max_replay_versions: db.historical.read().hot_version_count(),
        ..CounterfactualConfig::default()
    };
    let refused = db.counterfactual_replay("cap", ExclusionPredicate::source("nobody"), config);
    assert!(matches!(
        refused,
        Err(CounterfactualError::HistoryTooLarge { .. })
    ));
}

#[test]
fn structural_ids_start_after_every_recorded_id() {
    let id = |raw| VersionId::new(raw).expect("id");
    let structural = |seq| VersionId::structural(seq).expect("id");

    let mut ids = StructuralIds::after([id(9), structural(4)].into_iter());
    assert_eq!(ids.mint().expect("mint"), structural(10));
    assert_eq!(ids.mint().expect("mint"), structural(11));

    let mut ids = StructuralIds::after([id(4), structural(9)].into_iter());
    assert_eq!(ids.mint().expect("mint"), structural(10));
    let mut ids = StructuralIds::after(std::iter::empty());
    assert_eq!(ids.mint().expect("mint"), structural(0));
}
