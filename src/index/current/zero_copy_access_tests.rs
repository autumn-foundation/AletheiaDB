use super::tests::{create_test_edge, create_test_node};
use super::*;
use crate::core::interning::GLOBAL_INTERNER;

// ========================================================================
// Tests for with_node callback method
// ========================================================================

/// Test that with_node provides zero-copy access to node data.
#[test]
fn test_with_node_returns_value() {
    let indexes = CurrentIndexes::new();
    let node = create_test_node(1, "Person");
    indexes.insert_node(node);

    // Use with_node to extract label without cloning the entire node
    let label = indexes.with_node(NodeId::new(1).unwrap(), |n| n.label);
    assert!(label.is_some());

    let person_label = GLOBAL_INTERNER.intern("Person").unwrap();
    assert_eq!(label.unwrap(), person_label);
}

/// Test that with_node returns None for non-existent node.
#[test]
fn test_with_node_nonexistent() {
    let indexes = CurrentIndexes::new();

    let result = indexes.with_node(NodeId::new(999).unwrap(), |n| n.label);
    assert!(result.is_none());
}

/// Test that with_node can extract multiple fields in a single call.
#[test]
fn test_with_node_extract_multiple_fields() {
    let indexes = CurrentIndexes::new();
    let node = create_test_node(42, "Company");
    indexes.insert_node(node);

    // Extract multiple fields in one closure
    let (id, label) = indexes
        .with_node(NodeId::new(42).unwrap(), |n| (n.id, n.label))
        .unwrap();

    assert_eq!(id, NodeId::new(42).unwrap());
    let company_label = GLOBAL_INTERNER.intern("Company").unwrap();
    assert_eq!(label, company_label);
}

/// Test that with_node can perform computations on node data.
#[test]
fn test_with_node_computation() {
    let indexes = CurrentIndexes::new();
    let node = create_test_node(5, "Person");
    indexes.insert_node(node);

    let person_label = GLOBAL_INTERNER.intern("Person").unwrap();

    // Check if node has a specific label
    let is_person = indexes
        .with_node(NodeId::new(5).unwrap(), |n| n.label == person_label)
        .unwrap_or(false);

    assert!(is_person);
}

// ========================================================================
// Tests for with_edge callback method
// ========================================================================

/// Test that with_edge provides zero-copy access to edge data.
#[test]
fn test_with_edge_returns_value() {
    let indexes = CurrentIndexes::new();
    let edge = create_test_edge(1, 10, 20, "KNOWS");
    indexes.insert_edge(edge);

    // Use with_edge to extract endpoints without cloning
    let endpoints = indexes.with_edge(EdgeId::new(1).unwrap(), |e| (e.source, e.target));
    assert!(endpoints.is_some());

    let (source, target) = endpoints.unwrap();
    assert_eq!(source, NodeId::new(10).unwrap());
    assert_eq!(target, NodeId::new(20).unwrap());
}

/// Test that with_edge returns None for non-existent edge.
#[test]
fn test_with_edge_nonexistent() {
    let indexes = CurrentIndexes::new();

    let result = indexes.with_edge(EdgeId::new(999).unwrap(), |e| e.label);
    assert!(result.is_none());
}

/// Test that with_edge can extract label.
#[test]
fn test_with_edge_extract_label() {
    let indexes = CurrentIndexes::new();
    let edge = create_test_edge(7, 1, 2, "FOLLOWS");
    indexes.insert_edge(edge);

    let label = indexes
        .with_edge(EdgeId::new(7).unwrap(), |e| e.label)
        .unwrap();

    let follows_label = GLOBAL_INTERNER.intern("FOLLOWS").unwrap();
    assert_eq!(label, follows_label);
}

// ========================================================================
// Tests for get_node_label field accessor
// ========================================================================

/// Test that get_node_label returns the label without cloning.
#[test]
fn test_get_node_label() {
    let indexes = CurrentIndexes::new();
    let node = create_test_node(1, "Person");
    indexes.insert_node(node);

    let label = indexes.get_node_label(NodeId::new(1).unwrap());
    assert!(label.is_some());

    let person_label = GLOBAL_INTERNER.intern("Person").unwrap();
    assert_eq!(label.unwrap(), person_label);
}

