use super::*;

use std::collections::{BTreeMap, HashSet};

use proptest::prelude::*;

use crate::PropertyMapBuilder;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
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

// ---- AS OF and "since" ------------------------------------------------------

/// The database's read point: later than every commit so far, and earlier
/// than every commit to come.
fn checkpoint(db: &AletheiaDB) -> Timestamp {
    db.current_timestamp
        .snapshot_for_read()
        .expect("read snapshot")
}

fn audit_as_of(db: &AletheiaDB, at: Timestamp) -> StalePremiseReport {
    db.stale_premises(&StalePremiseQuery::new().as_of(at))
        .expect("stale premises as of")
}

fn since(db: &AletheiaDB, at: Timestamp) -> StalenessDelta {
    db.stale_premises_since(&StalenessSinceQuery::new(at))
        .expect("stale premises since")
}

fn change_versions(delta: &StalenessDelta) -> Vec<(VersionId, &'static str)> {
    delta
        .changes
        .iter()
        .map(|c| (c.conclusion().version, c.kind()))
        .collect()
}

#[test]
fn as_of_before_the_revision_reports_the_conclusion_fresh() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let summary = conclude(&db, "from a", &[a]);
    let before = checkpoint(&db);
    revise(&db, a, "a v2");

    let then = audit_as_of(&db, before);
    assert!(then.conclusions.is_empty(), "{then:?}");
    assert_eq!(then.conclusions_checked, 1);
    assert_eq!(versions(&audit(&db)), vec![summary.version]);
    assert_eq!(
        versions(&audit_as_of(&db, checkpoint(&db))),
        vec![summary.version]
    );
}

#[test]
fn as_of_ignores_conclusions_recorded_later() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let before = checkpoint(&db);
    conclude(&db, "from a", &[a]);
    revise(&db, a, "a v2");

    let then = audit_as_of(&db, before);
    assert_eq!(then, StalePremiseReport::default());
}

#[test]
fn as_of_sees_a_deletion_only_after_it() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let summary = conclude(&db, "from a", &[a]);
    let before = checkpoint(&db);
    db.write(|tx| tx.delete_node(node(a))).expect("delete");
    let after = checkpoint(&db);

    assert!(audit_as_of(&db, before).conclusions.is_empty());
    let then = audit_as_of(&db, after);
    assert_eq!(versions(&then), vec![summary.version]);
    assert!(matches!(
        then.conclusions[0].stale[0].problem,
        PremiseProblem::Retracted { since: Some(_) }
    ));
}

#[test]
fn as_of_names_the_revision_visible_then() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let summary = conclude(&db, "from a", &[a]);
    let v2 = revise(&db, a, "a v2");
    let mid = checkpoint(&db);
    // Re-derive the summary: it leaves force now, but was stale at `mid`.
    db.update_node_with_lineage(node(summary), props("from a v2"), &[v2])
        .expect("rederive");

    let then = audit_as_of(&db, mid);
    assert_eq!(versions(&then), vec![summary.version]);
    let PremiseProblem::Revised {
        superseded_by,
        since,
    } = then.conclusions[0].stale[0].problem
    else {
        panic!("expected revised: {then:?}");
    };
    assert_eq!(superseded_by, Some(v2.version));
    assert!(since.is_some_and(|t| t <= mid));
    assert!(audit(&db).conclusions.is_empty());
}

