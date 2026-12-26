use std::collections::BTreeSet;

use proptest::prelude::*;

use super::super::SeedRowIterator;
use super::*;
use crate::api::transaction::WriteOps;
use crate::core::PropertyMap;
use crate::core::error::{Error, QueryError, TemporalError};
use crate::core::namespace::{Namespace, NamespaceScope};
use crate::core::property::PropertyMapBuilder;
use crate::query::builder::{Query, QueryBuilder};
use crate::query::ir::{QueryOp, TraversalDepth};
use crate::{AletheiaDB, query::plan::TemporalContext};

/// A label that no test interns.
const UNKNOWN: &str = "range_traversal_label_never_interned";

fn props(name: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("n", name).build()
}

fn node(db: &AletheiaDB, name: &str) -> NodeId {
    db.create_node_with_valid_time("P", props(name), Some(1.into()))
        .unwrap()
}

/// An edge `label` valid over `[from, to)`, or from `from` on.
fn edge(
    db: &AletheiaDB,
    label: &str,
    (source, target): (NodeId, NodeId),
    from: i64,
    to: Option<i64>,
) -> EdgeId {
    let id = db
        .create_edge_with_valid_time(source, target, label, props(label), Some(from.into()))
        .unwrap();
    if let Some(to) = to {
        db.retract_edge(id, to.into()).unwrap();
    }
    id
}

fn hop(direction: Direction, label: Option<&str>, depth: TraversalDepth) -> QueryOp {
    let label = label.map(str::to_string);
    match direction {
        Direction::Outgoing => QueryOp::TraverseOut { label, depth },
        Direction::Incoming => QueryOp::TraverseIn { label, depth },
        Direction::Both => QueryOp::TraverseBoth { label, depth },
    }
}

fn out(label: &str) -> QueryOp {
    hop(Direction::Outgoing, Some(label), TraversalDepth::Exact(1))
}

/// A hop over the edges with any of `labels`.
fn any_of(direction: Direction, labels: &[&str], depth: TraversalDepth) -> QueryOp {
    QueryOp::TraverseAnyOf {
        direction,
        labels: labels.iter().map(ToString::to_string).collect(),
        depth,
    }
}

/// A query from `start` through `hops`, at the time `context`.
fn query(start: NodeId, hops: &[QueryOp], context: TemporalContext) -> Query {
    let mut query = QueryBuilder::new().start(start).build();
    query.ops.extend_from_slice(hops);
    query.temporal_context = Some(context);
    query
}

fn between(start: i64, end: i64) -> TemporalContext {
    TemporalContext::valid_time_between(TimeRange::new(start.into(), end.into()).unwrap())
}

fn rows(db: &AletheiaDB, query: Query) -> Vec<QueryRow> {
    db.execute_query(query)
        .unwrap()
        .collect::<Result<_>>()
        .unwrap()
}

fn name(row: &QueryRow) -> String {
    match &row.entity {
        EntityResult::Null => "null".to_string(),
        entity => entity
            .as_node()
            .and_then(|n| n.properties.get("n"))
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string(),
    }
}

fn names(db: &AletheiaDB, query: Query) -> Vec<String> {
    let mut names: Vec<_> = rows(db, query).iter().map(name).collect();
    names.sort();
    names
}

