use std::path::Path;
use std::time::Duration;

use proptest::prelude::*;

use super::*;
use crate::PropertyMapBuilder;
use crate::config::{AletheiaDBConfig, WalConfigBuilder};
use crate::core::error_code::ErrorCode;
use crate::core::id::{NodeId, VersionId};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMap;
use crate::core::temporal::time;
use crate::provenance_chain::{ChainConfig, ChainFsyncMode};
use crate::storage::index_persistence::PersistenceConfig;
use crate::storage::wal::DurabilityMode;

// ---------------------------------------------------------------- fixtures

fn chained_db(dir: &Path) -> AletheiaDB {
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.join("wal"))
                .durability_mode(DurabilityMode::Synchronous)
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: dir.join("indexes"),
            load_on_startup: true,
            ..Default::default()
        })
        .chain(ChainConfig {
            enabled: true,
            fsync: ChainFsyncMode::PerTransaction,
            dir: None,
        })
        .build();
    AletheiaDB::with_unified_config(config).unwrap()
}

fn props(name: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("name", name).build()
}

/// Create a node derived from `sources` and return its version reference.
fn fact(db: &AletheiaDB, name: &str, sources: &[LineageRef]) -> LineageRef {
    let id = db
        .create_node_with_lineage("Fact", props(name), sources)
        .unwrap();
    db.node_lineage_ref(id).unwrap()
}

fn node(reference: LineageRef) -> NodeId {
    match reference.entity {
        EntityId::Node(id) => id,
        EntityId::Edge(_) => panic!("fixture reference is a node"),
    }
}

/// Block until the background sealer has sealed every version in `refs`.
fn wait_sealed(db: &AletheiaDB, refs: &[LineageRef]) {
    for _ in 0..500 {
        let all = refs.iter().all(|r| {
            let (kind, id) = chain_key(r.entity);
            db.chain_sealed_seq(kind, id, r.version.as_u64())
                .unwrap()
                .is_some()
        });
        if all {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("versions {refs:?} were never sealed");
}

/// Rewrite a stored node version's label in place, the same way the
/// provenance chain's own tamper tests do (`src/db/chain/tamper_tests.rs`).
fn tamper_node_version(db: &AletheiaDB, reference: LineageRef) {
    let mut hist = db.historical.write();
    let mut version = hist.get_node_version(reference.version).unwrap().clone();
    version.label = GLOBAL_INTERNER.intern("Forged").unwrap();
    hist.insert_restored_node_version(version).unwrap();
}

fn attest(db: &AletheiaDB, root: LineageRef) -> PremiseAttestation {
    db.attest_premises(&PremiseAttestationQuery::new(root))
        .unwrap()
}

fn premise_for(report: &PremiseAttestation, reference: LineageRef) -> &AttestedFact {
    report
        .premises
        .iter()
        .find(|p| p.reference == reference)
        .unwrap_or_else(|| panic!("no premise {reference:?} in {report:#?}"))
}

/// a <- b <- c: `c` is derived from `b`, which is derived from `a`.
fn two_hop(db: &AletheiaDB) -> (LineageRef, LineageRef, LineageRef) {
    let a = fact(db, "a", &[]);
    let b = fact(db, "b", &[a]);
    let c = fact(db, "c", &[b]);
    wait_sealed(db, &[a, b, c]);
    (a, b, c)
}

// ---------------------------------------------------------------- errors

#[test]
fn refuses_when_the_chain_is_disabled() {
    let db = AletheiaDB::new().unwrap();
    let root = fact(&db, "a", &[]);
    let err = db
        .attest_premises(&PremiseAttestationQuery::new(root))
        .unwrap_err();
    assert!(matches!(err, Error::FailedPrecondition(_)), "{err:?}");
}

#[test]
fn unknown_root_version_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let a = fact(&db, "a", &[]);
    let missing = LineageRef::new(node(a), VersionId::new(9_999_999).unwrap());
    let err = db
        .attest_premises(&PremiseAttestationQuery::new(missing))
        .unwrap_err();
    assert_eq!(err.classify().0, ErrorCode::NotFound, "{err:?}");
}

#[test]
fn root_version_of_another_entity_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let a = fact(&db, "a", &[]);
    let b = fact(&db, "b", &[]);
    // b's id with a's version: the version exists but is not b's.
    let mismatched = LineageRef::new(node(b), a.version);
    let err = db
        .attest_premises(&PremiseAttestationQuery::new(mismatched))
        .unwrap_err();
    assert_eq!(err.classify().0, ErrorCode::NotFound, "{err:?}");
}