#[test]
fn since_reports_newly_stale_and_resolved_in_version_order() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let b = fact(&db, "b");
    let c = fact(&db, "c");
    let from_a = conclude(&db, "from a", &[a]);
    let from_b = conclude(&db, "from b", &[b]);
    let from_c = conclude(&db, "from c", &[c]);
    let a2 = revise(&db, a, "a v2");
    revise(&db, c, "c v2");
    let monday = checkpoint(&db);
    assert_eq!(
        versions(&audit_as_of(&db, monday)),
        vec![from_a.version, from_c.version]
    );

    // Tuesday: b changes, from_a is re-derived, from_c is withdrawn.
    revise(&db, b, "b v2");
    let rederived = db
        .update_node_with_lineage(node(from_a), props("from a v2"), &[a2])
        .expect("rederive");
    db.write(|tx| tx.delete_node(node(from_c)))
        .expect("withdraw");

    let delta = since(&db, monday);
    assert_eq!(
        change_versions(&delta),
        vec![
            (from_a.version, "resolved"),
            (from_b.version, "newly_stale"),
            (from_c.version, "resolved"),
        ]
    );
    assert_eq!(delta.stale_then, 2);
    assert_eq!(delta.stale_now, 1);
    assert_eq!(delta.next_cursor, None);
    assert!(delta.until > monday);

    let StalenessChange::Resolved {
        stale_then, fate, ..
    } = &delta.changes[0]
    else {
        panic!("expected resolved: {delta:?}");
    };
    assert_eq!(stale_then[0].source, a);
    assert!(
        matches!(fate, Resolution::Superseded { by: Some(v), at: Some(_) } if *v == rederived),
        "{fate:?}"
    );
    assert_eq!(fate.as_str(), "superseded");
    let StalenessChange::NewlyStale(newly) = &delta.changes[1] else {
        panic!("expected newly stale: {delta:?}");
    };
    assert_eq!(newly.stale[0].source, b);
    let StalenessChange::Resolved { fate, .. } = &delta.changes[2] else {
        panic!("expected resolved: {delta:?}");
    };
    assert!(
        matches!(fate, Resolution::Withdrawn { at: Some(_) }),
        "{fate:?}"
    );
    assert_eq!(fate.as_str(), "withdrawn");

    // Chaining: nothing changed since the delta's own read point.
    let again = since(&db, delta.until);
    assert!(again.changes.is_empty(), "{again:?}");
    assert_eq!(again.stale_then, 1);
}

#[test]
fn since_the_beginning_lists_everything_stale_now() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let summary = conclude(&db, "from a", &[a]);
    let inherited = conclude(&db, "from summary", &[summary]);
    revise(&db, a, "a v2");

    let delta = since(&db, Timestamp::new_unchecked(0, 0));
    assert_eq!(
        change_versions(&delta),
        vec![
            (summary.version, "newly_stale"),
            (inherited.version, "newly_stale")
        ]
    );
    assert_eq!(delta.stale_then, 0);
}

#[test]
fn since_pages_resume_from_the_cursor() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let monday = checkpoint(&db);
    let expected: Vec<VersionId> = (0..5)
        .map(|i| conclude(&db, &format!("c{i}"), &[a]).version)
        .collect();
    revise(&db, a, "a v2");

    let first = db
        .stale_premises_since(&StalenessSinceQuery::new(monday).with_limit(3))
        .expect("page 1");
    let cursor = first.next_cursor.expect("more pages");
    let second = db
        .stale_premises_since(&StalenessSinceQuery::new(monday).with_limit(3).after(cursor))
        .expect("page 2");
    assert_eq!(second.next_cursor, None);
    let got: Vec<VersionId> = first
        .changes
        .iter()
        .chain(&second.changes)
        .map(|c| c.conclusion().version)
        .collect();
    assert_eq!(got, expected);
    assert_eq!(second.stale_now, 5);
}

#[test]
fn since_limit_out_of_range_is_invalid_argument() {
    let db = AletheiaDB::new().expect("db");
    let at = checkpoint(&db);
    for limit in [0, MAX_STALE_PREMISE_LIMIT + 1] {
        let err = db
            .stale_premises_since(&StalenessSinceQuery::new(at).with_limit(limit))
            .expect_err("bad limit");
        assert!(
            matches!(
                &err,
                Error::Query(QueryError::InvalidParameter { parameter, .. }) if parameter == "limit"
            ),
            "{err:?}"
        );
    }
    let query = StalenessSinceQuery::new(at);
    assert_eq!(query.limit, DEFAULT_STALE_PREMISE_LIMIT);
    assert_eq!(query.after, None);
    assert_eq!(StalePremiseQuery::new().as_of, None);
}

