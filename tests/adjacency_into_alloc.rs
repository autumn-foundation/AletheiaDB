//! Buffer-reuse adjacency reads (Issue #3808).
//!
//! The `Vec`-returning adjacency reads allocate one `Vec` on each call, on the
//! frozen path and on the merged path. The `_into` reads append to a buffer
//! that the caller supplies. With a warm buffer they must not allocate.
//!
//! The allocator below counts allocations on this thread only while a
//! measurement is armed. It is the global allocator of this test binary only.

#![cfg(not(miri))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use aletheiadb::config::WalConfigBuilder;
use aletheiadb::core::id::{EdgeId, NodeId};
use aletheiadb::index::adjacency_maintenance::AdjacencyMaintenanceConfig;
use aletheiadb::storage::current::CurrentStorage;
use aletheiadb::{AletheiaDB, AletheiaDBConfig, PropertyMapBuilder};
use proptest::prelude::*;

thread_local! {
    static MEASURING: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

struct CountingAllocator;

// SAFETY: Each call goes to the system allocator without change. The
// thread-local counters are `Cell<Copy>` values. They do not allocate, so the
// allocator is not entered again while it counts.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwards the caller's layout unchanged; the caller upholds `GlobalAlloc::alloc`'s contract.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && MEASURING.try_with(Cell::get).unwrap_or(false) {
            ALLOCS.with(|a| a.set(a.get() + 1));
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwards the caller's arguments unchanged; the caller upholds `GlobalAlloc::realloc`'s contract.
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() && MEASURING.try_with(Cell::get).unwrap_or(false) {
            ALLOCS.with(|a| a.set(a.get() + 1));
        }
        new
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwards the caller's arguments unchanged; the caller upholds `GlobalAlloc::dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Count the allocations that `f` makes on this thread.
fn count_allocs(f: impl FnOnce()) -> usize {
    ALLOCS.with(|a| a.set(0));
    MEASURING.with(|m| m.set(true));
    f();
    MEASURING.with(|m| m.set(false));
    ALLOCS.with(Cell::get)
}

/// Storage with no background worker, so the test controls each layer.
fn storage() -> CurrentStorage {
    CurrentStorage::with_adjacency_maintenance(AdjacencyMaintenanceConfig::disabled())
}

/// A hub with `degree` outgoing `KNOWS`/`LIKES` edges, alternating.
fn hub(storage: &CurrentStorage, degree: usize) -> (NodeId, Vec<NodeId>) {
    let props = || PropertyMapBuilder::new().build();
    let hub = storage.create_node("Person", props()).expect("create hub");
    let leaves: Vec<NodeId> = (0..degree)
        .map(|_| storage.create_node("Person", props()).expect("create leaf"))
        .collect();
    for (i, leaf) in leaves.iter().enumerate() {
        let label = if i % 2 == 0 { "KNOWS" } else { "LIKES" };
        storage
            .create_edge(hub, *leaf, label, props())
            .expect("create edge");
    }
    (hub, leaves)
}

/// Run each of the four `_into` reads once with `buf`, cleared first.
/// Return the four counts.
fn read_all_into(
    storage: &CurrentStorage,
    hub: NodeId,
    leaf: NodeId,
    buf: &mut Vec<EdgeId>,
) -> [usize; 4] {
    buf.clear();
    let out = storage.get_outgoing_edges_into(hub, buf);
    buf.clear();
    let inc = storage.get_incoming_edges_into(leaf, buf);
    buf.clear();
    let out_label = storage.get_outgoing_edges_with_label_into(hub, "KNOWS", buf);
    buf.clear();
    let inc_label = storage.get_incoming_edges_with_label_into(leaf, "KNOWS", buf);
    [out, inc, out_label, inc_label]
}

/// Measure one `read_all_into` call. An unmeasured read comes first: the
/// first `ArcSwap::load` on a thread can allocate a debt node in arc-swap.
fn measure_read_all_into(
    storage: &CurrentStorage,
    hub: NodeId,
    leaf: NodeId,
) -> (usize, [usize; 4]) {
    let mut buf = Vec::with_capacity(64);
    let _ = read_all_into(storage, hub, leaf, &mut buf);
    let mut counts = [0; 4];
    let allocs = count_allocs(|| counts = read_all_into(storage, hub, leaf, &mut buf));
    (allocs, counts)
}

#[test]
fn into_reads_do_not_allocate_with_a_warm_buffer_on_the_merged_path() {
    let storage = storage();
    let (hub, leaves) = hub(&storage, 16);
    assert!(
        !storage.adjacency_stats().is_fully_compacted(),
        "the delta layer must hold edges for this test"
    );

    let (allocs, counts) = measure_read_all_into(&storage, hub, leaves[0]);
    assert_eq!(counts, [16, 1, 8, 1]);
    assert_eq!(allocs, 0, "merged-path _into reads allocated");
}

#[test]
fn into_reads_do_not_allocate_with_a_warm_buffer_on_the_frozen_path() {
    let storage = storage();
    let (hub, leaves) = hub(&storage, 16);
    storage.compact_adjacency();
    assert!(storage.adjacency_stats().is_fully_compacted());

    let (allocs, counts) = measure_read_all_into(&storage, hub, leaves[0]);
    assert_eq!(counts, [16, 1, 8, 1]);
    assert_eq!(allocs, 0, "frozen-path _into reads allocated");
}

#[test]
fn into_reads_do_not_allocate_with_tombstones_present() {
    let storage = storage();
    let (hub, leaves) = hub(&storage, 16);
    storage.compact_adjacency();
    let victim = storage.get_outgoing_edges(hub)[0];
    storage.delete_edge(victim).expect("delete edge");
    assert!(!storage.adjacency_stats().is_fully_compacted());

    // The victim is the edge to `leaves[0]`, so `leaves[2]` (KNOWS) stays.
    let (allocs, counts) = measure_read_all_into(&storage, hub, leaves[2]);
    assert_eq!(counts, [15, 1, 7, 1]);
    assert_eq!(allocs, 0, "tombstone-path _into reads allocated");
}

#[test]
fn vec_reads_allocate_at_most_once_per_call() {
    // The Vec reads must keep one exact allocation per call (no growth
    // reallocation) on both paths.
    let storage = storage();
    let (hub, leaves) = hub(&storage, 16);
    let leaf = leaves[0];
    let reads = |storage: &CurrentStorage| {
        [
            count_allocs(|| drop(storage.get_outgoing_edges(hub))),
            count_allocs(|| drop(storage.get_incoming_edges(leaf))),
            count_allocs(|| drop(storage.get_outgoing_edges_with_label(hub, "KNOWS"))),
            count_allocs(|| drop(storage.get_incoming_edges_with_label(leaf, "KNOWS"))),
        ]
    };
    // Unmeasured warm-up: see `measure_read_all_into`.
    let _ = storage.get_outgoing_edges(hub);
    assert_eq!(reads(&storage), [1; 4], "merged-path Vec reads");
    storage.compact_adjacency();
    assert_eq!(reads(&storage), [1; 4], "frozen-path Vec reads");
}

#[test]
fn into_appends_and_returns_the_count_appended() {
    let storage = storage();
    let (hub, leaves) = hub(&storage, 4);
    let sentinel = EdgeId::new(999_999).expect("valid id");

    let mut buf = vec![sentinel];
    let added = storage.get_outgoing_edges_into(hub, &mut buf);
    assert_eq!(added, 4);
    assert_eq!(buf[0], sentinel, "existing content must stay");
    assert_eq!(&buf[1..], storage.get_outgoing_edges(hub).as_slice());

    let added = storage.get_incoming_edges_into(leaves[0], &mut buf);
    assert_eq!(added, 1);
    assert_eq!(buf.len(), 6);

    let added = storage.get_outgoing_edges_with_label_into(hub, "LIKES", &mut buf);
    assert_eq!(added, 2);
    assert_eq!(buf.len(), 8);
}

#[test]
fn into_on_an_unknown_node_or_label_appends_nothing() {
    let storage = storage();
    let (hub, _) = hub(&storage, 4);
    let absent = NodeId::new(9_999_999).expect("valid id");

    let mut buf = Vec::new();
    assert_eq!(storage.get_outgoing_edges_into(absent, &mut buf), 0);
    assert_eq!(storage.get_incoming_edges_into(absent, &mut buf), 0);
    assert_eq!(
        storage.get_outgoing_edges_with_label_into(hub, "NO_SUCH_LABEL_3808", &mut buf),
        0
    );
    assert_eq!(
        storage.get_incoming_edges_with_label_into(hub, "NO_SUCH_LABEL_3808", &mut buf),
        0
    );
    assert!(buf.is_empty());
    assert_eq!(buf.capacity(), 0, "an empty read must not allocate");
}

#[test]
fn aletheiadb_into_reads_match_vec_reads() {
    // Maintenance off: a compaction between two reads can change the order.
    let dir = tempfile::tempdir().expect("tempdir");
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .adjacency(AdjacencyMaintenanceConfig::disabled())
        .build();
    let db = AletheiaDB::with_unified_config(config).expect("db");
    let props = || PropertyMapBuilder::new().build();
    let a = db.create_node("Person", props()).expect("a");
    let b = db.create_node("Person", props()).expect("b");
    db.create_edge(a, b, "KNOWS", props()).expect("e1");
    db.create_edge(a, b, "LIKES", props()).expect("e2");
    db.create_edge(b, a, "KNOWS", props()).expect("e3");

    let mut buf = Vec::new();
    db.get_outgoing_edges_into(a, &mut buf);
    assert_eq!(buf, db.get_outgoing_edges(a));
    buf.clear();
    db.get_incoming_edges_into(a, &mut buf);
    assert_eq!(buf, db.get_incoming_edges(a));
    buf.clear();
    db.get_outgoing_edges_with_label_into(a, "KNOWS", &mut buf);
    assert_eq!(buf, db.get_outgoing_edges_with_label(a, "KNOWS"));
    buf.clear();
    db.get_incoming_edges_with_label_into(b, "LIKES", &mut buf);
    assert_eq!(buf, db.get_incoming_edges_with_label(b, "LIKES"));

    // Frozen path.
    db.compact_adjacency();
    buf.clear();
    assert_eq!(db.get_outgoing_edges_into(a, &mut buf), 2);
    assert_eq!(buf, db.get_outgoing_edges(a));
    buf.clear();
    assert_eq!(db.get_incoming_edges_into(a, &mut buf), 1);
    assert_eq!(buf, db.get_incoming_edges(a));
}

#[derive(Debug, Clone)]
enum Op {
    Create { src: usize, dst: usize, knows: bool },
    Delete { pick: usize },
    Compact,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => (0..8usize, 0..8usize, any::<bool>())
            .prop_map(|(src, dst, knows)| Op::Create { src, dst, knows }),
        2 => (0..64usize).prop_map(|pick| Op::Delete { pick }),
        1 => Just(Op::Compact),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// After any mix of inserts, deletes and compactions, each `_into` read
    /// appends exactly the live edges of a reference model, in the order of
    /// the matching `Vec` read.
    #[test]
    fn into_reads_equal_vec_reads(ops in prop::collection::vec(op(), 0..48)) {
        let storage = storage();
        let props = || PropertyMapBuilder::new().build();
        let nodes: Vec<NodeId> = (0..8)
            .map(|_| storage.create_node("Person", props()).expect("node"))
            .collect();
        // Model: each live edge as (id, source index, target index, label).
        let mut live: Vec<(EdgeId, usize, usize, &str)> = Vec::new();

        for op in ops {
            match op {
                Op::Create { src, dst, knows } => {
                    let label = if knows { "KNOWS" } else { "LIKES" };
                    let id = storage
                        .create_edge(nodes[src], nodes[dst], label, props())
                        .expect("edge");
                    live.push((id, src, dst, label));
                }
                Op::Delete { pick } if !live.is_empty() => {
                    let (id, ..) = live.swap_remove(pick % live.len());
                    storage.delete_edge(id).expect("delete");
                }
                Op::Delete { .. } => {}
                Op::Compact => storage.compact_adjacency(),
            }
        }

        // `want(filter)` is the sorted model answer for one read.
        let want = |keep: &dyn Fn(usize, usize, &str) -> bool| {
            let mut ids: Vec<EdgeId> = live
                .iter()
                .filter(|(_, s, d, l)| keep(*s, *d, l))
                .map(|(id, ..)| *id)
                .collect();
            ids.sort_unstable();
            ids
        };
        let sorted_tail = |buf: &[EdgeId]| {
            let mut tail = buf[1..].to_vec();
            tail.sort_unstable();
            tail
        };

        let prefix = EdgeId::new(1_000_000).expect("valid id");
        // Check the state after the ops, then the same state compacted
        // (frozen path).
        for pass in 0..2 {
            if pass == 1 {
                storage.compact_adjacency();
            }
            for (i, &n) in nodes.iter().enumerate() {
                let mut buf = vec![prefix];
                let added = storage.get_outgoing_edges_into(n, &mut buf);
                prop_assert_eq!(buf[0], prefix);
                prop_assert_eq!(added, buf.len() - 1);
                prop_assert_eq!(sorted_tail(&buf), want(&|s, _, _| s == i));
                // Same order as the Vec read.
                prop_assert_eq!(buf[1..].to_vec(), storage.get_outgoing_edges(n));

                let mut buf = vec![prefix];
                storage.get_incoming_edges_into(n, &mut buf);
                prop_assert_eq!(sorted_tail(&buf), want(&|_, d, _| d == i));
                prop_assert_eq!(buf[1..].to_vec(), storage.get_incoming_edges(n));

                for label in ["KNOWS", "LIKES"] {
                    let mut buf = vec![prefix];
                    storage.get_outgoing_edges_with_label_into(n, label, &mut buf);
                    prop_assert_eq!(sorted_tail(&buf), want(&|s, _, l| s == i && l == label));
                    prop_assert_eq!(
                        buf[1..].to_vec(),
                        storage.get_outgoing_edges_with_label(n, label)
                    );

                    let mut buf = vec![prefix];
                    storage.get_incoming_edges_with_label_into(n, label, &mut buf);
                    prop_assert_eq!(sorted_tail(&buf), want(&|_, d, l| d == i && l == label));
                    prop_assert_eq!(
                        buf[1..].to_vec(),
                        storage.get_incoming_edges_with_label(n, label)
                    );
                }
            }
        }
    }
}