/// Test that get_node_label returns None for non-existent node.
#[test]
fn test_get_node_label_nonexistent() {
    let indexes = CurrentIndexes::new();

    let label = indexes.get_node_label(NodeId::new(999).unwrap());
    assert!(label.is_none());
}

// ========================================================================
// Tests for get_edge_endpoints field accessor
// ========================================================================

/// Test that get_edge_endpoints returns source and target.
#[test]
fn test_get_edge_endpoints() {
    let indexes = CurrentIndexes::new();
    let edge = create_test_edge(1, 10, 20, "KNOWS");
    indexes.insert_edge(edge);

    let endpoints = indexes.get_edge_endpoints(EdgeId::new(1).unwrap());
    assert!(endpoints.is_some());

    let (source, target) = endpoints.unwrap();
    assert_eq!(source, NodeId::new(10).unwrap());
    assert_eq!(target, NodeId::new(20).unwrap());
}

/// Test that get_edge_endpoints returns None for non-existent edge.
#[test]
fn test_get_edge_endpoints_nonexistent() {
    let indexes = CurrentIndexes::new();

    let endpoints = indexes.get_edge_endpoints(EdgeId::new(999).unwrap());
    assert!(endpoints.is_none());
}

// ========================================================================
// Tests for get_edge_label field accessor
// ========================================================================

/// Test that get_edge_label returns the label without cloning.
#[test]
fn test_get_edge_label() {
    let indexes = CurrentIndexes::new();
    let edge = create_test_edge(1, 10, 20, "KNOWS");
    indexes.insert_edge(edge);

    let label = indexes.get_edge_label(EdgeId::new(1).unwrap());
    assert!(label.is_some());

    let knows_label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    assert_eq!(label.unwrap(), knows_label);
}

/// Test that get_edge_label returns None for non-existent edge.
#[test]
fn test_get_edge_label_nonexistent() {
    let indexes = CurrentIndexes::new();

    let label = indexes.get_edge_label(EdgeId::new(999).unwrap());
    assert!(label.is_none());
}

// ========================================================================
// Tests for get_edge_source and get_edge_target field accessors
// ========================================================================

/// Test that get_edge_source returns the source node.
#[test]
fn test_get_edge_source() {
    let indexes = CurrentIndexes::new();
    let edge = create_test_edge(1, 10, 20, "KNOWS");
    indexes.insert_edge(edge);

    let source = indexes.get_edge_source(EdgeId::new(1).unwrap());
    assert!(source.is_some());
    assert_eq!(source.unwrap(), NodeId::new(10).unwrap());
}

/// Test that get_edge_source returns None for non-existent edge.
#[test]
fn test_get_edge_source_nonexistent() {
    let indexes = CurrentIndexes::new();

    let source = indexes.get_edge_source(EdgeId::new(999).unwrap());
    assert!(source.is_none());
}

/// Test that get_edge_target returns the target node.
#[test]
fn test_get_edge_target() {
    let indexes = CurrentIndexes::new();
    let edge = create_test_edge(1, 10, 20, "KNOWS");
    indexes.insert_edge(edge);

    let target = indexes.get_edge_target(EdgeId::new(1).unwrap());
    assert!(target.is_some());
    assert_eq!(target.unwrap(), NodeId::new(20).unwrap());
}

/// Test that get_edge_target returns None for non-existent edge.
#[test]
fn test_get_edge_target_nonexistent() {
    let indexes = CurrentIndexes::new();

    let target = indexes.get_edge_target(EdgeId::new(999).unwrap());
    assert!(target.is_none());
}

