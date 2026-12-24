//! Decision review: `db.review_decision` over the real write path, and a
//! proptest against an independent model of the valid-time map.
use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::PropertyMapBuilder;
use crate::core::id::{EdgeId, NodeId};
use PremiseVerdict::{Holds, Mistaken, Outdated, Overlooked, Unresolved, Withdrawn};

// ---- fixtures ----------------------------------------------------------

/// `step` seconds after `base`.
fn at(base: i64, step: i64) -> Timestamp {
    Timestamp::new(base + step * 1_000_000, 0).unwrap()
}

/// A base far enough back that every small step is in the past.
fn base() -> i64 {
    time::now().wallclock() - 1_000_000_000
}

fn body(value: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("v", value).build()
}

fn from(valid_from: Timestamp) -> WriteRequestOptions {
    WriteRequestOptions::new().with_valid_from(valid_from)
}

fn node_of(reference: LineageRef) -> NodeId {
    match reference.entity {
        EntityId::Node(id) => id,
        EntityId::Edge(_) => panic!("expected a node"),
    }
}

fn fact(db: &AletheiaDB, value: &str, valid_from: Timestamp) -> LineageRef {
    conclude_at(db, value, valid_from, &[])
}

fn revise(db: &AletheiaDB, r: LineageRef, value: &str, valid_from: Timestamp) -> LineageRef {
    let version = db
        .update_node_with_options_and_lineage(node_of(r), body(value), from(valid_from), &[])
        .unwrap();
    LineageRef::new(r.entity, version)
}

fn conclude(db: &AletheiaDB, value: &str, sources: &[LineageRef]) -> LineageRef {
    let (id, version) = db
        .create_node_with_options_and_lineage(
            "Claim",
            body(value),
            WriteRequestOptions::new(),
            sources,
        )
        .unwrap();
    LineageRef::new(id, version)
}

fn conclude_at(
    db: &AletheiaDB,
    value: &str,
    valid_from: Timestamp,
    sources: &[LineageRef],
) -> LineageRef {
    let (id, version) = db
        .create_node_with_options_and_lineage("Claim", body(value), from(valid_from), sources)
        .unwrap();
    LineageRef::new(id, version)
}

fn review(db: &AletheiaDB, conclusion: LineageRef) -> DecisionReview {
    db.review_decision(&DecisionReviewQuery::new(conclusion))
        .unwrap()
}

/// The single finding of a review that must have exactly one.
fn only(review: &DecisionReview) -> PremiseFinding {
    assert_eq!(review.findings.len(), 1, "{review:?}");
    assert_eq!(review.verdict, Some(review.findings[0].verdict));
    review.findings[0]
}

fn commit_of(db: &AletheiaDB, r: LineageRef) -> Timestamp {
    db.historical
        .read()
        .get_node_version(r.version)
        .unwrap()
        .commit_timestamp
}

// ---- verdicts ----------------------------------------------------------

#[test]
fn untouched_premise_holds() {
    let db = AletheiaDB::new().unwrap();
    let price = fact(&db, "40", at(base(), 0));
    let c = conclude(&db, "buy", &[price]);
    let r = review(&db, c);
    assert_eq!(r.verdict, Some(Holds));
    assert_eq!((r.findings.len(), r.citations_judged), (0, 1));
    assert!(!r.truncated);
}

#[test]
fn world_change_after_the_decision_is_outdated() {
    let db = AletheiaDB::new().unwrap();
    let price = fact(&db, "40", at(base(), 0));
    let c = conclude(&db, "buy", &[price]);
    let rise = LineageRef::new(
        price.entity,
        db.update_node_with_lineage(node_of(price), body("55"), &[])
            .unwrap(),
    );
    let f = only(&review(&db, c));
    assert_eq!(f.verdict, Outdated);
    assert_eq!((f.premise, f.cited_by, f.depth), (price, c, 1));
    assert_eq!(f.on_record, Some(rise));
    assert_eq!(f.on_record_since, Some(commit_of(&db, rise)));
}

