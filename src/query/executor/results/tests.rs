use super::*;
use crate::core::id::VersionId;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;

fn test_node(id: u64) -> Node {
    Node::new(
        NodeId::new(id).unwrap(),
        GLOBAL_INTERNER.intern("Test").unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    )
}

fn test_edge(id: u64) -> Edge {
    Edge::new(
        EdgeId::new(id).unwrap(),
        GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    )
}

// Mock iterator for testing QueryResults
struct MockIterator {
    items: std::vec::IntoIter<Result<QueryRow>>,
}

impl MockIterator {
    fn new(rows: Vec<QueryRow>) -> Self {
        MockIterator {
            items: rows.into_iter().map(Ok).collect::<Vec<_>>().into_iter(),
        }
    }

    fn with_error(mut rows: Vec<QueryRow>, error_at: usize) -> Self {
        let mut results: Vec<Result<QueryRow>> = Vec::new();
        for (i, row) in rows.drain(..).enumerate() {
            if i == error_at {
                results.push(Err(crate::core::error::Error::Other(
                    "Test error".to_string(),
                )));
            }
            results.push(Ok(row));
        }
        if error_at >= results.len() {
            results.push(Err(crate::core::error::Error::Other(
                "Test error".to_string(),
            )));
        }
        MockIterator {
            items: results.into_iter(),
        }
    }
}

impl ResultIterator for MockIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.items.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.items.size_hint()
    }
}

#[test]
fn test_entity_result() {
    let node = test_node(1);
    let result = EntityResult::Node(node.clone());

    assert!(result.as_node().is_some());
    assert!(result.as_edge().is_none());
    assert_eq!(result.node_id(), Some(node.id));
}

#[test]
fn test_entity_result_edge() {
    let edge = test_edge(1);
    let result = EntityResult::Edge(edge.clone());

    assert!(result.as_edge().is_some());
    assert!(result.as_node().is_none());
    assert_eq!(result.node_id(), None);

    match result.id() {
        Some(EntityId::Edge(id)) => assert_eq!(id, edge.id),
        other => panic!("Expected Edge, got {:?}", other),
    }
}

#[test]
fn test_entity_result_edge_id() {
    let edge_id = EdgeId::new(1).unwrap();
    let result = EntityResult::EdgeId(edge_id);

    assert!(result.as_edge().is_none());
    assert!(result.as_node().is_none());
    assert_eq!(result.node_id(), None);

    match result.id() {
        Some(EntityId::Edge(id)) => assert_eq!(id, edge_id),
        other => panic!("Expected Edge, got {:?}", other),
    }
}

#[test]
fn test_entity_result_null() {
    let result = EntityResult::Null;

    assert!(result.is_null());
    assert!(result.as_node().is_none());
    assert!(result.as_edge().is_none());
    assert_eq!(result.node_id(), None);
    assert_eq!(result.id(), None);
}

#[test]
fn test_query_row() {
    let node = test_node(1);
    let row = QueryRow::from_entity(EntityResult::Node(node));

    assert!(row.score.is_none());
    assert!(row.path.is_none());
    assert!(row.timestamp.is_none());
    assert!(row.as_node().is_some());
}

#[test]
fn test_query_row_with_score() {
    let node = test_node(1);
    let row = QueryRow::with_score(EntityResult::Node(node), 0.95);

    assert_eq!(row.score(), Some(0.95));
}

#[test]
fn test_query_row_with_path() {
    let node = test_node(1);
    let path = vec![
        EntityId::Node(NodeId::new(1).unwrap()),
        EntityId::Node(NodeId::new(2).unwrap()),
    ];
    let row = QueryRow::with_path(EntityResult::Node(node), path.clone());

    assert!(row.score.is_none());
    assert_eq!(row.path, Some(path));
}

#[test]
fn test_query_row_at_time() {
    let node = test_node(1);
    let row = QueryRow::from_entity(EntityResult::Node(node)).at_time(12345.into());

    assert_eq!(row.timestamp, Some(12345.into()));
}

#[test]
fn test_entity_id() {
    let node_id = NodeId::new(1).unwrap();
    let entity = EntityResult::NodeId(node_id);

    match entity.id() {
        Some(EntityId::Node(id)) => assert_eq!(id, node_id),
        other => panic!("Expected Node, got {:?}", other),
    }
}

#[test]
fn test_query_results_collect_all() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::from_entity(EntityResult::Node(test_node(2))),
        QueryRow::from_entity(EntityResult::Node(test_node(3))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let collected = results.collect_all().unwrap();
    assert_eq!(collected.len(), 3);
}

#[test]
fn test_query_results_collect_nodes() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(2).unwrap())), // Not a full node
        QueryRow::from_entity(EntityResult::Node(test_node(3))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let nodes = results.collect_nodes().unwrap();
    assert_eq!(nodes.len(), 2); // Only full nodes
}

