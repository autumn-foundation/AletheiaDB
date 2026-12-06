use super::*;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;

#[test]
fn test_validate_csr_invariants_logic() {
    // 1. Valid case
    let node_ids = vec![10, 20];
    let offsets = vec![0, 1, 2];
    let edge_ids = vec![100, 101];
    assert!(AdjacencyIndex::validate_csr_invariants(&node_ids, &offsets, &edge_ids).is_ok());

    // 2. Invalid offsets length
    let invalid_offsets_len = vec![0, 1]; // too short
    let err_len =
        AdjacencyIndex::validate_csr_invariants(&node_ids, &invalid_offsets_len, &edge_ids)
            .unwrap_err();
    assert!(err_len.contains("CSR offsets length mismatch"));

    // 3. Invalid last offset
    let invalid_offsets_val = vec![0, 1, 5]; // last is 5, but edges len is 2
    let err_val =
        AdjacencyIndex::validate_csr_invariants(&node_ids, &invalid_offsets_val, &edge_ids)
            .unwrap_err();
    assert!(err_val.contains("CSR last offset mismatch"));

    // 4. Invalid first offset
    let invalid_first_offset = vec![1, 1, 2];
    let err_first =
        AdjacencyIndex::validate_csr_invariants(&node_ids, &invalid_first_offset, &edge_ids)
            .unwrap_err();
    assert!(err_first.contains("CSR first offset mismatch"));

    // 5. Non-monotonic offsets
    let non_monotonic_offsets = vec![0, 2, 1]; // 2 > 1
    // We need 3 edge ids to match the last offset 1, or wait, last offset is 1, so edge len = 1
    let err_monotonic =
        AdjacencyIndex::validate_csr_invariants(&node_ids, &non_monotonic_offsets, &[100])
            .unwrap_err();
    assert!(err_monotonic.contains("CSR offsets are not monotonically increasing"));

    // 6. Unsorted node ids
    let unsorted_node_ids = vec![20, 10]; // unsorted
    let err_unsorted =
        AdjacencyIndex::validate_csr_invariants(&unsorted_node_ids, &offsets, &edge_ids)
            .unwrap_err();
    assert!(err_unsorted.contains("CSR node_ids are not strictly monotonically increasing"));

    // 7. Duplicate node ids
    let duplicate_node_ids = vec![10, 10]; // duplicate
    let err_duplicate =
        AdjacencyIndex::validate_csr_invariants(&duplicate_node_ids, &offsets, &edge_ids)
            .unwrap_err();
    assert!(err_duplicate.contains("CSR node_ids are not strictly monotonically increasing"));
}

#[test]
#[should_panic(expected = "CSR offsets length mismatch")]
fn test_import_csr_panics_on_invalid() {
    // Integration check: ensure import_csr actually calls validate and panics
    let node_ids = vec![10];
    let offsets = vec![0]; // invalid len (should be 2)
    let edge_ids = vec![100]; // Non-empty to bypass early return
    let edges_map = HashMap::with_hasher(BuildHasherDefault::<IdentityHasher>::default());
    AdjacencyIndex::import_csr(node_ids, offsets, edge_ids, &edges_map);
}

#[test]
fn test_import_csr_success() {
    // Multi-node case to fully exercise loop and max_node_id logic
    let node_ids: Vec<u64> = vec![10, 20];
    // Offsets: node 10 has 1 edge (0..1), node 20 has 1 edge (1..2)
    let offsets: Vec<u64> = vec![0, 1, 2];
    let edge_ids: Vec<u64> = vec![100, 101];

    let mut edges_map = HashMap::with_hasher(BuildHasherDefault::<IdentityHasher>::default());
    let target = NodeId::new(99).unwrap();
    let label = crate::core::interning::InternedString::from_raw(1);

    edges_map.insert(EdgeId::new(100).unwrap(), (target, label));
    edges_map.insert(EdgeId::new(101).unwrap(), (target, label));

    // Should not panic
    let index = AdjacencyIndex::import_csr(node_ids, offsets, edge_ids, &edges_map);

    assert_eq!(index.edge_count(), 2);
    assert_eq!(index.node_count(), 2);
    assert_eq!(index.max_node_id(), 20);
}

