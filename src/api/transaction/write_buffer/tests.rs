use super::*;
use crate::core::temporal::time;

#[test]
fn test_write_buffer_creation() {
    let buffer = WriteBuffer::new();
    assert_eq!(buffer.len(), 0);
    assert!(buffer.is_empty());
}

#[test]
fn test_write_buffer_add_node() {
    let mut buffer = WriteBuffer::new();
    let node_id = NodeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Person")
        .unwrap();
    let properties = PropertyMap::new();
    let valid_from = time::now();

    buffer
        .add(BufferedWrite::CreateNode {
            node_id,
            version_id,
            label,
            properties,
            valid_from,
            provenance: None,
        })
        .unwrap();

    assert_eq!(buffer.len(), 1);
    assert!(!buffer.is_empty());
    assert!(buffer.has_modified_node(node_id));
    assert!(!buffer.has_modified_node(NodeId::new(2).unwrap()));
}

#[test]
fn test_write_buffer_add_edge() {
    let mut buffer = WriteBuffer::new();
    let edge_id = EdgeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("KNOWS")
        .unwrap();
    let properties = PropertyMap::new();
    let valid_from = time::now();

    buffer
        .add(BufferedWrite::CreateEdge {
            edge_id,
            version_id,
            source,
            target,
            label,
            properties,
            valid_from,
            provenance: None,
        })
        .unwrap();

    assert_eq!(buffer.len(), 1);
    assert!(buffer.has_modified_edge(edge_id));
    assert!(!buffer.has_modified_edge(EdgeId::new(2).unwrap()));
}

