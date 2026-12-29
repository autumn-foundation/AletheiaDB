use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::index::property_index::PropertyIndexKind::{Equality, Ordered};
use crate::query::parse_query;
use crate::query::planner::{QueryPlanner, Statistics};
use std::sync::Arc;

/// 200 `P` with a unique `email` and one of 50 `team`s, and 20 `C` with a unique
/// `name`, a `size` of 0..20 and one of two `kind`s.
fn storage() -> Arc<CurrentStorage> {
    let storage = Arc::new(CurrentStorage::new());
    for i in 0..200_i64 {
        let props = PropertyMapBuilder::new()
            .insert("email", format!("u{i}").as_str())
            .insert("team", i % 50)
            .build();
        storage.create_node("P", props).expect("node");
    }
    for i in 0..20_i64 {
        let props = PropertyMapBuilder::new()
            .insert("name", format!("c{i}").as_str())
            .insert("size", i)
            .insert("kind", i % 2)
            .build();
        storage.create_node("C", props).expect("node");
    }
    for (label, key, kind) in [
        ("P", "email", Equality),
        ("P", "team", Equality),
        ("C", "name", Equality),
        ("C", "kind", Equality),
        ("C", "size", Ordered),
    ] {
        storage
            .ensure_property_index(label, key, kind)
            .expect("index");
    }
    storage
}

/// The last line of the plan: the scan of the first node.
fn source(storage: &Arc<CurrentStorage>, aql: &str) -> String {
    let plan = QueryPlanner::new(Arc::new(Statistics::default()), Arc::clone(storage))
        .plan(parse_query(aql).expect("parse"))
        .expect("plan")
        .explain();
    let line = plan.lines().last().unwrap_or_default();
    line.trim().trim_start_matches("└─ ").to_owned()
}

#[test]
fn a_condition_on_a_later_node_gives_the_first_nodes() {
    let storage = storage();
    let works = "MATCH (p:P)-[:W]->(c:C) WHERE";
    for (query, expected) in [
        (
            format!("{works} c.name = 'c3' RETURN p"),
            "PatternEndScan (rows: ~1) [label=P] [hops=1, end=PropertyScan label=C key=name]",
        ),
        (
            format!("{works} c.name IN ['c3', 'c4'] RETURN p, c"),
            "PatternEndScan (rows: ~2) [label=P] [hops=1, end=PropertyValuesScan label=C key=name]",
        ),
        (
            format!("{works} c.size > 16 RETURN c"),
            "PatternEndScan (rows: ~3) [label=P] [hops=1, end=PropertyRangeScan label=C key=size]",
        ),
        (
            "MATCH (p)<-[:W]-(c {id: 7}) RETURN p".to_owned(),
            "PatternEndScan (rows: ~1) [hops=1, end=NodeLookup]",
        ),
        // The condition with the fewest nodes, on any node after the first.
        (
            format!("{works} c.kind = 1 AND c.name = 'c3' RETURN p"),
            "PatternEndScan (rows: ~1) [label=P] [hops=1, end=PropertyScan label=C key=name]",
        ),
        (
            "MATCH (a:P)-[:K]->(b:P)-[:W]->(c:C) WHERE b.team = 1 AND c.name = 'c3' RETURN a"
                .to_owned(),
            "PatternEndScan (rows: ~1) [label=P] [hops=2, end=PropertyScan label=C key=name]",
        ),
        (
            "MATCH (a:P)-[:K]->(b:P)-[:W]->(c:C) WHERE b.email = 'u1' AND c.name = 'c3' RETURN a"
                .to_owned(),
            "PatternEndScan (rows: ~1) [label=P] [hops=1, end=PropertyScan label=P key=email]",
        ),
        (
            "MATCH (a:P)-[:K]->(b:P)-[:W]->(c:C {id: 7}) WHERE b.email = 'u1' RETURN a".to_owned(),
            "PatternEndScan (rows: ~1) [label=P] [hops=1, end=PropertyScan label=P key=email]",
        ),
        // Eight nodes from the index of the first node, one from that of the last.
        (
            format!("{works} p.team IN [1, 2] AND c.name = 'c3' RETURN p"),
            "PatternEndScan (rows: ~1) [label=P] [hops=1, end=PropertyScan label=C key=name]",
        ),
        // An equality on the first node without an index stays as a filter.
        (
            format!("{works} p.size = 3 AND c.name = 'c3' RETURN p"),
            "PatternEndScan (rows: ~1) [label=P] [hops=1, end=PropertyScan label=C key=name]",
        ),
    ] {
        assert_eq!(source(&storage, &query), expected, "{query}");
    }
}

/// The scan in place of a `PropertyScan` does not check its equality.
#[test]
fn an_equality_on_the_first_node_becomes_a_filter() {
    let query = "MATCH (p:P)-[:W]->(c:C) WHERE p.size = 3 AND c.name = 'c3' RETURN p";
    let plan = QueryPlanner::new(Arc::new(Statistics::default()), storage())
        .plan(parse_query(query).expect("parse"))
        .expect("plan")
        .explain();
    let filters = plan.matches("key: \"size\", value: Int(3)").count();
    assert_eq!(filters, 1, "{plan}");
}