#[test]
fn test_iter_nodes_returns_references() {
    let indexes = CurrentIndexes::new();
    let node = create_test_node(1, "Person");
    indexes.insert_node(node.clone());

    // Should be able to deref without clone
    let collected: Vec<_> = indexes.iter_nodes().map(|n| n.id).collect();
    assert_eq!(collected.len(), 1);
    assert_eq!(collected[0], node.id);

    // Should be able to clone when needed
    let cloned: Vec<Node> = indexes.iter_nodes().map(|n| n.clone()).collect();
    assert_eq!(cloned.len(), 1);
    assert_eq!(cloned[0].id, node.id);
}

#[test]
fn test_iter_edges_returns_references() {
    let indexes = CurrentIndexes::new();
    let edge = create_test_edge(1, 0, 1, "KNOWS");
    indexes.insert_edge(edge.clone());

    // Should be able to deref without clone
    let collected: Vec<_> = indexes.iter_edges().map(|e| e.id).collect();
    assert_eq!(collected.len(), 1);
    assert_eq!(collected[0], edge.id);

    // Should be able to clone when needed
    let cloned: Vec<Edge> = indexes.iter_edges().map(|e| e.clone()).collect();
    assert_eq!(cloned.len(), 1);
    assert_eq!(cloned[0].id, edge.id);
}

// ========================================================================
// Tests for property accessors
// ========================================================================

/// Test that get_node_property returns a property value.
#[test]
fn test_get_node_property() {
    let indexes = CurrentIndexes::new();

    // Create a node with properties
    use crate::core::id::VersionId;
    use crate::core::property::PropertyMapBuilder;
    let node = Node::new(
        NodeId::new(1).unwrap(),
        GLOBAL_INTERNER.intern("Person").unwrap(),
        PropertyMapBuilder::new()
            .insert("name", "Alice")
            .insert("age", 30i64)
            .build(),
        VersionId::new(1).unwrap(),
    );
    indexes.insert_node(node);

    // Get specific properties
    let name = indexes.get_node_property(NodeId::new(1).unwrap(), "name");
    assert!(name.is_some());
    assert_eq!(name.unwrap().as_str(), Some("Alice"));

    let age = indexes.get_node_property(NodeId::new(1).unwrap(), "age");
    assert!(age.is_some());
    assert_eq!(age.unwrap().as_int(), Some(30));
}

/// Test that get_node_property returns None for non-existent property.
#[test]
fn test_get_node_property_missing_key() {
    let indexes = CurrentIndexes::new();
    let node = create_test_node(1, "Person");
    indexes.insert_node(node);

    let prop = indexes.get_node_property(NodeId::new(1).unwrap(), "nonexistent");
    assert!(prop.is_none());
}

/// Test that get_node_property returns None for non-existent node.
#[test]
fn test_get_node_property_nonexistent_node() {
    let indexes = CurrentIndexes::new();

    let prop = indexes.get_node_property(NodeId::new(999).unwrap(), "name");
    assert!(prop.is_none());
}

/// Test that get_edge_property returns a property value.
#[test]
fn test_get_edge_property() {
    let indexes = CurrentIndexes::new();

    // Create an edge with properties
    use crate::core::id::VersionId;
    use crate::core::property::PropertyMapBuilder;
    let edge = Edge::new(
        EdgeId::new(1).unwrap(),
        GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        NodeId::new(10).unwrap(),
        NodeId::new(20).unwrap(),
        PropertyMapBuilder::new()
            .insert("since", 2020i64)
            .insert("strength", 0.9f64)
            .build(),
        VersionId::new(1).unwrap(),
    );
    indexes.insert_edge(edge);

    // Get specific properties
    let since = indexes.get_edge_property(EdgeId::new(1).unwrap(), "since");
    assert!(since.is_some());
    assert_eq!(since.unwrap().as_int(), Some(2020));

    let strength = indexes.get_edge_property(EdgeId::new(1).unwrap(), "strength");
    assert!(strength.is_some());
    assert_eq!(strength.unwrap().as_float(), Some(0.9));
}

/// Test that get_edge_property returns None for non-existent property.
#[test]
fn test_get_edge_property_missing_key() {
    let indexes = CurrentIndexes::new();
    let edge = create_test_edge(1, 10, 20, "KNOWS");
    indexes.insert_edge(edge);

    let prop = indexes.get_edge_property(EdgeId::new(1).unwrap(), "nonexistent");
    assert!(prop.is_none());
}

