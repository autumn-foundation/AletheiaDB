use super::*;
use crate::AletheiaDB;
use crate::core::property::PropertyMapBuilder;
use crate::query::executor::{EntityResult, ExecutionConfig};
use crate::query::planner::physical::PhysicalPlan;
use crate::query::{QueryPlanner, parse_query};

/// `P` node `i` works at `C` node `i % 10`, and knows the next `P`.
fn graph(people: usize) -> (AletheiaDB, Vec<NodeId>) {
    let db = AletheiaDB::new().expect("db");
    let none = || PropertyMapBuilder::new().build();
    let company = |i: i64| {
        let props = PropertyMapBuilder::new().insert("v", i).build();
        db.create_node("C", props).expect("node")
    };
    let companies: Vec<NodeId> = (0..10).map(company).collect();
    let people: Vec<NodeId> = (0..people)
        .map(|_| db.create_node("P", none()).expect("node"))
        .collect();
    for (i, person) in people.iter().enumerate() {
        db.create_edge(*person, companies[i % 10], "WORKS_AT", none())
            .expect("edge");
        db.create_edge(*person, people[(i + 1) % people.len()], "KNOWS", none())
            .expect("edge");
    }
    db.property_index("C", "v").enable().expect("index");
    (db, people)
}

fn executor(db: &AletheiaDB, config: ExecutionConfig) -> QueryExecutor {
    QueryExecutor::with_config(Arc::clone(&db.current), Arc::clone(&db.historical), config)
}

fn plan(db: &AletheiaDB, aql: &str) -> PhysicalPlan {
    let plan = QueryPlanner::new(Arc::clone(&db.stats), Arc::clone(&db.current))
        .plan(parse_query(aql).expect("parse"))
        .expect("plan");
    assert!(plan.explain().contains("PatternEndScan"));
    plan
}

/// The hops, the end and the limit of the `PatternEndScan` of a plan.
fn scan_of(op: &PhysicalOp) -> (Vec<PatternHop>, PhysicalOp, usize) {
    match op {
        PhysicalOp::PatternEndScan {
            hops,
            end,
            max_edges,
            ..
        } => (hops.clone(), (**end).clone(), *max_edges),
        PhysicalOp::Filter { input, .. }
        | PhysicalOp::Variables { input, .. }
        | PhysicalOp::IndexedTraversal { input, .. } => scan_of(input),
        other => panic!("no scan: {other:?}"),
    }
}

fn start_ids(db: &AletheiaDB, aql: &str, max_edges: Option<usize>) -> Option<Vec<NodeId>> {
    let (hops, end, planned) = scan_of(&plan(db, aql).root);
    executor(db, ExecutionConfig::default())
        .pattern_start_ids(&hops, &end, max_edges.unwrap_or(planned))
        .expect("walk")
}

const WORKS: &str = "MATCH (a:P)-[:WORKS_AT]->(c:C {v: 3}) RETURN a";

#[test]
fn the_walk_finds_the_first_nodes_and_no_others() {
    let (db, people) = graph(100);
    let every_tenth =
        |from: usize| -> Vec<NodeId> { people.iter().skip(from).step_by(10).copied().collect() };
    assert_eq!(start_ids(&db, WORKS, None), Some(every_tenth(3)));
    let two_hops = "MATCH (a:P)-[:KNOWS]->(b:P)-[:WORKS_AT]->(c:C {v: 3}) RETURN a";
    assert_eq!(start_ids(&db, two_hops, None), Some(every_tenth(2)));
    // Node ids: 10 companies, then the people. 0 to 2 steps before person 5.
    let near = "MATCH (a:P)-[:KNOWS*0..2]->(b:P {id: 15}) RETURN a";
    assert_eq!(start_ids(&db, near, None), Some(people[3..=5].to_vec()));
    let one_or_two = "MATCH (a:P)-[:KNOWS*1..2]->(b:P {id: 15}) RETURN a";
    assert_eq!(
        start_ids(&db, one_or_two, None),
        Some(people[3..=5].to_vec())
    );
    // One end, and one edge on each side.
    let both = "MATCH (a:P)-[:KNOWS]-(b:P {id: 15}) RETURN a";
    assert_eq!(start_ids(&db, both, None), Some(vec![people[4], people[6]]));
}

