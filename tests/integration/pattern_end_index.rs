//! A pattern whose `WHERE` names a node after the first one can start from the
//! index of that node. That changes how much the query reads, never the rows or
//! their order. Each test runs a query without the index, adds the index to the
//! same database, and runs it again.

use aletheiadb::core::namespace::Namespace;
use aletheiadb::core::property::{PropertyMap, PropertyMapBuilder, PropertyValue};
use aletheiadb::query::executor::EntityResult;
use aletheiadb::{AletheiaDB, NamespaceScope, NodeId};
use proptest::prelude::*;

#[derive(Debug, Clone)]
pub(crate) struct Graph {
    /// Label and `v` of each node. `None` is a node without the property.
    nodes: Vec<(bool, Option<PropertyValue>)>,
    /// Source, target, and which of two types.
    edges: Vec<(usize, usize, bool)>,
    /// Deleted after the edges, which stay behind.
    deleted: Vec<usize>,
}

pub(crate) fn graph() -> impl Strategy<Value = Graph> {
    let value = prop_oneof![
        1 => Just(None),
        6 => (0i64..4).prop_map(|i| Some(PropertyValue::Int(i))),
        2 => (0i32..4).prop_map(|i| Some(PropertyValue::Float(f64::from(i)))),
        1 => Just(Some(PropertyValue::Null)),
        2 => Just(Some(PropertyValue::from("a"))),
    ];
    (4usize..40).prop_flat_map(move |count| {
        (
            prop::collection::vec((any::<bool>(), value.clone()), count),
            prop::collection::vec((0..count, 0..count, any::<bool>()), 0..60),
            prop::collection::vec(0..count, 0..3),
        )
            .prop_map(|(nodes, edges, deleted)| Graph {
                nodes,
                edges,
                deleted,
            })
    })
}

pub(crate) fn props(value: Option<&PropertyValue>, group: usize) -> PropertyMap {
    let mut props = PropertyMapBuilder::new().insert("g", (group % 3) as i64);
    if let Some(value) = value {
        props = props.insert("v", value.clone());
    }
    props.build()
}

pub(crate) fn build(graph: &Graph) -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    let ids: Vec<NodeId> = graph
        .nodes
        .iter()
        .enumerate()
        .map(|(i, (person, value))| {
            let label = if *person { "P" } else { "C" };
            let props = props(value.as_ref(), i);
            if i % 5 == 4 {
                db.create_node_in_namespace(label, props, "agent")
            } else {
                db.create_node(label, props)
            }
            .expect("node")
        })
        .collect();
    for (from, to, knows) in &graph.edges {
        let label = if *knows { "KNOWS" } else { "WORKS_AT" };
        db.create_edge(
            ids[*from],
            ids[*to],
            label,
            PropertyMapBuilder::new().build(),
        )
        .expect("edge");
    }
    for at in &graph.deleted {
        // The same node can be in the list twice.
        let _ = db.delete_node_with_valid_time(ids[*at], None);
    }
    // The background compaction can reorder the edges of a node. After this one
    // there is nothing left to compact.
    db.compact_adjacency();
    db
}

/// Patterns that name `v` of a node after the first one, and some that must
/// keep the scan of the first node.
fn queries(limit: usize) -> Vec<String> {
    let patterns = [
        "(a:P)-[:WORKS_AT]->(b:C)",
        "(a:P)<-[:KNOWS]-(b:C)",
        "(a:P)-[:KNOWS]-(b:P)",
        "(a)-[:KNOWS]->(b:P)",
        "(a:P)-[]->(b:P)",
        "(a:P)-[:KNOWS]->(b)",
        "(a:P)-[:NEVER]->(b:C)",
        "(a:Never)-[:KNOWS]->(b:C)",
        "(a:P)-[:KNOWS*1..3]->(b:C)",
        "(a:P)-[:KNOWS*0..2]->(b:P)",
        "(a:P)-[:KNOWS*2]-(b:P)",
        "(a:P)-[:KNOWS]->(x:P)-[:WORKS_AT]->(b:C)",
        "(a:P)-[:KNOWS]-(x)-[:KNOWS]-(b:P)",
        "(a:P)-[:KNOWS]->(b:P)-[:WORKS_AT]->(x:C)",
        "(a:P)-[:KNOWS]->(b:P)-[:KNOWS*1..2]->(x)",
    ];
    let filters = [
        "b.v = 1",
        "b.v = 2.0",
        "b.v = 'a'",
        "b.v = 9",
        "b.v = null",
        "b.v IS NULL",
        "b.v IN [1, 'a', null]",
        "b.v = 1 OR b.v = 3",
        "NOT b.v = 1",
        "b.v > 1 AND b.g = 1",
        "b.v = 1 AND a.g = 0",
        "b.v = 1 AND a.v = 2",
        "a.v = 1",
    ];
    let mut queries = Vec::new();
    for pattern in patterns {
        for filter in filters {
            let start = format!("MATCH {pattern} WHERE {filter} RETURN");
            queries.push(format!("{start} a, b"));
            queries.push(format!("{start} a.g, b.v LIMIT {limit}"));
            queries.push(format!("{start} b ORDER BY a.g DESC LIMIT {limit}"));
        }
        queries.push(format!("MATCH {pattern} WHERE b.v = 1 RETURN COUNT(*)"));
        queries.push(format!("MATCH {pattern} WHERE b.v = 1 RETURN DISTINCT a"));
    }
    queries.push("MATCH (a:P)-[:KNOWS]->(b {id: 3}) RETURN a, b".to_owned());
    queries.push("MATCH (a:P)-[:KNOWS*1..2]->(b:P {id: 3}) RETURN a".to_owned());
    queries
}