#[test]
fn test_query_results_collect_nodes_with_scores() {
    let rows = vec![
        QueryRow::with_score(EntityResult::Node(test_node(1)), 0.9),
        QueryRow::from_entity(EntityResult::Node(test_node(2))), // No score
        QueryRow::with_score(EntityResult::Node(test_node(3)), 0.8),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let nodes_with_scores = results.collect_nodes_with_scores().unwrap();
    assert_eq!(nodes_with_scores.len(), 2); // Only nodes with scores
    assert_eq!(nodes_with_scores[0].1, 0.9);
    assert_eq!(nodes_with_scores[1].1, 0.8);
}

#[test]
fn test_query_results_take_n() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::from_entity(EntityResult::Node(test_node(2))),
        QueryRow::from_entity(EntityResult::Node(test_node(3))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let taken = results.take_n(2).unwrap();
    assert_eq!(taken.len(), 2);
}

#[test]
fn test_query_results_take_n_more_than_available() {
    let rows = vec![QueryRow::from_entity(EntityResult::Node(test_node(1)))];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let taken = results.take_n(10).unwrap();
    assert_eq!(taken.len(), 1);
}

#[test]
fn test_query_results_skip_n() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::from_entity(EntityResult::Node(test_node(2))),
        QueryRow::from_entity(EntityResult::Node(test_node(3))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let remaining = results.skip_n(1).collect_all().unwrap();
    assert_eq!(remaining.len(), 2);
}

#[test]
fn test_query_results_skip_n_all() {
    let rows = vec![QueryRow::from_entity(EntityResult::Node(test_node(1)))];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let remaining = results.skip_n(10).collect_all().unwrap();
    assert!(remaining.is_empty());
}

#[test]
fn test_query_results_count_all() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::from_entity(EntityResult::Node(test_node(2))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let count = results.count_all().unwrap();
    assert_eq!(count, 2);
}

#[test]
fn test_query_results_is_empty_check_false() {
    let rows = vec![QueryRow::from_entity(EntityResult::Node(test_node(1)))];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    assert!(!results.is_empty_check().unwrap());
}

#[test]
fn test_query_results_is_empty_check_true() {
    let rows: Vec<QueryRow> = vec![];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    assert!(results.is_empty_check().unwrap());
}

#[test]
fn test_query_results_estimated_size() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::from_entity(EntityResult::Node(test_node(2))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let (min, max) = results.estimated_size();
    assert!(min <= 2);
    assert!(max.is_some());
}

#[test]
fn test_query_results_iterator() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::from_entity(EntityResult::Node(test_node(2))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let mut count = 0;
    for row in results {
        assert!(row.is_ok());
        count += 1;
    }
    assert_eq!(count, 2);
}

#[test]
fn test_query_results_size_hint() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::from_entity(EntityResult::Node(test_node(2))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let (min, max) = results.size_hint();
    assert!(min <= 2);
    assert!(max.is_some());
}

#[test]
fn test_query_results_collect_all_with_error() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::from_entity(EntityResult::Node(test_node(2))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::with_error(rows, 1)));

    let result = results.collect_all();
    assert!(result.is_err());
}

#[test]
fn test_query_results_take_n_with_error() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::from_entity(EntityResult::Node(test_node(2))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::with_error(rows, 0)));

    let result = results.take_n(5);
    assert!(result.is_err());
}

// ==================== QueryResult Tests ====================

#[test]
fn test_query_result_new() {
    let result = QueryResult::new();
    assert!(result.is_empty());
    assert_eq!(result.len(), 0);
    assert!(result.scores.is_none());
    assert!(result.paths.is_none());
    assert!(result.versions.is_none());
}

#[test]
fn test_query_result_default() {
    let result = QueryResult::default();
    assert!(result.is_empty());
    assert_eq!(result.len(), 0);
}

#[test]
fn test_query_result_with_nodes() {
    let nodes = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];
    let result = QueryResult::with_nodes(nodes.clone());

    assert_eq!(result.len(), 2);
    assert!(!result.is_empty());
    assert_eq!(result.nodes, nodes);
    assert!(result.scores.is_none());
    assert!(result.paths.is_none());
    assert!(result.versions.is_none());
}

#[test]
fn test_query_result_with_scores() {
    let nodes = vec![NodeId::new(1).unwrap()];
    let scores = vec![0.95];
    let result = QueryResult::with_nodes(nodes).with_scores(scores.clone());

    assert!(result.scores.is_some());
    assert_eq!(result.scores.unwrap(), scores);
}

