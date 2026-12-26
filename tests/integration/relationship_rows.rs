//! Issue #4100: a single hop answers one row per matching edge.
//!
//! What the query reads must not change the row count. The model counts the
//! edges directly: parallel edges and self-loops each count, and the hops of
//! one pattern never cross the same edge twice.

use aletheiadb::AletheiaDB;
use aletheiadb::core::id::NodeId;
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};
use aletheiadb::core::temporal::time;
use aletheiadb::query::executor::QueryRow;
use proptest::prelude::*;

type Edges = Vec<(usize, usize)>;

const ARROWS: [(&str, &str); 3] = [("-", "->"), ("<-", "-"), ("-", "-")];

fn build(nodes: usize, edges: &Edges) -> (AletheiaDB, Vec<NodeId>) {
    let db = AletheiaDB::new().expect("db");
    let ids: Vec<NodeId> = (0..nodes)
        .map(|_| {
            db.create_node("P", PropertyMapBuilder::new().build())
                .expect("node")
        })
        .collect();
    for (s, t) in edges {
        let props = PropertyMapBuilder::new().insert("w", 1i64).build();
        db.create_edge(ids[*s], ids[*t], "K", props).expect("edge");
    }
    (db, ids)
}

fn aql(db: &AletheiaDB, q: &str) -> Vec<QueryRow> {
    db.execute_aql(q)
        .and_then(|r| r.collect_all())
        .unwrap_or_else(|e| panic!("{q}: {e}"))
}

fn count(rows: &[QueryRow]) -> usize {
    match rows[0].columns.as_deref() {
        Some([(_, PropertyValue::Int(n))]) => usize::try_from(*n).expect("count"),
        other => panic!("not a count row: {other:?}"),
    }
}

fn nodes(rows: &[QueryRow]) -> Vec<NodeId> {
    let mut out: Vec<NodeId> = rows.iter().filter_map(|r| r.entity.node_id()).collect();
    out.sort_unstable();
    out
}

/// The far node and edge index of each way to leave `from` over one edge.
fn steps(edges: &Edges, arrow: usize, from: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (i, &(s, t)) in edges.iter().enumerate() {
        let leaves = arrow != 1 && s == from;
        let enters = arrow != 0 && t == from;
        if leaves {
            out.push((t, i));
        }
        // An undirected hop sees a self-loop once.
        if enters && !(leaves && s == t) {
            out.push((s, i));
        }
    }
    out
}

/// The end node of each walk over `arrows` that uses no edge twice.
fn walks(n: usize, edges: &Edges, arrows: &[usize]) -> Vec<usize> {
    let mut walks: Vec<(usize, Vec<usize>)> = (0..n).map(|v| (v, Vec::new())).collect();
    for &arrow in arrows {
        walks = walks
            .iter()
            .flat_map(|(at, used)| {
                steps(edges, arrow, *at)
                    .into_iter()
                    .filter(|(_, e)| !used.contains(e))
                    .map(|(to, e)| (to, [used.as_slice(), &[e]].concat()))
                    .collect::<Vec<_>>()
            })
            .collect();
    }
    walks.into_iter().map(|(at, _)| at).collect()
}

fn chain(arrows: &[usize]) -> String {
    let mut out = "MATCH (n0:P)".to_string();
    for (i, &arrow) in arrows.iter().enumerate() {
        let (left, right) = ARROWS[arrow];
        out += &format!("{left}[:K]{right}(n{})", i + 1);
    }
    out
}

/// The three edges of the issue: two parallel, one self-loop.
#[test]
fn issue_4100_counts_every_edge() {
    let (db, _) = build(2, &vec![(0, 1), (0, 1), (0, 0)]);
    let m = "MATCH (a:P)-[r:K]->(b)";
    assert_eq!(count(&aql(&db, &format!("{m} RETURN COUNT(r)"))), 3);
    assert_eq!(count(&aql(&db, &format!("{m} RETURN COUNT(*)"))), 3);
    assert_eq!(
        count(&aql(&db, &format!("{m} WHERE r.w = 1 RETURN COUNT(r)"))),
        3
    );
    assert_eq!(aql(&db, &format!("{m} RETURN b")).len(), 3);
    assert_eq!(aql(&db, &format!("{m} RETURN b ORDER BY r.w")).len(), 3);
    assert_eq!(aql(&db, &format!("{m} RETURN DISTINCT b")).len(), 2);
}

#[cfg(feature = "cypher")]
#[test]
fn issue_4100_cypher_count_star() {
    let (db, _) = build(2, &vec![(0, 1), (0, 1), (0, 0)]);
    let rows = |q: &str| {
        db.execute_cypher(q)
            .and_then(|r| r.collect_all())
            .unwrap_or_else(|e| panic!("{q}: {e}"))
    };
    let m = "MATCH (a:P)-[r:K]->(b)";
    assert_eq!(count(&rows(&format!("{m} RETURN count(*)"))), 3);
    // The multi-variable evaluator agrees.
    assert_eq!(rows(&format!("{m} RETURN a, b")).len(), 3);
}

