use super::*;
use crate::core::id::{NodeId, VersionId};
use crate::core::interning::InternedString;
use crate::core::property::PropertyMap;

#[test]
fn test_current_snapshot_creation() {
    let lsn = LSN(42);
    let nodes = Arc::new(vec![Node::new(
        NodeId::new(1).unwrap(),
        InternedString::from_raw(1),
        PropertyMap::new(),
        VersionId::new(1).unwrap(),
    )]);
    let edges = Arc::new(vec![]);

    let snapshot = CurrentStorageSnapshot::new(lsn, nodes, edges);

    assert_eq!(snapshot.lsn(), LSN(42));
    assert_eq!(snapshot.node_count(), 1);
    assert_eq!(snapshot.edge_count(), 0);
}

#[test]
fn test_current_snapshot_iteration() {
    let lsn = LSN(10);
    let nodes = Arc::new(vec![
        Node::new(
            NodeId::new(1).unwrap(),
            InternedString::from_raw(1),
            PropertyMap::new(),
            VersionId::new(1).unwrap(),
        ),
        Node::new(
            NodeId::new(2).unwrap(),
            InternedString::from_raw(1),
            PropertyMap::new(),
            VersionId::new(2).unwrap(),
        ),
    ]);

    let snapshot = CurrentStorageSnapshot::new(lsn, nodes, Arc::new(vec![]));

    let collected: Vec<Node> = snapshot.iter_nodes().collect();
    assert_eq!(collected.len(), 2);
    assert_eq!(collected[0].id, NodeId::new(1).unwrap());
    assert_eq!(collected[1].id, NodeId::new(2).unwrap());
}

#[test]
fn test_iterator_exact_size() {
    let lsn = LSN(10);
    let nodes = Arc::new(vec![
        Node::new(
            NodeId::new(1).unwrap(),
            InternedString::from_raw(1),
            PropertyMap::new(),
            VersionId::new(1).unwrap(),
        ),
        Node::new(
            NodeId::new(2).unwrap(),
            InternedString::from_raw(1),
            PropertyMap::new(),
            VersionId::new(2).unwrap(),
        ),
    ]);

    let snapshot = CurrentStorageSnapshot::new(lsn, nodes, Arc::new(vec![]));
    let mut iter = snapshot.iter_nodes();

    assert_eq!(iter.len(), 2);
    iter.next();
    assert_eq!(iter.len(), 1);
    iter.next();
    assert_eq!(iter.len(), 0);
}
