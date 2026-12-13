use super::*;

use std::collections::BTreeMap;

use proptest::prelude::*;

use crate::PropertyMapBuilder;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::error::{Error, QueryError};
use crate::core::id::NodeId;
use crate::core::property::PropertyMap;
use crate::core::temporal::time;

// ---- fixtures -------------------------------------------------------------

const SHARED: &str = "shared";
const PLANNER: &str = "agent:planner";
const RESEARCHER: &str = "agent:researcher";

fn props(body: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("body", body).build()
}

fn ns(name: &str) -> Namespace {
    Namespace::new(name).expect("namespace")
}

fn scope(names: &[&str]) -> NamespaceScope {
    NamespaceScope::list(names.iter().map(|n| ns(n)).collect()).expect("scope")
}

/// A database with the three walkthrough namespaces registered.
fn db() -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    for name in [SHARED, PLANNER, RESEARCHER] {
        db.create_namespace(name, None).expect("create namespace");
    }
    db
}

fn node(reference: LineageRef) -> NodeId {
    match reference.entity {
        EntityId::Node(id) => id,
        EntityId::Edge(_) => panic!("expected a node reference"),
    }
}

/// A node in `namespace` derived from `sources` (none for a plain fact).
fn put(db: &AletheiaDB, namespace: &str, body: &str, sources: &[LineageRef]) -> LineageRef {
    let (id, version) = db
        .create_node_with_options_and_lineage(
            "Fact",
            props(body),
            WriteRequestOptions::new().with_namespace(ns(namespace)),
            sources,
        )
        .expect("create node");
    LineageRef::new(id, version)
}

fn audit(db: &AletheiaDB, names: &[&str]) -> HiddenPremiseReport {
    db.hidden_premises(&HiddenPremiseQuery::new(scope(names)))
        .expect("hidden premises")
}

fn versions(report: &HiddenPremiseReport) -> Vec<VersionId> {
    report
        .conclusions
        .iter()
        .map(|c| c.conclusion.version)
        .collect()
}

fn hidden_of(conclusion: &HiddenConclusion) -> Vec<(VersionId, &str, usize)> {
    conclusion
        .hidden
        .iter()
        .map(|p| (p.source.version, p.namespace.as_str(), p.depth))
        .collect()
}

fn vid(n: u64) -> VersionId {
    VersionId::new(n).expect("version id")
}

fn nref(entity: u64, version: u64) -> LineageRef {
    LineageRef::new(NodeId::new(entity).expect("node id"), vid(version))
}

fn record(derived: LineageRef, sources: Vec<LineageRef>) -> LineageRecord {
    LineageRecord {
        derived,
        sources,
        recorded_at: Timestamp::new_unchecked(1, 0),
    }
}

// ---- database: what is and is not reported ----------------------------------

#[test]
fn empty_database_reports_nothing() {
    let report = audit(&db(), &[SHARED]);
    assert!(report.conclusions.is_empty());
    assert_eq!(report.conclusions_checked, 0);
    assert_eq!(report.next_cursor, None);
}

#[test]
fn conclusion_from_visible_facts_is_checked_but_not_reported() {
    let db = db();
    let a = put(&db, SHARED, "a", &[]);
    let b = put(&db, SHARED, "b", &[]);
    put(&db, SHARED, "a and b", &[a, b]);

    let report = audit(&db, &[SHARED]);
    assert!(report.conclusions.is_empty());
    assert_eq!(report.conclusions_checked, 1);
}

#[test]
fn shared_conclusion_from_private_scratch_is_reported() {
    let db = db();
    let public = put(&db, SHARED, "public fact", &[]);
    let note = put(&db, PLANNER, "planner's private note", &[]);
    let conclusion = put(&db, SHARED, "promoted conclusion", &[public, note]);

    let report = audit(&db, &[SHARED]);
    assert_eq!(versions(&report), vec![conclusion.version]);
    let found = &report.conclusions[0];
    assert_eq!(found.namespace.as_str(), SHARED);
    assert_eq!(hidden_of(found), vec![(note.version, PLANNER, 1)]);
    assert_eq!(found.visible_premises, 1);
    assert_eq!(found.hidden_direct(), 1);
    assert_eq!(report.conclusions_checked, 1);
}

