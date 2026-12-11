use super::*;

use std::collections::{BTreeMap, HashSet};

use proptest::prelude::*;

use crate::PropertyMapBuilder;
use crate::api::transaction::WriteOps;
use crate::core::error::{Error, QueryError};
use crate::core::id::{EdgeId, NodeId};
use crate::core::property::PropertyMap;
use crate::core::temporal::time;

// ---- fixtures -------------------------------------------------------------

fn props(body: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("body", body).build()
}

fn node(reference: LineageRef) -> NodeId {
    match reference.entity {
        EntityId::Node(id) => id,
        EntityId::Edge(_) => panic!("expected a node reference"),
    }
}

/// A plain fact, returned as a ref to its current version.
fn fact(db: &AletheiaDB, body: &str) -> LineageRef {
    let id = db.create_node("Fact", props(body)).expect("create fact");
    db.node_lineage_ref(id).expect("fact ref")
}

/// A conclusion derived from `sources`, returned as a ref to its version.
fn conclude(db: &AletheiaDB, body: &str, sources: &[LineageRef]) -> LineageRef {
    let id = db
        .create_node_with_lineage("Conclusion", props(body), sources)
        .expect("create conclusion");
    db.node_lineage_ref(id).expect("conclusion ref")
}

/// Write a new version of the node behind `reference`, with no lineage.
fn revise(db: &AletheiaDB, reference: LineageRef, body: &str) -> LineageRef {
    let version = db
        .update_node_with_lineage(node(reference), props(body), &[])
        .expect("revise");
    LineageRef::new(node(reference), version)
}

fn audit(db: &AletheiaDB) -> StalePremiseReport {
    db.stale_premises(&StalePremiseQuery::new())
        .expect("stale premises")
}

fn versions(report: &StalePremiseReport) -> Vec<VersionId> {
    report
        .conclusions
        .iter()
        .map(|c| c.conclusion.version)
        .collect()
}

fn vid(n: u64) -> VersionId {
    VersionId::new(n).expect("version id")
}

fn nref(entity: u64, version: u64) -> LineageRef {
    LineageRef::new(NodeId::new(entity).expect("node id"), vid(version))
}

fn ts(micros: i64) -> Timestamp {
    Timestamp::new_unchecked(micros, 0)
}

// ---- database: happy paths --------------------------------------------------

#[test]
fn empty_database_reports_nothing() {
    let db = AletheiaDB::new().expect("db");
    let report = audit(&db);
    assert!(report.conclusions.is_empty());
    assert_eq!(report.conclusions_checked, 0);
    assert_eq!(report.next_cursor, None);
}

#[test]
fn conclusion_over_current_facts_is_fresh() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let b = fact(&db, "b");
    conclude(&db, "a+b", &[a, b]);

    let report = audit(&db);
    assert!(report.conclusions.is_empty(), "{report:?}");
    assert_eq!(report.conclusions_checked, 1);
}

#[test]
fn revised_premise_makes_conclusion_stale() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a v1");
    let b = fact(&db, "b");
    let summary = conclude(&db, "a+b", &[a, b]);
    let a2 = revise(&db, a, "a v2");

    let report = audit(&db);
    assert_eq!(report.conclusions.len(), 1, "{report:?}");
    let stale = &report.conclusions[0];
    assert_eq!(stale.conclusion, summary);
    assert_eq!(stale.fresh_premises, 1);
    assert_eq!(stale.stale.len(), 1);
    assert_eq!(stale.stale[0].source, a);
    let PremiseProblem::Revised {
        superseded_by,
        since,
    } = stale.stale[0].problem
    else {
        panic!("expected revised, got {:?}", stale.stale[0].problem);
    };
    assert_eq!(superseded_by, Some(a2.version));
    let committed = db
        .historical
        .read()
        .get_node_version(a2.version)
        .map(|v| v.commit_timestamp);
    assert_eq!(since, committed);
    assert!(since.is_some_and(|s| s >= stale.recorded_at));
}

#[test]
fn revised_names_the_first_revision_not_the_latest() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a v1");
    conclude(&db, "from a", &[a]);
    let a2 = revise(&db, a, "a v2");
    let a3 = revise(&db, a, "a v3");
    assert_ne!(a2.version, a3.version);

    let report = audit(&db);
    assert!(matches!(
        report.conclusions[0].stale[0].problem,
        PremiseProblem::Revised { superseded_by: Some(v), .. } if v == a2.version
    ));
}

#[test]
fn rederiving_from_the_new_version_clears_staleness() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a v1");
    let summary = conclude(&db, "from a v1", &[a]);
    let a2 = revise(&db, a, "a v2");
    assert_eq!(audit(&db).conclusions.len(), 1);

    db.update_node_with_lineage(node(summary), props("from a v2"), &[a2])
        .expect("re-derive");

    let report = audit(&db);
    assert!(report.conclusions.is_empty(), "{report:?}");
    // The old summary version is history now; only the new one is in force.
    assert_eq!(report.conclusions_checked, 1);
}