#[test]
fn successor_as_of_ignores_versions_committed_later() {
    let chain: BTreeMap<VersionId, (Option<VersionId>, Timestamp)> = [
        (vid(1), (None, ts(10))),
        (vid(2), (Some(vid(1)), ts(20))),
        (vid(3), (Some(vid(2)), ts(30))),
    ]
    .into_iter()
    .collect();
    let step = |v: VersionId| chain.get(&v).copied();
    assert_eq!(
        successor_of_at(Some(vid(3)), vid(1), Some(ts(25)), step),
        Successor::Changed(Some(vid(2)), Some(ts(20)))
    );
    assert_eq!(
        successor_of_at(Some(vid(3)), vid(1), Some(ts(19)), step),
        Successor::None
    );
    assert_eq!(
        successor_of_at(Some(vid(3)), vid(1), Some(ts(20)), step),
        Successor::Changed(Some(vid(2)), Some(ts(20))),
        "as_of is inclusive"
    );
}

#[test]
fn diff_orders_by_version_and_fates_only_resolved() {
    let premise = StalePremise {
        source: nref(1, 1),
        problem: PremiseProblem::Retracted { since: None },
    };
    let stale = |v: u64| StaleConclusion {
        conclusion: nref(v, v),
        recorded_at: ts(1),
        stale: vec![premise],
        fresh_premises: 0,
    };
    let then = vec![stale(2), stale(4), stale(6)];
    let now = vec![stale(3), stale(4), stale(5)];
    let mut asked = Vec::new();
    let changes = diff_staleness(then, now, |r| {
        asked.push(r.version);
        Resolution::Refreshed
    });
    assert_eq!(asked, vec![vid(2), vid(6)]);
    let got: Vec<(u64, &str)> = changes
        .iter()
        .map(|c| (c.conclusion().version.as_u64(), c.kind()))
        .collect();
    assert_eq!(
        got,
        vec![
            (2, "resolved"),
            (3, "newly_stale"),
            (5, "newly_stale"),
            (6, "resolved")
        ]
    );
    assert_eq!(Resolution::Refreshed.as_str(), "refreshed");
}

// ---- AS OF agrees with current state when valid time is not "now" (#4088) --

const DAY: i64 = 86_400_000_000;

fn days_from_now(days: i64) -> Timestamp {
    Timestamp::new(time::now().wallclock() + days * DAY, 0).expect("timestamp")
}

fn kinds(report: &StalePremiseReport) -> Vec<(VersionId, Vec<&'static str>)> {
    report
        .conclusions
        .iter()
        .map(|c| {
            (
                c.conclusion.version,
                c.stale.iter().map(|s| s.problem.as_str()).collect(),
            )
        })
        .collect()
}

/// The audit now, the audit as of the read point, and `since(0)` agree.
fn assert_paths_agree(db: &AletheiaDB) {
    let now = audit(db);
    let delta = since(db, ts(0));
    assert_eq!(kinds(&audit_as_of(db, delta.until)), kinds(&now));
    assert_eq!(delta.stale_now, now.conclusions.len());
    assert_eq!(delta.changes.len(), now.conclusions.len(), "{delta:?}");
}

#[test]
fn premise_valid_from_tomorrow_is_fresh_in_every_path() {
    let db = AletheiaDB::new().expect("db");
    let id = db
        .create_node_with_valid_time("Fact", props("a"), Some(days_from_now(1)))
        .expect("future fact");
    let a = db.node_lineage_ref(id).expect("ref");
    conclude(&db, "from a", &[a]);

    assert!(audit(&db).conclusions.is_empty());
    assert_paths_agree(&db);
}

#[test]
fn premise_retracted_from_tomorrow_is_retracted_in_every_path() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let summary = conclude(&db, "from a", &[a]);
    db.retract_node(node(a), days_from_now(1)).expect("retract");

    let now = audit(&db);
    assert_eq!(kinds(&now), vec![(summary.version, vec!["retracted"])]);
    assert_paths_agree(&db);
}

