//! Read accessors of `CurrentStorage` that only higher layers called
//! (Issue #3948): edge endpoint and label lookups, frozen views and CSR
//! export, node paging, namespace membership, and per-property temporal
//! vector index bookkeeping.

use super::*;
use crate::core::error::Error;
use crate::core::namespace::{NAMESPACE_KEY, Namespace};
use crate::core::property::PropertyMapBuilder;
use crate::index::vector::DistanceMetric;
use crate::index::vector::temporal::{RetentionPolicy, SnapshotStrategy};

fn empty() -> PropertyMap {
    PropertyMapBuilder::new().build()
}

/// a -KNOWS-> b, a -LIKES-> c, b -KNOWS-> c.
fn triangle() -> (CurrentStorage, [NodeId; 3], [EdgeId; 3]) {
    let storage = CurrentStorage::new();
    let a = storage.create_node("Person", empty()).expect("a");
    let b = storage.create_node("Person", empty()).expect("b");
    let c = storage.create_node("Thing", empty()).expect("c");
    let ab = storage.create_edge(a, b, "KNOWS", empty()).expect("ab");
    let ac = storage.create_edge(a, c, "LIKES", empty()).expect("ac");
    let bc = storage.create_edge(b, c, "KNOWS", empty()).expect("bc");
    (storage, [a, b, c], [ab, ac, bc])
}

#[test]
fn edge_endpoints_and_labels_match_the_created_edges() {
    let (storage, [a, b, c], [ab, ac, bc]) = triangle();
    assert_eq!(storage.get_edge_endpoints(ab).expect("ab"), (a, b));
    assert_eq!(storage.get_edge_endpoints(ac).expect("ac"), (a, c));
    assert_eq!(storage.get_edge_endpoints(bc).expect("bc"), (b, c));
    assert_eq!(
        storage.get_edge_label(ab).expect("ab"),
        GLOBAL_INTERNER.intern("KNOWS").expect("intern")
    );
    assert_eq!(
        storage.get_edge_label(ac).expect("ac"),
        GLOBAL_INTERNER.intern("LIKES").expect("intern")
    );

    let missing = EdgeId::new(9_999).expect("id");
    assert!(matches!(
        storage.get_edge_endpoints(missing),
        Err(Error::Storage(StorageError::EdgeNotFound(id))) if id == missing
    ));
    assert!(matches!(
        storage.get_edge_label(missing),
        Err(Error::Storage(StorageError::EdgeNotFound(id))) if id == missing
    ));
}

#[test]
fn frozen_views_and_csr_export_reflect_compacted_adjacency() {
    let (storage, [a, b, c], [ab, ac, bc]) = triangle();

    // Uncompacted edges sit in the delta, so no frozen view is offered.
    assert!(storage.frozen_outgoing_view().is_none());
    assert!(storage.frozen_incoming_view().is_none());

    #[allow(deprecated)]
    storage.rebuild_adjacency();

    let out = storage.frozen_outgoing_view().expect("clean outgoing view");
    let mut from_a: Vec<(NodeId, EdgeId)> = out
        .get_adjacency(a)
        .iter()
        .map(|e| (e.target, e.edge_id))
        .collect();
    from_a.sort();
    assert_eq!(from_a, vec![(b, ab), (c, ac)]);
    assert!(out.get_adjacency(c).is_empty());

    let inc = storage.frozen_incoming_view().expect("clean incoming view");
    let mut into_c: Vec<(NodeId, EdgeId)> = inc
        .get_adjacency(c)
        .iter()
        .map(|e| (e.target, e.edge_id))
        .collect();
    into_c.sort();
    assert_eq!(into_c, vec![(a, ac), (b, bc)]);

    // CSR export: node ids, offsets (one more than nodes), and the edge ids
    // of each node's slice.
    for (node_ids, offsets, edge_ids, expected) in [
        {
            let (n, o, e) = storage.export_outgoing_csr();
            (n, o, e, vec![(a, vec![ab, ac]), (b, vec![bc])])
        },
        {
            let (n, o, e) = storage.export_incoming_csr();
            (n, o, e, vec![(b, vec![ab]), (c, vec![ac, bc])])
        },
    ] {
        assert_eq!(offsets.len(), node_ids.len() + 1);
        assert_eq!(*offsets.last().expect("offsets") as usize, edge_ids.len());
        let mut slices: Vec<(NodeId, Vec<EdgeId>)> = node_ids
            .iter()
            .enumerate()
            .filter_map(|(i, &node)| {
                let range = offsets[i] as usize..offsets[i + 1] as usize;
                let mut ids: Vec<EdgeId> = edge_ids[range]
                    .iter()
                    .map(|&id| EdgeId::new(id).expect("edge id"))
                    .collect();
                ids.sort();
                (!ids.is_empty()).then(|| (NodeId::new(node).expect("node id"), ids))
            })
            .collect();
        slices.sort();
        assert_eq!(slices, expected);
    }
}