/// Test that get_edge_property returns None for non-existent edge.
#[test]
fn test_get_edge_property_nonexistent_edge() {
    let indexes = CurrentIndexes::new();

    let prop = indexes.get_edge_property(EdgeId::new(999).unwrap(), "weight");
    assert!(prop.is_none());
}

// ========================================================================
// Tests for interned-key property accessors (hot path optimization)
// ========================================================================

/// Test that get_node_property_by_key works with pre-interned keys.
#[test]
fn test_get_node_property_by_key() {
    let indexes = CurrentIndexes::new();

    // Create a node with properties
    use crate::core::id::VersionId;
    use crate::core::property::PropertyMapBuilder;
    let node = Node::new(
        NodeId::new(1).unwrap(),
        GLOBAL_INTERNER.intern("Person").unwrap(),
        PropertyMapBuilder::new()
            .insert("name", "Alice")
            .insert("age", 30i64)
            .build(),
        VersionId::new(1).unwrap(),
    );
    indexes.insert_node(node);

    // Pre-intern the key
    let name_key = GLOBAL_INTERNER.intern("name").unwrap();

    // Get property using interned key
    let name = indexes.get_node_property_by_key(NodeId::new(1).unwrap(), &name_key);
    assert!(name.is_some());
    assert_eq!(name.unwrap().as_str(), Some("Alice"));
}

/// Test that get_node_property_by_key returns None for missing key.
#[test]
fn test_get_node_property_by_key_missing() {
    let indexes = CurrentIndexes::new();
    let node = create_test_node(1, "Person");
    indexes.insert_node(node);

    let nonexistent_key = GLOBAL_INTERNER.intern("nonexistent_key_test").unwrap();
    let prop = indexes.get_node_property_by_key(NodeId::new(1).unwrap(), &nonexistent_key);
    assert!(prop.is_none());
}

/// Test that get_edge_property_by_key works with pre-interned keys.
#[test]
fn test_get_edge_property_by_key() {
    let indexes = CurrentIndexes::new();

    // Create an edge with properties
    use crate::core::id::VersionId;
    use crate::core::property::PropertyMapBuilder;
    let edge = Edge::new(
        EdgeId::new(1).unwrap(),
        GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        NodeId::new(10).unwrap(),
        NodeId::new(20).unwrap(),
        PropertyMapBuilder::new().insert("since", 2020i64).build(),
        VersionId::new(1).unwrap(),
    );
    indexes.insert_edge(edge);

    // Pre-intern the key
    let since_key = GLOBAL_INTERNER.intern("since").unwrap();

    // Get property using interned key
    let since = indexes.get_edge_property_by_key(EdgeId::new(1).unwrap(), &since_key);
    assert!(since.is_some());
    assert_eq!(since.unwrap().as_int(), Some(2020));
}

/// Test that get_edge_property_by_key returns None for missing key.
#[test]
fn test_get_edge_property_by_key_missing() {
    let indexes = CurrentIndexes::new();
    let edge = create_test_edge(1, 10, 20, "KNOWS");
    indexes.insert_edge(edge);

    let nonexistent_key = GLOBAL_INTERNER.intern("nonexistent_edge_key_test").unwrap();
    let prop = indexes.get_edge_property_by_key(EdgeId::new(1).unwrap(), &nonexistent_key);
    assert!(prop.is_none());
}

// ========================================================================
// Integration tests - verify zero-copy methods work correctly with
// concurrent operations
// ========================================================================