#[test]
fn the_walk_stops_when_it_needs_too_many_edges() {
    let (db, _) = graph(100);
    // One end and ten edges.
    assert!(start_ids(&db, WORKS, Some(11)).is_some());
    assert_eq!(start_ids(&db, WORKS, Some(10)), None);
    assert_eq!(start_ids(&db, WORKS, Some(0)), None);
    let in_two = "MATCH (a:P)-[:KNOWS*2]->(b:P {id: 15}) RETURN a";
    assert!(start_ids(&db, in_two, Some(3)).is_some());
    assert_eq!(start_ids(&db, in_two, Some(2)), None);
}

/// A node with very many edges of another label is not read.
#[test]
fn the_walk_does_not_read_a_hub_for_a_few_edges() {
    let (db, people) = graph(100);
    let hub = db
        .create_node("C", PropertyMapBuilder::new().insert("v", 50).build())
        .expect("hub");
    let edge = |from: NodeId, to: NodeId, label: &str| {
        db.create_edge(from, to, label, PropertyMapBuilder::new().build())
            .expect("edge");
    };
    edge(people[0], hub, "WORKS_AT");
    edge(hub, people[0], "OWNS");
    for person in &people[..63] {
        edge(*person, hub, "VIEWED");
        edge(hub, *person, "SENT");
    }
    for query in [
        "MATCH (a:P)-[:WORKS_AT]->(c:C {v: 50}) RETURN a",
        "MATCH (a:P)<-[:OWNS]-(c:C {v: 50}) RETURN a",
    ] {
        // 64 edges on each side of the hub, and room for one end and 3 or 4 edges.
        assert_eq!(start_ids(&db, query, Some(4)), None);
        assert_eq!(start_ids(&db, query, Some(5)), Some(vec![people[0]]));
    }
}

fn rows(executor: &QueryExecutor, plan: PhysicalPlan) -> Vec<NodeId> {
    let rows = executor
        .execute(plan)
        .and_then(|rows| rows.collect_all())
        .expect("rows");
    let id = |row: &crate::query::executor::QueryRow| match &row.entity {
        EntityResult::Node(node) => node.id,
        other => panic!("{other:?}"),
    };
    rows.iter().map(id).collect()
}

/// After the plan was made, the index can be dropped, and the end can get many
/// edges. The rows are still those of the scan of the first nodes.
#[test]
fn a_walk_that_cannot_finish_reads_the_label() {
    let (db, people) = graph(100);
    let expected: Vec<NodeId> = people.iter().skip(3).step_by(10).copied().collect();
    for parallel in [false, true] {
        let config = || ExecutionConfig {
            parallel,
            ..ExecutionConfig::default()
        };
        let mut plan = plan(&db, WORKS);
        assert_eq!(rows(&executor(&db, config()), plan.clone()), expected);
        set_max_edges(&mut plan.root, 5);
        assert_eq!(rows(&executor(&db, config()), plan), expected);
    }

    let list = "MATCH (a:P)-[:WORKS_AT]->(c:C) WHERE c.v IN [3, 77] RETURN a";
    let plan = plan(&db, list);
    db.drop_property_index("C", "v").expect("drop");
    let executor = executor(&db, ExecutionConfig::default());
    assert_eq!(rows(&executor, plan), expected);
}

fn set_max_edges(op: &mut PhysicalOp, to: usize) {
    match op {
        PhysicalOp::PatternEndScan { max_edges, .. } => *max_edges = to,
        PhysicalOp::Filter { input, .. }
        | PhysicalOp::Variables { input, .. }
        | PhysicalOp::IndexedTraversal { input, .. } => set_max_edges(input, to),
        other => panic!("no scan: {other:?}"),
    }
}

#[test]
fn the_walk_stops_at_the_deadline() {
    let (db, _) = graph(100);
    let mut config = ExecutionConfig::default();
    config.limits.deadline = Some(std::time::Instant::now());
    let plan = plan(&db, WORKS);
    let result = executor(&db, config)
        .execute(plan)
        .and_then(|rows| rows.collect_all());
    let error = result.expect_err("the deadline has passed").to_string();
    assert!(error.contains("wall_clock_timeout"), "{error}");
}