#[test]
fn later_correction_is_mistaken() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    let c = conclude_at(&db, "buy", at(b, 5), &[price]);
    let fix = revise(&db, price, "55", at(b, 0));
    let f = only(&review(&db, c));
    assert_eq!((f.verdict, f.on_record), (Mistaken, Some(fix)));
    assert_eq!(f.about, Some(at(b, 5)));
}

#[test]
fn late_news_of_a_change_before_the_decision_is_mistaken() {
    // The world changed at 3, the decision is about 5, and nobody recorded the
    // change until after the decision.
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    let c = conclude_at(&db, "buy", at(b, 5), &[price]);
    revise(&db, price, "55", at(b, 3));
    assert_eq!(only(&review(&db, c)).verdict, Mistaken);
}

#[test]
fn change_recorded_before_a_backdated_decision_does_not_touch_it() {
    // Cites the version in force at 2, about 2, although a later one exists.
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    revise(&db, price, "55", at(b, 5));
    let c = conclude_at(&db, "buy", at(b, 2), &[price]);
    assert_eq!(only(&review(&db, c)).verdict, Outdated);
}

#[test]
fn citing_a_superseded_version_is_overlooked() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    let newer = revise(&db, price, "55", at(b, 5));
    let c = conclude(&db, "buy", &[price]);
    let f = only(&review(&db, c));
    assert_eq!((f.verdict, f.on_record), (Overlooked, Some(newer)));
    assert!(f.on_record_since.unwrap() < commit_of(&db, c));
}

#[test]
fn overlooked_names_what_was_on_record_then_not_now() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    let then = revise(&db, price, "55", at(b, 5));
    let c = conclude(&db, "buy", &[price]);
    revise(&db, price, "60", at(b, 5));
    assert_eq!(only(&review(&db, c)).on_record, Some(then));
}

#[test]
fn corrected_and_corrected_back_holds() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    let c = conclude(&db, "buy", &[price]);
    revise(&db, price, "55", at(b, 0));
    assert_eq!(review(&db, c).verdict, Some(Mistaken));
    revise(&db, price, "40", at(b, 0));
    assert_eq!(review(&db, c).verdict, Some(Holds));
}

#[test]
fn deleted_premise_is_withdrawn() {
    let db = AletheiaDB::new().unwrap();
    let price = fact(&db, "40", at(base(), 0));
    let c = conclude(&db, "buy", &[price]);
    db.write(|tx| tx.delete_node(node_of(price))).unwrap();
    let f = only(&review(&db, c));
    assert_eq!((f.verdict, f.on_record), (Withdrawn, None));
}

#[test]
fn retraction_is_outdated_or_mistaken_by_when_it_took_effect() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    let early = conclude_at(&db, "early", at(b, 2), &[price]);
    let late = conclude_at(&db, "late", at(b, 8), &[price]);
    db.retract_node(node_of(price), at(b, 5)).unwrap();
    assert_eq!(only(&review(&db, early)).verdict, Outdated);
    let f = only(&review(&db, late));
    assert_eq!((f.verdict, f.on_record), (Mistaken, None));
}

#[test]
fn citing_an_already_retracted_fact_is_overlooked() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    db.retract_node(node_of(price), at(b, 5)).unwrap();
    let c = conclude(&db, "buy", &[price]);
    let f = only(&review(&db, c));
    assert_eq!((f.verdict, f.on_record), (Overlooked, None));
}

#[test]
fn citing_a_deletion_holds() {
    // "It is gone" is the claim, and it is still gone.
    let db = AletheiaDB::new().unwrap();
    let price = fact(&db, "40", at(base(), 0));
    db.write(|tx| tx.delete_node(node_of(price))).unwrap();
    let tombstone = db.node_lineage_ref(node_of(price)).unwrap();
    assert_ne!(tombstone.version, price.version);
    let c = conclude(&db, "discontinued", &[tombstone]);
    assert_eq!(review(&db, c).verdict, Some(Holds));
}

#[test]
fn reaffirmed_value_holds() {
    let db = AletheiaDB::new().unwrap();
    let price = fact(&db, "40", at(base(), 0));
    let c = conclude(&db, "buy", &[price]);
    db.update_node_with_lineage(node_of(price), body("40"), &[])
        .unwrap();
    assert_eq!(review(&db, c).verdict, Some(Holds));
}