/// A hop over several labels (`[:A|B]`) follows each of them in the range, and
/// no other edge.
#[test]
fn a_hop_follows_every_label_it_names() {
    let db = AletheiaDB::new().unwrap();
    let [a, b, c, d] = ["a", "b", "c", "d"].map(|n| node(&db, n));
    edge(&db, "E", (a, b), 100, Some(200));
    edge(&db, "F", (a, c), 150, Some(300));
    edge(&db, "G", (a, d), 100, None);

    type Names = &'static [&'static str];
    let one = TraversalDepth::Exact(1);
    let cases: [(Names, (i64, i64), Names); 6] = [
        (&["E", "F"], (100, 300), &["b", "c"]),
        (&["E", "F"], (100, 120), &["b"]),
        (&["E", "F"], (250, 260), &["c"]),
        (&["F", UNKNOWN], (100, 300), &["c"]),
        (&[UNKNOWN], (100, 300), &[]),
        (&[], (100, 300), &["b", "c", "d"]),
    ];
    for (labels, (start, end), want) in cases {
        let hop = any_of(Direction::Outgoing, labels, one);
        let found = names(&db, query(a, &[hop], between(start, end)));
        assert_eq!(found, want, "{labels:?} [{start}, {end})");
    }
    let hop = any_of(Direction::Incoming, &["E", "F"], one);
    assert_eq!(names(&db, query(c, &[hop], between(100, 300))), ["a"]);
}

/// Issue #4149: Alice knew Bob over [100, 200) and knows Carol from 500.
#[test]
fn a_range_follows_the_edges_valid_in_it() {
    let db = AletheiaDB::new().unwrap();
    let [alice, bob, carol] = ["alice", "bob", "carol"].map(|n| node(&db, n));
    edge(&db, "KNOWS", (alice, bob), 100, Some(200));
    edge(&db, "KNOWS", (alice, carol), 500, None);

    let cases: [((i64, i64), &[&str]); 8] = [
        ((120, 150), &["bob"]),
        ((300, 400), &[]),
        ((600, 700), &["carol"]),
        ((150, 600), &["bob", "carol"]),
        // `[start, end)` on both sides.
        ((50, 100), &[]),
        ((50, 101), &["bob"]),
        ((200, 500), &[]),
        // An empty range holds no instant.
        ((150, 150), &[]),
    ];
    for ((start, end), want) in cases {
        for op in [
            out("KNOWS"),
            hop(Direction::Both, None, TraversalDepth::Exact(1)),
            hop(
                Direction::Outgoing,
                Some("KNOWS"),
                TraversalDepth::Range { min: 1, max: 3 },
            ),
        ] {
            let found = names(
                &db,
                query(alice, std::slice::from_ref(&op), between(start, end)),
            );
            assert_eq!(found, want, "[{start}, {end}) {op:?}");
        }
    }
    let incoming = hop(Direction::Incoming, Some("KNOWS"), TraversalDepth::Exact(1));
    assert_eq!(
        names(
            &db,
            query(bob, std::slice::from_ref(&incoming), between(120, 150))
        ),
        ["alice"]
    );
    assert!(names(&db, query(bob, &[incoming], between(300, 400))).is_empty());
    // A label no edge has.
    let unknown = out(UNKNOWN);
    assert!(names(&db, query(alice, &[unknown], between(1, 900))).is_empty());
}

/// Two edges that are never valid together do not make a path.
#[test]
fn a_path_needs_one_instant_for_all_its_edges() {
    let db = AletheiaDB::new().unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|n| node(&db, n));
    edge(&db, "E", (a, b), 100, Some(200));
    edge(&db, "E", (b, c), 300, None);

    let two_hops = [out("E"), out("E")];
    let exact = [hop(
        Direction::Outgoing,
        Some("E"),
        TraversalDepth::Exact(2),
    )];
    assert!(names(&db, query(a, &two_hops, between(1, 900))).is_empty());
    assert!(names(&db, query(a, &exact, between(1, 900))).is_empty());

    // A second a->b edge that meets b->c makes the path valid.
    edge(&db, "E", (a, b), 400, Some(500));
    assert_eq!(
        names(&db, query(a, &[out("E")], between(1, 900))),
        ["b", "b"]
    );
    assert_eq!(names(&db, query(a, &two_hops, between(1, 900))), ["c"]);
    assert_eq!(names(&db, query(a, &exact, between(1, 900))), ["c"]);
    assert!(names(&db, query(a, &two_hops, between(1, 400))).is_empty());
}