#[test]
fn test_query_result_with_paths() {
    let nodes = vec![NodeId::new(1).unwrap()];
    let path = vec![EntityId::Node(NodeId::new(1).unwrap())];
    let paths = vec![path.clone()];
    let result = QueryResult::with_nodes(nodes).with_paths(paths.clone());

    assert!(result.paths.is_some());
    assert_eq!(result.paths.as_ref().unwrap()[0], path);
}

#[test]
fn test_query_result_with_versions() {
    let nodes = vec![NodeId::new(1).unwrap()];
    let versions = vec![VersionId::new(100).unwrap()];
    let result = QueryResult::with_nodes(nodes).with_versions(versions.clone());

    assert!(result.versions.is_some());
    assert_eq!(result.versions.unwrap(), versions);
}

#[test]
fn test_query_result_builder_pattern() {
    let nodes = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];
    let scores = vec![0.9, 0.8];
    let path1 = vec![EntityId::Node(NodeId::new(1).unwrap())];
    let path2 = vec![EntityId::Node(NodeId::new(2).unwrap())];
    let paths = vec![path1, path2];
    let versions = vec![VersionId::new(100).unwrap(), VersionId::new(101).unwrap()];

    let result = QueryResult::with_nodes(nodes.clone())
        .with_scores(scores.clone())
        .with_paths(paths.clone())
        .with_versions(versions.clone());

    assert_eq!(result.len(), 2);
    assert_eq!(result.nodes, nodes);
    assert_eq!(result.scores, Some(scores));
    assert_eq!(result.paths, Some(paths));
    assert_eq!(result.versions, Some(versions));
}

#[test]
fn test_query_result_nodes_with_scores() {
    let nodes = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];
    let scores = vec![0.9, 0.8];
    let result = QueryResult::with_nodes(nodes.clone()).with_scores(scores.clone());

    let pairs = result.nodes_with_scores();
    assert!(pairs.is_some());

    let pairs = pairs.unwrap();
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0], (nodes[0], scores[0]));
    assert_eq!(pairs[1], (nodes[1], scores[1]));
}

#[test]
fn test_query_result_nodes_with_scores_none() {
    let nodes = vec![NodeId::new(1).unwrap()];
    let result = QueryResult::with_nodes(nodes);

    assert!(result.nodes_with_scores().is_none());
}

#[test]
fn test_query_result_nodes_with_paths() {
    let nodes = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];
    let path1 = vec![EntityId::Node(NodeId::new(1).unwrap())];
    let path2 = vec![EntityId::Node(NodeId::new(2).unwrap())];
    let paths = vec![path1.clone(), path2.clone()];
    let result = QueryResult::with_nodes(nodes.clone()).with_paths(paths);

    let pairs = result.nodes_with_paths();
    assert!(pairs.is_some());

    let pairs = pairs.unwrap();
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].0, nodes[0]);
    assert_eq!(pairs[0].1, &path1);
    assert_eq!(pairs[1].0, nodes[1]);
    assert_eq!(pairs[1].1, &path2);
}

#[test]
fn test_query_result_nodes_with_paths_none() {
    let nodes = vec![NodeId::new(1).unwrap()];
    let result = QueryResult::with_nodes(nodes);

    assert!(result.nodes_with_paths().is_none());
}

#[test]
fn test_query_result_nodes_with_versions() {
    let nodes = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];
    let versions = vec![VersionId::new(100).unwrap(), VersionId::new(101).unwrap()];
    let result = QueryResult::with_nodes(nodes.clone()).with_versions(versions.clone());

    let pairs = result.nodes_with_versions();
    assert!(pairs.is_some());

    let pairs = pairs.unwrap();
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0], (nodes[0], versions[0]));
    assert_eq!(pairs[1], (nodes[1], versions[1]));
}

#[test]
fn test_query_result_nodes_with_versions_none() {
    let nodes = vec![NodeId::new(1).unwrap()];
    let result = QueryResult::with_nodes(nodes);

    assert!(result.nodes_with_versions().is_none());
}

#[test]
fn test_query_result_display() {
    let nodes = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];
    let scores = vec![0.9, 0.8];
    let result = QueryResult::with_nodes(nodes).with_scores(scores);

    let display = format!("{}", result);
    // Check for headers
    assert!(display.contains("Node ID"));
    assert!(display.contains("Score"));

    // Check for data
    assert!(display.contains("0.9000"));
    assert!(display.contains("0.8000"));
}

#[test]
fn test_query_result_display_empty() {
    let result = QueryResult::new();
    let display = format!("{}", result);

    assert!(display.contains("QueryResult"));
    assert!(display.contains("0 items"));
}

