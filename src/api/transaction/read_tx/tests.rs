use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;

use parking_lot::RwLock;
use std::sync::Arc;

// Helper to create a test ReadTransaction with snapshot
fn create_test_read_tx(tx_id: TxId, current: Arc<CurrentStorage>) -> ReadTransaction {
    let visibility_manager = Arc::new(TxVisibilityManager::new());
    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let snapshot = TransactionSnapshot {
        snapshot_timestamp: time::now(),
        active_transactions: None,
    };
    ReadTransaction::from_parts(tx_id, snapshot, current, visibility_manager, historical)
}

#[test]
fn test_read_transaction_creation() {
    let current = Arc::new(CurrentStorage::new());
    let tx = create_test_read_tx(TxId::new(1), current);

    assert_eq!(tx.tx_id(), TxId::new(1));
    let metadata = tx.metadata();
    assert_eq!(metadata.tx_id, TxId::new(1));
    assert!(metadata.is_read_only);
    assert_eq!(metadata.state, TxState::Active);
    assert_eq!(metadata.commit_timestamp, None);
}

#[test]
fn test_read_transaction_get_node() {
    let current = Arc::new(CurrentStorage::new());

    // Create a node in the storage
    let props = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert("age", 30i64)
        .build();
    let node_id = current.create_node("Person", props.clone()).unwrap();

    // Read through transaction
    let tx = create_test_read_tx(TxId::new(1), Arc::clone(&current));
    let node = tx.get_node(node_id).unwrap();

    assert_eq!(node.id, node_id);
    assert_eq!(
        node.get_property("name").and_then(|v| v.as_str()),
        Some("Alice")
    );
    assert_eq!(node.get_property("age").and_then(|v| v.as_int()), Some(30));
}

#[test]
fn test_read_transaction_get_node_not_found() {
    let current = Arc::new(CurrentStorage::new());
    let tx = create_test_read_tx(TxId::new(1), current);

    let result = tx.get_node(NodeId::new(999).unwrap());
    assert!(result.is_err());
}

#[test]
fn test_read_transaction_node_count() {
    let current = Arc::new(CurrentStorage::new());

    // Create some nodes
    let props = PropertyMapBuilder::new().build();
    current.create_node("Person", props.clone()).unwrap();
    current.create_node("Person", props.clone()).unwrap();
    current.create_node("Person", props).unwrap();

    let tx = create_test_read_tx(TxId::new(1), current);
    assert_eq!(tx.node_count(), 3);
}

#[test]
fn test_read_transaction_get_edges() {
    let current = Arc::new(CurrentStorage::new());

    // Create nodes and edge
    let props = PropertyMapBuilder::new().build();
    let node1 = current.create_node("Person", props.clone()).unwrap();
    let node2 = current.create_node("Person", props.clone()).unwrap();
    let edge_id = current.create_edge(node1, node2, "KNOWS", props).unwrap();

    let tx = create_test_read_tx(TxId::new(1), current);

    // Get edge
    let edge = tx.get_edge(edge_id).unwrap();
    assert_eq!(edge.id, edge_id);
    assert_eq!(edge.source, node1);
    assert_eq!(edge.target, node2);

    // Get outgoing edges
    let outgoing = tx.get_outgoing_edges(node1).unwrap();
    assert_eq!(outgoing.len(), 1);
    assert_eq!(outgoing[0], edge_id);

    // Get incoming edges
    let incoming = tx.get_incoming_edges(node2).unwrap();
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0], edge_id);
}

#[test]
fn test_read_transaction_get_outgoing_edges_with_label() {
    let current = Arc::new(CurrentStorage::new());

    let props = PropertyMapBuilder::new().build();
    let node1 = current.create_node("Person", props.clone()).unwrap();
    let node2 = current.create_node("Person", props.clone()).unwrap();
    let node3 = current.create_node("Person", props.clone()).unwrap();

    // Create edges with different labels
    let edge1 = current
        .create_edge(node1, node2, "KNOWS", props.clone())
        .unwrap();
    let _edge2 = current.create_edge(node1, node3, "FOLLOWS", props).unwrap();

    let tx = create_test_read_tx(TxId::new(1), current);

    // Get only KNOWS edges
    let knows_edges = tx.get_outgoing_edges_with_label(node1, "KNOWS").unwrap();
    assert_eq!(knows_edges.len(), 1);
    assert_eq!(knows_edges[0], edge1);

    // Get only FOLLOWS edges
    let follows_edges = tx.get_outgoing_edges_with_label(node1, "FOLLOWS").unwrap();
    assert_eq!(follows_edges.len(), 1);
}

#[test]
fn test_read_transaction_concurrent_access() {
    use std::thread;

    let current = Arc::new(CurrentStorage::new());

    // Pre-populate with data
    let props = PropertyMapBuilder::new().insert("value", 42i64).build();
    let node_id = current.create_node("Test", props).unwrap();

    // Spawn multiple reader threads
    let mut handles = vec![];
    for i in 0..10 {
        let current_clone = Arc::clone(&current);
        let handle = thread::spawn(move || {
            let tx = create_test_read_tx(TxId::new(i), current_clone);
            let node = tx.get_node(node_id).unwrap();
            assert_eq!(
                node.get_property("value").and_then(|v| v.as_int()),
                Some(42)
            );
        });
        handles.push(handle);
    }

    // Wait for all readers
    for handle in handles {
        handle.join().unwrap();
    }
}