#[test]
fn widening_the_scope_to_the_owner_makes_the_premise_visible() {
    let db = db();
    let note = put(&db, PLANNER, "note", &[]);
    put(&db, SHARED, "conclusion", &[note]);

    assert_eq!(audit(&db, &[SHARED]).conclusions.len(), 1);
    let planner_view = audit(&db, &[SHARED, PLANNER]);
    assert!(planner_view.conclusions.is_empty());
    assert_eq!(planner_view.conclusions_checked, 1);
    // The researcher sees the same conclusion and still cannot check it.
    assert_eq!(audit(&db, &[SHARED, RESEARCHER]).conclusions.len(), 1);
}

#[test]
fn hidden_fact_two_hops_up_is_found_through_a_visible_conclusion() {
    let db = db();
    let note = put(&db, PLANNER, "note", &[]);
    let middle = put(&db, SHARED, "middle", &[note]);
    let top = put(&db, SHARED, "top", &[middle]);

    let report = audit(&db, &[SHARED]);
    assert_eq!(versions(&report), vec![middle.version, top.version]);
    assert_eq!(
        hidden_of(&report.conclusions[1]),
        vec![(note.version, PLANNER, 2)]
    );
    assert_eq!(report.conclusions[1].visible_premises, 1);
    assert_eq!(report.conclusions[1].hidden_direct(), 0);
}

#[test]
fn walk_continues_through_a_hidden_conclusion() {
    let db = db();
    let public = put(&db, SHARED, "public", &[]);
    let secret = put(&db, RESEARCHER, "secret", &[]);
    let private = put(&db, PLANNER, "private synthesis", &[public, secret]);
    let top = put(&db, SHARED, "top", &[private]);

    let report = audit(&db, &[SHARED]);
    assert_eq!(versions(&report), vec![top.version]);
    assert_eq!(
        hidden_of(&report.conclusions[0]),
        vec![
            (private.version, PLANNER, 1),
            (secret.version, RESEARCHER, 2)
        ]
    );
    // `public` sits behind the hidden synthesis but is itself visible.
    assert_eq!(report.conclusions[0].visible_premises, 1);
}

#[test]
fn minimum_depth_wins_when_a_fact_is_reached_twice() {
    let db = db();
    let note = put(&db, PLANNER, "note", &[]);
    let middle = put(&db, SHARED, "middle", &[note]);
    let top = put(&db, SHARED, "top", &[middle, note]);

    let report = audit(&db, &[SHARED]);
    let found = report
        .conclusions
        .iter()
        .find(|c| c.conclusion == top)
        .expect("top reported");
    assert_eq!(hidden_of(found), vec![(note.version, PLANNER, 1)]);
}

#[test]
fn conclusion_outside_the_scope_is_not_audited() {
    let db = db();
    let note = put(&db, RESEARCHER, "note", &[]);
    put(&db, PLANNER, "planner's conclusion", &[note]);

    let report = audit(&db, &[SHARED]);
    assert!(report.conclusions.is_empty());
    assert_eq!(report.conclusions_checked, 0);
}

#[test]
fn revised_conclusion_is_no_longer_in_force() {
    let db = db();
    let note = put(&db, PLANNER, "note", &[]);
    let conclusion = put(&db, SHARED, "conclusion", &[note]);
    db.update_node_with_lineage(node(conclusion), props("rewritten from scratch"), &[])
        .expect("revise");

    let report = audit(&db, &[SHARED]);
    assert!(report.conclusions.is_empty());
    assert_eq!(report.conclusions_checked, 0);
}

#[test]
fn revision_that_cites_a_private_note_is_reported_at_its_new_version() {
    let db = db();
    let public = put(&db, SHARED, "public", &[]);
    let conclusion = put(&db, SHARED, "conclusion", &[public]);
    let note = put(&db, PLANNER, "note", &[]);
    let revised = db
        .update_node_with_lineage(node(conclusion), props("revised"), &[public, note])
        .expect("revise");

    let report = audit(&db, &[SHARED]);
    assert_eq!(versions(&report), vec![revised]);
}

#[test]
fn deleted_conclusion_is_not_audited() {
    let db = db();
    let note = put(&db, PLANNER, "note", &[]);
    let conclusion = put(&db, SHARED, "conclusion", &[note]);
    db.write(|tx| tx.delete_node(node(conclusion)))
        .expect("delete");

    assert_eq!(audit(&db, &[SHARED]).conclusions_checked, 0);
}

