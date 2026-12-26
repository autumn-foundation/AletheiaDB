//! Source track record: `db.source_track_record` over the real write path, and
//! proptests against the patches as issued and against point-in-time reads.
use proptest::prelude::*;

use super::*;
use crate::AletheiaDB;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::id::{EdgeId, NodeId};
use crate::core::property::PropertyMap;
use crate::core::temporal::time;
use crate::core::{Error, PropertyMapBuilder};

// ---- fixtures ----------------------------------------------------------

/// `step` seconds after `base`.
fn at(base: i64, step: i64) -> Timestamp {
    Timestamp::new(base + step * 1_000_000, 0).unwrap()
}

/// A base far enough back that every small step is in the past.
fn base() -> i64 {
    time::now().wallclock() - 1_000_000_000
}

fn props(pairs: &[(&str, i64)]) -> PropertyMap {
    pairs
        .iter()
        .fold(PropertyMapBuilder::new(), |b, (k, v)| b.insert(k, *v))
        .build()
}

fn by(source: &str, confidence: Option<f64>, valid_from: Timestamp) -> WriteRequestOptions {
    let mut provenance = Provenance::builder().source(source);
    if let Some(confidence) = confidence {
        provenance = provenance.confidence(confidence);
    }
    WriteRequestOptions::new()
        .with_valid_from(valid_from)
        .with_provenance(provenance.build().unwrap())
}

fn create(db: &AletheiaDB, pairs: &[(&str, i64)], options: WriteRequestOptions) -> NodeId {
    db.write(|tx| tx.create_node_with_options("City", props(pairs), options))
        .unwrap()
}

fn patch(db: &AletheiaDB, id: NodeId, pairs: &[(&str, i64)], options: WriteRequestOptions) {
    db.write(|tx| tx.update_node_with_options(id, props(pairs), options))
        .unwrap();
}

fn report(db: &AletheiaDB) -> TrackRecordReport {
    db.source_track_record(&TrackRecordQuery::new()).unwrap()
}

fn record(report: &TrackRecordReport, source: &str) -> SourceTrackRecord {
    report
        .sources
        .iter()
        .find(|s| s.source == source)
        .unwrap_or_else(|| panic!("no record for {source}: {report:?}"))
        .clone()
}

/// `(holds, outdated, mistaken, withdrawn)`.
fn fates(r: &SourceTrackRecord) -> (usize, usize, usize, usize) {
    (r.holds, r.outdated, r.mistaken, r.withdrawn)
}

// ---- fates -------------------------------------------------------------

#[test]
fn an_unchallenged_claim_holds() {
    let db = AletheiaDB::new().unwrap();
    create(&db, &[("pop", 1)], by("a", None, at(base(), 0)));
    let r = report(&db);
    assert_eq!(fates(&record(&r, "a")), (1, 0, 0, 0));
    assert_eq!((r.entities_scanned, r.entities_skipped), (1, 0));
    assert!(!r.sampled);
}

#[test]
fn a_correction_counts_against_the_source_it_corrects() {
    let db = AletheiaDB::new().unwrap();
    let t = at(base(), 0);
    let id = create(&db, &[("pop", 1)], by("a", None, t));
    patch(&db, id, &[("pop", 2)], by("b", None, t));
    let r = report(&db);
    let a = record(&r, "a");
    assert_eq!(fates(&a), (0, 0, 1, 0));
    assert_eq!(a.self_corrected, 0);
    assert_eq!(fates(&record(&r, "b")), (1, 0, 0, 0));

    let history = db.get_node_history(id).unwrap();
    let [first, second] = &history.versions[..] else {
        panic!("two writes")
    };
    assert_eq!(
        a.mistakes,
        [Mistake {
            claim: LineageRef::new(id, first.version_id),
            property_key: "pop".into(),
            corrected_by: LineageRef::new(id, second.version_id),
            corrected_by_source: Some("b".into()),
            corrected_at: second.temporal.transaction_time().start(),
        }]
    );
    // Worst first.
    assert_eq!(r.sources[0].source, "a");
}