/// The entity with its properties in a fixed order.
pub(crate) fn entity_text(entity: &EntityResult) -> String {
    let EntityResult::Node(node) = entity else {
        return format!("{entity:?}");
    };
    let mut props: Vec<String> = node
        .properties
        .iter()
        .map(|(key, value)| format!("{key:?}:{value:?}"))
        .collect();
    props.sort_unstable();
    format!("{:?} {props:?}", node.id)
}

fn rows(db: &AletheiaDB, query: &str, scope: &NamespaceScope) -> Vec<String> {
    db.execute_aql_scoped(query, scope.clone())
        .and_then(|rows| rows.collect_all())
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .iter()
        .map(|row| {
            let bound: Vec<String> = row
                .bindings
                .iter()
                .flatten()
                .map(|(name, entity)| format!("{name}={}", entity_text(entity)))
                .collect();
            format!("{} {bound:?} {:?}", entity_text(&row.entity), row.columns)
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(40))]

    #[test]
    fn an_index_on_a_later_node_does_not_change_the_rows(
        graph in graph(),
        ordered in any::<bool>(),
        limit in 0usize..4,
    ) {
        let db = build(&graph);
        let scopes = [
            NamespaceScope::All,
            NamespaceScope::single(Namespace::default()),
        ];
        let queries = queries(limit);
        let run = || -> Vec<Vec<String>> {
            queries
                .iter()
                .flat_map(|query| scopes.iter().map(|scope| rows(&db, query, scope)))
                .collect()
        };
        let plain = run();
        for label in ["P", "C"] {
            let index = db.property_index(label, "v");
            if ordered { index.ordered() } else { index }.enable().expect("index");
        }
        for (at, (before, after)) in plain.iter().zip(run()).enumerate() {
            prop_assert_eq!(before, &after, "{}", queries[at / scopes.len()]);
        }
    }
}

/// Eight people work at each of 25 companies.
pub(crate) fn employers() -> (AletheiaDB, Vec<NodeId>) {
    let db = AletheiaDB::new().expect("db");
    let companies: Vec<NodeId> = (0..25_i64)
        .map(|v| db.create_node("C", props(Some(&v.into()), 0)).expect("C"))
        .collect();
    for i in 0..200 {
        let person = db.create_node("P", props(None, i)).expect("P");
        db.create_edge(
            person,
            companies[i % 25],
            "WORKS_AT",
            PropertyMapBuilder::new().build(),
        )
        .expect("edge");
    }
    db.property_index("C", "v").enable().expect("index");
    (db, companies)
}

#[test]
fn a_past_read_does_not_use_the_index_of_a_later_node() {
    let (db, companies) = employers();
    let query = "MATCH (a:P)-[:WORKS_AT]->(b:C) WHERE b.v = 7 RETURN a";
    std::thread::sleep(std::time::Duration::from_millis(5));
    let then = aletheiadb::core::temporal::time::now().wallclock();
    std::thread::sleep(std::time::Duration::from_millis(5));
    db.update_node_with_valid_time(companies[7], props(Some(&99_i64.into()), 0), None)
        .expect("update");
    assert_eq!(rows(&db, query, &NamespaceScope::All).len(), 0);
    let past = rows(
        &db,
        &format!("AS OF '{then}' {query}"),
        &NamespaceScope::All,
    );
    assert_eq!(past.len(), 8);
}
