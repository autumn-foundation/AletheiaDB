use super::*;
use crate::core::property::PropertyMapBuilder;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn node(id: u64, label: &str) -> Node {
    Node::new(
        NodeId::new(id).unwrap(),
        GLOBAL_INTERNER.intern(label).unwrap(),
        PropertyMapBuilder::new().insert("n", id as i64).build(),
        VersionId::new(id).unwrap(),
    )
}

#[test]
fn gate_starts_disarmed_and_arms_on_demand() {
    let storage = CurrentStorage::new();
    assert!(
        !storage.apply_gate_armed(),
        "a primary's current storage must not pay the gate"
    );
    storage.arm_apply_gate();
    assert!(storage.apply_gate_armed());
    storage.disarm_apply_gate();
    assert!(!storage.apply_gate_armed());
}

#[test]
fn reads_still_work_inside_a_publish_window_on_the_publishing_thread() {
    // The replay engine's #3419 idempotency guards call `get_node` from
    // inside the window; without re-entrancy this would deadlock.
    let storage = CurrentStorage::new();
    storage.arm_apply_gate();

    let _publish = storage.begin_apply_publish();
    let ts = crate::core::temporal::time::now();
    storage.insert_node_direct(node(1, "Person"), ts).unwrap();
    assert!(storage.get_node(NodeId::new(1).unwrap()).is_ok());
    assert!(storage.contains_node(1));
}

/// The failure this issue reports: a two-node "transaction" applied one
/// operation at a time must never be observed half-present.
///
/// Writes are append-only (each round publishes a fresh pair), so presence
/// is monotone and the pair's two reads can be taken independently -- the
/// same shape the `torn_frame_safety_*` integration tests observe. Seeing
/// the *later* node of a pair without its *earlier* one means the reader
/// caught the publish mid-flight.
#[test]
fn concurrent_reads_never_observe_half_of_a_published_batch() {
    const ROUNDS: u64 = 400;

    let storage = Arc::new(CurrentStorage::new());
    storage.arm_apply_gate();
    let stop = Arc::new(AtomicBool::new(false));

    let publisher = {
        let (storage, stop) = (Arc::clone(&storage), Arc::clone(&stop));
        std::thread::spawn(move || {
            let ts = crate::core::temporal::time::now();
            for k in 0..ROUNDS {
                let _publish = storage.begin_apply_publish();
                storage
                    .insert_node_direct(node(2 * k + 1, "Person"), ts)
                    .unwrap();
                std::thread::yield_now();
                storage
                    .insert_node_direct(node(2 * k + 2, "Person"), ts)
                    .unwrap();
            }
            stop.store(true, Ordering::SeqCst);
        })
    };

    let readers: Vec<_> = (0..3)
        .map(|_| {
            let (storage, stop) = (Arc::clone(&storage), Arc::clone(&stop));
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    for k in 0..ROUNDS {
                        // Read in PUBLISH order. Ungated, a reader landing
                        // between the two inserts sees (true, false). Gated,
                        // `first` can only be true once the whole window has
                        // closed -- at which point `second`, read strictly
                        // later, must be true as well.
                        let first = storage.contains_node(2 * k + 1);
                        let second = storage.contains_node(2 * k + 2);
                        assert!(
                            !first || second,
                            "a gated read observed half of an atomically published batch \
                                 (round {k}: first present, second missing)"
                        );
                    }
                }
            })
        })
        .collect();

    publisher.join().expect("publisher");
    for reader in readers {
        reader.join().expect("reader");
    }

    for k in 0..ROUNDS {
        assert!(storage.contains_node(2 * k + 1));
        assert!(storage.contains_node(2 * k + 2));
    }
}
