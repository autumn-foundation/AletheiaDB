use super::*;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::error::{Error, QueryError};
use crate::core::id::{EdgeId, EntityId, NodeId};
use crate::core::lineage::LineageRef;
use crate::core::property::PropertyMap;
use crate::core::provenance::Provenance;
use crate::core::temporal::time;
use proptest::prelude::*;

fn opts(confidence: f64) -> WriteRequestOptions {
    WriteRequestOptions::new().with_provenance(
        Provenance::builder()
            .confidence(confidence)
            .build()
            .unwrap(),
    )
}

/// Create a node with a declared confidence, derived from `sources`.
fn mk(db: &AletheiaDB, confidence: f64, sources: &[LineageRef]) -> LineageRef {
    let (node_id, version) = db
        .create_node_with_options_and_lineage("Fact", PropertyMap::new(), opts(confidence), sources)
        .unwrap();
    LineageRef::new(node_id, version)
}

/// Correct `fact`, recording `sources` as the new version's justification.
fn correct(db: &AletheiaDB, fact: LineageRef, sources: &[LineageRef]) -> LineageRef {
    let version = db
        .update_node_with_lineage(node(fact), PropertyMap::new(), sources)
        .unwrap();
    LineageRef::new(fact.entity, version)
}

fn node(reference: LineageRef) -> NodeId {
    match reference.entity {
        EntityId::Node(id) => id,
        EntityId::Edge(_) => panic!("fixture creates nodes only"),
    }
}

fn reach(db: &AletheiaDB, roots: &[LineageRef]) -> TrustReach {
    db.trust_dependents(&TrustReachQuery::new(roots.iter().map(|r| r.entity)))
        .unwrap()
}

fn facts(reach: &TrustReach) -> Vec<EntityId> {
    reach.dependents.iter().map(|d| d.fact).collect()
}

fn dependent(reach: &TrustReach, fact: LineageRef) -> TrustDependent {
    *reach
        .dependents
        .iter()
        .find(|d| d.fact == fact.entity)
        .unwrap_or_else(|| panic!("{:?} not in {reach:#?}", fact.entity))
}

// ---- happy path ----

#[test]
fn a_direct_conclusion_reads_its_source() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, 0.9, &[]);
    let summary = mk(&db, 0.5, &[source]);

    let reach = reach(&db, &[source]);

    let d = dependent(&reach, summary);
    assert_eq!(d.depth, 1);
    assert_eq!(d.via, source.entity);
    assert_eq!(d.head, summary);
    assert_eq!(reach.dependents.len(), 1);
    assert!(!reach.truncated);
}

#[test]
fn a_chain_reports_depth_and_predecessor() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, 0.9, &[]);
    let mid = mk(&db, 0.9, &[source]);
    let top = mk(&db, 0.9, &[mid]);

    let reach = reach(&db, &[source]);

    assert_eq!(facts(&reach), vec![mid.entity, top.entity]);
    let d = dependent(&reach, top);
    assert_eq!(d.depth, 2);
    assert_eq!(d.via, mid.entity);
}

/// Issue #4042: `C` cites `B@v1`; `B` is corrected with `A` as its
/// justification. Trust runs `C -> B@v2 -> A`, so `C` reads `A`, although no
/// version-pinned lineage walk from `A` reaches `C`.
#[test]
fn a_conclusion_behind_a_correction_reads_the_new_justification() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, 0.9, &[]);
    let b = mk(&db, 0.8, &[]);
    let c = mk(&db, 0.8, &[b]);
    let b2 = correct(&db, b, &[a]);

    let pinned: Vec<EntityId> = db
        .downstream_lineage(a, LineageQueryOptions::new())
        .entries
        .iter()
        .map(|e| e.reference.entity)
        .collect();
    assert!(
        !pinned.contains(&c.entity),
        "the version-pinned walk misses C"
    );

    let reach = reach(&db, &[a]);

    assert_eq!(facts(&reach), vec![b.entity, c.entity]);
    assert_eq!(dependent(&reach, b).head, b2);
    let d = dependent(&reach, c);
    assert_eq!(d.depth, 2);
    assert_eq!(d.via, b.entity);
}