// ---------------------------------------------------------------- happy paths

#[test]
fn a_fact_with_no_lineage_attests_itself() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let a = fact(&db, "a", &[]);
    wait_sealed(&db, &[a]);

    let report = attest(&db, a);
    assert_eq!(report.verdict, AttestationVerdict::Intact);
    assert!(report.premises.is_empty());
    assert!(!report.lineage_truncated);
    assert_eq!(report.conclusion.reference, a);
    assert_eq!(report.conclusion.depth, 0);
    assert_eq!(report.conclusion.status, FactStatus::Current);
    assert!(report.conclusion.is_vouched(), "{report:#?}");
}

#[test]
fn an_untouched_two_hop_closure_is_intact() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let (a, b, c) = two_hop(&db);

    let report = attest(&db, c);
    assert_eq!(report.verdict, AttestationVerdict::Intact, "{report:#?}");
    assert_eq!(report.premises.len(), 2);
    assert_eq!(premise_for(&report, b).depth, 1);
    assert_eq!(premise_for(&report, a).depth, 2);
    assert!(report.facts().all(AttestedFact::is_vouched));
    assert_eq!(report.tampered().count(), 0);
    assert_eq!(report.unvouched().count(), 0);
}

#[test]
fn every_sealed_seq_is_at_most_the_reported_head() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let (_, _, c) = two_hop(&db);

    let report = attest(&db, c);
    for f in report.facts() {
        let SealStatus::Sealed { seq } = f.seal else {
            panic!("unsealed fact in {report:#?}");
        };
        assert!(seq >= 1 && seq <= report.chain_head.seq, "{seq} vs head");
    }
    // The head is a usable anchor: the chain still extends it.
    assert!(db.verify_chain_against(&report.chain_head).unwrap().passed);
}

#[test]
fn an_edge_premise_is_attested_as_an_edge() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let a = fact(&db, "a", &[]);
    let b = fact(&db, "b", &[]);
    let edge = db
        .create_edge(node(a), node(b), "SUPPORTS", PropertyMap::new())
        .unwrap();
    let edge_ref = db.edge_lineage_ref(edge).unwrap();
    let c = fact(&db, "c", &[edge_ref]);
    wait_sealed(&db, &[a, b, edge_ref, c]);

    let report = attest(&db, c);
    assert_eq!(report.verdict, AttestationVerdict::Intact, "{report:#?}");
    let premise = premise_for(&report, edge_ref);
    assert!(matches!(premise.reference.entity, EntityId::Edge(_)));
    assert!(premise.is_vouched());
}

#[test]
fn a_superseded_premise_is_still_vouched_for_at_its_pinned_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let a = fact(&db, "a", &[]);
    let b = fact(&db, "b", &[a]);
    db.update_node_with_lineage(node(a), props("a2"), &[])
        .unwrap();
    let a2 = db.node_lineage_ref(node(a)).unwrap();
    wait_sealed(&db, &[a, b, a2]);

    let report = attest(&db, b);
    let premise = premise_for(&report, a);
    assert_eq!(premise.status, FactStatus::Superseded);
    assert!(premise.is_vouched(), "{report:#?}");
    assert_eq!(report.verdict, AttestationVerdict::Intact);
}

#[test]
fn a_superseded_root_reports_superseded() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let a = fact(&db, "a", &[]);
    db.update_node_with_lineage(node(a), props("a2"), &[])
        .unwrap();
    let a2 = db.node_lineage_ref(node(a)).unwrap();
    wait_sealed(&db, &[a, a2]);

    let report = attest(&db, a);
    assert_eq!(report.conclusion.status, FactStatus::Superseded);
    assert_eq!(report.verdict, AttestationVerdict::Intact);
}