#[test]
fn a_change_in_the_world_is_not_a_mistake() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let id = create(&db, &[("pop", 1)], by("a", None, at(b, 0)));
    patch(&db, id, &[("pop", 2)], by("a", None, at(b, 1)));
    patch(&db, id, &[("pop", 3)], by("b", None, at(b, 2)));
    let a = record(&report(&db), "a");
    assert_eq!(fates(&a), (0, 2, 0, 0));
    assert_eq!(a.outdated_by_others, 1);
    assert_eq!(a.upheld_rate(), Some(1.0));
}

#[test]
fn a_patch_is_judged_only_on_what_it_set() {
    let db = AletheiaDB::new().unwrap();
    let t = at(base(), 0);
    let id = create(&db, &[("pop", 1), ("area", 9)], by("a", None, t));
    patch(&db, id, &[("pop", 2)], by("b", None, t));
    patch(&db, id, &[("area", 8)], by("c", None, t));
    let r = report(&db);
    assert_eq!(fates(&record(&r, "a")), (0, 0, 2, 0));
    // b carried area=9 along; correcting that is not b's mistake.
    assert_eq!(fates(&record(&r, "b")), (1, 0, 0, 0));
}

#[test]
fn a_backdated_patch_does_not_contradict_what_it_carried_back() {
    // The stored version at 0 now says area=8 there, but c only spoke of pop.
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let id = create(&db, &[("pop", 1), ("area", 9)], by("a", None, at(b, 0)));
    patch(&db, id, &[("area", 8)], by("b", None, at(b, 5)));
    patch(&db, id, &[("pop", 2)], by("c", None, at(b, 0)));
    let r = report(&db);
    assert_eq!(fates(&record(&r, "a")), (0, 1, 1, 0));
    assert_eq!(record(&r, "a").mistakes[0].property_key, "pop");
    // After a backfill the head is still b's write: area=8 is not d's claim.
    patch(&db, id, &[("pop", 7)], by("d", None, at(b, 6)));
    assert_eq!(fates(&record(&report(&db), "d")), (1, 0, 0, 0));
}

#[test]
fn a_correction_that_is_reverted_clears_the_claim() {
    let db = AletheiaDB::new().unwrap();
    let t = at(base(), 0);
    let id = create(&db, &[("pop", 1)], by("a", None, t));
    patch(&db, id, &[("pop", 2)], by("b", None, t));
    patch(&db, id, &[("pop", 1)], by("b", None, t));
    let r = report(&db);
    assert_eq!(fates(&record(&r, "a")), (1, 0, 0, 0));
    let b = record(&r, "b");
    assert_eq!((fates(&b), b.self_corrected), ((1, 0, 1, 0), 1));
}

#[test]
fn removing_a_property_is_evidence_but_not_a_claim() {
    let db = AletheiaDB::new().unwrap();
    let id = create(
        &db,
        &[("pop", 1), ("area", 9)],
        by("a", None, at(base(), 0)),
    );
    db.write(|tx| tx.remove_node_property(id, "pop")).unwrap();
    let r = report(&db);
    assert_eq!(fates(&record(&r, "a")), (1, 1, 0, 0));
    assert_eq!(r.unattributed_claims, 0);
}

#[test]
fn a_deletion_withdraws_and_a_retraction_ends() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let gone = create(&db, &[("pop", 1)], by("deleted", Some(0.5), at(b, 0)));
    patch(&db, gone, &[("pop", 2)], by("fixer", None, at(b, 0)));
    db.write(|tx| tx.delete_node(gone)).unwrap();
    let ended = create(&db, &[("pop", 1)], by("ended", None, at(b, 0)));
    db.retract_node(ended, at(b, 5)).unwrap();
    let voided = create(&db, &[("pop", 1)], by("voided", Some(0.5), at(b, 0)));
    db.retract_node(voided, at(b, 0)).unwrap();

    let r = report(&db);
    // Corrected before the deletion: still a mistake.
    assert_eq!(fates(&record(&r, "deleted")), (0, 0, 1, 0));
    assert_eq!(fates(&record(&r, "fixer")), (0, 0, 0, 1));
    assert_eq!(fates(&record(&r, "ended")), (0, 1, 0, 0));
    let voided = record(&r, "voided");
    assert_eq!(fates(&voided), (0, 0, 0, 1));
    assert_eq!((voided.scored(), voided.upheld_rate()), (0, None));
    assert_eq!((voided.estimated_confidence(), voided.stated), (0.5, None));
}