/// The other half of the gap: `B@v1` was derived from `A`, but `B`'s head no
/// longer is. The evaluator never reads `A` for `B` or `C`, so neither depends
/// on it, although the version-pinned walk lists both.
#[test]
fn a_superseded_justification_is_no_longer_read() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, 0.9, &[]);
    let other = mk(&db, 0.7, &[]);
    let b = mk(&db, 0.8, &[a]);
    let _c = mk(&db, 0.8, &[b]);
    correct(&db, b, &[other]);

    assert!(reach(&db, &[a]).dependents.is_empty());
    let from_other = reach(&db, &[other]);
    assert_eq!(from_other.dependents.len(), 2);
}

#[test]
fn several_roots_keep_the_minimum_depth_and_smallest_predecessor() {
    let db = AletheiaDB::new().unwrap();
    let x = mk(&db, 0.9, &[]);
    let y = mk(&db, 0.9, &[]);
    let mid = mk(&db, 0.9, &[x]);
    let top = mk(&db, 0.9, &[mid, y]);

    let reach = reach(&db, &[x, y]);

    let d = dependent(&reach, top);
    assert_eq!(d.depth, 1, "top reads y directly");
    assert_eq!(d.via, y.entity);
    // Two first-level parents: the smaller entity id is the predecessor.
    let both = mk(&db, 0.9, &[y, x]);
    let d = dependent(&self::reach(&db, &[x, y]), both);
    assert_eq!(d.via, x.entity.min(y.entity));
}

#[test]
fn roots_are_never_their_own_dependents() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, 0.9, &[]);
    let summary = mk(&db, 0.9, &[source]);

    let reach = reach(&db, &[source, summary]);

    assert!(reach.dependents.is_empty());
}

// ---- edge cases ----

#[test]
fn a_deleted_intermediate_stops_the_walk() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, 0.9, &[]);
    let mid = mk(&db, 0.9, &[source]);
    let _top = mk(&db, 0.9, &[mid]);
    db.write(|tx| tx.delete_node(node(mid))).unwrap();

    // The evaluator stops at the deleted fact (0.0, dominating) and never
    // reads its sources, so nothing reads `source` any more.
    assert!(reach(&db, &[source]).dependents.is_empty());
}

#[test]
fn a_retracted_conclusion_is_not_a_dependent() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, 0.9, &[]);
    let summary = mk(&db, 0.9, &[source]);
    db.retract_node(node(summary), time::now()).unwrap();

    assert!(reach(&db, &[source]).dependents.is_empty());
}

#[test]
fn max_depth_bounds_the_walk_and_sets_truncated() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, 0.9, &[]);
    let mid = mk(&db, 0.9, &[source]);
    let _top = mk(&db, 0.9, &[mid]);

    let shallow = db
        .trust_dependents(&TrustReachQuery::new([source.entity]).with_max_depth(1))
        .unwrap();
    assert_eq!(facts(&shallow), vec![mid.entity]);
    assert!(shallow.truncated);

    let exact = db
        .trust_dependents(&TrustReachQuery::new([source.entity]).with_max_depth(2))
        .unwrap();
    assert_eq!(exact.dependents.len(), 2);
    assert!(!exact.truncated, "nothing was left unvisited");
}

#[test]
fn as_of_sees_the_graph_before_the_correction() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, 0.9, &[]);
    let b = mk(&db, 0.8, &[]);
    let c = mk(&db, 0.8, &[b]);
    let before = time::now();
    correct(&db, b, &[a]);

    let then = db
        .trust_dependents(&TrustReachQuery::new([a.entity]).with_as_of(before))
        .unwrap();
    assert!(then.dependents.is_empty());
    assert_eq!(facts(&reach(&db, &[a])), vec![b.entity, c.entity]);
}

#[test]
fn a_head_following_cycle_terminates() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, 0.9, &[]);
    let b = mk(&db, 0.9, &[a]);
    correct(&db, a, &[b]); // a@v2 <- b <- a@v1: an entity-level cycle

    let from_a = reach(&db, &[a]);
    assert_eq!(facts(&from_a), vec![b.entity]);
    let from_b = reach(&db, &[b]);
    assert_eq!(facts(&from_b), vec![a.entity]);
}

#[test]
fn edges_are_facts_too() {
    let db = AletheiaDB::new().unwrap();
    let from = mk(&db, 0.9, &[]);
    let to = mk(&db, 0.9, &[]);
    let (edge, edge_version) = db
        .create_edge_with_options_and_lineage(
            node(from),
            node(to),
            "SUPPORTS",
            PropertyMap::new(),
            opts(0.9),
            &[from],
        )
        .unwrap();
    let edge_ref = LineageRef::new(edge, edge_version);
    let summary = mk(&db, 0.9, &[edge_ref]);

    let reach = reach(&db, &[from]);

    assert_eq!(facts(&reach), vec![EntityId::Edge(edge), summary.entity]);
    assert_eq!(dependent(&reach, summary).via, EntityId::Edge(edge));
    let from_edge = db
        .trust_dependents(&TrustReachQuery::new([EntityId::Edge(edge)]))
        .unwrap();
    assert_eq!(facts(&from_edge), vec![summary.entity]);
}