#[test]
fn deleted_private_premise_is_still_hidden_and_keeps_its_namespace() {
    let db = db();
    let note = put(&db, PLANNER, "note", &[]);
    let conclusion = put(&db, SHARED, "conclusion", &[note]);
    db.write(|tx| tx.delete_node(node(note))).expect("delete");

    let report = audit(&db, &[SHARED]);
    assert_eq!(versions(&report), vec![conclusion.version]);
    assert_eq!(
        hidden_of(&report.conclusions[0]),
        vec![(note.version, PLANNER, 1)]
    );
}

#[test]
fn retracted_private_premise_is_still_hidden() {
    let db = db();
    let note = put(&db, PLANNER, "note", &[]);
    put(&db, SHARED, "conclusion", &[note]);
    db.retract_node(node(note), time::now()).expect("retract");

    let report = audit(&db, &[SHARED]);
    assert_eq!(report.conclusions.len(), 1);
    assert_eq!(report.conclusions[0].hidden[0].namespace.as_str(), PLANNER);
}

#[test]
fn private_premise_revised_after_citation_resolves_its_namespace() {
    let db = db();
    let note = put(&db, PLANNER, "note", &[]);
    put(&db, SHARED, "conclusion", &[note]);
    // A delta version after the pinned one must not change the answer.
    db.update_node_with_lineage(node(note), props("note v2"), &[])
        .expect("revise note");

    let report = audit(&db, &[SHARED]);
    assert_eq!(report.conclusions[0].hidden[0].namespace.as_str(), PLANNER);
    assert_eq!(report.conclusions[0].hidden[0].source, note);
}

#[test]
fn edges_are_audited_like_nodes() {
    let db = db();
    let x = put(&db, SHARED, "x", &[]);
    let y = put(&db, SHARED, "y", &[]);
    let (private_edge, edge_version) = db
        .create_edge_with_options_and_lineage(
            node(x),
            node(y),
            "SUSPECTS",
            props("planner's hunch"),
            WriteRequestOptions::new().with_namespace(ns(PLANNER)),
            &[],
        )
        .expect("private edge");
    let hunch = LineageRef::new(private_edge, edge_version);
    let (shared_edge, shared_version) = db
        .create_edge_with_options_and_lineage(
            node(y),
            node(x),
            "CONFIRMED",
            props("promoted"),
            WriteRequestOptions::new().with_namespace(ns(SHARED)),
            &[hunch],
        )
        .expect("shared edge");

    let report = audit(&db, &[SHARED]);
    assert_eq!(report.conclusions.len(), 1);
    let found = &report.conclusions[0];
    assert_eq!(
        found.conclusion,
        LineageRef::new(shared_edge, shared_version)
    );
    assert_eq!(found.namespace.as_str(), SHARED);
    assert_eq!(hidden_of(found), vec![(edge_version, PLANNER, 1)]);
}

#[test]
fn default_scope_audits_legacy_default_namespace_data() {
    let db = db();
    let note = put(&db, PLANNER, "note", &[]);
    let id = db
        .create_node_with_lineage("Fact", props("default conclusion"), &[note])
        .expect("default node");

    let report = db
        .hidden_premises(&HiddenPremiseQuery::new(NamespaceScope::default()))
        .expect("audit");
    assert_eq!(report.conclusions.len(), 1);
    assert_eq!(report.conclusions[0].conclusion.entity, EntityId::Node(id));
    assert_eq!(report.conclusions[0].namespace.as_str(), Namespace::DEFAULT);
}

#[test]
fn all_scope_sees_everything_so_nothing_is_hidden() {
    let db = db();
    let note = put(&db, PLANNER, "note", &[]);
    put(&db, SHARED, "conclusion", &[note]);
    put(&db, RESEARCHER, "other", &[note]);

    let report = db
        .hidden_premises(&HiddenPremiseQuery::new(NamespaceScope::all()))
        .expect("audit");
    assert!(report.conclusions.is_empty());
    assert_eq!(report.conclusions_checked, 2);
}