#[test]
fn premise_deleted_from_tomorrow_is_retracted_in_every_path() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    let summary = conclude(&db, "from a", &[a]);
    db.delete_node_with_valid_time(node(a), Some(days_from_now(1)))
        .expect("delete");

    assert_eq!(
        kinds(&audit(&db)),
        vec![(summary.version, vec!["retracted"])]
    );
    assert_paths_agree(&db);
}

#[test]
fn conclusion_valid_from_tomorrow_is_in_force_in_every_path() {
    let db = AletheiaDB::new().expect("db");
    let a = fact(&db, "a");
    db.create_node_with_options_and_lineage(
        "Conclusion",
        props("from a"),
        WriteRequestOptions::new().with_valid_from(days_from_now(1)),
        &[a],
    )
    .expect("future conclusion");
    revise(&db, a, "a v2");

    assert_eq!(audit(&db).conclusions.len(), 1);
    assert_paths_agree(&db);
}

#[test]
fn edge_retracted_from_tomorrow_is_retracted_in_every_path() {
    let db = AletheiaDB::new().expect("db");
    let from = db.create_node("Fact", props("x")).expect("x");
    let to = db.create_node("Fact", props("y")).expect("y");
    let edge = db
        .create_edge(from, to, "KNOWS", PropertyMap::new())
        .expect("edge");
    let e = db.edge_lineage_ref(edge).expect("edge ref");
    let summary = conclude(&db, "from the edge", &[e]);
    db.retract_edge(edge, days_from_now(1)).expect("retract");

    assert_eq!(
        kinds(&audit(&db)),
        vec![(summary.version, vec!["retracted"])]
    );
    assert_paths_agree(&db);
}

#[test]
fn a_premise_coming_into_force_is_not_a_change() {
    let db = AletheiaDB::new().expect("db");
    let soon = Timestamp::new(time::now().wallclock() + 50_000, 0).expect("soon");
    let id = db
        .create_node_with_valid_time("Fact", props("a"), Some(soon))
        .expect("fact from soon");
    let a = db.node_lineage_ref(id).expect("ref");
    conclude(&db, "from a", &[a]);

    let first = since(&db, ts(0));
    assert!(first.changes.is_empty(), "{first:?}");
    std::thread::sleep(std::time::Duration::from_millis(100));
    let second = since(&db, first.until);
    assert!(second.changes.is_empty(), "{second:?}");
    assert!(audit(&db).conclusions.is_empty());
}

#[test]
fn in_current_state_at_reads_the_head_committed_by_then() {
    // 5 (open, t=50) -> 4 (closed, t=40) -> 3 (open, t=30)
    let chain = |v: VersionId| match v.as_u64() {
        5 => Some(ChainLink {
            prev: Some(vid(4)),
            committed: ts(50),
            open: true,
        }),
        4 => Some(ChainLink {
            prev: Some(vid(3)),
            committed: ts(40),
            open: false,
        }),
        3 => Some(ChainLink {
            prev: None,
            committed: ts(30),
            open: true,
        }),
        _ => None,
    };
    let at = |t: i64| in_current_state_at(Some(vid(5)), ts(t), chain);
    assert!(!at(29), "not written yet");
    assert!(at(30));
    assert!(at(39));
    assert!(!at(40), "closed head: deleted or retracted then");
    assert!(at(50), "written again");
    assert!(!in_current_state_at(None, ts(50), chain));
    // An unknown link ends the walk: not live.
    assert!(!in_current_state_at(Some(vid(9)), ts(50), chain));
}

/// One step of a random lineage workload.
#[derive(Debug, Clone)]
enum Op {
    Fact,
    Conclude(Vec<usize>),
    Revise(usize),
    Rederive(usize, Vec<usize>),
    Delete(usize),
    Retract(usize),
    /// A fact valid from `n` days ahead (negative: backdated).
    FactFrom(i64),
    /// A conclusion valid from `n` days ahead.
    ConcludeFrom(Vec<usize>, i64),
    /// A revision valid from `n` days back (a backfill when it predates the head).
    ReviseFrom(usize, i64),
    /// A retraction effective `n` days ahead.
    RetractFrom(usize, i64),
    /// A deletion effective `n` days ahead.
    DeleteFrom(usize, i64),
}

