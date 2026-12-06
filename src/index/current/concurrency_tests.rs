use super::tests::{create_test_edge, create_test_node};
use super::*;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// Test that rebuilds complete successfully without deadlock.
#[test]
fn test_no_deadlock_insert_rebuild() {
    use std::time::Instant;

    let indexes = Arc::new(CurrentIndexes::new());

    for i in 0..5 {
        indexes.insert_node(create_test_node(i, "Node"));
    }

    let start = Instant::now();
    let timeout = Duration::from_secs(5);

    let indexes_clone = Arc::clone(&indexes);
    let insert_handle = thread::spawn(move || {
        for i in 0..500 {
            indexes_clone.insert_edge(create_test_edge(i, i % 5, (i + 1) % 5, "EDGE"));
        }
    });

    let indexes_clone = Arc::clone(&indexes);
    let rebuild_handle = thread::spawn(move || {
        for _ in 0..50 {
            indexes_clone.compact_adjacency();
        }
    });

    // Both should complete within timeout (no deadlock)
    insert_handle.join().unwrap();
    rebuild_handle.join().unwrap();

    assert!(
        start.elapsed() < timeout,
        "Operations should complete without deadlock"
    );

    // Verify final state
    indexes.compact_adjacency();
    assert_eq!(indexes.edge_count(), 500);
}

/// Test concurrent lazy rebuild without explicit rebuild_adjacency() calls.
///
/// This test verifies that multiple threads can safely insert edges and
/// access adjacency concurrently, relying on lazy rebuilding rather than
/// explicit rebuild calls.
#[test]
fn test_concurrent_lazy_rebuild() {
    use std::sync::Arc;
    use std::thread;

    let indexes = Arc::new(CurrentIndexes::new());

    // Add initial nodes
    for i in 0..20 {
        indexes.insert_node(create_test_node(i, "Node"));
    }

    let mut handles = Vec::new();

    // Spawn 3 threads that insert edges WITHOUT calling rebuild_adjacency()
    for thread_id in 0..3 {
        let indexes_clone = Arc::clone(&indexes);
        handles.push(thread::spawn(move || {
            for i in 0..50 {
                let edge_id = thread_id * 100 + i;
                indexes_clone.insert_edge(create_test_edge(
                    edge_id,
                    edge_id % 20,
                    (edge_id + 1) % 20,
                    "LINK",
                ));
            }
        }));
    }

    // Spawn 2 threads that read adjacency (triggering lazy rebuilds)
    for _ in 0..2 {
        let indexes_clone = Arc::clone(&indexes);
        handles.push(thread::spawn(move || {
            for node_id in 0..20 {
                let node = NodeId::new(node_id).unwrap();
                // This should trigger lazy rebuild if needed
                let _outgoing = indexes_clone.get_outgoing(node);
                let _degree = indexes_clone.out_degree(node);
            }
        }));
    }

    // Wait for all threads to complete
    for handle in handles {
        handle.join().unwrap();
    }

    // Verify final state: all edges should be accessible via adjacency
    assert_eq!(
        indexes.edge_count(),
        150,
        "Should have 150 edges (3 threads × 50 edges)"
    );

    // Verify adjacency is correct (may trigger final lazy rebuild)
    let mut total_out_degree = 0;
    let mut total_in_degree = 0;
    for i in 0..20 {
        total_out_degree += indexes.out_degree(NodeId::new(i).unwrap());
        total_in_degree += indexes.in_degree(NodeId::new(i).unwrap());
    }

    assert_eq!(
        total_out_degree, 150,
        "Lazy rebuild should make all edges accessible via outgoing adjacency"
    );
    assert_eq!(
        total_in_degree, 150,
        "Lazy rebuild should make all edges accessible via incoming adjacency"
    );
}