#[test]
fn read_transactions_never_enter_the_active_set() {
    // The active set answers exactly one question: was the transaction that
    // *created* this version still in flight when the snapshot was taken? A
    // read transaction creates nothing, so its membership can never be
    // tested -- registering it was unobservable work on the hottest path
    // there is. This pins that it stays out, on both create and drop.
    let db = crate::AletheiaDB::new().expect("db");
    let before = db.visibility_manager.active_count();

    {
        let _tx = db.read_transaction().expect("read tx");
        assert_eq!(
            db.visibility_manager.active_count(),
            before,
            "a read transaction must not register itself as active"
        );
    }

    assert_eq!(
        db.visibility_manager.active_count(),
        before,
        "and must leave the active set exactly as it found it"
    );
}

#[test]
fn write_transactions_still_register_and_deregister() {
    // The counterpart: writers DO create versions, so they must still be
    // tracked -- removing reads from the set must not have removed writes.
    let db = crate::AletheiaDB::new().expect("db");
    let before = db.visibility_manager.active_count();

    let tx = db.write_transaction().expect("write tx");
    assert_eq!(
        db.visibility_manager.active_count(),
        before + 1,
        "a write transaction must register as active"
    );

    drop(tx);
    assert_eq!(
        db.visibility_manager.active_count(),
        before,
        "and must deregister when it goes away"
    );
}

#[test]
fn test_read_transaction_find_nodes_by_property() {
    let current = Arc::new(CurrentStorage::new());

    let alice_id = current
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert("name", "Alice")
                .insert("age", 30i64)
                .build(),
        )
        .unwrap();
    let _bob_id = current
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert("name", "Bob")
                .insert("age", 25i64)
                .build(),
        )
        .unwrap();

    let tx = create_test_read_tx(TxId::new(1), current);

    let results = tx.find_nodes_by_property(
        "Person",
        "name",
        &crate::core::property::PropertyValue::String("Alice".into()),
    );
    assert_eq!(results, vec![alice_id]);
}

// Issue #359: edge-listing methods return Result so callers can
// distinguish "node doesn't exist" (Err) from "node has no edges" (Ok(empty)).

#[test]
fn test_get_outgoing_edges_nonexistent_node_errors() {
    let current = Arc::new(CurrentStorage::new());
    let tx = create_test_read_tx(TxId::new(1), current);

    let missing = NodeId::new(999).unwrap();
    let result = tx.get_outgoing_edges(missing);
    assert!(
        matches!(
            result,
            Err(crate::core::error::Error::Storage(
                crate::core::error::StorageError::NodeNotFound(id)
            )) if id == missing
        ),
        "get_outgoing_edges on a nonexistent node must return Err(NodeNotFound), got {result:?}"
    );
}

#[test]
fn test_get_incoming_edges_nonexistent_node_errors() {
    let current = Arc::new(CurrentStorage::new());
    let tx = create_test_read_tx(TxId::new(1), current);

    let result = tx.get_incoming_edges(NodeId::new(999).unwrap());
    assert!(
        result.is_err(),
        "get_incoming_edges on a nonexistent node must return Err, got {result:?}"
    );
}

#[test]
fn test_get_outgoing_edges_with_label_nonexistent_node_errors() {
    let current = Arc::new(CurrentStorage::new());
    let tx = create_test_read_tx(TxId::new(1), current);

    let result = tx.get_outgoing_edges_with_label(NodeId::new(999).unwrap(), "KNOWS");
    assert!(
        result.is_err(),
        "get_outgoing_edges_with_label on a nonexistent node must return Err, got {result:?}"
    );
}

#[test]
fn test_get_outgoing_edges_existing_node_no_edges_ok_empty() {
    let current = Arc::new(CurrentStorage::new());
    let props = PropertyMapBuilder::new().build();
    let node = current.create_node("Person", props).unwrap();

    let tx = create_test_read_tx(TxId::new(1), current);
    let edges = tx
        .get_outgoing_edges(node)
        .expect("existing node with no edges must be Ok");
    assert!(edges.is_empty(), "expected Ok(empty), got {edges:?}");
}

#[test]
fn test_get_incoming_edges_existing_node_no_edges_ok_empty() {
    let current = Arc::new(CurrentStorage::new());
    let props = PropertyMapBuilder::new().build();
    let node = current.create_node("Person", props).unwrap();

    let tx = create_test_read_tx(TxId::new(1), current);
    let edges = tx
        .get_incoming_edges(node)
        .expect("existing node with no edges must be Ok");
    assert!(edges.is_empty(), "expected Ok(empty), got {edges:?}");
}

#[test]
fn test_get_outgoing_edges_with_label_no_match_ok_empty() {
    let current = Arc::new(CurrentStorage::new());
    let props = PropertyMapBuilder::new().build();
    let node1 = current.create_node("Person", props.clone()).unwrap();
    let node2 = current.create_node("Person", props.clone()).unwrap();
    current.create_edge(node1, node2, "KNOWS", props).unwrap();

    let tx = create_test_read_tx(TxId::new(1), current);
    // Node exists and has edges, but none with this label: the label is a
    // filter, not an existence check, so this is Ok(empty) and not an error.
    let edges = tx
        .get_outgoing_edges_with_label(node1, "FOLLOWS")
        .expect("existing node with no matching label must be Ok");
    assert!(edges.is_empty(), "expected Ok(empty), got {edges:?}");
}

#[test]
fn test_read_transaction_find_nodes_by_property_empty() {
    let current = Arc::new(CurrentStorage::new());
    let tx = create_test_read_tx(TxId::new(1), current);

    let results = tx.find_nodes_by_property(
        "Person",
        "name",
        &crate::core::property::PropertyValue::String("Nobody".into()),
    );
    assert!(results.is_empty());
}
