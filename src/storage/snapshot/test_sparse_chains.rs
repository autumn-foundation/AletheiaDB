//! Snapshots whose versions have sparse vector deltas, for the tests of each
//! path that saves a snapshot (checkpoint and index save).
//!
//! A node and an edge have three versions each: an anchor, then two that
//! change one element of a 128-element vector.

use std::sync::Arc;

use super::HistoricalStorageSnapshot;
use crate::core::error::Result;
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::Timestamp;
use crate::storage::historical::HistoricalStorage;
use crate::storage::index_persistence::formats::TemporalIndexData;
use crate::storage::index_persistence::temporal::{
    needs_sparse_vector_materialization, restore_into_historical_storage,
};
use crate::storage::wal::LSN;

pub(crate) const NODE_VERSIONS: [u64; 3] = [1, 2, 3];
pub(crate) const EDGE_VERSIONS: [u64; 3] = [4, 5, 6];

fn vid(id: u64) -> VersionId {
    VersionId::new(id).unwrap()
}

/// The vector of the version at `index` in its chain.
fn vector(index: usize) -> Vec<f32> {
    let mut vector = vec![0.5f32; 128];
    vector[..index].fill(9.0);
    vector
}

pub(crate) fn storage() -> HistoricalStorage {
    let mut storage = HistoricalStorage::new();
    let label = GLOBAL_INTERNER.intern("SparseChain").unwrap();
    let (a, b) = (NodeId::new(1).unwrap(), NodeId::new(2).unwrap());
    let edge = EdgeId::new(1).unwrap();
    for index in 0..3 {
        let t = Timestamp::from(1_000 * (index as i64 + 1));
        let props = PropertyMapBuilder::new()
            .insert_vector("embedding", &vector(index))
            .build();
        let (node_version, edge_version) = (vid(NODE_VERSIONS[index]), vid(EDGE_VERSIONS[index]));
        storage
            .add_node_version(a, node_version, t, t, label, props.clone(), false)
            .unwrap();
        storage
            .add_edge_version(edge, edge_version, t, t, label, a, b, props, false)
            .unwrap();
    }
    storage
}

pub(crate) fn snapshot() -> HistoricalStorageSnapshot {
    let snapshot = storage().create_snapshot(LSN(0));
    let sparse_nodes = snapshot
        .iter_node_versions()
        .filter(|v| needs_sparse_vector_materialization(&v.data));
    let sparse_edges = snapshot
        .iter_edge_versions()
        .filter(|v| needs_sparse_vector_materialization(&v.data));
    assert_eq!((sparse_nodes.count(), sparse_edges.count()), (2, 2));
    snapshot
}

/// The snapshot without the versions `ids`.
fn without(ids: &[u64]) -> HistoricalStorageSnapshot {
    let full = snapshot();
    let keep = |id: VersionId| !ids.contains(&id.as_u64());
    HistoricalStorageSnapshot::new(
        LSN(0),
        full.iter_node_versions().filter(|v| keep(v.id)).collect(),
        full.iter_edge_versions().filter(|v| keep(v.id)).collect(),
    )
}

/// The snapshot in which the second version of each chain is the first: a
/// delta with no version before it.
fn without_anchors() -> HistoricalStorageSnapshot {
    let rest = without(&[NODE_VERSIONS[0], EDGE_VERSIONS[0]]);
    let nodes = rest.iter_node_versions().map(|v| {
        let mut v = (*v).clone();
        v.prev_version = v.prev_version.filter(|id| *id != vid(NODE_VERSIONS[0]));
        Arc::new(v)
    });
    let edges = rest.iter_edge_versions().map(|v| {
        let mut v = (*v).clone();
        v.prev_version = v.prev_version.filter(|id| *id != vid(EDGE_VERSIONS[0]));
        Arc::new(v)
    });
    HistoricalStorageSnapshot::new(LSN(0), nodes.collect(), edges.collect())
}

/// Check that a load of `saved` gives the vector of each version of `ids`.
pub(crate) fn assert_vectors(saved: &TemporalIndexData) {
    let mut restored = HistoricalStorage::new();
    restore_into_historical_storage(saved, &mut restored).unwrap();
    for index in 0..3 {
        let node = restored.reconstruct_node_properties(vid(NODE_VERSIONS[index]));
        let edge = restored.reconstruct_edge_properties(vid(EDGE_VERSIONS[index]));
        for props in [node.unwrap(), edge.unwrap()] {
            let restored = props.get("embedding").and_then(|v| v.as_vector());
            assert_eq!(restored, Some(vector(index).as_slice()), "version {index}");
        }
    }
}

/// What every path that saves a snapshot does with sparse vector deltas.
///
/// `save` saves a snapshot and gives the saved data back. `is_own_error` is
/// true for the error type of that path.
pub(crate) fn assert_save_rules(
    save: impl Fn(&HistoricalStorageSnapshot) -> Result<TemporalIndexData>,
    is_own_error: impl Fn(&crate::core::error::Error) -> bool,
) {
    assert_vectors(&save(&snapshot()).unwrap());

    // A save never writes an entry that no load can rebuild.
    for (ids, kind) in [(NODE_VERSIONS, "node"), (EDGE_VERSIONS, "edge")] {
        let error = save(&without(&ids[..1])).unwrap_err();
        assert!(is_own_error(&error), "{error:?}");
        let text = error.to_string();
        assert!(
            text.contains("Cannot materialize sparse vector delta"),
            "{text}"
        );
        assert!(text.to_lowercase().contains(kind), "{text}");
        assert!(text.contains(&vid(ids[0]).to_string()), "{text}");
    }
    let error = save(&without_anchors()).unwrap_err();
    assert!(is_own_error(&error), "{error:?}");
    assert!(error.to_string().contains("no anchor"), "{error}");
}
