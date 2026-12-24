//! Differential battle test: Cypher over a random graph vs. a direct model.
//!
//! The model encodes the engine's documented semantics: openCypher
//! three-valued logic (an absent property makes every comparison null, and
//! `NOT null` is null), and
//! a hop binds each distinct neighbor once per anchor, never the anchor
//! itself (`TraversalIterator`'s node-distinct v1 semantics). It found the
//! negative-literal parse failure (`tests/cypher_negative_literals.rs`).
#![cfg(feature = "cypher")]

use aletheiadb::AletheiaDB;
use aletheiadb::core::id::NodeId;
use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::query::QueryRow;
use aletheiadb::query::executor::EntityResult;
use proptest::prelude::*;

#[derive(Debug, Clone)]
struct G {
    nodes: Vec<(u8, Option<i64>)>,
    edges: Vec<(usize, usize, u8)>,
}

fn graph() -> impl Strategy<Value = G> {
    (1usize..8).prop_flat_map(|n| {
        (
            proptest::collection::vec((0u8..2, proptest::option::of(-2i64..3)), n),
            proptest::collection::vec((0..n, 0..n, 0u8..2), 0..12),
        )
            .prop_map(|(nodes, edges)| G { nodes, edges })
    })
}

fn build(g: &G) -> (AletheiaDB, Vec<NodeId>) {
    let db = AletheiaDB::new().expect("db");
    let ids: Vec<NodeId> = g
        .nodes
        .iter()
        .map(|(l, k)| {
            let mut b = PropertyMapBuilder::new();
            if let Some(k) = k {
                b = b.insert("k", *k);
            }
            db.create_node(&format!("L{l}"), b.build()).expect("node")
        })
        .collect();
    for (s, t, l) in &g.edges {
        db.create_edge(
            ids[*s],
            ids[*t],
            &format!("E{l}"),
            PropertyMapBuilder::new().build(),
        )
        .expect("edge");
    }
    (db, ids)
}

fn row_node(row: &QueryRow, var: &str) -> Option<NodeId> {
    if let Some(b) = &row.bindings {
        return b
            .iter()
            .find(|(n, _)| n == var)
            .and_then(|(_, e)| e.node_id());
    }
    match &row.entity {
        EntityResult::Node(n) => Some(n.id),
        _ => None,
    }
}

fn run(db: &AletheiaDB, q: &str, var: &str) -> Result<Vec<NodeId>, TestCaseError> {
    let rows = db
        .execute_cypher(q)
        .and_then(|r| r.collect_all())
        .map_err(|e| TestCaseError::fail(format!("{q}: {e}")))?;
    let mut out = Vec::new();
    for r in &rows {
        out.push(
            row_node(r, var)
                .ok_or_else(|| TestCaseError::fail(format!("{q}: row without {var}")))?,
        );
    }
    out.sort();
    Ok(out)
}

/// openCypher three-valued comparison: `None` is null.
fn cmp_opt(op: &str, a: Option<i64>, b: i64) -> Option<bool> {
    a.map(|a| cmp(op, a, b))
}

/// One hop as the traversal engine defines it (documented v1 semantics):
/// per anchor, each distinct neighbor once, and never the anchor itself.
fn hop(g: &G, label: u8, elabel: u8, outgoing: bool) -> Vec<(usize, usize)> {
    let mut out = std::collections::BTreeSet::new();
    for (s, t, l) in &g.edges {
        let (anchor, other) = if outgoing { (*s, *t) } else { (*t, *s) };
        if *l == elabel && g.nodes[anchor].0 == label && anchor != other {
            out.insert((anchor, other));
        }
    }
    out.into_iter().collect()
}