#[test]
fn test_query_result_display_with_paths() {
    let nodes = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];
    let path1 = vec![
        EntityId::Node(NodeId::new(1).unwrap()),
        EntityId::Node(NodeId::new(2).unwrap()),
    ];
    let path2 = vec![
        EntityId::Node(NodeId::new(3).unwrap()),
        EntityId::Node(NodeId::new(4).unwrap()),
        EntityId::Node(NodeId::new(5).unwrap()),
    ];
    let paths = vec![path1, path2];
    let result = QueryResult::with_nodes(nodes).with_paths(paths);

    let display = format!("{}", result);
    assert!(display.contains("Path")); // Header
    assert!(display.contains("len: 2")); // Path 1 length
    assert!(display.contains("len: 3")); // Path 2 length
}

#[test]
fn test_collect_structured_nodes_only() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(1).unwrap())),
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(2).unwrap())),
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(3).unwrap())),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured().unwrap();
    assert_eq!(structured.len(), 3);
    assert_eq!(structured.nodes[0], NodeId::new(1).unwrap());
    assert_eq!(structured.nodes[1], NodeId::new(2).unwrap());
    assert_eq!(structured.nodes[2], NodeId::new(3).unwrap());
    assert!(structured.scores.is_none());
    assert!(structured.paths.is_none());
    assert!(structured.versions.is_none());
}

#[test]
fn test_collect_structured_with_scores() {
    let rows = vec![
        QueryRow::with_score(EntityResult::NodeId(NodeId::new(1).unwrap()), 0.9),
        QueryRow::with_score(EntityResult::NodeId(NodeId::new(2).unwrap()), 0.8),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured().unwrap();
    assert_eq!(structured.len(), 2);
    assert!(structured.scores.is_some());

    let scores = structured.scores.unwrap();
    assert_eq!(scores.len(), 2);
    assert_eq!(scores[0], 0.9);
    assert_eq!(scores[1], 0.8);
}

#[test]
fn test_collect_structured_with_paths() {
    let path1 = vec![
        EntityId::Node(NodeId::new(1).unwrap()),
        EntityId::Node(NodeId::new(2).unwrap()),
    ];
    let path2 = vec![EntityId::Node(NodeId::new(3).unwrap())];
    let rows = vec![
        QueryRow::with_path(EntityResult::NodeId(NodeId::new(1).unwrap()), path1.clone()),
        QueryRow::with_path(EntityResult::NodeId(NodeId::new(2).unwrap()), path2.clone()),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured().unwrap();
    assert_eq!(structured.len(), 2);
    assert!(structured.paths.is_some());

    let paths = structured.paths.unwrap();
    assert_eq!(paths.len(), 2);
    assert_eq!(paths[0], path1);
    assert_eq!(paths[1], path2);
}

#[test]
fn test_collect_structured_with_timestamps() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(1).unwrap())).at_time(100.into()),
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(2).unwrap())).at_time(200.into()),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured().unwrap();
    assert_eq!(structured.len(), 2);
    assert!(structured.versions.is_some());

    let versions = structured.versions.unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0], VersionId::new(100).unwrap());
    assert_eq!(versions[1], VersionId::new(200).unwrap());
}