#[test]
fn deleted_premise_is_retracted() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let summary = conclude(&db, "from a", &[a]);
    db.write(|tx| tx.delete_node(node(a))).expect("delete");

    let report = audit(&db);
    assert_eq!(report.conclusions.len(), 1, "{report:?}");
    assert_eq!(report.conclusions[0].conclusion, summary);
    assert!(matches!(
        report.conclusions[0].stale[0].problem,
        PremiseProblem::Retracted { .. }
    ));
    assert_eq!(report.conclusions[0].stale[0].problem.as_str(), "retracted");
}

#[test]
fn retracted_premise_is_retracted() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let summary = conclude(&db, "from a", &[a]);
    db.retract_node(node(a), time::now()).expect("retract");

    let report = audit(&db);
    let stale = report
        .conclusions
        .iter()
        .find(|c| c.conclusion == summary)
        .expect("summary is stale");
    assert!(
        matches!(stale.stale[0].problem, PremiseProblem::Retracted { .. }),
        "{stale:?}"
    );
}

#[test]
fn staleness_is_inherited_through_live_conclusions() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a v1");
    let b = fact(&db, "b");
    let mid = conclude(&db, "from a", &[a]);
    let top = conclude(&db, "from mid and b", &[mid, b]);
    revise(&db, a, "a v2");

    let report = audit(&db);
    assert_eq!(versions(&report), vec![mid.version, top.version]);
    let top_entry = &report.conclusions[1];
    assert_eq!(top_entry.stale.len(), 1);
    assert_eq!(top_entry.stale[0].source, mid);
    assert_eq!(top_entry.stale[0].problem, PremiseProblem::Inherited);
    assert_eq!(top_entry.stale[0].problem.as_str(), "inherited");
    assert_eq!(top_entry.fresh_premises, 1);
    assert_eq!(report.conclusions_checked, 2);
}

#[test]
fn superseded_intermediate_is_revised_not_inherited() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let mid = conclude(&db, "mid v1", &[a]);
    let top = conclude(&db, "from mid", &[mid]);
    // mid is rewritten without lineage: no longer a conclusion, and top's
    // pinned mid@v1 is superseded.
    revise(&db, mid, "mid v2");

    let report = audit(&db);
    assert_eq!(versions(&report), vec![top.version]);
    assert_eq!(report.conclusions[0].stale[0].problem.as_str(), "revised");
    assert_eq!(report.conclusions_checked, 1);
}

#[test]
fn superseded_conclusion_is_not_reported() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let summary = conclude(&db, "from a", &[a]);
    revise(&db, a, "a v2");
    // The conclusion itself is rewritten by hand, without lineage.
    revise(&db, summary, "edited");

    let report = audit(&db);
    assert!(report.conclusions.is_empty(), "{report:?}");
    assert_eq!(report.conclusions_checked, 0);
}

#[test]
fn edge_premise_and_edge_conclusion() {
    let db = AletheiaDB::new().expect("db");
    let x = db.create_node("P", props("x")).expect("x");
    let y = db.create_node("P", props("y")).expect("y");
    let edge: EdgeId = db
        .create_edge(x, y, "KNOWS", props("since 2020"))
        .expect("edge");
    let edge_ref = db.edge_lineage_ref(edge).expect("edge ref");
    let claim = conclude(&db, "x knows y", &[edge_ref]);
    let derived_edge = db
        .create_edge_with_lineage(y, x, "KNOWN_BY", props("derived"), &[edge_ref])
        .expect("derived edge");
    let derived_ref = db.edge_lineage_ref(derived_edge).expect("derived ref");

    db.update_edge_with_lineage(edge, props("since 2021"), &[])
        .expect("revise edge");

    let report = audit(&db);
    assert_eq!(versions(&report), vec![claim.version, derived_ref.version]);
    for conclusion in &report.conclusions {
        assert_eq!(conclusion.stale[0].source, edge_ref);
        assert_eq!(conclusion.stale[0].problem.as_str(), "revised");
    }

    db.write(|tx| tx.delete_edge(edge)).expect("delete edge");
    let report = audit(&db);
    // The derived edge is still live; both conclusions now cite a deleted edge.
    assert_eq!(report.conclusions.len(), 2);
    for conclusion in &report.conclusions {
        assert_eq!(conclusion.stale[0].problem.as_str(), "retracted");
    }
}