#[test]
fn the_scan_of_the_first_node_stays_when_it_reads_less() {
    let storage = storage();
    let works = "MATCH (p:P)-[:W]->(c:C) WHERE";
    for (query, expected) in [
        // One node, and four nodes of a team, from the index of the first node.
        (
            format!("{works} p.email = 'u1' AND c.name = 'c3' RETURN p"),
            "PropertyScan",
        ),
        (
            format!("{works} p.team = 1 AND c.kind = 1 RETURN p"),
            "PropertyScan",
        ),
        // No index, no label, or no value that an index holds.
        (
            format!("{works} c.key_of_no_node = 'c3' RETURN p"),
            "NodeScan",
        ),
        (
            format!("{works} c.key_of_no_node IN ['c3', 'c4'] RETURN p"),
            "NodeScan",
        ),
        (format!("{works} c.email = 'c3' RETURN p"), "NodeScan"),
        (
            "MATCH (p:P)-[:W]->(c) WHERE c.name = 'c3' RETURN p".to_owned(),
            "NodeScan",
        ),
        (format!("{works} NOT c.name = 'c3' RETURN p"), "NodeScan"),
        (format!("{works} c.name = null RETURN p"), "NodeScan"),
        // The query needs no row at all.
        (format!("{works} c.kind = 1 RETURN p LIMIT 0"), "NodeScan"),
        (
            "MATCH (p:P)-[:W]->(c:C {id: 7}) RETURN p LIMIT 0".to_owned(),
            "NodeScan",
        ),
        // The first node of `C` is the one with the condition.
        (
            "MATCH (c:C)<-[:W]-(p:P) WHERE c.name = 'c3' RETURN p".to_owned(),
            "PropertyScan",
        ),
        // The past is not in the index.
        (
            format!("AS OF '1000' {works} c.name = 'c3' RETURN p"),
            "TemporalNodeScan",
        ),
        // A pattern of one node.
        (
            "MATCH (p:P) WHERE p.team > 1 RETURN p".to_owned(),
            "NodeScan",
        ),
    ] {
        let source = source(&storage, &query);
        assert!(source.starts_with(expected), "{query}: {source}");
    }
}

fn max_edges(limit: Option<usize>, sorted: bool) -> Option<usize> {
    let mut op = PhysicalOp::Filter {
        input: Box::new(PhysicalOp::IndexedTraversal {
            input: Box::new(PhysicalOp::NodeScan {
                label: Some("P".into()),
                estimated_rows: 0,
            }),
            direction: crate::query::ir::Direction::Outgoing,
            labels: vec!["W".into()],
            min_depth: 1,
            depth: 1,
            temporal_context: None,
        }),
        predicate: Predicate::HasLabel("C".into()).and(Predicate::eq("name", "c3")),
    };
    if sorted {
        op = PhysicalOp::Sort {
            input: Box::new(op),
            keys: Vec::new(),
        };
    }
    if let Some(count) = limit {
        op = PhysicalOp::Limit {
            input: Box::new(op),
            count,
            offset: 1,
        };
    }
    start_from_a_later_node(&storage(), &mut op);
    let mut op = &mut op;
    loop {
        if let PhysicalOp::PatternEndScan { max_edges, .. } = op {
            return Some(*max_edges);
        }
        op = input_mut(op)?;
    }
}

#[test]
fn a_small_limit_leaves_less_room_for_the_walk() {
    assert_eq!(max_edges(None, false), Some(50));
    // sqrt((1 + 1) * 200)
    assert_eq!(max_edges(Some(1), false), Some(20));
    assert_eq!(max_edges(Some(100), false), Some(50));
    // The sort reads every row, whatever the limit.
    assert_eq!(max_edges(Some(1), true), Some(50));
}

#[test]
fn a_hop_in_the_past_or_from_a_selected_variable_stops_the_rewrite() {
    let hop = |input: PhysicalOp| PhysicalOp::IndexedTraversal {
        input: Box::new(input),
        direction: crate::query::ir::Direction::Outgoing,
        labels: Vec::new(),
        min_depth: 1,
        depth: 1,
        temporal_context: None,
    };
    let scan = || PhysicalOp::NodeScan {
        label: Some("P".into()),
        estimated_rows: 0,
    };
    let selected = PhysicalOp::Variables {
        input: Box::new(hop(scan())),
        op: VariableOp::Select("p".into()),
    };
    for (input, rewritten) in [(hop(scan()), true), (hop(selected), false)] {
        let mut op = PhysicalOp::Filter {
            input: Box::new(input),
            predicate: Predicate::HasNodeId(crate::core::NodeId::new(3).expect("id")),
        };
        start_from_a_later_node(&storage(), &mut op);
        assert_eq!(format!("{op:?}").contains("PatternEndScan"), rewritten);
    }
}