#[test]
fn a_value_replaced_inside_its_own_transaction_is_not_a_claim() {
    let db = AletheiaDB::new().unwrap();
    let t = at(base(), 0);
    db.write(|tx| {
        let id = tx.create_node_with_options("City", props(&[("pop", 1)]), by("a", None, t))?;
        tx.update_node_with_options(id, props(&[("pop", 2)]), by("a", None, t))
    })
    .unwrap();
    assert_eq!(fates(&record(&report(&db), "a")), (1, 0, 0, 0));
}

#[test]
fn edges_are_scored_too() {
    let db = AletheiaDB::new().unwrap();
    let t = at(base(), 0);
    let n = create(&db, &[], by("a", None, t));
    let e: EdgeId = db
        .write(|tx| {
            tx.create_edge_with_options(n, n, "ROAD", props(&[("km", 1)]), by("a", None, t))
        })
        .unwrap();
    db.write(|tx| tx.update_edge_with_options(e, props(&[("km", 2)]), by("b", None, t)))
        .unwrap();
    let a = record(&report(&db), "a");
    assert_eq!(fates(&a), (0, 0, 1, 0));
    assert_eq!(a.mistakes[0].claim.entity, EntityId::Edge(e));
}

// ---- scores ------------------------------------------------------------

#[test]
fn calibration_compares_stated_confidence_with_outcome() {
    let db = AletheiaDB::new().unwrap();
    let t = at(base(), 0);
    let ids: Vec<NodeId> = (0..4)
        .map(|_| create(&db, &[("pop", 1)], by("a", Some(0.75), t)))
        .collect();
    create(&db, &[("pop", 1)], by("a", None, t));
    for &id in &ids[..2] {
        patch(&db, id, &[("pop", 2)], by("b", None, t));
    }
    let a = record(&report(&db), "a");
    let stated = a.stated.unwrap();
    assert_eq!(
        (stated.claims, stated.mean_confidence, stated.upheld_rate),
        (4, 0.75, 0.5)
    );
    assert_eq!(stated.overconfidence(), 0.25);
    assert_eq!((a.scored(), a.upheld_rate()), (5, Some(0.6)));
    assert_eq!(a.estimated_confidence(), 4.0 / 7.0);
}

#[test]
fn mistakes_are_listed_latest_correction_first_and_capped() {
    let db = AletheiaDB::new().unwrap();
    let t = at(base(), 0);
    let ids: Vec<NodeId> = (0..3)
        .map(|_| create(&db, &[("pop", 1)], by("a", None, t)))
        .collect();
    for i in [1, 0, 2] {
        patch(&db, ids[i], &[("pop", 2)], by("b", None, t));
    }
    let query = TrackRecordQuery::new().with_max_mistakes(2);
    let a = record(&db.source_track_record(&query).unwrap(), "a");
    let listed: Vec<EntityId> = a.mistakes.iter().map(|m| m.claim.entity).collect();
    assert_eq!(listed, [EntityId::Node(ids[2]), EntityId::Node(ids[0])]);
    assert_eq!(a.mistaken, 3);
}

#[test]
fn fate_tokens() {
    use ClaimFate::{Holds, Mistaken, Outdated, Withdrawn};
    assert_eq!(
        [Holds, Outdated, Mistaken, Withdrawn].map(ClaimFate::as_str),
        ["holds", "outdated", "mistaken", "withdrawn"]
    );
}

// ---- scope and bounds --------------------------------------------------

#[test]
fn filters_narrow_the_claims_but_not_the_evidence() {
    let db = AletheiaDB::new().unwrap();
    let t = at(base(), 0);
    let id = create(&db, &[("pop", 1), ("area", 9)], by("a", None, t));
    patch(&db, id, &[("pop", 2)], by("b", None, t));
    db.write(|tx| tx.create_node_with_options("River", props(&[("pop", 1)]), by("a", None, t)))
        .unwrap();
    db.create_node("River", props(&[("pop", 1)])).unwrap();
    let run = |q: TrackRecordQuery| db.source_track_record(&q).unwrap();

    let all = run(TrackRecordQuery::default());
    assert_eq!(fates(&record(&all, "a")), (2, 0, 1, 0));
    assert_eq!(all.unattributed_claims, 1);

    let rivers = run(TrackRecordQuery::new().with_label("River"));
    assert_eq!(rivers.entities_scanned, 2);
    assert_eq!(fates(&record(&rivers, "a")), (1, 0, 0, 0));

    let pop = run(TrackRecordQuery::new().with_property_key("pop"));
    assert_eq!(fates(&record(&pop, "a")), (1, 0, 1, 0));

    let only_a = run(TrackRecordQuery::new().with_source("a"));
    assert_eq!(only_a.sources, [record(&all, "a")]);
    assert_eq!(only_a.unattributed_claims, 0);
}