/// A target updated inside the range gives one row per state it had there.
#[test]
fn each_target_state_in_the_range_is_a_row() {
    let db = AletheiaDB::new().unwrap();
    let (a, b) = (node(&db, "a"), node(&db, "b1"));
    db.update_node_with_valid_time(b, props("b2"), Some(300.into()))
        .unwrap();
    let e = edge(&db, "E", (a, b), 100, Some(400));

    // The row's time and path are kept only with provenance.
    let mut with_provenance = query(a, &[out("E")], between(1, 900));
    with_provenance.hints.include_provenance = true;
    let found = rows(&db, with_provenance);
    let path = [EntityId::Node(a), EntityId::Edge(e), EntityId::Node(b)];
    assert!(found.iter().all(|r| r.path.as_deref() == Some(&path[..])));
    let states: Vec<_> = found.iter().map(|r| (name(r), r.timestamp)).collect();
    let state = |n: &str, t: i64| (n.to_string(), Some(t.into()));
    assert_eq!(states, [state("b1", 1), state("b2", 300)]);
    assert_eq!(names(&db, query(a, &[out("E")], between(1, 200))), ["b1"]);
    assert_eq!(names(&db, query(a, &[out("E")], between(350, 900))), ["b2"]);
}

/// `OPTIONAL MATCH` keeps a row with no hop in the range, as null.
#[test]
fn an_optional_hop_reads_the_range() {
    let db = AletheiaDB::new().unwrap();
    let (a, b) = (node(&db, "a"), node(&db, "b"));
    edge(&db, "E", (a, b), 100, Some(200));
    edge(&db, "E", (a, a), 700, None);

    let optional = [QueryOp::Optional {
        ops: vec![out("E")],
    }];
    assert_eq!(names(&db, query(a, &optional, between(120, 150))), ["b"]);
    assert_eq!(names(&db, query(a, &optional, between(300, 400))), ["null"]);
}

/// A lookup by id gives the states in the range, and no row outside it.
#[test]
fn a_lookup_by_id_reads_the_range() {
    let db = AletheiaDB::new().unwrap();
    let id = db
        .create_node_with_valid_time("P", props("old"), Some(100.into()))
        .unwrap();
    db.update_node_with_valid_time(id, props("new"), Some(300.into()))
        .unwrap();

    assert!(names(&db, query(id, &[], between(1, 100))).is_empty());
    assert_eq!(names(&db, query(id, &[], between(100, 200))), ["old"]);
    assert_eq!(
        names(&db, query(id, &[], between(200, 400))),
        ["new", "old"]
    );
    assert_eq!(names(&db, query(id, &[], between(300, 400))), ["new"]);
}

/// An explicit transaction time goes with the range: a fact recorded later is
/// not seen.
#[test]
fn a_range_is_read_at_the_given_transaction_time() {
    let db = AletheiaDB::new().unwrap();
    let (a, b) = (node(&db, "a"), node(&db, "b"));
    std::thread::sleep(std::time::Duration::from_millis(2));
    let before = crate::core::temporal::time::now();
    std::thread::sleep(std::time::Duration::from_millis(2));
    edge(&db, "E", (a, b), 100, None);

    let mut context = between(1, 900);
    assert_eq!(names(&db, query(a, &[out("E")], context.clone())), ["b"]);
    context.transaction_time_as_of = Some(before);
    assert!(names(&db, query(a, &[out("E")], context.clone())).is_empty());
    assert_eq!(names(&db, query(a, &[], context)), ["a"]);
}

/// A transaction-time range has no lowering. It is refused, not answered from
/// the current state.
#[test]
fn a_transaction_time_range_is_refused() {
    let db = AletheiaDB::new().unwrap();
    let a = node(&db, "a");
    let range = TimeRange::new(1.into(), 900.into()).unwrap();
    for hops in [&[][..], &[out("E")]] {
        let context = TemporalContext::transaction_time_between(range);
        assert!(matches!(
            db.execute_query(query(a, hops, context)),
            Err(Error::Query(QueryError::UnsupportedFeature { .. }))
        ));
    }
}