#[test]
fn backdated_update_premise_stays_comparable() {
    // A valid-time update writes structural carry-forward versions; the pinned
    // head before it is still superseded by the update's ordinary version, and
    // a conclusion pinned to the new head is fresh.
    let db = AletheiaDB::new().expect("db");
    let now = time::now().wallclock();
    let hour = 3_600_000_000_i64;
    let t1 = Timestamp::new_unchecked(now - 3 * hour, 0);
    let t2 = Timestamp::new_unchecked(now - hour, 0);
    let id = db
        .create_node_with_valid_time("Fact", props("Paris"), Some(t1))
        .expect("create");
    let before = db.node_lineage_ref(id).expect("ref");
    let old = conclude(&db, "lives in Paris", &[before]);
    db.update_node_with_valid_time(id, props("London"), Some(t2))
        .expect("backdated update");
    let after = db.node_lineage_ref(id).expect("ref");
    conclude(&db, "lives in London", &[after]);

    let report = audit(&db);
    assert_eq!(versions(&report), vec![old.version], "{report:?}");
    let PremiseProblem::Revised { superseded_by, .. } = report.conclusions[0].stale[0].problem
    else {
        panic!("expected revised");
    };
    assert!(superseded_by.is_some_and(|v| !v.is_structural()));
    assert_eq!(report.conclusions_checked, 2);
}

// ---- database: paging and errors -------------------------------------------

#[test]
fn pages_resume_from_the_cursor() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let expected: Vec<VersionId> = (0..5)
        .map(|i| conclude(&db, &format!("c{i}"), &[a]).version)
        .collect();
    revise(&db, a, "a v2");

    let first = db
        .stale_premises(&StalePremiseQuery::new().with_limit(2))
        .expect("page 1");
    assert_eq!(versions(&first), expected[..2]);
    let cursor = first.next_cursor.expect("more pages");
    assert_eq!(cursor, expected[1]);

    let second = db
        .stale_premises(&StalePremiseQuery::new().with_limit(2).after(cursor))
        .expect("page 2");
    assert_eq!(versions(&second), expected[2..4]);

    let third = db
        .stale_premises(
            &StalePremiseQuery::new()
                .with_limit(2)
                .after(second.next_cursor.expect("page 3")),
        )
        .expect("page 3");
    assert_eq!(versions(&third), expected[4..]);
    assert_eq!(third.next_cursor, None);
    assert_eq!(third.conclusions_checked, 5);

    let exact = db
        .stale_premises(&StalePremiseQuery::new().with_limit(5))
        .expect("exact page");
    assert_eq!(exact.next_cursor, None, "a full last page has no cursor");
}

#[test]
fn limit_out_of_range_is_invalid_argument() {
    let db = AletheiaDB::new().expect("db");
    for limit in [0, MAX_STALE_PREMISE_LIMIT + 1] {
        let err = db
            .stale_premises(&StalePremiseQuery::new().with_limit(limit))
            .expect_err("bad limit");
        assert!(
            matches!(
                &err,
                Error::Query(QueryError::InvalidParameter { parameter, .. }) if parameter == "limit"
            ),
            "{err:?}"
        );
    }
    assert!(
        db.stale_premises(&StalePremiseQuery::new().with_limit(MAX_STALE_PREMISE_LIMIT))
            .is_ok()
    );
}

#[test]
fn query_defaults() {
    let query = StalePremiseQuery::default();
    assert_eq!(query.limit, DEFAULT_STALE_PREMISE_LIMIT);
    assert_eq!(query.after, None);
    assert_eq!(
        PremiseProblem::Revised {
            superseded_by: None,
            since: None
        }
        .as_str(),
        "revised"
    );
}

// ---- chain walk -----------------------------------------------------------

#[test]
fn successor_of_walks_back_to_the_pinned_version() {
    // Chain 1 <- 2 <- S(3) <- 4, head 4. Structural ids are skipped.
    let structural = VersionId::structural(3).expect("structural");
    let chain: BTreeMap<VersionId, (Option<VersionId>, Timestamp)> = [
        (vid(1), (None, ts(10))),
        (vid(2), (Some(vid(1)), ts(20))),
        (structural, (Some(vid(2)), ts(30))),
        (vid(4), (Some(structural), ts(40))),
    ]
    .into_iter()
    .collect();
    let step = |v: VersionId| chain.get(&v).copied();

    assert_eq!(successor_of(Some(vid(4)), vid(4), step), Successor::None);
    assert_eq!(
        successor_of(Some(vid(4)), vid(2), step),
        Successor::Changed(Some(vid(4)), Some(ts(40)))
    );
    assert_eq!(
        successor_of(Some(vid(4)), vid(1), step),
        Successor::Changed(Some(vid(2)), Some(ts(20)))
    );
    // Only structural versions after the pin: not a change.
    assert_eq!(
        successor_of(Some(structural), vid(2), step),
        Successor::None
    );
    // Pinned version not on the chain, or an unknown link: changed, unknown.
    assert_eq!(
        successor_of(Some(vid(4)), vid(99), step),
        Successor::Changed(None, None)
    );
    assert_eq!(
        successor_of(Some(vid(77)), vid(1), step),
        Successor::Changed(None, None)
    );
    assert_eq!(
        successor_of(None, vid(1), step),
        Successor::Changed(None, None)
    );
}