#[test]
fn a_retracted_premise_is_absent_but_its_history_is_still_vouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let a = fact(&db, "a", &[]);
    let b = fact(&db, "b", &[a]);
    db.retract_node(node(a), time::now()).unwrap();
    wait_sealed(&db, &[a, b]);
    // Let the retraction's own transaction seal too, so the entity check
    // covers it.
    let head = db.export_chain_head().unwrap().seq;
    for _ in 0..300 {
        if db.export_chain_head().unwrap().seq > head {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let report = attest(&db, b);
    let premise = premise_for(&report, a);
    assert_eq!(premise.status, FactStatus::Absent);
    assert!(premise.is_vouched(), "{report:#?}");
}

#[test]
fn two_versions_of_one_entity_share_one_check() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let a = fact(&db, "a", &[]);
    db.update_node_with_lineage(node(a), props("a2"), &[])
        .unwrap();
    let a2 = db.node_lineage_ref(node(a)).unwrap();
    let c = fact(&db, "c", &[a, a2]);
    wait_sealed(&db, &[a, a2, c]);

    let report = attest(&db, c);
    let first = premise_for(&report, a);
    let second = premise_for(&report, a2);
    assert_eq!(first.integrity, second.integrity);
    assert_ne!(first.seal, second.seal, "each version has its own seal");
}

// ---------------------------------------------------------------- tamper

#[test]
fn a_forged_premise_two_hops_up_makes_the_verdict_tampered() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let (a, b, c) = two_hop(&db);
    tamper_node_version(&db, a);

    let report = attest(&db, c);
    assert_eq!(report.verdict, AttestationVerdict::Tampered);
    let tampered: Vec<_> = report.tampered().map(|f| f.reference).collect();
    assert_eq!(tampered, vec![a], "only the forged premise is named");
    let IntegrityCheck::Broken {
        earliest_broken_seq,
        ..
    } = &premise_for(&report, a).integrity
    else {
        panic!("forged premise not broken: {report:#?}");
    };
    assert!(earliest_broken_seq.is_some(), "the break is localized");
    assert!(premise_for(&report, b).is_vouched());
    assert!(report.conclusion.is_vouched());
}

#[test]
fn a_forged_conclusion_makes_the_verdict_tampered() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let (_, _, c) = two_hop(&db);
    tamper_node_version(&db, c);

    let report = attest(&db, c);
    assert_eq!(report.verdict, AttestationVerdict::Tampered);
    assert!(matches!(
        report.conclusion.integrity,
        IntegrityCheck::Broken { .. }
    ));
}

#[test]
fn a_forgery_outside_the_closure_does_not_taint_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let (_, _, c) = two_hop(&db);
    let bystander = fact(&db, "unrelated", &[]);
    wait_sealed(&db, &[bystander]);
    tamper_node_version(&db, bystander);

    assert_eq!(attest(&db, c).verdict, AttestationVerdict::Intact);
    assert!(
        !db.verify_chain().unwrap().passed,
        "the whole chain is broken"
    );
}

// ---------------------------------------------------------------- bounds

#[test]
fn a_truncated_closure_is_incomplete_not_intact() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let (_, b, c) = two_hop(&db);

    let report = db
        .attest_premises(&PremiseAttestationQuery::new(c).with_max_depth(1))
        .unwrap();
    assert!(report.lineage_truncated);
    assert_eq!(report.verdict, AttestationVerdict::Incomplete);
    assert_eq!(
        report
            .premises
            .iter()
            .map(|p| p.reference)
            .collect::<Vec<_>>(),
        vec![b]
    );
    // Nothing is unvouched: incompleteness comes from the bound alone.
    assert_eq!(report.unvouched().count(), 0);
}