#[test]
fn trust_dependents_writes_nothing() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, 0.9, &[]);
    mk(&db, 0.9, &[source]);
    let records = db.lineage.len();

    reach(&db, &[source]);

    assert_eq!(db.lineage.len(), records);
}

// ---- errors ----

fn invalid_parameter(result: Result<TrustReach>) -> String {
    match result {
        Err(Error::Query(QueryError::InvalidParameter { parameter, .. })) => parameter,
        other => panic!("expected InvalidParameter, got {other:?}"),
    }
}

#[test]
fn bad_queries_are_invalid_arguments() {
    let db = AletheiaDB::new().unwrap();
    let source = mk(&db, 0.9, &[]);
    assert_eq!(
        invalid_parameter(db.trust_dependents(&TrustReachQuery::new([]))),
        "roots"
    );
    assert_eq!(
        invalid_parameter(
            db.trust_dependents(&TrustReachQuery::new([source.entity]).with_max_depth(0))
        ),
        "max_depth"
    );
}

#[test]
fn unknown_roots_are_errors() {
    let db = AletheiaDB::new().unwrap();
    let missing_node = EntityId::Node(NodeId::new(4242).unwrap());
    assert!(
        db.trust_dependents(&TrustReachQuery::new([missing_node]))
            .is_err()
    );
    let missing_edge = EntityId::Edge(EdgeId::new(4242).unwrap());
    assert!(
        db.trust_dependents(&TrustReachQuery::new([missing_edge]))
            .is_err()
    );
}

// ---- pure core: breadth-first levels vs a shortest-path oracle ----

fn n(i: u64) -> EntityId {
    EntityId::Node(NodeId::new(i).unwrap())
}

#[test]
fn reach_levels_on_an_empty_graph_is_empty() {
    let roots: BTreeSet<EntityId> = [n(1)].into_iter().collect();
    assert_eq!(
        reach_levels(&HashMap::new(), &roots, 3),
        (Vec::new(), false)
    );
}

/// Bellman-Ford style relaxation: the minimum hop count from any root.
fn oracle_depths(
    readers: &HashMap<EntityId, Vec<EntityId>>,
    roots: &BTreeSet<EntityId>,
) -> BTreeMap<EntityId, usize> {
    let mut dist: BTreeMap<EntityId, usize> = roots.iter().map(|r| (*r, 0)).collect();
    loop {
        let mut changed = false;
        let snapshot = dist.clone();
        for (from, d) in snapshot {
            for to in readers.get(&from).into_iter().flatten() {
                if dist.get(to).is_none_or(|old| *old > d + 1) {
                    dist.insert(*to, d + 1);
                    changed = true;
                }
            }
        }
        if !changed {
            return dist;
        }
    }
}