#[test]
fn scheduled_conclusion_is_judged_at_its_start() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now().wallclock();
    let plan = fact(&db, "tariff", at(now, 5_000));
    let c = conclude_at(&db, "budget", at(now, 6_000), &[plan]);
    assert_eq!(review(&db, c).verdict, Some(Holds));
    // The premise is about later than the conclusion's start: judged there.
    let early = conclude(&db, "heads-up", &[plan]);
    assert_eq!(review(&db, early).verdict, Some(Holds));
    revise(&db, plan, "no tariff", at(now, 5_000));
    assert_eq!(only(&review(&db, c)).verdict, Mistaken);
}

#[test]
fn edge_premise_and_edge_conclusion() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let a = node_of(fact(&db, "a", at(b, 0)));
    let z = node_of(fact(&db, "z", at(b, 0)));
    let edge = |valid_from, sources: &[LineageRef]| -> LineageRef {
        let (id, version): (EdgeId, VersionId) = db
            .create_edge_with_options_and_lineage(
                a,
                z,
                "OWNS",
                body("1"),
                from(valid_from),
                sources,
            )
            .unwrap();
        LineageRef::new(id, version)
    };
    let owns = edge(at(b, 1), &[]);
    let c = edge(at(b, 4), &[owns]);
    assert_eq!(review(&db, c).verdict, Some(Holds));
    let EntityId::Edge(id) = owns.entity else {
        panic!("edge")
    };
    let fix = db
        .update_edge_with_options_and_lineage(id, body("2"), from(at(b, 1)), &[])
        .unwrap();
    let f = only(&review(&db, c));
    assert_eq!(f.verdict, Mistaken);
    assert_eq!(f.on_record, Some(LineageRef::new(id, fix)));
}

// ---- walk --------------------------------------------------------------

#[test]
fn each_citation_is_judged_at_its_own_citers_time() {
    // The note about 3 was right to cite the price in force at 3; the price
    // changed at 5, before the conclusion about 8.
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    let note = conclude_at(&db, "note", at(b, 3), &[price]);
    revise(&db, price, "55", at(b, 5));
    let c = conclude_at(&db, "buy", at(b, 8), &[note, price]);
    let r = review(&db, c);
    assert_eq!(r.citations_judged, 3);
    assert_eq!(r.verdict, Some(Overlooked));
    let got: Vec<_> = r
        .findings
        .iter()
        .map(|f| (f.cited_by, f.depth, f.verdict))
        .collect();
    assert_eq!(got, [(c, 1, Overlooked), (note, 2, Outdated)]);
}

#[test]
fn mistake_upstream_surfaces_through_an_untouched_note() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    let note = conclude(&db, "note", &[price]);
    let c = conclude(&db, "buy", &[note]);
    revise(&db, price, "55", at(b, 0));
    let f = only(&review(&db, c));
    assert_eq!((f.verdict, f.depth, f.cited_by), (Mistaken, 2, note));
}

#[test]
fn own_earlier_version_is_walked_but_not_judged() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    let first = conclude(&db, "buy", &[price]);
    let version = db
        .update_node_with_lineage(node_of(first), body("buy more"), &[first])
        .unwrap();
    let second = LineageRef::new(first.entity, version);
    let r = review(&db, second);
    assert_eq!((r.verdict, r.citations_judged), (Some(Holds), 1));
    revise(&db, price, "55", at(b, 0));
    let f = only(&review(&db, second));
    assert_eq!((f.verdict, f.cited_by, f.depth), (Mistaken, first, 2));
}

#[test]
fn shared_ancestor_is_judged_once_per_citer() {
    let db = AletheiaDB::new().unwrap();
    let price = fact(&db, "40", at(base(), 0));
    let left = conclude(&db, "l", &[price]);
    let right = conclude(&db, "r", &[price]);
    let c = conclude(&db, "c", &[left, right]);
    let d = conclude(&db, "d", &[c, left]);
    // d->c, d->left, c->left, c->right, left->price, right->price.
    assert_eq!(review(&db, d).citations_judged, 6);
}