#[test]
fn an_entry_limit_also_truncates() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let (_, _, c) = two_hop(&db);

    let report = db
        .attest_premises(&PremiseAttestationQuery::new(c).with_limit(1))
        .unwrap();
    assert!(report.lineage_truncated);
    assert_eq!(report.premises.len(), 1);
    assert_eq!(report.verdict, AttestationVerdict::Incomplete);
}

#[test]
fn as_of_excludes_lineage_recorded_later() {
    let dir = tempfile::tempdir().unwrap();
    let db = chained_db(dir.path());
    let a = fact(&db, "a", &[]);
    let b = fact(&db, "b", &[]);
    let before = time::now();
    // b gains a premise only after `before`.
    db.update_node_with_lineage(node(b), props("b2"), &[a])
        .unwrap();
    let b2 = db.node_lineage_ref(node(b)).unwrap();
    wait_sealed(&db, &[a, b, b2]);

    let now = attest(&db, b2);
    assert_eq!(now.premises.len(), 1);
    let then = db
        .attest_premises(&PremiseAttestationQuery::new(b2).with_as_of(before))
        .unwrap();
    assert!(then.premises.is_empty(), "{then:#?}");
}

// ---------------------------------------------------------------- pure core

fn fact_with(seal: SealStatus, integrity: IntegrityCheck) -> AttestedFact {
    AttestedFact {
        reference: LineageRef::new(NodeId::new(1).unwrap(), VersionId::new(1).unwrap()),
        depth: 0,
        status: FactStatus::Current,
        seal,
        integrity,
    }
}

fn verified() -> IntegrityCheck {
    IntegrityCheck::Verified {
        transactions_checked: 1,
    }
}

fn broken() -> IntegrityCheck {
    IntegrityCheck::Broken {
        earliest_broken_seq: Some(1),
        reason: "forged".into(),
    }
}

#[test]
fn seal_status_classifies_by_leaf_then_genesis() {
    assert_eq!(seal_status(Some(7), 0, 100), SealStatus::Sealed { seq: 7 });
    assert_eq!(seal_status(None, 99, 100), SealStatus::PredatesChain);
    assert_eq!(seal_status(None, 100, 100), SealStatus::Pending);
    assert_eq!(seal_status(None, 101, 100), SealStatus::Pending);
}

#[test]
fn verdict_of_an_empty_set_follows_truncation() {
    assert_eq!(verdict_of([], false), AttestationVerdict::Intact);
    assert_eq!(verdict_of([], true), AttestationVerdict::Incomplete);
}

#[test]
fn pending_and_predating_facts_are_incomplete() {
    for seal in [SealStatus::Pending, SealStatus::PredatesChain] {
        let f = fact_with(seal, verified());
        assert_eq!(verdict_of([&f], false), AttestationVerdict::Incomplete);
        assert!(!f.is_vouched());
    }
    let not_in_chain = fact_with(SealStatus::PredatesChain, IntegrityCheck::NotInChain);
    assert_eq!(
        verdict_of([&not_in_chain], false),
        AttestationVerdict::Incomplete
    );
}

#[test]
fn string_forms_are_stable() {
    assert_eq!(SealStatus::Sealed { seq: 1 }.as_str(), "sealed");
    assert_eq!(SealStatus::Pending.as_str(), "pending");
    assert_eq!(SealStatus::PredatesChain.as_str(), "predates_chain");
    assert_eq!(AttestationVerdict::Intact.as_str(), "intact");
    assert_eq!(AttestationVerdict::Incomplete.as_str(), "incomplete");
    assert_eq!(AttestationVerdict::Tampered.as_str(), "tampered");
}

fn arb_seal() -> impl Strategy<Value = SealStatus> {
    prop_oneof![
        (1u64..100).prop_map(|seq| SealStatus::Sealed { seq }),
        Just(SealStatus::Pending),
        Just(SealStatus::PredatesChain),
    ]
}

fn arb_integrity() -> impl Strategy<Value = IntegrityCheck> {
    prop_oneof![
        (1u64..10).prop_map(|n| IntegrityCheck::Verified {
            transactions_checked: n
        }),
        Just(IntegrityCheck::NotInChain),
        Just(broken()),
    ]
}