#[test]
fn test_write_buffer_multiple_operations() {
    let mut buffer = WriteBuffer::new();
    let node_id = NodeId::new(1).unwrap();
    let edge_id = EdgeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Test")
        .unwrap();
    let properties = PropertyMap::new();
    let valid_from = time::now();

    // Add node
    buffer
        .add(BufferedWrite::CreateNode {
            node_id,
            version_id,
            label,
            properties: properties.clone(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Add edge
    buffer
        .add(BufferedWrite::CreateEdge {
            edge_id,
            version_id,
            source: node_id,
            target: NodeId::new(2).unwrap(),
            label,
            properties,
            valid_from,
            provenance: None,
        })
        .unwrap();

    assert_eq!(buffer.len(), 2);
    assert!(buffer.has_modified_node(node_id));
    assert!(buffer.has_modified_edge(edge_id));
}

#[test]
fn test_write_buffer_clear() {
    let mut buffer = WriteBuffer::new();
    let node_id = NodeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Test")
        .unwrap();
    let properties = PropertyMap::new();
    let valid_from = time::now();

    buffer
        .add(BufferedWrite::CreateNode {
            node_id,
            version_id,
            label,
            properties,
            valid_from,
            provenance: None,
        })
        .unwrap();

    assert_eq!(buffer.len(), 1);

    buffer.clear();

    assert_eq!(buffer.len(), 0);
    assert!(buffer.is_empty());
    assert!(!buffer.has_modified_node(node_id));
}

#[test]
fn test_write_buffer_update_tracking() {
    let mut buffer = WriteBuffer::new();
    let node_id = NodeId::new(1).unwrap();
    let version_id_1 = VersionId::new(1).unwrap();
    let version_id_2 = VersionId::new(2).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Test")
        .unwrap();
    let properties = PropertyMap::new();
    let valid_from = time::now();

    // Create node
    buffer
        .add(BufferedWrite::CreateNode {
            node_id,
            version_id: version_id_1,
            label,
            properties: properties.clone(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Update same node
    buffer
        .add(BufferedWrite::UpdateNode {
            node_id,
            version_id: version_id_2,
            label,
            properties,
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should have 2 operations, but node appears once in modified_nodes
    assert_eq!(buffer.len(), 2);
    assert!(buffer.has_modified_node(node_id));

    // The most recent operation index should be stored
    assert_eq!(buffer.modified_nodes.get(&node_id), Some(&1));
}

#[test]
fn test_capacity_exceeded() {
    // Create buffer with small capacity
    let mut buffer = WriteBuffer::with_max_operations(2);
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Test")
        .unwrap();
    let properties = PropertyMap::new();
    let valid_from = time::now();

    // Add first operation - should succeed
    buffer
        .add(BufferedWrite::CreateNode {
            node_id: NodeId::new(1).unwrap(),
            version_id: VersionId::new(1).unwrap(),
            label,
            properties: properties.clone(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Add second operation - should succeed
    buffer
        .add(BufferedWrite::CreateNode {
            node_id: NodeId::new(2).unwrap(),
            version_id: VersionId::new(2).unwrap(),
            label,
            properties: properties.clone(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Add third operation - should fail (exceeds capacity)
    let result = buffer.add(BufferedWrite::CreateNode {
        node_id: NodeId::new(3).unwrap(),
        version_id: VersionId::new(3).unwrap(),
        label,
        properties,
        valid_from,
        provenance: None,
    });

    assert!(result.is_err());
    match result.unwrap_err() {
        crate::core::error::Error::Storage(StorageError::CapacityExceeded {
            resource,
            current,
            limit,
        }) => {
            assert_eq!(resource, "transaction operations");
            assert_eq!(current, 2);
            assert_eq!(limit, 2);
        }
        _ => panic!("Expected CapacityExceeded error"),
    }
}

#[test]
fn test_write_buffer_with_capacity() {
    let buffer = WriteBuffer::with_capacity(10);
    assert_eq!(buffer.operations.capacity(), 10);
    assert!(buffer.is_empty());
}

#[test]
fn test_vector_operations_tracking_nodes() {
    use crate::core::property::PropertyValue;

    let mut buffer = WriteBuffer::new();
    let node_id = NodeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Document")
        .unwrap();
    let valid_from = time::now();

    // Initially, no vector operations
    assert!(!buffer.has_vector_operations());

    // Create node with vector property
    let mut props = PropertyMap::new();
    props = props
        .builder()
        .insert("embedding", PropertyValue::vector([0.1, 0.2, 0.3]))
        .build();

    buffer
        .add(BufferedWrite::CreateNode {
            node_id,
            version_id,
            label,
            properties: props,
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should now track vector operations
    assert!(buffer.has_vector_operations());
}

#[test]
fn test_vector_operations_tracking_no_vectors() {
    let mut buffer = WriteBuffer::new();
    let node_id = NodeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Person")
        .unwrap();
    let valid_from = time::now();

    // Create node with only scalar properties (no vectors)
    let props = PropertyMap::new()
        .builder()
        .insert("name", "Alice")
        .insert("age", 30i64)
        .insert("active", true)
        .build();

    buffer
        .add(BufferedWrite::CreateNode {
            node_id,
            version_id,
            label,
            properties: props,
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should NOT track vector operations
    assert!(!buffer.has_vector_operations());
}

#[test]
fn test_vector_operations_clear() {
    use crate::core::property::PropertyValue;

    let mut buffer = WriteBuffer::new();
    let node_id = NodeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Document")
        .unwrap();
    let valid_from = time::now();

    // Add operation with vector
    let props = PropertyMap::new()
        .builder()
        .insert("embedding", PropertyValue::vector([0.1, 0.2, 0.3]))
        .build();

    buffer
        .add(BufferedWrite::CreateNode {
            node_id,
            version_id,
            label,
            properties: props,
            valid_from,
            provenance: None,
        })
        .unwrap();

    assert!(buffer.has_vector_operations());

    // Clear should reset the flag
    buffer.clear();
    assert!(!buffer.has_vector_operations());
    assert!(buffer.is_empty());
}

#[test]
fn test_vector_operations_tracking_edges() {
    use crate::core::property::PropertyValue;

    let mut buffer = WriteBuffer::new();
    let edge_id = EdgeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("SIMILAR_TO")
        .unwrap();
    let valid_from = time::now();

    // Initially, no vector operations
    assert!(!buffer.has_vector_operations());

    // Create edge with vector property
    let props = PropertyMap::new()
        .builder()
        .insert("similarity", PropertyValue::vector([0.95, 0.85, 0.90]))
        .build();

    buffer
        .add(BufferedWrite::CreateEdge {
            edge_id,
            version_id,
            source,
            target,
            label,
            properties: props,
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should now track vector operations
    assert!(buffer.has_vector_operations());
}

#[test]
fn test_vector_operations_update_node() {
    use crate::core::property::PropertyValue;

    let mut buffer = WriteBuffer::new();
    let node_id = NodeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Document")
        .unwrap();
    let valid_from = time::now();

    // Update node with vector property
    let props = PropertyMap::new()
        .builder()
        .insert("embedding", PropertyValue::vector([0.1, 0.2, 0.3]))
        .build();

    buffer
        .add(BufferedWrite::UpdateNode {
            node_id,
            version_id,
            label,
            properties: props,
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should track vector operations
    assert!(buffer.has_vector_operations());
}

#[test]
fn test_vector_operations_update_edge() {
    use crate::core::property::PropertyValue;

    let mut buffer = WriteBuffer::new();
    let edge_id = EdgeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("SIMILAR_TO")
        .unwrap();
    let valid_from = time::now();

    // Update edge with vector property
    let props = PropertyMap::new()
        .builder()
        .insert("similarity", PropertyValue::vector([0.95]))
        .build();

    buffer
        .add(BufferedWrite::UpdateEdge {
            edge_id,
            version_id,
            source,
            target,
            label,
            properties: props,
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should track vector operations
    assert!(buffer.has_vector_operations());
}

#[test]
fn test_vector_operations_mark_manually() {
    let mut buffer = WriteBuffer::new();

    assert!(!buffer.has_vector_operations());

    // Manually mark as having vector operations
    buffer.mark_has_vector_operations();

    assert!(buffer.has_vector_operations());
}

#[test]
fn test_vector_operations_mixed_operations() {
    use crate::core::property::PropertyValue;

    let mut buffer = WriteBuffer::new();
    let valid_from = time::now();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Test")
        .unwrap();

    // Add several operations without vectors
    for i in 0..5 {
        buffer
            .add(BufferedWrite::CreateNode {
                node_id: NodeId::new(i).unwrap(),
                version_id: VersionId::new(i).unwrap(),
                label,
                properties: PropertyMap::new().builder().insert("id", i as i64).build(),
                valid_from,
                provenance: None,
            })
            .unwrap();
    }

    assert!(!buffer.has_vector_operations());

    // Add one operation with a vector
    let props = PropertyMap::new()
        .builder()
        .insert("embedding", PropertyValue::vector([0.1, 0.2]))
        .build();

    buffer
        .add(BufferedWrite::CreateNode {
            node_id: NodeId::new(100).unwrap(),
            version_id: VersionId::new(100).unwrap(),
            label,
            properties: props,
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should now track vector operations
    assert!(buffer.has_vector_operations());

    // Add more non-vector operations - flag should remain true
    for i in 6..10 {
        buffer
            .add(BufferedWrite::CreateNode {
                node_id: NodeId::new(i).unwrap(),
                version_id: VersionId::new(i).unwrap(),
                label,
                properties: PropertyMap::new().builder().insert("id", i as i64).build(),
                valid_from,
                provenance: None,
            })
            .unwrap();
    }

    assert!(buffer.has_vector_operations());
}

#[test]
fn test_edge_operations_tracking_create_edge() {
    let mut buffer = WriteBuffer::new();
    let edge_id = EdgeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("KNOWS")
        .unwrap();
    let valid_from = time::now();

    // Initially, no edge operations
    assert!(!buffer.has_edge_operations());

    // Create edge
    buffer
        .add(BufferedWrite::CreateEdge {
            edge_id,
            version_id,
            source,
            target,
            label,
            properties: PropertyMap::new(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should now track edge operations
    assert!(buffer.has_edge_operations());
}

#[test]
fn test_edge_operations_tracking_update_edge() {
    let mut buffer = WriteBuffer::new();
    let edge_id = EdgeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("KNOWS")
        .unwrap();
    let valid_from = time::now();

    // Initially, no edge operations
    assert!(!buffer.has_edge_operations());

    // Update edge (property-only, doesn't change topology)
    buffer
        .add(BufferedWrite::UpdateEdge {
            edge_id,
            version_id,
            source,
            target,
            label,
            properties: PropertyMap::new(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should NOT track edge operations (property updates don't affect adjacency)
    assert!(!buffer.has_edge_operations());
}

#[test]
fn test_edge_operations_tracking_delete_edge() {
    let mut buffer = WriteBuffer::new();
    let edge_id = EdgeId::new(1).unwrap();

    // Initially, no edge operations
    assert!(!buffer.has_edge_operations());

    // Delete edge
    buffer
        .add(BufferedWrite::DeleteEdge {
            edge_id,
            valid_from: crate::core::temporal::time::now(),
            provenance: None,
        })
        .unwrap();

    // Should now track edge operations
    assert!(buffer.has_edge_operations());
}

#[test]
fn test_edge_operations_tracking_only_nodes() {
    let mut buffer = WriteBuffer::new();
    let node_id = NodeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Person")
        .unwrap();
    let valid_from = time::now();

    // Create node (no edge operations)
    let props = PropertyMap::new().builder().insert("name", "Alice").build();

    buffer
        .add(BufferedWrite::CreateNode {
            node_id,
            version_id,
            label,
            properties: props,
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should NOT track edge operations
    assert!(!buffer.has_edge_operations());
}

#[test]
fn test_edge_operations_tracking_clear() {
    let mut buffer = WriteBuffer::new();
    let edge_id = EdgeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("KNOWS")
        .unwrap();
    let valid_from = time::now();

    // Add edge operation
    buffer
        .add(BufferedWrite::CreateEdge {
            edge_id,
            version_id,
            source,
            target,
            label,
            properties: PropertyMap::new(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    assert!(buffer.has_edge_operations());

    // Clear should reset the flag
    buffer.clear();
    assert!(!buffer.has_edge_operations());
    assert!(buffer.is_empty());
}

#[test]
fn test_edge_operations_tracking_mixed_operations() {
    let mut buffer = WriteBuffer::new();
    let node_id = NodeId::new(1).unwrap();
    let edge_id = EdgeId::new(1).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Person")
        .unwrap();
    let valid_from = time::now();

    // Initially, no edge operations
    assert!(!buffer.has_edge_operations());

    // Add node operation
    buffer
        .add(BufferedWrite::CreateNode {
            node_id,
            version_id,
            label,
            properties: PropertyMap::new(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should still be false (only node operations so far)
    assert!(!buffer.has_edge_operations());

    // Add edge operation
    buffer
        .add(BufferedWrite::CreateEdge {
            edge_id,
            version_id,
            source: node_id,
            target: NodeId::new(2).unwrap(),
            label,
            properties: PropertyMap::new(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    // Should now track edge operations
    assert!(buffer.has_edge_operations());

    // Add more node operations - flag should remain true
    buffer
        .add(BufferedWrite::CreateNode {
            node_id: NodeId::new(3).unwrap(),
            version_id: VersionId::new(2).unwrap(),
            label,
            properties: PropertyMap::new(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    assert!(buffer.has_edge_operations());
}

#[test]
fn test_edge_operations_tracking_create_update_distinction() {
    let mut buffer = WriteBuffer::new();
    let edge_id_1 = EdgeId::new(1).unwrap();
    let edge_id_2 = EdgeId::new(2).unwrap();
    let version_id = VersionId::new(1).unwrap();
    let source = NodeId::new(1).unwrap();
    let target = NodeId::new(2).unwrap();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("KNOWS")
        .unwrap();
    let valid_from = time::now();

    // Initially, no edge operations
    assert!(!buffer.has_edge_operations());

    // UpdateEdge alone should NOT trigger the flag
    buffer
        .add(BufferedWrite::UpdateEdge {
            edge_id: edge_id_1,
            version_id,
            source,
            target,
            label,
            properties: PropertyMap::new(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    assert!(!buffer.has_edge_operations());

    // CreateEdge SHOULD trigger the flag
    buffer
        .add(BufferedWrite::CreateEdge {
            edge_id: edge_id_2,
            version_id,
            source,
            target,
            label,
            properties: PropertyMap::new(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    assert!(buffer.has_edge_operations());

    // Clear and test with DeleteEdge
    buffer.clear();
    assert!(!buffer.has_edge_operations());

    // UpdateEdge alone still shouldn't trigger
    buffer
        .add(BufferedWrite::UpdateEdge {
            edge_id: edge_id_1,
            version_id,
            source,
            target,
            label,
            properties: PropertyMap::new(),
            valid_from,
            provenance: None,
        })
        .unwrap();

    assert!(!buffer.has_edge_operations());

    // DeleteEdge SHOULD trigger the flag
    buffer
        .add(BufferedWrite::DeleteEdge {
            edge_id: edge_id_1,
            valid_from,
            provenance: None,
        })
        .unwrap();

    assert!(buffer.has_edge_operations());
}

// =========================================================================
// Phase 3: True Bi-Temporal - BufferedWrite with valid_from Tests
// =========================================================================

#[test]
fn test_buffered_write_stores_valid_from_separately() {
    use crate::core::hlc::HybridTimestamp;

    let valid_from = HybridTimestamp::new(1000, 0).unwrap();

    let write = BufferedWrite::CreateNode {
        node_id: NodeId::new(1).unwrap(),
        version_id: VersionId::new(1).unwrap(),
        label: crate::core::interning::GLOBAL_INTERNER
            .intern("Person")
            .unwrap(),
        properties: PropertyMap::new(),
        valid_from,
        provenance: None,
    };

    match write {
        BufferedWrite::CreateNode { valid_from: vf, .. } => {
            assert_eq!(vf, valid_from);
        }
        _ => panic!("Wrong variant"),
    }
}

#[test]
fn test_buffered_write_update_stores_valid_from() {
    use crate::core::hlc::HybridTimestamp;

    let valid_from = HybridTimestamp::new(2000, 0).unwrap();

    let write = BufferedWrite::UpdateNode {
        node_id: NodeId::new(1).unwrap(),
        version_id: VersionId::new(2).unwrap(),
        label: crate::core::interning::GLOBAL_INTERNER
            .intern("Person")
            .unwrap(),
        properties: PropertyMap::new(),
        valid_from,
        provenance: None,
    };

    match write {
        BufferedWrite::UpdateNode { valid_from: vf, .. } => {
            assert_eq!(vf, valid_from);
        }
        _ => panic!("Wrong variant"),
    }
}

#[test]
fn test_buffered_write_create_edge_stores_valid_from() {
    use crate::core::hlc::HybridTimestamp;

    let valid_from = HybridTimestamp::new(3000, 0).unwrap();

    let write = BufferedWrite::CreateEdge {
        edge_id: EdgeId::new(1).unwrap(),
        version_id: VersionId::new(1).unwrap(),
        source: NodeId::new(1).unwrap(),
        target: NodeId::new(2).unwrap(),
        label: crate::core::interning::GLOBAL_INTERNER
            .intern("KNOWS")
            .unwrap(),
        properties: PropertyMap::new(),
        valid_from,
        provenance: None,
    };

    match write {
        BufferedWrite::CreateEdge { valid_from: vf, .. } => {
            assert_eq!(vf, valid_from);
        }
        _ => panic!("Wrong variant"),
    }
}

#[test]
fn test_buffered_write_update_edge_stores_valid_from() {
    use crate::core::hlc::HybridTimestamp;

    let valid_from = HybridTimestamp::new(4000, 0).unwrap();

    let write = BufferedWrite::UpdateEdge {
        edge_id: EdgeId::new(1).unwrap(),
        version_id: VersionId::new(2).unwrap(),
        source: NodeId::new(1).unwrap(),
        target: NodeId::new(2).unwrap(),
        label: crate::core::interning::GLOBAL_INTERNER
            .intern("KNOWS")
            .unwrap(),
        properties: PropertyMap::new(),
        valid_from,
        provenance: None,
    };

    match write {
        BufferedWrite::UpdateEdge { valid_from: vf, .. } => {
            assert_eq!(vf, valid_from);
        }
        _ => panic!("Wrong variant"),
    }
}