fn op_strategy() -> impl Strategy<Value = Op> {
    let picks = || proptest::collection::vec(0usize..64, 1..4);
    prop_oneof![
        2 => Just(Op::Fact),
        3 => picks().prop_map(Op::Conclude),
        2 => (0usize..64).prop_map(Op::Revise),
        2 => (0usize..64, picks()).prop_map(|(i, s)| Op::Rederive(i, s)),
        1 => (0usize..64).prop_map(Op::Delete),
        1 => (0usize..64).prop_map(Op::Retract),
        1 => (-10i64..=2).prop_map(Op::FactFrom),
        1 => (picks(), 1i64..3).prop_map(|(p, d)| Op::ConcludeFrom(p, d)),
        1 => (0usize..64, 0i64..10).prop_map(|(i, d)| Op::ReviseFrom(i, d)),
        1 => (0usize..64, 1i64..3).prop_map(|(i, d)| Op::RetractFrom(i, d)),
        1 => (0usize..64, 1i64..3).prop_map(|(i, d)| Op::DeleteFrom(i, d)),
    ]
}

/// Apply `op` to the live entities; returns false when it had nothing to act on.
fn apply(db: &AletheiaDB, live: &mut Vec<NodeId>, op: &Op) -> bool {
    let pick = |i: usize| live.get(i % live.len().max(1)).copied();
    let refs = |picks: &[usize]| -> Vec<LineageRef> {
        let mut out: Vec<LineageRef> = picks
            .iter()
            .filter_map(|i| pick(*i))
            .filter_map(|id| db.node_lineage_ref(id))
            .collect();
        out.dedup();
        out
    };
    match op {
        Op::Fact => {
            let id = db.create_node("Fact", props("f")).expect("fact");
            live.push(id);
        }
        Op::Conclude(picks) => {
            let sources = refs(picks);
            if sources.is_empty() {
                return false;
            }
            let id = db
                .create_node_with_lineage("Conclusion", props("c"), &sources)
                .expect("conclude");
            live.push(id);
        }
        Op::Revise(i) => {
            let Some(id) = pick(*i) else { return false };
            // Refused for a node whose valid time starts later.
            return db.update_node_with_lineage(id, props("r"), &[]).is_ok();
        }
        Op::Rederive(i, picks) => {
            let Some(id) = pick(*i) else { return false };
            let sources: Vec<LineageRef> =
                refs(picks).into_iter().filter(|r| node(*r) != id).collect();
            if sources.is_empty() {
                return false;
            }
            return db
                .update_node_with_lineage(id, props("d"), &sources)
                .is_ok();
        }
        Op::Delete(i) | Op::Retract(i) => {
            let Some(id) = pick(*i) else { return false };
            // Both are refused for a node whose valid time starts later.
            let done = if matches!(op, Op::Delete(_)) {
                db.write(|tx| tx.delete_node(id)).is_ok()
            } else {
                db.retract_node(id, time::now()).is_ok()
            };
            if !done {
                return false;
            }
            live.retain(|n| *n != id);
        }
        Op::FactFrom(days) => {
            let id = db
                .create_node_with_valid_time("Fact", props("f"), Some(days_from_now(*days)))
                .expect("fact from");
            live.push(id);
        }
        Op::ConcludeFrom(picks, days) => {
            let sources = refs(picks);
            if sources.is_empty() {
                return false;
            }
            let (id, _) = db
                .create_node_with_options_and_lineage(
                    "Conclusion",
                    props("c"),
                    WriteRequestOptions::new().with_valid_from(days_from_now(*days)),
                    &sources,
                )
                .expect("conclude from");
            live.push(id);
        }
        Op::ReviseFrom(i, days) => {
            let Some(id) = pick(*i) else { return false };
            // Refused when it would predate the node's own valid start.
            return db
                .update_node_with_valid_time(id, props("b"), Some(days_from_now(-days)))
                .is_ok();
        }
        Op::RetractFrom(i, days) | Op::DeleteFrom(i, days) => {
            let Some(id) = pick(*i) else { return false };
            let at = days_from_now(*days);
            let done = if matches!(op, Op::RetractFrom(..)) {
                db.retract_node(id, at).is_ok()
            } else {
                db.delete_node_with_valid_time(id, Some(at)).is_ok()
            };
            if !done {
                return false;
            }
            live.retain(|n| *n != id);
        }
    }
    true
}