#[test]
fn no_lineage_gives_no_verdict() {
    let db = AletheiaDB::new().unwrap();
    let price = fact(&db, "40", at(base(), 0));
    let r = review(&db, price);
    assert_eq!((r.verdict, r.citations_judged), (None, 0));
}

// ---- bounds and errors -------------------------------------------------

#[test]
fn bounds_truncate_and_say_so() {
    let db = AletheiaDB::new().unwrap();
    let p = fact(&db, "p", at(base(), 0));
    let q = fact(&db, "q", at(base(), 0));
    let note = conclude(&db, "note", &[p]);
    let c = conclude(&db, "c", &[note, q]);
    let run = |query: DecisionReviewQuery| {
        let r = db.review_decision(&query).unwrap();
        (r.citations_judged, r.truncated)
    };
    let query = DecisionReviewQuery::new(c);
    assert_eq!(run(query), (3, false));
    assert_eq!(run(query.with_max_depth(1)), (2, true));
    assert_eq!(run(query.with_max_depth(2)), (3, false));
    assert_eq!(run(query.with_limit(2)), (2, true));
    assert_eq!(run(query.with_limit(1)), (1, true));
    assert_eq!(run(query.with_limit(3)), (3, false));
    assert_eq!(run(query.with_limit(MAX_REVIEW_LIMIT)), (3, false));
}

#[test]
fn bad_arguments_and_unknown_versions_are_errors() {
    let db = AletheiaDB::new().unwrap();
    let c = fact(&db, "c", at(base(), 0));
    let other = fact(&db, "o", at(base(), 0));
    let query = DecisionReviewQuery::new(c);
    for bad in [
        query.with_max_depth(0),
        query.with_limit(0),
        query.with_limit(MAX_REVIEW_LIMIT + 1),
    ] {
        assert!(matches!(
            db.review_decision(&bad),
            Err(Error::Query(QueryError::InvalidParameter { .. }))
        ));
    }
    let edge = LineageRef::new(EdgeId::new(1).unwrap(), c.version);
    for unknown in [
        LineageRef::new(c.entity, VersionId::new(999_999).unwrap()),
        LineageRef::new(other.entity, c.version),
        edge,
    ] {
        assert!(matches!(
            db.review_decision(&DecisionReviewQuery::new(unknown)),
            Err(Error::Storage(StorageError::VersionNotFound(v))) if v == unknown.version
        ));
    }
}

#[test]
fn version_gone_from_the_hot_tier_is_unresolved() {
    let db = AletheiaDB::new().unwrap();
    let b = base();
    let price = fact(&db, "40", at(b, 0));
    let c = conclude(&db, "buy", &[price]);
    let mid = revise(&db, price, "50", at(b, 0));
    revise(&db, price, "55", at(b, 0));
    // A gap between the head and the cited version: what was on record in
    // between cannot be read, so the review must not guess.
    db.historical
        .write()
        .__test_remove_node_version(mid.version);
    let f = only(&review(&db, c));
    assert_eq!((f.verdict, f.about, f.on_record), (Unresolved, None, None));

    db.historical
        .write()
        .__test_remove_node_version(price.version);
    assert_eq!(only(&review(&db, c)).verdict, Unresolved);
}

/// Two writes of one sealed value differ as ciphertext: compared as plaintext
/// while the subject is active, not guessed at once it is erased.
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
    let person = fact(&db, "draft", at(b, 0));
    let id = node_of(person).as_u64();
    db.designate_subject("s", vec![DesignationTarget::WholeNode(id)])
        .unwrap();
    let sealed = revise(&db, person, "40", at(b, 1));
    let c = conclude(&db, "buy", &[sealed]);
    revise(&db, person, "40", at(b, 1));
    assert_eq!(review(&db, c).verdict, Some(Holds));
    db.erase_subject("s").unwrap();
    let f = only(&review(&db, c));
    assert_eq!((f.verdict, f.about, f.on_record), (Unresolved, None, None));
}