/// A persisted CSR may name an edge the persisted edge list no longer has:
/// the two are snapshots of a live database taken at slightly different
/// instants, so an edge deleted in between is in one and not the other.
///
/// Such an entry must be DROPPED, not materialized (Issue #3810). Before
/// the fix it became `AdjacencyEntry::new(NodeId(0), edge_id, from_raw(0))`
/// -- a phantom adjacency to node 0 under label 0, conjured on restore --
/// and because the placeholder kept its slot, every following node's
/// offsets still pointed at it.
#[test]
fn import_csr_drops_entries_whose_edge_is_absent_and_rebuilds_offsets() {
    // Node 10 owns edges 100, 101; node 20 owns edge 102.
    let node_ids: Vec<u64> = vec![10, 20];
    let offsets: Vec<u64> = vec![0, 2, 3];
    let edge_ids: Vec<u64> = vec![100, 101, 102];

    // Edge 101 is missing from the edge list: deleted after the CSR
    // snapshot was taken, its tombstone not yet compacted away.
    let mut edges_map = HashMap::with_hasher(BuildHasherDefault::<IdentityHasher>::default());
    let target = NodeId::new(99).unwrap();
    let label = crate::core::interning::InternedString::from_raw(1);
    edges_map.insert(EdgeId::new(100).unwrap(), (target, label));
    edges_map.insert(EdgeId::new(102).unwrap(), (target, label));

    let index = AdjacencyIndex::import_csr(node_ids, offsets, edge_ids, &edges_map);

    // The absent edge is gone, not replaced by a placeholder.
    assert_eq!(index.edge_count(), 2, "the absent edge must be dropped");

    // No phantom: nothing points at node 0 under label 0, and edge 101
    // appears nowhere.
    let node_10 = index.get_adjacency(NodeId::new(10).unwrap());
    let node_20 = index.get_adjacency(NodeId::new(20).unwrap());
    for entry in node_10.iter().chain(node_20.iter()) {
        assert_ne!(
            entry.target,
            NodeId::new_unchecked(0),
            "phantom adjacency to node 0 materialized on import"
        );
        assert_ne!(
            entry.edge_id,
            EdgeId::new(101).unwrap(),
            "the absent edge leaked into the index"
        );
    }

    // Offsets were rebuilt around the hole rather than left pointing past
    // it: node 10 keeps only edge 100, and node 20 still resolves to 102
    // (with stale offsets it would have read the dropped slot instead).
    assert_eq!(node_10.len(), 1, "node 10 keeps only its surviving edge");
    assert_eq!(node_10[0].edge_id, EdgeId::new(100).unwrap());
    assert_eq!(node_20.len(), 1, "node 20's edge must not be shifted away");
    assert_eq!(node_20[0].edge_id, EdgeId::new(102).unwrap());
}

/// The all-present path must not drop anything -- guards the `dropped`
/// bookkeeping in the opposite direction from the test above.
#[test]
fn import_csr_keeps_every_entry_when_no_edge_is_absent() {
    let node_ids: Vec<u64> = vec![10, 20];
    let offsets: Vec<u64> = vec![0, 2, 3];
    let edge_ids: Vec<u64> = vec![100, 101, 102];

    let mut edges_map = HashMap::with_hasher(BuildHasherDefault::<IdentityHasher>::default());
    let target = NodeId::new(99).unwrap();
    let label = crate::core::interning::InternedString::from_raw(1);
    for id in [100u64, 101, 102] {
        edges_map.insert(EdgeId::new(id).unwrap(), (target, label));
    }

    let index = AdjacencyIndex::import_csr(node_ids, offsets, edge_ids, &edges_map);

    assert_eq!(index.edge_count(), 3);
    assert_eq!(index.get_adjacency(NodeId::new(10).unwrap()).len(), 2);
    assert_eq!(index.get_adjacency(NodeId::new(20).unwrap()).len(), 1);
}