/// With an edge variable, each edge state in the range is a row, and the edge
/// condition reads that state.
#[test]
fn a_bound_edge_is_the_edge_of_the_range() {
    let db = AletheiaDB::new().unwrap();
    let (a, b) = (node(&db, "a"), node(&db, "b"));
    let first = edge(&db, "E", (a, b), 100, None);
    db.update_edge_with_valid_time(first, props("changed"), Some(300.into()))
        .unwrap();
    db.retract_edge(first, 400.into()).unwrap();
    edge(&db, "E", (a, b), 600, None);

    let run = |start: i64, end: i64, condition: &str| {
        let q = format!(
            "BETWEEN {start} AND {end} MATCH (x:P {{n: \"a\"}})-[r:E]->(y) \
             WHERE r.n = \"{condition}\" RETURN y"
        );
        db.execute_aql(&q).unwrap().count()
    };
    assert_eq!(run(1, 900, "E"), 2);
    assert_eq!(run(1, 900, "changed"), 1);
    assert_eq!(run(1, 300, "changed"), 0);
    assert_eq!(run(400, 600, "E"), 0);
    assert_eq!(run(350, 700, "E"), 1);
}

/// A single hop gives one row per edge state, whether or not the query reads
/// the edge. A variable-length hop gives each target state once (Issue #4100).
#[test]
fn a_single_hop_gives_a_row_per_edge() {
    let db = AletheiaDB::new().unwrap();
    let (a, b) = (node(&db, "a"), node(&db, "b"));
    edge(&db, "E", (a, b), 100, Some(200));
    let second = edge(&db, "E", (a, b), 150, None);
    edge(&db, "E", (a, a), 100, None);

    let count = |hop: &str, tail: &str, (start, end): (i64, i64)| {
        let q =
            format!("BETWEEN {start} AND {end} MATCH (x:P {{n: \"a\"}}){hop}(y) {tail} RETURN y");
        db.execute_aql(&q).unwrap().count()
    };
    let always_true = "WHERE r.n = \"E\"";
    for (hop, range, want) in [
        ("-[r:E]->", (1, 900), 3),
        ("-[r:E]->", (100, 150), 2),
        // An undirected hop crosses the self-loop once.
        ("-[r:E]-", (1, 900), 3),
        ("<-[r:E]-", (1, 900), 1),
    ] {
        assert_eq!(count(hop, "", range), want, "{hop} {range:?}");
        assert_eq!(count(hop, always_true, range), want, "{hop} {range:?}");
    }
    // The start node is reached at depth 0, so only `b` is left.
    assert_eq!(count("-[:E*1..2]->", "", (1, 900)), 1);

    db.update_edge_with_valid_time(second, props("E"), Some(300.into()))
        .unwrap();
    assert_eq!(count("-[r:E]->", "", (1, 900)), 4);
    assert_eq!(count("-[r:E]->", always_true, (1, 900)), 4);
}