/// [`in_current_state_at`] over the node's real chain.
fn head_in_current_state(db: &AletheiaDB, id: NodeId, at: Timestamp) -> bool {
    let historical = db.historical.read();
    in_current_state_at(historical.get_current_node_version(id), at, |v| {
        historical.get_node_version(v).map(|n| ChainLink {
            prev: n.prev_version,
            committed: n.commit_timestamp,
            open: n.temporal.valid_time().is_current(),
        })
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// AS OF `t` reproduces exactly the report the database gave at `t`, and
    /// `since(t)` is exactly the set difference between that report and now.
    #[test]
    fn as_of_replays_what_the_audit_said_then(
        ops in proptest::collection::vec(op_strategy(), 1..24),
    ) {
        let db = AletheiaDB::new().expect("db");
        let mut live = Vec::new();
        let mut seen: Vec<(Timestamp, StalePremiseReport)> = Vec::new();
        let mut created: Vec<NodeId> = Vec::new();
        for op in &ops {
            if apply(&db, &mut live, op) {
                for id in &live {
                    if !created.contains(id) {
                        created.push(*id);
                    }
                }
                // The rule `as_of` stands on: current-state membership is an
                // open-ended head (spec for `in_current_state_at`).
                let at = checkpoint(&db);
                for id in &created {
                    prop_assert_eq!(
                        head_in_current_state(&db, *id, at),
                        db.current.contains_node(id.as_u64()),
                        "node {:?} after {:?}", id, op
                    );
                }
                let report = db
                    .stale_premises(&StalePremiseQuery::new().with_limit(MAX_STALE_PREMISE_LIMIT))
                    .expect("audit");
                seen.push((checkpoint(&db), report));
            }
        }
        let final_report = db
            .stale_premises(&StalePremiseQuery::new().with_limit(MAX_STALE_PREMISE_LIMIT))
            .expect("audit");
        let final_set: BTreeSet<VersionId> =
            final_report.conclusions.iter().map(|c| c.conclusion.version).collect();

        for (at, then) in &seen {
            let replay = db
                .stale_premises(
                    &StalePremiseQuery::new()
                        .with_limit(MAX_STALE_PREMISE_LIMIT)
                        .as_of(*at),
                )
                .expect("audit as of");
            prop_assert_eq!(&replay, then);

            let delta = db
                .stale_premises_since(
                    &StalenessSinceQuery::new(*at).with_limit(MAX_STALE_PREMISE_LIMIT),
                )
                .expect("since");
            let then_set: BTreeSet<VersionId> =
                then.conclusions.iter().map(|c| c.conclusion.version).collect();
            let expected: Vec<(VersionId, &str)> = then_set
                .symmetric_difference(&final_set)
                .map(|v| (*v, if final_set.contains(v) { "newly_stale" } else { "resolved" }))
                .collect();
            prop_assert_eq!(change_versions(&delta), expected);
            prop_assert_eq!(delta.stale_then, then_set.len());
            prop_assert_eq!(delta.stale_now, final_set.len());
            for change in &delta.changes {
                if let StalenessChange::NewlyStale(c) = change {
                    let now = final_report
                        .conclusions
                        .iter()
                        .find(|f| f.conclusion == c.conclusion)
                        .expect("in the final report");
                    prop_assert_eq!(c, now);
                }
            }
        }
    }
}