/// The report agrees with the scoped read API: every conclusion it names is
/// readable in the scope, every live hidden premise is `NOT_FOUND` there.
#[test]
fn report_agrees_with_scoped_reads() {
    let db = db();
    let public = put(&db, SHARED, "public", &[]);
    let note = put(&db, PLANNER, "note", &[]);
    let secret = put(&db, RESEARCHER, "secret", &[]);
    let middle = put(&db, SHARED, "middle", &[note, public]);
    put(&db, SHARED, "top", &[middle, secret]);

    let reader = scope(&[SHARED]);
    let report = db
        .hidden_premises(&HiddenPremiseQuery::new(reader.clone()))
        .expect("audit");
    assert_eq!(report.conclusions.len(), 2);
    for conclusion in &report.conclusions {
        db.get_node_scoped(node(conclusion.conclusion), &reader)
            .expect("conclusion visible");
        for premise in &conclusion.hidden {
            assert!(
                db.get_node_scoped(node(premise.source), &reader).is_err(),
                "hidden premise must be unreadable in scope"
            );
            db.get_node_scoped(node(premise.source), &NamespaceScope::all())
                .expect("premise exists");
        }
    }
}

// ---- paging and arguments ----------------------------------------------------

#[test]
fn pages_follow_the_cursor_to_the_end() {
    let db = db();
    let note = put(&db, PLANNER, "note", &[]);
    let expected: Vec<VersionId> = (0..5)
        .map(|i| put(&db, SHARED, &format!("c{i}"), &[note]).version)
        .collect();

    let mut seen = Vec::new();
    let mut query = HiddenPremiseQuery::new(scope(&[SHARED])).with_limit(2);
    let mut pages = 0;
    loop {
        let page = db.hidden_premises(&query).expect("page");
        assert!(page.conclusions.len() <= 2);
        assert_eq!(page.conclusions_checked, 5);
        seen.extend(versions(&page));
        pages += 1;
        match page.next_cursor {
            Some(cursor) => query = query.after(cursor),
            None => break,
        }
    }
    assert_eq!(seen, expected);
    assert_eq!(pages, 3);
}

#[test]
fn limit_out_of_range_is_invalid_argument() {
    let db = db();
    for limit in [0, MAX_HIDDEN_PREMISE_LIMIT + 1] {
        let err = db
            .hidden_premises(&HiddenPremiseQuery::new(scope(&[SHARED])).with_limit(limit))
            .expect_err("bad limit");
        assert!(
            matches!(err, Error::Query(QueryError::InvalidParameter { .. })),
            "{err:?}"
        );
    }
    db.hidden_premises(
        &HiddenPremiseQuery::new(scope(&[SHARED])).with_limit(MAX_HIDDEN_PREMISE_LIMIT),
    )
    .expect("max limit is allowed");
}

#[test]
fn unregistered_namespace_in_scope_is_not_found() {
    let db = db();
    let err = db
        .hidden_premises(&HiddenPremiseQuery::new(scope(&["agent:typo"])))
        .expect_err("unknown namespace");
    assert_eq!(
        err.classify().0,
        crate::core::error_code::ErrorCode::NotFound,
        "{err:?}"
    );
}

// ---- pure core ---------------------------------------------------------------

#[test]
fn core_skips_records_not_in_force_or_out_of_scope() {
    let records = vec![
        record(nref(2, 2), vec![nref(1, 1)]),
        record(nref(3, 3), vec![nref(1, 1)]),
        record(nref(4, 4), vec![nref(1, 1)]),
    ];
    let (found, checked) = find_hidden_premises(
        &records,
        |r| r.version != vid(3),
        |r| match r.version.as_u64() {
            1 => (ns(PLANNER), false),
            4 => (ns(RESEARCHER), false),
            _ => (ns(SHARED), true),
        },
    );
    assert_eq!(checked, 1);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].conclusion, nref(2, 2));
}

#[test]
fn core_calls_each_oracle_once_per_version() {
    let records = vec![
        record(nref(2, 2), vec![nref(1, 1)]),
        record(nref(3, 3), vec![nref(2, 2), nref(1, 1)]),
        record(nref(4, 4), vec![nref(3, 3), nref(1, 1)]),
    ];
    let mut force_calls: BTreeMap<u64, usize> = BTreeMap::new();
    let mut locate_calls: BTreeMap<u64, usize> = BTreeMap::new();
    let (found, _) = find_hidden_premises(
        &records,
        |r| {
            *force_calls.entry(r.version.as_u64()).or_default() += 1;
            true
        },
        |r| {
            *locate_calls.entry(r.version.as_u64()).or_default() += 1;
            (ns(SHARED), r.version != vid(1))
        },
    );
    assert_eq!(found.len(), 3);
    assert!(force_calls.values().all(|&n| n == 1), "{force_calls:?}");
    assert!(locate_calls.values().all(|&n| n == 1), "{locate_calls:?}");
}