#[test]
fn the_entity_cap_keeps_the_lowest_ids_and_says_so() {
    let db = AletheiaDB::new().unwrap();
    let t = at(base(), 0);
    for source in ["a", "b", "c"] {
        create(&db, &[("pop", 1)], by(source, None, t));
    }
    let run = |cap| {
        db.source_track_record(&TrackRecordQuery::new().with_max_entities(cap))
            .unwrap()
    };
    let r = run(2);
    let names: Vec<&str> = r.sources.iter().map(|s| s.source.as_str()).collect();
    assert_eq!((names, r.sampled), (vec!["a", "b"], true));
    assert!(!run(3).sampled);
}

#[test]
fn bad_arguments_are_refused() {
    let db = AletheiaDB::new().unwrap();
    for (query, name) in [
        (TrackRecordQuery::new().with_max_entities(0), "max_entities"),
        (TrackRecordQuery::new().with_label(""), "label"),
        (
            TrackRecordQuery::new().with_property_key(""),
            "property_key",
        ),
        (TrackRecordQuery::new().with_source(""), "source"),
    ] {
        let err = db.source_track_record(&query).unwrap_err();
        assert!(
            matches!(&err, Error::Query(crate::core::error::QueryError::InvalidParameter { parameter, .. }) if parameter == name),
            "{name}: {err:?}"
        );
    }
}

#[test]
fn an_entity_with_cold_history_is_skipped_and_counted() {
    let db = AletheiaDB::new().unwrap();
    let t = at(base(), 0);
    let id = create(&db, &[("pop", 1)], by("a", None, t));
    patch(&db, id, &[("pop", 2)], by("b", None, t));
    let first = db.get_node_history(id).unwrap().versions[0].version_id;
    db.historical.write().__test_remove_node_version(first);
    let r = report(&db);
    assert_eq!((r.entities_scanned, r.entities_skipped), (0, 1));
    assert!(r.sources.is_empty());
}

/// Two writes of one sealed value differ as ciphertext: compared as plaintext
/// while the subject is active, left out once it is erased.
#[cfg(feature = "audit-export")]
#[test]
fn crypto_shred_values_are_compared_in_plaintext_or_not_at_all() {
    use crate::config::AletheiaDBConfig;
    use crate::db::crypto_shred::DesignationTarget;
    use crate::encryption::{FileKeyProvider, config::EncryptionConfig};
    use crate::storage::index_persistence::PersistenceConfig;

    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("mek.key");
    FileKeyProvider::generate_key_file(&key).unwrap();
    let config = AletheiaDBConfig::builder()
        .wal(
            crate::config::WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: dir.path().join("data"),
            ..Default::default()
        })
        .encryption(EncryptionConfig::file_based(&key))
        .build();
    let db = AletheiaDB::with_unified_config(config).unwrap();

    let b = base();
    let id = create(&db, &[("pop", 1)], by("a", None, at(b, 0)));
    db.designate_subject("s", vec![DesignationTarget::WholeNode(id.as_u64())])
        .unwrap();
    patch(&db, id, &[("pop", 2)], by("b", None, at(b, 1)));
    patch(&db, id, &[("pop", 2)], by("c", None, at(b, 1)));
    let r = report(&db);
    assert_eq!(fates(&record(&r, "a")), (0, 1, 0, 0));
    assert_eq!(fates(&record(&r, "b")), (1, 0, 0, 0));
    assert_eq!((r.sources.len(), r.erased_properties), (2, 0));

    db.erase_subject("s").unwrap();
    let r = report(&db);
    assert_eq!((r.sources.len(), r.erased_properties), (0, 1));
}

// ---- model -------------------------------------------------------------

const KEYS: [&str; 2] = ["p", "q"];
const SOURCES: [&str; 2] = ["a", "b"];