#[test]
fn test_collect_structured_hybrid() {
    let path = vec![EntityId::Node(NodeId::new(1).unwrap())];
    let rows = vec![
        QueryRow::with_score(EntityResult::NodeId(NodeId::new(1).unwrap()), 0.95)
            .at_time(100.into()),
        QueryRow::with_path(EntityResult::NodeId(NodeId::new(2).unwrap()), path.clone()),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured().unwrap();
    assert_eq!(structured.len(), 2);

    // Should have scores (with padding for second row)
    assert!(structured.scores.is_some());
    let scores = structured.scores.as_ref().unwrap();
    assert_eq!(scores[0], 0.95);
    assert_eq!(scores[1], 0.0); // Padded

    // Should have paths (with padding for first row)
    assert!(structured.paths.is_some());
    let paths = structured.paths.as_ref().unwrap();
    assert!(paths[0].is_empty()); // Padded
    assert_eq!(paths[1], path);

    // Should have versions (with padding for second row)
    assert!(structured.versions.is_some());
    let versions = structured.versions.as_ref().unwrap();
    assert_eq!(versions[0], VersionId::new(100).unwrap());
    assert_eq!(versions[1], VersionId::new(0).unwrap()); // Padded
}

#[test]
fn test_collect_structured_empty() {
    let rows: Vec<QueryRow> = vec![];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured().unwrap();
    assert!(structured.is_empty());
    assert_eq!(structured.len(), 0);
    assert!(structured.scores.is_none());
    assert!(structured.paths.is_none());
    assert!(structured.versions.is_none());
}

// -- Edge structured projection (Issue #3626) --------------------------------------

/// Build an edge with explicit id / endpoints / label / one property so tests can
/// assert each field round-trips independently.
fn edge_with(id: u64, source: u64, target: u64, label: &str, since: i64) -> Edge {
    Edge::new(
        EdgeId::new(id).unwrap(),
        GLOBAL_INTERNER.intern(label).unwrap(),
        NodeId::new(source).unwrap(),
        NodeId::new(target).unwrap(),
        PropertyMapBuilder::new().insert("since", since).build(),
        VersionId::new(1).unwrap(),
    )
}

#[test]
fn test_collect_structured_edges_basic() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 2020))),
        QueryRow::from_entity(EntityResult::Edge(edge_with(11, 2, 3, "LIKES", 2021))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    assert_eq!(structured.len(), 2);
    assert!(!structured.is_empty());

    assert_eq!(structured.edges[0], EdgeId::new(10).unwrap());
    assert_eq!(structured.edges[1], EdgeId::new(11).unwrap());

    let sources = structured
        .sources
        .as_ref()
        .expect("full edges carry sources");
    let targets = structured
        .targets
        .as_ref()
        .expect("full edges carry targets");
    assert_eq!(sources[0], NodeId::new(1).unwrap());
    assert_eq!(targets[0], NodeId::new(2).unwrap());
    assert_eq!(sources[1], NodeId::new(2).unwrap());
    assert_eq!(targets[1], NodeId::new(3).unwrap());

    let labels = structured.labels.as_ref().expect("full edges carry labels");
    assert_eq!(labels[0], GLOBAL_INTERNER.intern("KNOWS").unwrap());
    assert_eq!(labels[1], GLOBAL_INTERNER.intern("LIKES").unwrap());

    let props = structured
        .properties
        .as_ref()
        .expect("full edges carry properties");
    assert_eq!(props[0].get("since"), Some(&PropertyValue::Int(2020)));
    assert_eq!(props[1].get("since"), Some(&PropertyValue::Int(2021)));

    // No scores / versions on these rows.
    assert!(structured.scores.is_none());
    assert!(structured.versions.is_none());
}

#[test]
fn test_collect_structured_edges_preserves_order() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Edge(edge_with(30, 1, 2, "KNOWS", 1))),
        QueryRow::from_entity(EntityResult::Edge(edge_with(10, 3, 4, "KNOWS", 2))),
        QueryRow::from_entity(EntityResult::Edge(edge_with(20, 5, 6, "KNOWS", 3))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    let ids: Vec<u64> = structured.edges.iter().map(|e| e.as_u64()).collect();
    assert_eq!(
        ids,
        vec![30, 10, 20],
        "edges preserve stream order, not sorted"
    );
}

#[test]
fn test_collect_structured_edges_with_scores() {
    let rows = vec![
        QueryRow::with_score(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1)), 0.9),
        QueryRow::with_score(EntityResult::Edge(edge_with(11, 2, 3, "KNOWS", 2)), 0.8),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    let scores = structured.scores.expect("scores present");
    assert_eq!(scores, vec![0.9, 0.8]);
}

#[test]
fn test_collect_structured_edges_with_timestamps() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1)))
            .at_time(100.into()),
        QueryRow::from_entity(EntityResult::Edge(edge_with(11, 2, 3, "KNOWS", 2)))
            .at_time(200.into()),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    let versions = structured.versions.expect("versions present");
    assert_eq!(versions[0], VersionId::new(100).unwrap());
    assert_eq!(versions[1], VersionId::new(200).unwrap());
}

#[test]
fn test_collect_structured_edges_drops_nodes() {
    // A mixed stream: only the edge rows survive; node rows are dropped and do NOT
    // advance any parallel vector (edge-only, symmetric to collect_structured's edge drop).
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::with_score(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 7)), 0.5),
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(9).unwrap())),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    assert_eq!(structured.len(), 1, "only the single edge row survives");
    assert_eq!(structured.edges[0], EdgeId::new(10).unwrap());
    // Parallel vectors stayed aligned to the surviving edge only.
    assert_eq!(structured.sources.as_ref().unwrap().len(), 1);
    assert_eq!(structured.scores.as_ref().unwrap(), &vec![0.5]);
}

#[test]
fn test_collect_structured_edges_empty() {
    let rows: Vec<QueryRow> = vec![];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    assert!(structured.is_empty());
    assert_eq!(structured.len(), 0);
    assert!(structured.sources.is_none());
    assert!(structured.targets.is_none());
    assert!(structured.labels.is_none());
    assert!(structured.properties.is_none());
    assert!(structured.scores.is_none());
    assert!(structured.versions.is_none());
    assert!(structured.edges_with_endpoints().is_none());
}