fn arb_graph()
-> impl Strategy<Value = (HashMap<EntityId, Vec<EntityId>>, BTreeSet<EntityId>, usize)> {
    (
        prop::collection::vec((1u64..12, 1u64..12), 0..30),
        prop::collection::btree_set(1u64..12, 1..3),
        1usize..6,
    )
        .prop_map(|(edges, roots, max_depth)| {
            let mut readers: HashMap<EntityId, Vec<EntityId>> = HashMap::new();
            for (from, to) in edges {
                readers.entry(n(from)).or_default().push(n(to));
            }
            for list in readers.values_mut() {
                list.sort_unstable();
                list.dedup();
            }
            (readers, roots.into_iter().map(n).collect(), max_depth)
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Every fact within `max_depth` of a root is reported once with its
    /// shortest distance; its predecessor reads-edge exists one level up;
    /// `truncated` is set iff some fact lies beyond `max_depth`.
    #[test]
    fn prop_reach_levels_matches_shortest_paths((readers, roots, max_depth) in arb_graph()) {
        let (found, truncated) = reach_levels(&readers, &roots, max_depth);
        let oracle = oracle_depths(&readers, &roots);

        let expected: BTreeMap<EntityId, usize> = oracle
            .iter()
            .filter(|(fact, depth)| !roots.contains(fact) && **depth <= max_depth)
            .map(|(f, d)| (*f, *d))
            .collect();
        let got: BTreeMap<EntityId, usize> = found.iter().map(|(f, d, _)| (*f, *d)).collect();
        prop_assert_eq!(got.len(), found.len(), "a fact was reported twice");
        prop_assert_eq!(&got, &expected);
        prop_assert_eq!(truncated, oracle.values().any(|d| *d > max_depth));

        for (fact, depth, via) in &found {
            prop_assert_eq!(oracle[via] + 1, *depth);
            prop_assert!(readers[via].contains(fact));
        }
        let order: Vec<(usize, EntityId)> = found.iter().map(|(f, d, _)| (*d, *f)).collect();
        let mut sorted = order.clone();
        sorted.sort_unstable();
        prop_assert_eq!(order, sorted);
    }
}

// ---- end to end: agreement with the trust evaluator ----

/// A random acyclic history: node `i` is created from sources `< i`, then
/// some nodes are corrected with new sources `< i`, and some are deleted.
#[derive(Debug, Clone)]
struct History {
    nodes: Vec<(f64, Vec<usize>)>,
    corrections: Vec<(usize, Vec<usize>)>,
    deleted: Vec<usize>,
    root: usize,
}

fn below(i: usize, picks: &[prop::sample::Index]) -> Vec<usize> {
    if i == 0 {
        return Vec::new();
    }
    let mut v: Vec<usize> = picks.iter().map(|p| p.index(i)).collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn arb_history() -> impl Strategy<Value = History> {
    (2usize..10).prop_flat_map(|count| {
        let node = (
            0.1f64..=1.0,
            prop::collection::vec(any::<prop::sample::Index>(), 0..3),
        );
        let correction = (
            any::<prop::sample::Index>(),
            prop::collection::vec(any::<prop::sample::Index>(), 0..3),
        );
        (
            prop::collection::vec(node, count),
            prop::collection::vec(correction, 0..4),
            prop::collection::vec(any::<prop::sample::Index>(), 0..2),
            any::<prop::sample::Index>(),
        )
            .prop_map(move |(raw, fixes, dels, root)| History {
                nodes: raw
                    .into_iter()
                    .enumerate()
                    .map(|(i, (c, s))| (c, below(i, &s)))
                    .collect(),
                corrections: fixes
                    .into_iter()
                    .map(|(target, s)| {
                        let t = target.index(count);
                        (t, below(t, &s))
                    })
                    .collect(),
                deleted: dels.iter().map(|d| d.index(count)).collect(),
                root: root.index(count),
            })
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Under weakest-link with every leaf confidence positive, a retracted
    /// input drives every fact that reads it, at any depth, to 0.0, and no
    /// other fact. So among live facts with positive confidence, the
    /// dependents of the root are exactly the facts the evaluator zeroes when
    /// the root is hypothetically retracted.
    #[test]
    fn prop_dependents_are_exactly_what_a_retraction_zeroes(history in arb_history()) {
        let db = AletheiaDB::new().unwrap();
        let mut refs: Vec<LineageRef> = Vec::new();
        for (confidence, sources) in &history.nodes {
            let sources: Vec<LineageRef> = sources.iter().map(|&s| refs[s]).collect();
            refs.push(mk(&db, *confidence, &sources));
        }
        for (target, sources) in &history.corrections {
            let sources: Vec<LineageRef> = sources.iter().map(|&s| refs[s]).collect();
            correct(&db, refs[*target], &sources);
        }
        for &gone in &history.deleted {
            if gone != history.root {
                let _ = db.write(|tx| tx.delete_node(node(refs[gone])));
            }
        }
        let root = refs[history.root];

        let reach = reach(&db, &[root]);
        let reached: BTreeSet<EntityId> = facts(&reach).into_iter().collect();
        for reference in &refs {
            if reference.entity == root.entity {
                continue;
            }
            let Some(head) = db.node_lineage_ref(node(*reference)) else { continue };
            let Ok((before, after, _)) =
                db.computed_confidence_if_retracted(head, &|e| e == root.entity)
            else {
                continue;
            };
            if before == 0.0 {
                continue; // already zero: a retraction cannot show the read
            }
            prop_assert_eq!(
                reached.contains(&reference.entity),
                after == 0.0,
                "fact {:?}: before {} after {}", reference.entity, before, after
            );
        }
    }
}