// ---- pure core --------------------------------------------------------------

fn record(derived: LineageRef, sources: Vec<LineageRef>) -> LineageRecord {
    LineageRecord {
        derived,
        sources,
        recorded_at: ts(1),
    }
}

#[test]
fn core_calls_freshness_once_per_version() {
    let a = nref(1, 1);
    let b = nref(2, 2);
    let c = nref(3, 3);
    let records = vec![record(b, vec![a]), record(c, vec![a, b])];
    let mut calls: Vec<VersionId> = Vec::new();
    let (stale, checked) = find_stale_conclusions(&records, |r| {
        calls.push(r.version);
        (r.version == a.version).then_some(PremiseProblem::Retracted { since: None })
    });
    let unique: HashSet<VersionId> = calls.iter().copied().collect();
    assert_eq!(calls.len(), unique.len(), "{calls:?}");
    assert_eq!(checked, 2);
    // c cites a directly (retracted) and b (inherited), in declaration order.
    assert_eq!(stale.len(), 2);
    assert_eq!(stale[1].conclusion, c);
    assert_eq!(
        stale[1]
            .stale
            .iter()
            .map(|p| p.problem.as_str())
            .collect::<Vec<_>>(),
        vec!["retracted", "inherited"]
    );
    assert_eq!(stale[1].fresh_premises, 0);
}

/// Naive oracle: a live conclusion is stale iff a source is not fresh, or a
/// source is a live conclusion that is stale.
fn oracle(
    version: VersionId,
    by_derived: &HashMap<VersionId, Vec<VersionId>>,
    not_fresh: &HashSet<VersionId>,
) -> bool {
    by_derived.get(&version).is_some_and(|sources| {
        sources.iter().any(|s| {
            not_fresh.contains(s)
                || (by_derived.contains_key(s) && oracle(*s, by_derived, not_fresh))
        })
    })
}

proptest! {
    #[test]
    fn core_matches_recursive_oracle(
        n in 2usize..24,
        edges in proptest::collection::vec((0usize..24, 0usize..24), 0..60),
        derived_mask in proptest::collection::vec(any::<bool>(), 24),
        stale_mask in proptest::collection::vec(0u8..6, 24),
    ) {
        // Versions 1..=n; lineage edges point from higher to lower versions
        // (a DAG, as the write path guarantees).
        let mut sources: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (x, y) in edges {
            let (x, y) = (x % n, y % n);
            if x == y { continue; }
            let (hi, lo) = if x > y { (x, y) } else { (y, x) };
            if derived_mask[hi] {
                let list = sources.entry(hi).or_default();
                if !list.contains(&lo) { list.push(lo); }
            }
        }
        let problem = |i: usize| match stale_mask[i] {
            0 => Some(PremiseProblem::Retracted { since: None }),
            1 => Some(PremiseProblem::Revised { superseded_by: None, since: None }),
            _ => None,
        };
        let to_ref = |i: usize| nref(i as u64 + 1, i as u64 + 1);
        let records: Vec<LineageRecord> = sources
            .iter()
            .map(|(d, ss)| record(to_ref(*d), ss.iter().map(|s| to_ref(*s)).collect()))
            .collect();

        let (stale, checked) = find_stale_conclusions(&records, |r| {
            problem(usize::try_from(r.version.as_u64()).unwrap_or(0) - 1)
        });

        let not_fresh: HashSet<VersionId> = (0..n)
            .filter(|i| problem(*i).is_some())
            .map(|i| to_ref(i).version)
            .collect();
        // Only live conclusions participate in the oracle's recursion.
        let by_derived: HashMap<VersionId, Vec<VersionId>> = records
            .iter()
            .filter(|r| !not_fresh.contains(&r.derived.version))
            .map(|r| (r.derived.version, r.sources.iter().map(|s| s.version).collect()))
            .collect();
        let expected: Vec<VersionId> = by_derived
            .keys()
            .copied()
            .filter(|v| oracle(*v, &by_derived, &not_fresh))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let got: Vec<VersionId> = stale.iter().map(|c| c.conclusion.version).collect();
        prop_assert_eq!(got, expected);
        prop_assert_eq!(checked, by_derived.len());
        for conclusion in &stale {
            prop_assert!(!conclusion.stale.is_empty());
            let declared = by_derived[&conclusion.conclusion.version].len();
            prop_assert_eq!(conclusion.stale.len() + conclusion.fresh_premises, declared);
        }
    }
}