#[test]
fn test_collect_structured_edges_id_only_stream() {
    // A stream of bare EdgeId rows populates only `edges`; the intrinsic-edge vectors
    // stay None because no full Edge was seen.
    let rows = vec![
        QueryRow::from_entity(EntityResult::EdgeId(EdgeId::new(10).unwrap())),
        QueryRow::from_entity(EntityResult::EdgeId(EdgeId::new(11).unwrap())),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    assert_eq!(structured.len(), 2);
    assert_eq!(structured.edges[0], EdgeId::new(10).unwrap());
    assert!(structured.sources.is_none());
    assert!(structured.targets.is_none());
    assert!(structured.labels.is_none());
    assert!(structured.properties.is_none());
    assert!(structured.edges_with_endpoints().is_none());
}

#[test]
fn test_collect_structured_edges_mixed_full_and_id_pads() {
    // Mixed full-edge + bare-id: parallel vectors exist (a full edge was seen) and the
    // bare-id row is padded so every vector stays aligned to `edges`.
    let rows = vec![
        QueryRow::from_entity(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 5))),
        QueryRow::from_entity(EntityResult::EdgeId(EdgeId::new(11).unwrap())),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    assert_eq!(structured.len(), 2);
    let sources = structured.sources.as_ref().unwrap();
    let targets = structured.targets.as_ref().unwrap();
    let props = structured.properties.as_ref().unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(targets.len(), 2);
    assert_eq!(props.len(), 2);
    // Full edge keeps real data.
    assert_eq!(sources[0], NodeId::new(1).unwrap());
    assert_eq!(props[0].get("since"), Some(&PropertyValue::Int(5)));
    // Bare-id row is padded (endpoints NodeId(0), empty properties).
    assert_eq!(sources[1], NodeId::new(0).unwrap());
    assert_eq!(targets[1], NodeId::new(0).unwrap());
    assert!(props[1].get("since").is_none());
}

#[test]
fn test_collect_structured_edges_edges_with_endpoints() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1))),
        QueryRow::from_entity(EntityResult::Edge(edge_with(11, 3, 4, "KNOWS", 2))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    let triples = structured
        .edges_with_endpoints()
        .expect("endpoints available");
    assert_eq!(
        triples,
        vec![
            (
                EdgeId::new(10).unwrap(),
                NodeId::new(1).unwrap(),
                NodeId::new(2).unwrap()
            ),
            (
                EdgeId::new(11).unwrap(),
                NodeId::new(3).unwrap(),
                NodeId::new(4).unwrap()
            ),
        ]
    );
}

#[test]
fn test_collect_edges_returns_full_edges_and_drops_nodes() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Node(test_node(1))),
        QueryRow::from_entity(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1))),
        QueryRow::from_entity(EntityResult::Edge(edge_with(11, 2, 3, "KNOWS", 2))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let edges = results.collect_edges().unwrap();
    assert_eq!(edges.len(), 2, "node row dropped, both edges kept");
    assert_eq!(edges[0].id, EdgeId::new(10).unwrap());
    assert_eq!(edges[1].source, NodeId::new(2).unwrap());
}

#[test]
fn test_edge_query_result_default_is_empty() {
    let r = EdgeQueryResult::default();
    assert!(r.is_empty());
    assert_eq!(r.len(), 0);
}

#[test]
fn test_collect_structured_edges_bare_id_pads_scores_and_versions() {
    // A bare `EdgeId` row following a full edge that carries a score and a timestamp
    // must pad the score/version vectors so both stay parallel to `edges` (length 2).
    let rows = vec![
        QueryRow::with_score(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1)), 0.9)
            .at_time(100.into()),
        QueryRow::from_entity(EntityResult::EdgeId(EdgeId::new(11).unwrap())),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    assert_eq!(structured.len(), 2);

    let scores = structured.scores.expect("scores present");
    assert_eq!(scores, vec![0.9, 0.0], "index-1 padded, aligned to edges");

    let versions = structured.versions.expect("versions present");
    assert_eq!(
        versions,
        vec![VersionId::new(100).unwrap(), VersionId::new(0).unwrap()],
        "index-1 padded with VersionId(0), aligned to edges"
    );
}

#[test]
fn test_collect_structured_edges_partial_score_and_timestamp_pads() {
    // Two full edge rows where ONLY the first carries a score and ONLY the first a
    // timestamp: the second row is padded (default score 0.0, VersionId(0)) so both
    // vectors stay aligned to `edges`.
    let rows = vec![
        QueryRow::with_score(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1)), 0.9)
            .at_time(100.into()),
        QueryRow::from_entity(EntityResult::Edge(edge_with(11, 2, 3, "KNOWS", 2))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    assert_eq!(structured.len(), 2);

    let scores = structured.scores.expect("scores present");
    assert_eq!(scores, vec![0.9, 0.0], "index-1 padded default score");

    let versions = structured.versions.expect("versions present");
    assert_eq!(
        versions,
        vec![VersionId::new(100).unwrap(), VersionId::new(0).unwrap()],
        "index-1 padded default version"
    );
}

