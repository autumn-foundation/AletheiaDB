use super::*;
use crate::core::graph::Node;
use crate::core::id::{NodeId, VersionId};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};

/// A secondary index entry must never be visible before the node it points
/// at.
///
/// `insert_node` used to publish the property index first and the node
/// second, so a lookup racing an insert could be handed an id and then fail
/// to resolve it -- `find_nodes_by_property` returns `NodeId(n)`,
/// `get_node(n)` says `NodeNotFound`. The window is two instructions wide,
/// which is why it survived: at the commit rates group commit could reach
/// (~93/s, before the flush wait moved out of the commit lock) the
/// integration suite never hit it in 120 runs. Driving `insert_node`
/// directly removes the commit path from the picture and reproduces it in
/// well under a second.
#[test]
fn a_property_index_hit_always_resolves_to_a_node() {
    let indexes = Arc::new(CurrentIndexes::new());
    let label = GLOBAL_INTERNER.intern("Item").unwrap();
    let key = GLOBAL_INTERNER.intern("batch").unwrap();
    assert!(indexes.enable_property_index(label, key));

    let stop = Arc::new(AtomicBool::new(false));
    let dangling = Arc::new(AtomicU64::new(0));
    let probes = Arc::new(AtomicU64::new(0));

    let writer = {
        let indexes = Arc::clone(&indexes);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut id = 1u64;
            while !stop.load(AtomicOrdering::Relaxed) && id < 200_000 {
                indexes.insert_node(Node::new(
                    NodeId::new(id).unwrap(),
                    label,
                    PropertyMapBuilder::new().insert("batch", "v").build(),
                    VersionId::new(1).unwrap(),
                ));
                id += 1;
            }
            id
        })
    };

    let readers: Vec<_> = (0..3)
        .map(|_| {
            let indexes = Arc::clone(&indexes);
            let stop = Arc::clone(&stop);
            let dangling = Arc::clone(&dangling);
            let probes = Arc::clone(&probes);
            std::thread::spawn(move || {
                let vk = crate::index::property_index::value_key(
                    &crate::core::property::PropertyValue::from("v"),
                )
                .expect("string values are indexable");
                while !stop.load(AtomicOrdering::Relaxed) {
                    for id in indexes.find_nodes_by_property_indexed(label, key, &vk) {
                        probes.fetch_add(1, AtomicOrdering::Relaxed);
                        if indexes.get_node(id).is_none() {
                            dangling.fetch_add(1, AtomicOrdering::Relaxed);
                        }
                    }
                }
            })
        })
        .collect();

    std::thread::sleep(std::time::Duration::from_millis(400));
    stop.store(true, AtomicOrdering::Relaxed);

    let written = writer.join().expect("writer");
    for r in readers {
        r.join().expect("reader");
    }

    assert!(written > 1, "writer made no progress");
    assert!(
        probes.load(AtomicOrdering::Relaxed) > 0,
        "readers probed nothing, so the test proved nothing"
    );
    assert_eq!(
        dangling.load(AtomicOrdering::Relaxed),
        0,
        "the property index handed out ids that did not resolve to a node"
    );
}