fn cmp(op: &str, a: i64, b: i64) -> bool {
    match op {
        "=" => a == b,
        "<>" => a != b,
        "<" => a < b,
        "<=" => a <= b,
        ">" => a > b,
        ">=" => a >= b,
        _ => unreachable!(),
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, .. ProptestConfig::default() })]

    #[test]
    fn cypher_matches_model(g in graph(), label in 0u8..2, elabel in 0u8..2, v in -2i64..3,
                            op in prop::sample::select(vec!["=", "<>", "<", "<=", ">", ">="])) {
        let (db, ids) = build(&g);
        let sorted = |mut v: Vec<NodeId>| { v.sort(); v };

        // Label scan.
        let want = sorted(g.nodes.iter().enumerate().filter(|(_, (l, _))| *l == label).map(|(i, _)| ids[i]).collect());
        prop_assert_eq!(run(&db, &format!("MATCH (n:L{label}) RETURN n"), "n")?, want);

        // Property comparison.
        let q = format!("MATCH (n:L{label}) WHERE n.k {op} {v} RETURN n");
        let want = sorted(g.nodes.iter().enumerate()
            .filter(|(_, (l, k))| *l == label && cmp_opt(op, *k, v) == Some(true))
            .map(|(i, _)| ids[i]).collect());
        prop_assert_eq!(run(&db, &q, "n")?, want, "{}", q);

        // NOT of the comparison.
        let q = format!("MATCH (n:L{label}) WHERE NOT (n.k {op} {v}) RETURN n");
        let want = sorted(g.nodes.iter().enumerate()
            .filter(|(_, (l, k))| *l == label && cmp_opt(op, *k, v) == Some(false))
            .map(|(i, _)| ids[i]).collect());
        prop_assert_eq!(run(&db, &q, "n")?, want, "{}", q);

        // One hop, one row per matching edge.
        let q = format!("MATCH (a:L{label})-[:E{elabel}]->(b) RETURN b");
        let want = sorted(hop(&g, label, elabel, true).into_iter().map(|(_, t)| ids[t]).collect());
        prop_assert_eq!(run(&db, &q, "b")?, want, "{}", q);

        // One hop with a label on the target, for each target label.
        for target in 0u8..2 {
            let q = format!("MATCH (a:L{label})-[:E{elabel}]->(b:L{target}) RETURN b");
            let want = sorted(hop(&g, label, elabel, true).into_iter()
                .filter(|(_, t)| g.nodes[*t].0 == target)
                .map(|(_, t)| ids[t]).collect());
            prop_assert_eq!(&run(&db, &q, "b")?, &want, "{}", q);
            let aql = db.execute_aql(&q).and_then(|r| r.collect_all())
                .map_err(|e| TestCaseError::fail(format!("AQL {q}: {e}")))?;
            let aql = sorted(aql.iter().filter_map(|r| row_node(r, "b")).collect());
            prop_assert_eq!(aql, want, "AQL {}", q);
        }

        // Incoming direction.
        let q = format!("MATCH (a:L{label})<-[:E{elabel}]-(b) RETURN b");
        let want = sorted(hop(&g, label, elabel, false).into_iter().map(|(_, s)| ids[s]).collect());
        prop_assert_eq!(run(&db, &q, "b")?, want, "{}", q);

        // Hop with a target filter.
        let q = format!("MATCH (a:L{label})-[:E{elabel}]->(b) WHERE b.k {op} {v} RETURN b");
        let want = sorted(hop(&g, label, elabel, true).into_iter()
            .filter(|(_, t)| cmp_opt(op, g.nodes[*t].1, v) == Some(true))
            .map(|(_, t)| ids[t]).collect());
        prop_assert_eq!(run(&db, &q, "b")?, want, "{}", q);

        // count(*)
        let q = format!("MATCH (n:L{label}) RETURN count(*) AS c");
        let rows = db.execute_cypher(&q).and_then(|r| r.collect_all())
            .map_err(|e| TestCaseError::fail(format!("{q}: {e}")))?;
        let c = rows.first().and_then(|r| r.columns.as_ref())
            .and_then(|c| c.iter().find(|(n, _)| n == "c")).and_then(|(_, v)| v.as_int());
        let want = g.nodes.iter().filter(|(l, _)| *l == label).count() as i64;
        prop_assert_eq!(c, Some(want), "{}", q);

        // ORDER BY + SKIP + LIMIT over nodes that have k.
        let q = format!("MATCH (n:L{label}) WHERE n.k IS NOT NULL RETURN n ORDER BY n.k DESC SKIP 1 LIMIT 2");
        let rows = db.execute_cypher(&q).and_then(|r| r.collect_all())
            .map_err(|e| TestCaseError::fail(format!("{q}: {e}")))?;
        let got: Vec<i64> = rows.iter().filter_map(|r| r.as_node().and_then(|n| n.properties.get("k")).and_then(|v| v.as_int())).collect();
        let mut ks: Vec<i64> = g.nodes.iter().filter(|(l, _)| *l == label).filter_map(|(_, k)| *k).collect();
        ks.sort_unstable_by(|a, b| b.cmp(a));
        let want: Vec<i64> = ks.into_iter().skip(1).take(2).collect();
        prop_assert_eq!(got, want, "{}", q);
    }
}