#[test]
fn verdict_tokens_and_severity() {
    let all = [Holds, Unresolved, Outdated, Withdrawn, Mistaken, Overlooked];
    assert!(all.is_sorted());
    assert_eq!(
        all.map(PremiseVerdict::as_str),
        [
            "holds",
            "unresolved",
            "outdated",
            "withdrawn",
            "mistaken",
            "overlooked"
        ]
    );
}

#[test]
fn review_writes_nothing() {
    let db = AletheiaDB::new().unwrap();
    let price = fact(&db, "40", at(base(), 0));
    let c = conclude(&db, "buy", &[price]);
    let versions = || db.historical.read().hot_version_count();
    let before = versions();
    assert_eq!(review(&db, c), review(&db, c));
    assert_eq!(versions(), before);
}

// ---- proptest: an independent model ------------------------------------

/// One entity's belief over valid time: `start -> value`, up to `end`.
/// An update at `t` claims `[t, next start)`, which is one map insert.
#[derive(Debug, Clone, Default)]
struct Belief {
    starts: BTreeMap<i64, u8>,
    end: Option<i64>,
}

impl Belief {
    fn read(&self, t: i64) -> Option<u8> {
        if self.end.is_some_and(|end| t >= end) {
            return None;
        }
        self.starts.range(..=t).next_back().map(|(_, v)| *v)
    }
}

#[derive(Debug, Clone)]
enum Op {
    Update {
        at: i64,
        value: u8,
    },
    Retract {
        at: i64,
    },
    Delete,
    /// Conclude about `about` from the `pick`-th version written so far.
    Conclude {
        about: i64,
        pick: prop::sample::Index,
    },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (0..10i64, 0..3u8).prop_map(|(at, value)| Op::Update { at, value }),
        1 => (0..12i64).prop_map(|at| Op::Retract { at }),
        1 => Just(Op::Delete),
        6 => (0..12i64, any::<prop::sample::Index>())
            .prop_map(|(about, pick)| Op::Conclude { about, pick }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn verdict_matches_the_valid_time_model(ops in prop::collection::vec(op(), 1..14)) {
        let db = AletheiaDB::new().unwrap();
        let b = base();
        let first = fact(&db, "0", at(b, 2));
        let mut belief = Belief { starts: BTreeMap::from([(2, 0)]), end: None };
        // Every write that made a claim: its version, start and value.
        let mut claims = vec![(first, 2i64, 0u8)];
        let mut decisions = Vec::new();

        for op in ops {
            match op {
                Op::Update { at: t, value } => {
                    let written = db.update_node_with_options_and_lineage(
                        node_of(first), body(&value.to_string()), from(at(b, t)), &[],
                    );
                    // Refused before the entity's start or once it is gone.
                    if let Ok(version) = written {
                        belief.starts.insert(t, value);
                        claims.push((LineageRef::new(first.entity, version), t, value));
                    }
                }
                Op::Retract { at: t } => {
                    // Retracting what is already gone succeeds and writes nothing.
                    let done = db.retract_node(node_of(first), at(b, t));
                    if done.is_ok_and(|r| !r.already_retracted) {
                        belief.end = Some(t);
                    }
                }
                Op::Delete => {
                    if db.write(|tx| tx.delete_node(node_of(first))).is_ok() {
                        belief = Belief::default();
                    }
                }
                Op::Conclude { about, pick } => {
                    let (premise, start, value) = *pick.get(&claims);
                    let c = conclude_at(&db, "c", at(b, about), &[premise]);
                    decisions.push((c, about.max(start), start, value, belief.clone()));
                }
            }
        }

        for (c, about, start, value, then) in decisions {
            let claim = Some(value);
            let expected = if belief.read(about) == claim {
                if belief.read(i64::MAX) == claim { Holds } else { Outdated }
            } else if then.read(about) != claim {
                Overlooked
            } else if belief.read(about).is_none() && belief.read(start).is_none() {
                Withdrawn
            } else {
                Mistaken
            };
            prop_assert_eq!(review(&db, c).verdict, Some(expected));
        }
    }
}
