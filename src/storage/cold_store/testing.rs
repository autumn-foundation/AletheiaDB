//! Versions and keys for the tests of the cold stores.

use std::sync::Arc;

use super::ColdStore;
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::{BiTemporalInterval, TimeRange, Timestamp};
use crate::core::version::{EdgeVersion, NodeVersion};
use crate::encryption::cipher::{Aes256GcmCipher, Cipher};

pub(super) fn vid(id: u64) -> VersionId {
    VersionId::new(id).unwrap()
}

/// A node version. `rev` changes its content and its times.
pub(super) fn node(id: u64, rev: i64) -> NodeVersion {
    let range = |start| TimeRange::new(Timestamp::from(start), Timestamp::from(start + 5)).unwrap();
    let properties = PropertyMapBuilder::new()
        .insert("text", "some text")
        .insert("rev", rev)
        .build();
    NodeVersion::new_anchor(
        vid(id),
        NodeId::new(id / 3 + 1).unwrap(),
        BiTemporalInterval::new(range(100 + rev), range(1000 + rev)),
        GLOBAL_INTERNER.intern("ColdNode").unwrap(),
        properties,
    )
}

pub(super) fn edge(id: u64, rev: i64) -> EdgeVersion {
    let node = node(id, rev);
    EdgeVersion::new_anchor(
        node.id,
        EdgeId::new(id / 3 + 1).unwrap(),
        node.temporal,
        GLOBAL_INTERNER.intern("COLD_EDGE").unwrap(),
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().insert("rev", rev).build(),
    )
}

pub(super) fn cipher(key: u8) -> Arc<dyn Cipher> {
    Arc::new(Aes256GcmCipher::new(&zeroize::Zeroizing::new([key; 32])))
}

/// Everything that a store answers, in a form to compare.
#[derive(Debug, PartialEq)]
pub(super) struct Answers {
    nodes: Vec<String>,
    edges: Vec<String>,
    links: Vec<String>,
    counts: (u64, u64),
    highest: Option<u64>,
    lsn: Option<u64>,
    extent: String,
}

pub(super) fn answers(store: &dyn ColdStore) -> Answers {
    let (mut nodes, mut edges) = (vec![], vec![]);
    let visit = store.visit_node_versions(&mut |v| {
        let read = store.get_node_version(v.id)?.unwrap();
        assert_eq!(format!("{read:?}"), format!("{v:?}"));
        assert!(store.contains_node_version(v.id)?);
        nodes.push(format!("{v:?}"));
        Ok(())
    });
    visit.unwrap();
    let visit = store.visit_edge_versions(&mut |v| {
        let read = store.get_edge_version(v.id)?.unwrap();
        assert_eq!(format!("{read:?}"), format!("{v:?}"));
        assert!(store.contains_edge_version(v.id)?);
        edges.push(format!("{v:?}"));
        Ok(())
    });
    visit.unwrap();
    let links = std::cell::RefCell::new(vec![]);
    store
        .visit_links(
            &mut |v| links.borrow_mut().push(format!("{v:?}")),
            &mut |v| links.borrow_mut().push(format!("{v:?}")),
        )
        .unwrap();
    let stats = store.stats();
    Answers {
        nodes,
        edges,
        links: links.into_inner(),
        counts: (stats.node_versions_stored, stats.edge_versions_stored),
        highest: store.highest_version_sequence().unwrap(),
        lsn: store.get_flushed_lsn().unwrap().map(|lsn| lsn.0),
        extent: format!("{:?}", store.get_temporal_extent_bounds().unwrap()),
    }
}