#[test]
fn test_collect_structured_edges_negative_timestamp_clamped() {
    // A negative wallclock is clamped to VersionId(0) (reachable via From<i64>).
    let rows = vec![
        QueryRow::from_entity(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1)))
            .at_time((-5i64).into()),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    let versions = structured.versions.expect("versions present");
    assert_eq!(versions[0], VersionId::new(0).unwrap());
}

#[test]
fn test_collect_structured_edges_large_timestamp_boundary() {
    // Mirrors the node path's `test_collect_structured_with_invalid_timestamp`:
    // i64::MAX - 1000 as u64 is still < MAX_VALID_ID, so the conversion succeeds.
    // The `InvalidParameter` (MAX_VALID_ID) arm is therefore provably unreachable
    // through the safe `Timestamp` type -- a corrupted/out-of-range wallclock is the
    // only way to trip it -- consistent with the node path.
    let rows = vec![
        QueryRow::from_entity(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1)))
            .at_time((i64::MAX - 1000).into()),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let result = results.collect_structured_edges();
    assert!(result.is_ok());
    let versions = result.unwrap().versions.expect("versions present");
    assert_eq!(
        versions[0],
        VersionId::new((i64::MAX - 1000) as u64).unwrap()
    );
}

#[test]
fn test_collect_edges_empty_stream() {
    let rows: Vec<QueryRow> = vec![];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let edges = results.collect_edges().unwrap();
    assert!(edges.is_empty());
}

#[test]
fn test_collect_edges_drops_bare_edge_ids() {
    // `collect_edges` matches only `EntityResult::Edge` and silently drops bare
    // `EdgeId` rows -- a real behavior contrast with `collect_structured_edges`, which
    // keeps them (populating `edges`). Assert both halves of the contrast.
    let make_rows = || {
        vec![
            QueryRow::from_entity(EntityResult::EdgeId(EdgeId::new(10).unwrap())),
            QueryRow::from_entity(EntityResult::EdgeId(EdgeId::new(11).unwrap())),
        ]
    };

    let dropped = QueryResults::new(Box::new(MockIterator::new(make_rows())))
        .collect_edges()
        .unwrap();
    assert!(dropped.is_empty(), "collect_edges drops bare EdgeId rows");

    let kept = QueryResults::new(Box::new(MockIterator::new(make_rows())))
        .collect_structured_edges()
        .unwrap();
    assert_eq!(kept.len(), 2, "collect_structured_edges keeps EdgeId rows");
}

#[test]
fn test_edge_query_result_edges_with_scores() {
    let rows = vec![
        QueryRow::with_score(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1)), 0.9),
        QueryRow::with_score(EntityResult::Edge(edge_with(11, 2, 3, "KNOWS", 2)), 0.8),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    let pairs = structured.edges_with_scores().expect("scores available");
    assert_eq!(
        pairs,
        vec![
            (EdgeId::new(10).unwrap(), 0.9),
            (EdgeId::new(11).unwrap(), 0.8),
        ]
    );

    // No scores -> None (mirrors nodes_with_scores).
    let no_scores = QueryResults::new(Box::new(MockIterator::new(vec![QueryRow::from_entity(
        EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1)),
    )])))
    .collect_structured_edges()
    .unwrap();
    assert!(no_scores.edges_with_scores().is_none());
}

#[test]
fn test_edge_query_result_edges_with_versions() {
    let rows = vec![
        QueryRow::from_entity(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1)))
            .at_time(100.into()),
        QueryRow::from_entity(EntityResult::Edge(edge_with(11, 2, 3, "KNOWS", 2)))
            .at_time(200.into()),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    let pairs = structured
        .edges_with_versions()
        .expect("versions available");
    assert_eq!(
        pairs,
        vec![
            (EdgeId::new(10).unwrap(), VersionId::new(100).unwrap()),
            (EdgeId::new(11).unwrap(), VersionId::new(200).unwrap()),
        ]
    );

    // No timestamps -> None (mirrors nodes_with_versions).
    let no_versions = QueryResults::new(Box::new(MockIterator::new(vec![QueryRow::from_entity(
        EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1)),
    )])))
    .collect_structured_edges()
    .unwrap();
    assert!(no_versions.edges_with_versions().is_none());
}

