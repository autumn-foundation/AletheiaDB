//! The rules for a chain that cannot be followed are in
//! `crate::storage::snapshot::test_sparse_chains`, which runs them through
//! each path that saves history.

use super::*;
use crate::core::error::StorageError;
use crate::core::version::NodeVersion;
use crate::storage::snapshot::test_sparse_chains::{NODE_VERSIONS, snapshot};

/// The newest version of the test node. Its delta is sparse.
fn head() -> NodeVersion {
    let versions = snapshot();
    let mut versions = versions.iter_node_versions();
    let head = versions.find(|v| v.id.as_u64() == NODE_VERSIONS[2]);
    (*head.unwrap()).clone()
}

/// A chain in which every version before `head` is a delta, except the one
/// `steps` versions back.
fn find_anchor_after(steps: u64, head: &NodeVersion) -> impl Fn(VersionId) -> FindResult {
    let anchor = snapshot()
        .iter_node_versions()
        .find(|v| v.is_anchor())
        .unwrap();
    let first = head.prev_version.unwrap().as_u64();
    let delta = head.clone();
    move |id| {
        let mut found = delta.clone();
        if id.as_u64() - first + 1 == steps {
            found.data = anchor.data.clone();
        }
        // The ids count up, away from the head, so that they do not run out.
        found.prev_version = Some(VersionId::new(id.as_u64() + 1).unwrap());
        Ok(Some(Arc::new(found)))
    }
}

type FindResult = crate::core::error::Result<Option<Arc<NodeVersion>>>;

#[test]
fn the_walk_stops_at_the_depth_limit() {
    let head = head();
    let limit = MAX_RECONSTRUCTION_DEPTH as u64;
    assert!(with_full_vectors(&head, find_anchor_after(limit, &head)).is_ok());
    let error = with_full_vectors(&head, find_anchor_after(limit + 1, &head)).unwrap_err();
    assert!(error.to_string().contains("max reconstruction depth"));
}

#[test]
fn a_read_error_names_the_version() {
    let error = with_full_vectors(&head(), |id| {
        Err(StorageError::PersistenceError(format!("no disk for {id}")).into())
    })
    .unwrap_err()
    .to_string();
    assert!(error.contains("cannot read base version"), "{error}");
    assert!(error.contains("no disk for"), "{error}");
}

#[test]
fn a_version_without_a_sparse_delta_is_not_copied() {
    let anchor = snapshot()
        .iter_node_versions()
        .find(|v| v.is_anchor())
        .unwrap();
    let saved = with_full_vectors(&*anchor, |_| panic!("no lookup is needed")).unwrap();
    assert!(matches!(saved, Cow::Borrowed(_)));
}