#[test]
fn average_out_degree_is_edges_over_nodes() {
    assert_eq!(CurrentStorage::new().avg_out_degree(), 0.0);
    assert_eq!(CurrentStorage::default().node_count(), 0);
    let (storage, _, _) = triangle();
    assert!((storage.avg_out_degree() - 1.0).abs() < f64::EPSILON);
}

#[test]
fn node_id_pages_walk_ids_in_order_and_filter_by_label() {
    let (storage, [a, b, c], _) = triangle();

    let first = storage.collect_node_id_page(None, 2, None);
    assert_eq!(first, vec![a, b]);
    let rest = storage.collect_node_id_page(Some(b.as_u64()), 2, None);
    assert_eq!(rest, vec![c]);
    assert!(
        storage
            .collect_node_id_page(Some(c.as_u64()), 2, None)
            .is_empty()
    );
    assert!(storage.collect_node_id_page(None, 0, None).is_empty());

    let person = GLOBAL_INTERNER.intern("Person").expect("intern");
    assert_eq!(
        storage.collect_node_id_page(None, 10, Some(person)),
        vec![a, b]
    );
}

#[test]
fn namespace_membership_follows_the_namespace_property() {
    let storage = CurrentStorage::new();
    let team = Namespace::new("team").expect("namespace");
    let scoped = PropertyMapBuilder::new()
        .insert(NAMESPACE_KEY, "team")
        .build();
    let inside = storage.create_node("Doc", scoped.clone()).expect("inside");
    let outside = storage.create_node("Doc", empty()).expect("outside");
    let scoped_edge = storage
        .create_edge(inside, outside, "REFS", scoped)
        .expect("scoped edge");
    let plain_edge = storage
        .create_edge(outside, inside, "REFS", empty())
        .expect("plain edge");

    assert!(storage.node_in_namespace(inside, &team));
    assert!(!storage.node_in_namespace(outside, &team));
    assert!(storage.node_in_namespace(outside, &Namespace::default()));
    assert!(storage.edge_in_namespace(scoped_edge, &team));
    assert!(!storage.edge_in_namespace(plain_edge, &team));
    assert_eq!(storage.namespace_edge_ids(&team), vec![scoped_edge]);
    assert_eq!(storage.namespace_node_ids(&team), vec![inside]);
}

#[test]
fn temporal_vector_index_is_tracked_per_property() {
    let storage = CurrentStorage::new();
    let config = TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
        retention_policy: RetentionPolicy::KeepN(10),
        max_snapshots: 10,
        full_snapshot_interval: 5,
        hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
    };
    assert!(!storage.is_temporal_vector_index_enabled_for("embedding"));
    storage
        .enable_temporal_vector_index("embedding", config)
        .expect("enable");
    assert!(storage.is_temporal_vector_index_enabled_for("embedding"));
    assert!(!storage.is_temporal_vector_index_enabled_for("other"));

    assert!(storage.remove_temporal_vector_index("embedding"));
    assert!(!storage.is_temporal_vector_index_enabled_for("embedding"));
    assert!(!storage.remove_temporal_vector_index("embedding"));
}