/// Test that zero-copy methods work correctly under concurrent access.
#[test]
fn test_zero_copy_concurrent_access() {
    use std::sync::Arc;
    use std::thread;

    let indexes = Arc::new(CurrentIndexes::new());

    // Insert initial data
    for i in 0..100 {
        indexes.insert_node(create_test_node(i, "Node"));
        if i > 0 {
            indexes.insert_edge(create_test_edge(i, i - 1, i, "LINK"));
        }
    }

    let mut handles = Vec::new();

    // Spawn readers using zero-copy methods
    for _ in 0..4 {
        let indexes_clone = Arc::clone(&indexes);
        handles.push(thread::spawn(move || {
            for i in 0..100 {
                let node_id = NodeId::new(i).unwrap();
                let _label = indexes_clone.get_node_label(node_id);

                if i > 0 {
                    let edge_id = EdgeId::new(i).unwrap();
                    let _endpoints = indexes_clone.get_edge_endpoints(edge_id);
                    let _edge_label = indexes_clone.get_edge_label(edge_id);
                }
            }
        }));
    }

    // All threads should complete without issues
    for handle in handles {
        handle.join().expect("Thread should complete successfully");
    }
}

#[test]
fn test_iter_node_ids_optimization() {
    let indexes = CurrentIndexes::new();

    // Create nodes with properties to verify we're not cloning them
    let n1 = create_test_node(1, "Person");
    let n2 = create_test_node(2, "Person");
    indexes.insert_node(n1);
    indexes.insert_node(n2);

    // Collect IDs using new optimized method
    let ids: Vec<NodeId> = indexes.iter_node_ids().collect();

    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&NodeId::new(1).unwrap()));
    assert!(ids.contains(&NodeId::new(2).unwrap()));
}

#[test]
fn test_iter_edge_ids_optimization() {
    let indexes = CurrentIndexes::new();

    let e1 = create_test_edge(1, 0, 1, "KNOWS");
    let e2 = create_test_edge(2, 1, 2, "FOLLOWS");
    indexes.insert_edge(e1);
    indexes.insert_edge(e2);

    let ids: Vec<EdgeId> = indexes.iter_edge_ids().collect();

    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&EdgeId::new(1).unwrap()));
    assert!(ids.contains(&EdgeId::new(2).unwrap()));
}

// ========================================================================
// Tests for check_node_label (Issue #339)
// ========================================================================

/// check_node_label returns true when the node exists and its label matches.
#[test]
fn test_check_node_label_matches() {
    let indexes = CurrentIndexes::new();
    let node = create_test_node(1, "Person");
    indexes.insert_node(node);

    let person_label = GLOBAL_INTERNER.intern("Person").unwrap();
    assert!(indexes.check_node_label(NodeId::new(1).unwrap(), person_label));
}

/// check_node_label returns false when the node exists but its label differs.
#[test]
fn test_check_node_label_mismatch() {
    let indexes = CurrentIndexes::new();
    let node = create_test_node(1, "Person");
    indexes.insert_node(node);

    let company_label = GLOBAL_INTERNER.intern("Company").unwrap();
    assert!(!indexes.check_node_label(NodeId::new(1).unwrap(), company_label));
}

/// check_node_label returns false for a node that does not exist.
#[test]
fn test_check_node_label_nonexistent() {
    let indexes = CurrentIndexes::new();

    let person_label = GLOBAL_INTERNER.intern("Person").unwrap();
    assert!(!indexes.check_node_label(NodeId::new(999).unwrap(), person_label));
}

/// check_node_label is consistent with get_node_label for the same node.
#[test]
fn test_check_node_label_consistent_with_get_node_label() {
    let indexes = CurrentIndexes::new();
    let node = create_test_node(5, "Document");
    indexes.insert_node(node);

    let doc_label = GLOBAL_INTERNER.intern("Document").unwrap();
    let other_label = GLOBAL_INTERNER.intern("Article").unwrap();

    // check_node_label should agree with manual get_node_label comparison
    let node_id = NodeId::new(5).unwrap();
    let via_get = indexes
        .get_node_label(node_id)
        .map(|l| l == doc_label)
        .unwrap_or(false);
    assert_eq!(indexes.check_node_label(node_id, doc_label), via_get);

    let via_get_other = indexes
        .get_node_label(node_id)
        .map(|l| l == other_label)
        .unwrap_or(false);
    assert_eq!(
        indexes.check_node_label(node_id, other_label),
        via_get_other
    );
}
