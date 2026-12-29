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

/// A node that always holds one of the values of a list is in every read of
/// the list, also while writes move it from value to value.
///
/// Without the check of `prop_index_moves`, a reader that probes `a` before the
/// node gets there and `b` after it left misses it.
#[test]
fn a_node_that_moves_between_listed_values_is_never_missed() {
    let indexes = Arc::new(CurrentIndexes::new());
    let label = GLOBAL_INTERNER.intern("Mover").unwrap();
    let key = GLOBAL_INTERNER.intern("state").unwrap();
    assert!(indexes.enable_property_index(label, key));
    let id = NodeId::new(1).unwrap();
    let put = |indexes: &CurrentIndexes, state: &str| {
        indexes.insert_node(Node::new(
            id,
            label,
            PropertyMapBuilder::new().insert("state", state).build(),
            VersionId::new(1).unwrap(),
        ));
    };
    let states = ["a", "b", "c"];
    put(&indexes, states[0]);
    let values = states.map(|state| value_key(&state.into()).expect("indexable"));

    let stop = AtomicBool::new(false);
    let answered = std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for state in states.iter().cycle() {
                put(&indexes, state);
                // Pauses let some reads finish.
                std::thread::sleep(std::time::Duration::from_micros(20));
                if stop.load(AtomicOrdering::Relaxed) {
                    break;
                }
            }
        });
        let until = std::time::Instant::now() + std::time::Duration::from_millis(400);
        let mut answered = 0_u64;
        let mut missed = 0_u64;
        while std::time::Instant::now() < until {
            if let Some(ids) = indexes.find_nodes_by_property_values(label, key, &values) {
                answered += 1;
                missed += u64::from(ids != [id]);
            }
        }
        stop.store(true, AtomicOrdering::Relaxed);
        writer.join().expect("writer");
        assert_eq!(missed, 0, "of {answered} reads");
        answered
    });
    assert!(answered > 0, "no read finished, so the test proved nothing");
}

#[test]
fn a_read_of_several_values_gives_up_while_a_node_moves() {
    let indexes = CurrentIndexes::new();
    let label = GLOBAL_INTERNER.intern("Mover").unwrap();
    let key = GLOBAL_INTERNER.intern("state").unwrap();
    let values = [value_key(&"a".into()).expect("indexable")];
    let read = || indexes.find_nodes_by_property_values(label, key, &values);
    assert_eq!(read(), None, "no index");
    assert!(indexes.enable_property_index(label, key));
    assert_eq!(read(), Some(Vec::new()));
    let open = indexes.prop_index_moves.begin();
    assert_eq!(read(), None, "an open move");
    drop(open);
    assert_eq!(read(), Some(Vec::new()));
    let settled = indexes.prop_index_moves.settled().expect("no open move");
    drop(indexes.prop_index_moves.begin());
    assert!(!indexes.prop_index_moves.unchanged_since(settled));
}