/// A conclusion's version, its hidden `(version, depth)` list and its visible count.
type Expected = (VersionId, Vec<(VersionId, usize)>, usize);

/// Recursive oracle: the minimum hop depth from `root` to every version in its
/// upstream closure (root excluded).
fn oracle_depths(
    root: VersionId,
    sources: &HashMap<VersionId, Vec<VersionId>>,
) -> BTreeMap<VersionId, usize> {
    fn visit(
        at: VersionId,
        depth: usize,
        sources: &HashMap<VersionId, Vec<VersionId>>,
        out: &mut BTreeMap<VersionId, usize>,
    ) {
        for &s in sources.get(&at).into_iter().flatten() {
            let better = out.get(&s).is_none_or(|&d| depth + 1 < d);
            if better {
                out.insert(s, depth + 1);
                visit(s, depth + 1, sources, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(root, 0, sources, &mut out);
    out.remove(&root);
    out
}

proptest! {
    #[test]
    fn core_matches_recursive_oracle(
        n in 2usize..20,
        edges in proptest::collection::vec((0usize..20, 0usize..20), 0..50),
        derived_mask in proptest::collection::vec(any::<bool>(), 20),
        live_mask in proptest::collection::vec(0u8..5, 20),
        ns_mask in proptest::collection::vec(0usize..3, 20),
        scope_mask in proptest::collection::vec(any::<bool>(), 3),
    ) {
        let names = [SHARED, PLANNER, RESEARCHER];
        // Versions 1..=n; lineage points from higher to lower versions (a DAG).
        let mut graph: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (x, y) in edges {
            let (x, y) = (x % n, y % n);
            if x == y { continue; }
            let (hi, lo) = if x > y { (x, y) } else { (y, x) };
            if derived_mask[hi] {
                let list = graph.entry(hi).or_default();
                if !list.contains(&lo) { list.push(lo); }
            }
        }
        let index = |r: LineageRef| usize::try_from(r.version.as_u64()).unwrap_or(1) - 1;
        let to_ref = |i: usize| nref(i as u64 + 1, i as u64 + 1);
        let records: Vec<LineageRecord> = graph
            .iter()
            .map(|(d, ss)| record(to_ref(*d), ss.iter().map(|s| to_ref(*s)).collect()))
            .collect();

        let (found, checked) = find_hidden_premises(
            &records,
            |r| live_mask[index(r)] != 0,
            |r| {
                let k = ns_mask[index(r)];
                (ns(names[k]), scope_mask[k])
            },
        );

        let sources: HashMap<VersionId, Vec<VersionId>> = records
            .iter()
            .map(|r| (r.derived.version, r.sources.iter().map(|s| s.version).collect()))
            .collect();
        let visible = |v: VersionId| scope_mask[ns_mask[usize::try_from(v.as_u64()).unwrap_or(1) - 1]];
        let audited: Vec<VersionId> = records
            .iter()
            .map(|r| r.derived.version)
            .filter(|&v| live_mask[usize::try_from(v.as_u64()).unwrap_or(1) - 1] != 0 && visible(v))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        prop_assert_eq!(checked, audited.len());

        let mut expected = Vec::new();
        for &v in &audited {
            let depths = oracle_depths(v, &sources);
            let mut hidden: Vec<(VersionId, usize)> = depths
                .iter()
                .filter(|(u, _)| !visible(**u))
                .map(|(u, d)| (*u, *d))
                .collect();
            hidden.sort_by_key(|&(u, d)| (d, u));
            let visible_count = depths.keys().filter(|u| visible(**u)).count();
            if !hidden.is_empty() {
                expected.push((v, hidden, visible_count));
            }
        }
        let got: Vec<Expected> = found
            .iter()
            .map(|c| (
                c.conclusion.version,
                c.hidden.iter().map(|p| (p.source.version, p.depth)).collect(),
                c.visible_premises,
            ))
            .collect();
        prop_assert_eq!(got, expected);
        for c in &found {
            prop_assert!(scope_mask[ns_mask[index(c.conclusion)]]);
            prop_assert!(c.hidden.iter().all(|p| !scope_mask[ns_mask[index(p.source)]]));
        }
    }
}