/// One value a write set: `(start, key, value, source)`, in write order.
type Said = (i64, usize, i64, usize);

/// The value of `key` that stands at `start` among `said`, if any was set there.
fn standing(said: &[Said], key: usize, start: i64) -> Option<i64> {
    said.iter()
        .rfind(|s| s.0 == start && s.1 == key)
        .map(|s| s.2)
}

/// How the entity ended.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Alive,
    Deleted,
    Retracted,
}

fn fate_of(said: &[Said], &(start, key, value, _): &Said, end: End) -> ClaimFate {
    if standing(said, key, start) != Some(value) {
        ClaimFate::Mistaken
    } else if said
        .iter()
        .any(|s| s.0 > start && s.1 == key && standing(said, key, s.0) != Some(value))
        || end == End::Retracted
    {
        ClaimFate::Outdated
    } else if end == End::Deleted {
        ClaimFate::Withdrawn
    } else {
        ClaimFate::Holds
    }
}

fn read(p: &PropertyMap, key: usize) -> Option<i64> {
    p.get(KEYS[key]).and_then(PropertyValue::as_int)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Fates match an oracle over the patches as issued. What a patch set is
    /// taken from the database's own current state just before it.
    #[test]
    fn records_match_the_patches_as_issued(
        patches in prop::collection::vec(
            (0..6i64, prop::array::uniform2(prop::option::of(0..3i64)), 0..2usize), 1..14),
        end in prop_oneof![Just(End::Alive), Just(End::Deleted), Just(End::Retracted)],
    ) {
        let db = AletheiaDB::new().unwrap();
        let b = base();
        let id = create(&db, &[("p", 0), ("q", 0)], by("a", None, at(b, 0)));
        let mut said: Vec<Said> = vec![(0, 0, 0, 0), (0, 1, 0, 0)];
        for (start, values, source) in patches {
            let current = db.get_node(id).unwrap().properties;
            let mut pairs = Vec::new();
            for (key, value) in values.into_iter().enumerate() {
                let Some(value) = value else { continue };
                pairs.push((KEYS[key], value));
                if read(&current, key) != Some(value) {
                    said.push((start, key, value, source));
                }
            }
            patch(&db, id, &pairs, by(SOURCES[source], None, at(b, start)));
        }
        match end {
            End::Alive => {}
            End::Deleted => db.write(|tx| tx.delete_node(id)).unwrap(),
            End::Retracted => { db.retract_node(id, at(b, 100)).unwrap(); }
        }

        let r = report(&db);
        for (index, name) in SOURCES.iter().enumerate() {
            let mut want = (0, 0, 0, 0);
            for claim in said.iter().filter(|s| s.3 == index) {
                match fate_of(&said, claim, end) {
                    ClaimFate::Holds => want.0 += 1,
                    ClaimFate::Outdated => want.1 += 1,
                    ClaimFate::Mistaken => want.2 += 1,
                    ClaimFate::Withdrawn => want.3 += 1,
                }
            }
            let got = r.sources.iter().find(|s| s.source == *name).map(fates);
            prop_assert_eq!(got.unwrap_or_default(), want, "{} {:?}", name, &said);
        }
    }

    /// With one property nothing is carried over, so a claim is mistaken
    /// exactly when the database now reads another value at its start.
    #[test]
    fn mistakes_match_point_in_time_reads(
        patches in prop::collection::vec((0..6i64, 0..3i64), 1..14),
    ) {
        let db = AletheiaDB::new().unwrap();
        let b = base();
        let id = create(&db, &[("p", 0)], by("a", None, at(b, 0)));
        let mut said = vec![(0, 0)];
        for (start, value) in patches {
            if read(&db.get_node(id).unwrap().properties, 0) != Some(value) {
                patch(&db, id, &[("p", value)], by("a", None, at(b, start)));
                said.push((start, value));
            }
        }
        let mistaken = said
            .iter()
            .filter(|(start, value)| {
                let now = db.get_node_at_time(id, at(b, *start), time::now()).unwrap();
                read(&now.properties, 0) != Some(*value)
            })
            .count();
        let a = record(&report(&db), "a");
        prop_assert_eq!((a.mistaken, a.scored()), (mistaken, said.len()));
    }
}