#[test]
fn test_collect_structured_edges_node_score_does_not_flip_gate() {
    // Honesty guard (finding 7): a node row carrying a score/timestamp in a mixed
    // stream must NOT turn the edge result's `scores`/`versions` into all-default `Some`.
    // Only edge/edge-id rows may flip the gate. (Unreachable in practice -- EdgeScan is
    // homogeneous -- but proves the two-pass gate is edge-only.)
    let rows = vec![
        QueryRow::with_score(EntityResult::Node(test_node(1)), 0.7).at_time(999.into()),
        QueryRow::from_entity(EntityResult::Edge(edge_with(10, 1, 2, "KNOWS", 1))),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured_edges().unwrap();
    assert_eq!(structured.len(), 1, "only the edge row survives");
    assert!(
        structured.scores.is_none(),
        "node-only score must not gate edge scores on"
    );
    assert!(
        structured.versions.is_none(),
        "node-only timestamp must not gate edge versions on"
    );
}

#[test]
fn test_path_type_alias() {
    let path: Path = vec![
        EntityId::Node(NodeId::new(1).unwrap()),
        EntityId::Node(NodeId::new(2).unwrap()),
    ];
    assert_eq!(path.len(), 2);
}

// ==================== Error Handling Tests ====================

#[test]
fn test_collect_structured_with_negative_timestamp() {
    // Negative timestamps should be clamped to 0
    let rows = vec![
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(1).unwrap()))
            .at_time((-100i64).into()),
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(2).unwrap()))
            .at_time((-50i64).into()),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured().unwrap();
    assert_eq!(structured.len(), 2);
    assert!(structured.versions.is_some());

    // Both negative timestamps should be clamped to VersionId(0)
    let versions = structured.versions.unwrap();
    assert_eq!(versions[0], VersionId::new(0).unwrap());
    assert_eq!(versions[1], VersionId::new(0).unwrap());
}

#[test]
fn test_collect_structured_with_large_valid_timestamp() {
    // Test with large timestamps that are valid
    // Use values well below i64::MAX to ensure they're valid
    let large_ts = i64::MAX / 2;
    let rows = vec![
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(1).unwrap()))
            .at_time(large_ts.into()),
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(2).unwrap()))
            .at_time((large_ts - 1000).into()),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured().unwrap();
    assert_eq!(structured.len(), 2);
    assert!(structured.versions.is_some());

    let versions = structured.versions.unwrap();
    assert_eq!(versions[0], VersionId::new(large_ts as u64).unwrap());
    assert_eq!(
        versions[1],
        VersionId::new((large_ts - 1000) as u64).unwrap()
    );
}

#[test]
fn test_collect_structured_with_invalid_timestamp() {
    // Create a timestamp that will exceed MAX_VALID_ID when cast to u64
    // Since MAX_VALID_ID = u64::MAX - 1000, we need i64::MAX which becomes
    // 9223372036854775807 as u64, which is less than MAX_VALID_ID
    // So we create a custom row with an artificially large timestamp

    // Note: Since Timestamp is i64, the maximum positive value is i64::MAX
    // which as u64 is 9223372036854775807, which is actually < MAX_VALID_ID
    // This means we can't actually create an invalid timestamp through normal means
    // The invalid case would only occur with corrupted data or future changes

    // For now, let's test that very large timestamps still work
    let rows = vec![
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(1).unwrap()))
            .at_time((i64::MAX - 1000).into()),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let result = results.collect_structured();
    // Should succeed since i64::MAX as u64 < MAX_VALID_ID
    assert!(result.is_ok());
}

#[test]
fn test_query_result_display_with_nan_scores() {
    let nodes = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];
    let scores = vec![f32::NAN, 0.8];
    let result = QueryResult::with_nodes(nodes).with_scores(scores);

    let display = format!("{}", result);
    assert!(display.contains("Score"));
    assert!(display.contains("NaN"));
    assert!(display.contains("0.8000"));
}

#[test]
fn test_query_result_display_with_infinity_scores() {
    let nodes = vec![NodeId::new(1).unwrap()];
    let scores = vec![f32::INFINITY];
    let result = QueryResult::with_nodes(nodes).with_scores(scores);

    let display = format!("{}", result);
    assert!(display.contains("Score"));
    assert!(display.contains("inf"));
}

#[test]
fn test_collect_structured_mixed_timestamps() {
    // Test mixed positive, negative, and zero timestamps
    let rows = vec![
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(1).unwrap())).at_time(100.into()),
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(2).unwrap()))
            .at_time((-50i64).into()),
        QueryRow::from_entity(EntityResult::NodeId(NodeId::new(3).unwrap())).at_time(0.into()),
    ];
    let results = QueryResults::new(Box::new(MockIterator::new(rows)));

    let structured = results.collect_structured().unwrap();
    assert_eq!(structured.len(), 3);
    assert!(structured.versions.is_some());

    let versions = structured.versions.unwrap();
    assert_eq!(versions[0], VersionId::new(100).unwrap());
    assert_eq!(versions[1], VersionId::new(0).unwrap()); // Clamped
    assert_eq!(versions[2], VersionId::new(0).unwrap());
}