fn arb_fact() -> impl Strategy<Value = AttestedFact> {
    (arb_seal(), arb_integrity()).prop_map(|(seal, integrity)| fact_with(seal, integrity))
}

proptest! {
    /// `verdict_of` agrees with its definition, and does not depend on order.
    #[test]
    fn verdict_matches_its_definition(
        facts in prop::collection::vec(arb_fact(), 0..12),
        truncated in any::<bool>(),
    ) {
        let any_broken = facts
            .iter()
            .any(|f| matches!(f.integrity, IntegrityCheck::Broken { .. }));
        let all_vouched = facts.iter().all(AttestedFact::is_vouched);
        let expected = if any_broken {
            AttestationVerdict::Tampered
        } else if all_vouched && !truncated {
            AttestationVerdict::Intact
        } else {
            AttestationVerdict::Incomplete
        };
        prop_assert_eq!(verdict_of(&facts, truncated), expected);
        let reversed: Vec<_> = facts.iter().rev().cloned().collect();
        prop_assert_eq!(verdict_of(&reversed, truncated), expected);
    }

    /// Adding a broken fact always yields `Tampered`; adding a vouched fact
    /// never changes the verdict.
    #[test]
    fn verdict_is_monotone(
        facts in prop::collection::vec(arb_fact(), 0..12),
        truncated in any::<bool>(),
        at in any::<prop::sample::Index>(),
    ) {
        let base = verdict_of(&facts, truncated);
        let position = at.index(facts.len() + 1);

        let mut with_broken = facts.clone();
        with_broken.insert(position, fact_with(SealStatus::Sealed { seq: 1 }, broken()));
        prop_assert_eq!(verdict_of(&with_broken, truncated), AttestationVerdict::Tampered);

        let mut with_vouched = facts;
        with_vouched.insert(position, fact_with(SealStatus::Sealed { seq: 1 }, verified()));
        prop_assert_eq!(verdict_of(&with_vouched, truncated), base);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]

    /// End to end over a random lineage DAG: with nothing forged the root's
    /// closure is intact and covers every reachable ancestor; forging one
    /// fact taints exactly the roots that reach it, and names only it.
    #[test]
    fn forging_one_fact_taints_exactly_the_closures_that_reach_it(
        parents in prop::collection::vec(prop::collection::vec(any::<prop::sample::Index>(), 0..3), 2..7),
        forged in any::<prop::sample::Index>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db = chained_db(dir.path());
        let mut refs: Vec<LineageRef> = Vec::new();
        let mut ancestors: Vec<std::collections::BTreeSet<usize>> = Vec::new();
        for (i, picks) in parents.iter().enumerate() {
            let mut direct: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
            if i > 0 {
                for pick in picks {
                    direct.insert(pick.index(i));
                }
            }
            let sources: Vec<LineageRef> = direct.iter().map(|&p| refs[p]).collect();
            let mut closure = direct.clone();
            for &p in &direct {
                closure.extend(ancestors[p].iter().copied());
            }
            refs.push(fact(&db, &format!("f{i}"), &sources));
            ancestors.push(closure);
        }
        wait_sealed(&db, &refs);

        for (i, root) in refs.iter().enumerate() {
            let report = attest(&db, *root);
            prop_assert_eq!(report.verdict, AttestationVerdict::Intact);
            prop_assert_eq!(report.premises.len(), ancestors[i].len());
        }

        let victim = forged.index(refs.len());
        tamper_node_version(&db, refs[victim]);
        for (i, root) in refs.iter().enumerate() {
            let report = attest(&db, *root);
            let reaches = i == victim || ancestors[i].contains(&victim);
            let expected = if reaches {
                AttestationVerdict::Tampered
            } else {
                AttestationVerdict::Intact
            };
            prop_assert_eq!(report.verdict, expected);
            let named: Vec<_> = report.tampered().map(|f| f.reference).collect();
            let expected_named = if reaches { vec![refs[victim]] } else { vec![] };
            prop_assert_eq!(named, expected_named);
        }
    }
}