/// A self-loop is one edge, so a two-hop pattern cannot use it two times.
#[test]
fn a_pattern_does_not_cross_an_edge_twice() {
    let (db, _) = build(1, &vec![(0, 0)]);
    assert_eq!(aql(&db, "MATCH (a:P)-[:K]->(b) RETURN b").len(), 1);
    assert!(aql(&db, "MATCH (a:P)-[:K]->(b)-[:K]->(c) RETURN c").is_empty());
    let (db, _) = build(2, &vec![(0, 1)]);
    assert!(aql(&db, "MATCH (a:P)-[:K]->(b)<-[:K]-(c) RETURN c").is_empty());
}

/// A variable-length hop keeps one of the paths to a node, so its edges do not
/// block a later hop. The edges of a single hop before it still do.
#[test]
fn a_variable_length_hop_does_not_block_its_edges() {
    let (db, ids) = build(2, &vec![(0, 1)]);
    let rows = aql(&db, "MATCH (a:P)-[:K*1..2]->(b)<-[:K]-(c) RETURN c");
    assert_eq!(nodes(&rows), [ids[0]]);
    let q = "MATCH (a:P)-[:K]->(b)<-[:K*1..2]-(c) RETURN c";
    assert!(aql(&db, q).is_empty());
}

/// Each clause has its own relationship uniqueness.
#[cfg(feature = "cypher")]
#[test]
fn optional_match_may_cross_the_edge_of_the_match() {
    let (db, ids) = build(2, &vec![(0, 1)]);
    let rows = db
        .execute_cypher("MATCH (a:P)-[:K]->(b) OPTIONAL MATCH (b)<-[:K]-(c) RETURN c")
        .and_then(|r| r.collect_all())
        .expect("query");
    assert_eq!(nodes(&rows), [ids[0]]);
    // Inside one optional pattern, an edge is still used once.
    let rows = db
        .execute_cypher("MATCH (a:P)-[:K]->(b) OPTIONAL MATCH (b)<-[:K]-(c)-[:K]->(d) RETURN d")
        .and_then(|r| r.collect_all())
        .expect("query");
    assert_eq!(rows.len(), 1);
    assert!(rows[0].entity.is_null());
}

/// `traverse_and_rank` answers nodes, so parallel edges do not repeat one.
#[test]
fn traverse_and_rank_answers_each_node_once() {
    let db = AletheiaDB::new().expect("db");
    let node = |v: [f32; 2]| {
        let props = PropertyMapBuilder::new().insert_vector("embedding", &v);
        db.create_node("P", props.build()).expect("node")
    };
    let (a, b, c) = (node([1.0, 0.0]), node([0.9, 0.1]), node([0.0, 1.0]));
    db.vector_index("embedding")
        .hnsw(aletheiadb::index::vector::HnswConfig::new(
            2,
            aletheiadb::index::vector::DistanceMetric::Cosine,
        ))
        .enable()
        .expect("index");
    for to in [b, b, c] {
        db.create_edge(a, to, "K", PropertyMapBuilder::new().build())
            .expect("edge");
    }
    let rows = db
        .traverse_and_rank(a, "K", &[1.0, 0.0], 2)
        .and_then(|r| r.collect_all())
        .expect("rank");
    assert_eq!(nodes(&rows), [b, c]);
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, .. ProptestConfig::default() })]

    /// Every chain of one to three hops, in current state and `AS OF`.
    #[test]
    fn rows_match_the_edge_list(
        (n, edges) in (1usize..5).prop_flat_map(|n| {
            (Just(n), proptest::collection::vec((0..n, 0..n), 0..8))
        }),
        arrows in proptest::collection::vec(0usize..3, 1..4),
    ) {
        let (db, ids) = build(n, &edges);
        let mut want: Vec<NodeId> = walks(n, &edges, &arrows).into_iter().map(|v| ids[v]).collect();
        want.sort_unstable();
        let pattern = chain(&arrows);
        let last = format!("n{}", arrows.len());
        let last_commit = time::now().wallclock();
        while time::now().wallclock() <= last_commit {
            std::thread::yield_now();
        }
        let now = time::now().wallclock();
        for prefix in [String::new(), format!("AS OF {now}, {now} ")] {
            let q = format!("{prefix}{pattern} RETURN {last}");
            prop_assert_eq!(&nodes(&aql(&db, &q)), &want, "{}", q);
            let q = format!("{prefix}{pattern} RETURN COUNT(*)");
            prop_assert_eq!(count(&aql(&db, &q)), want.len(), "{}", q);
        }
        if let [arrow] = arrows[..] {
            let (left, right) = ARROWS[arrow];
            let q = format!("MATCH (a:P){left}[r:K]{right}(b) WHERE r.w = 1 RETURN b");
            prop_assert_eq!(&nodes(&aql(&db, &q)), &want, "{}", q);
        }
    }
}