/// A minimum depth of 0 gives the start node too, in each state it has in the
/// range (Issue #4202).
#[test]
fn a_minimum_of_zero_includes_the_start_node() {
    type Case = (&'static str, usize, (i64, i64), &'static [&'static str]);

    let db = AletheiaDB::new().unwrap();
    let (a, b) = (node(&db, "a1"), node(&db, "b"));
    db.update_node_with_valid_time(a, props("a2"), Some(300.into()))
        .unwrap();
    edge(&db, "E", (a, b), 100, Some(200));
    // A cycle does not give the start node again.
    edge(&db, "E", (b, a), 100, Some(200));

    let from_zero = |label, max| {
        let depth = TraversalDepth::Range { min: 0, max };
        hop(Direction::Outgoing, Some(label), depth)
    };
    let cases: [Case; 6] = [
        ("E", 0, (1, 900), &["a1", "a2"]),
        ("E", 3, (100, 200), &["a1", "b"]),
        ("E", 3, (200, 300), &["a1"]),
        ("E", 3, (300, 900), &["a2"]),
        ("E", 3, (1, 900), &["a1", "a2", "b"]),
        (UNKNOWN, 2, (100, 200), &["a1"]),
    ];
    for (label, max, (start, end), want) in cases {
        let op = from_zero(label, max);
        let optional = QueryOp::Optional {
            ops: vec![op.clone()],
        };
        for op in [op, optional] {
            let found = names(&db, query(a, &[op], between(start, end)));
            assert_eq!(found, want, "{label}*0..{max} [{start}, {end})");
        }
    }
}

/// The hops of one pattern cross an edge once. A new clause may cross it again
/// (Issue #4100).
#[test]
fn a_pattern_crosses_an_edge_once() {
    let db = AletheiaDB::new().unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|n| node(&db, n));
    edge(&db, "E", (a, b), 100, Some(300));
    edge(&db, "E", (c, b), 200, None);

    let one = TraversalDepth::Exact(1);
    let back = hop(Direction::Incoming, Some("E"), one);
    let far = hop(
        Direction::Incoming,
        Some("E"),
        TraversalDepth::Range { min: 1, max: 2 },
    );
    let run = |hops: &[QueryOp], start, end| names(&db, query(a, hops, between(start, end)));

    let there_and_back = [out("E"), back.clone()];
    assert_eq!(run(&there_and_back, 1, 900), ["c"]);
    assert!(run(&there_and_back, 100, 200).is_empty());
    // A variable-length hop skips the earlier edge too.
    assert_eq!(run(&[out("E"), far], 1, 900), ["c"]);
    assert!(run(&[out("E"), back.clone(), out("E")], 1, 900).is_empty());

    let optional = |ops: &[QueryOp]| QueryOp::Optional { ops: ops.to_vec() };
    assert_eq!(run(&[optional(&there_and_back)], 1, 900), ["c"]);
    assert_eq!(run(&[optional(&there_and_back)], 100, 200), ["null"]);
    assert_eq!(run(&[out("E"), optional(&[back])], 1, 900), ["a", "c"]);

    // A variable-length hop passes the earlier edge on: it comes back to `a`,
    // and the last hop does not cross a->b again. Only c->b is left.
    edge(&db, "F", (c, a), 100, None);
    let around = hop(
        Direction::Both,
        None,
        TraversalDepth::Range { min: 1, max: 2 },
    );
    assert_eq!(run(&[out("E"), around, out("E")], 1, 900), ["b"]);
}

/// A traversal does not cross an edge or node outside the namespace scope.
#[test]
fn a_range_traversal_stays_in_the_namespace_scope() {
    let db = AletheiaDB::new().unwrap();
    let private = Namespace::new("range_private").unwrap();
    let a = node(&db, "a");
    let b = node(&db, "b");
    let hidden = db
        .create_node_in_namespace("P", props("hidden"), private.as_str())
        .unwrap();
    let now = crate::core::temporal::time::now().wallclock();
    edge(&db, "E", (a, b), now, None);
    edge(&db, "E", (a, hidden), now, None);

    let scoped = |scope: NamespaceScope| {
        let mut q = query(a, &[out("E")], between(1, now + 1_000_000));
        q.scope = Some(scope);
        names(&db, q)
    };
    assert_eq!(scoped(NamespaceScope::All), ["b", "hidden"]);
    assert_eq!(scoped(NamespaceScope::Single(Namespace::default())), ["b"]);

    // An `OPTIONAL MATCH` hop has the same boundary.
    let optional = QueryOp::Optional {
        ops: vec![out("E")],
    };
    let mut q = query(a, &[optional], between(1, now + 1_000_000));
    q.scope = Some(NamespaceScope::Single(Namespace::default()));
    assert_eq!(names(&db, q), ["b"]);
}

/// The search checks the deadline itself, because it can run long before its
/// first row.
#[test]
fn a_range_traversal_stops_at_the_deadline() {
    let db = AletheiaDB::new().unwrap();
    let (a, b) = (node(&db, "a"), node(&db, "b"));
    edge(&db, "E", (a, b), 100, None);
    let traversal = || {
        let hops = RangeHops {
            direction: Direction::Outgoing,
            labels: Vec::new(),
            min_depth: 1,
            max_depth: 1,
            valid_range: TimeRange::new(1.into(), 900.into()).unwrap(),
            transaction_time: crate::core::temporal::time::now(),
        };
        // An id-only row starts from every state of its node.
        let seed = QueryRow::from_entity(EntityResult::NodeId(a));
        RangeTraversalIterator::new(
            Box::new(SeedRowIterator::new(seed)),
            hops,
            Arc::clone(&db.current),
            Arc::clone(&db.historical),
        )
    };
    let mut in_time = traversal();
    assert_eq!(name(&in_time.next().unwrap().unwrap()), "b");
    assert!(in_time.next().is_none());

    let past = DeadlinePoll::new(std::time::Instant::now(), None);
    let mut late = traversal().with_deadline_poll(Some(past));
    assert!(matches!(
        late.next(),
        Some(Err(Error::Query(QueryError::ResourceExhausted { .. })))
    ));
    assert!(late.next().is_none());
}

// ---------------------------------------------------------------------------
// Oracle: BETWEEN is the union of AS OF over every instant of the range.
// ---------------------------------------------------------------------------

const LAST: i64 = 12;
const NODES: usize = 4;

#[derive(Debug, Clone)]
enum Write {
    AddEdge(usize, usize, bool, i64),
    UpdateNode(usize, i64),
    UpdateEdge(usize, i64),
    RetractEdge(usize, i64),
    RetractNode(usize, i64),
    DeleteEdge(usize),
}

fn write() -> impl Strategy<Value = Write> {
    let time = 1..LAST;
    let n = 0..NODES;
    let e = 0..8usize;
    prop_oneof![
        6 => (n.clone(), n.clone(), any::<bool>(), time.clone())
            .prop_map(|(a, b, l, t)| Write::AddEdge(a, b, l, t)),
        2 => (n.clone(), time.clone()).prop_map(|(n, t)| Write::UpdateNode(n, t)),
        2 => (e.clone(), time.clone()).prop_map(|(e, t)| Write::UpdateEdge(e, t)),
        3 => (e.clone(), time.clone()).prop_map(|(e, t)| Write::RetractEdge(e, t)),
        1 => (n, time).prop_map(|(n, t)| Write::RetractNode(n, t)),
        1 => e.prop_map(Write::DeleteEdge),
    ]
}

/// Apply `writes`. A write the database refuses (an entity that is gone, or a
/// time it does not accept) changes nothing, so it is skipped.
fn build(writes: &[Write]) -> (AletheiaDB, Vec<NodeId>) {
    let db = AletheiaDB::new().unwrap();
    let nodes: Vec<_> = (0..NODES).map(|i| node(&db, &format!("n{i}"))).collect();
    let mut edges = Vec::new();
    for (i, write) in writes.iter().enumerate() {
        let state = props(&format!("w{i}"));
        let pick = |e: usize| edges.get(e).copied();
        match *write {
            Write::AddEdge(a, b, label, t) => {
                let label = if label { "E" } else { "F" };
                if let Ok(id) =
                    db.create_edge_with_valid_time(nodes[a], nodes[b], label, state, Some(t.into()))
                {
                    edges.push(id);
                }
            }
            Write::UpdateNode(n, t) => {
                let _ = db.update_node_with_valid_time(nodes[n], state, Some(t.into()));
            }
            Write::UpdateEdge(e, t) => {
                let _ = pick(e).map(|id| db.update_edge_with_valid_time(id, state, Some(t.into())));
            }
            Write::RetractEdge(e, t) => {
                let _ = pick(e).map(|id| db.retract_edge(id, t.into()));
            }
            Write::RetractNode(n, t) => {
                let _ = db.retract_node_detach(nodes[n], t.into());
            }
            Write::DeleteEdge(e) => {
                let _ = pick(e).map(|id| db.write(|tx| tx.delete_edge(id)));
            }
        }
    }
    (db, nodes)
}

/// The target version of each row and, if every hop is a single hop, the path
/// of the last one. The path to a target of a longer hop is any of several.
fn found(rows: &[QueryRow], hops: &[QueryOp]) -> BTreeSet<(VersionId, String)> {
    let longer = |op: &QueryOp| {
        matches!(op, QueryOp::TraverseOut { depth, .. }
            | QueryOp::TraverseIn { depth, .. }
            | QueryOp::TraverseBoth { depth, .. }
            | QueryOp::TraverseAnyOf { depth, .. }
            if *depth != TraversalDepth::Exact(1))
    };
    let with_path = !hops.iter().any(longer);
    rows.iter()
        .map(|row| {
            let path = row.path.as_ref().filter(|_| with_path);
            let version = row.entity.as_node().unwrap().current_version;
            (version, format!("{path:?}"))
        })
        .collect()
}

/// A query whose rows keep their path.
fn with_path(start: NodeId, hops: &[QueryOp], context: TemporalContext) -> Query {
    let mut query = query(start, hops, context);
    query.hints.include_provenance = true;
    query
}

/// What `AS OF` finds at the valid time `t`. The start node may not be valid
/// then, which a lookup reports as an error.
fn as_of(
    db: &AletheiaDB,
    start: NodeId,
    hops: &[QueryOp],
    t: i64,
) -> BTreeSet<(VersionId, String)> {
    let context = TemporalContext::as_of_valid_time(t.into());
    let rows: Result<Vec<_>> = db
        .execute_query(with_path(start, hops, context))
        .and_then(|rows| rows.collect());
    match rows {
        Ok(rows) => found(&rows, hops),
        Err(Error::Temporal(TemporalError::NodeNotFoundAtTime { .. })) => BTreeSet::new(),
        Err(error) => panic!("{error}"),
    }
}

fn patterns() -> Vec<Vec<QueryOp>> {
    let range = |min, max| TraversalDepth::Range { min, max };
    let mut patterns = vec![vec![]];
    for direction in [Direction::Outgoing, Direction::Incoming, Direction::Both] {
        let one = |label| hop(direction, label, TraversalDepth::Exact(1));
        patterns.extend([
            vec![one(Some("E"))],
            vec![one(None)],
            vec![one(Some("E")), one(Some("F"))],
            vec![one(None), one(None)],
            vec![
                one(None),
                hop(Direction::Both, None, TraversalDepth::Exact(1)),
            ],
            vec![any_of(direction, &["E", UNKNOWN], TraversalDepth::Exact(1))],
            vec![any_of(direction, &["F", "E", "F"], range(1, 3))],
            vec![hop(direction, None, range(1, 3))],
            vec![hop(direction, None, range(2, 3))],
            vec![hop(direction, Some("E"), range(0, 2))],
            vec![hop(direction, Some(UNKNOWN), range(0, 1)), one(None)],
            vec![one(None), hop(direction, None, range(0, 1)), one(None)],
        ]);
    }
    patterns
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// For random histories, a pattern under `BETWEEN` finds a target state
    /// through an edge if and only if `AS OF` does so at some instant of the
    /// range.
    #[test]
    fn between_is_the_union_of_as_of(
        writes in prop::collection::vec(write(), 1..14),
        bounds in (0..=LAST, 0..=LAST),
        start in 0..NODES,
    ) {
        let (db, nodes) = build(&writes);
        let (from, to) = (bounds.0.min(bounds.1), bounds.0.max(bounds.1));
        for hops in patterns() {
            let want: BTreeSet<_> = (from..to)
                .flat_map(|t| as_of(&db, nodes[start], &hops, t))
                .collect();
            let rows = rows(&db, with_path(nodes[start], &hops, between(from, to)));
            let got = found(&rows, &hops);
            prop_assert_eq!(&got, &want, "[{}, {}) {:?}", from, to, &hops);
        }
    }
}
