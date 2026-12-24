//! Allocation guards for reads that visit many facts: lineage closure walks
//! (Issue #3371 lineage, Bolt) and point-in-time finds.
//!
//! A downstream closure (the retraction blast-radius report) visits every
//! fact derived from the root. Each visited fact must not cost a heap
//! allocation of its own: the walk reads each neighbour list into buffers it
//! reuses, so allocations grow with the buffers' doubling (logarithmic in the
//! closure size), not with the number of facts visited.
//!
//! A point-in-time find resolves the version of every candidate node at the
//! queried point. That lookup answers with at most one version, so it must not
//! put its answer on the heap.
//!
//! Counts allocations made on the calling thread only, so the database's
//! background WAL flusher does not disturb the count.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use aletheiadb::AletheiaDB;
use aletheiadb::core::PropertyMapBuilder;
use aletheiadb::core::lineage::{LineageQueryOptions, LineageRef};
use aletheiadb::core::temporal::time;

struct CountingAlloc;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: every method forwards to `System` with the caller's arguments
// unchanged; the only addition is a thread-local counter bump, which neither
// allocates nor touches the returned memory.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        // SAFETY: forwarded unchanged from our caller's contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        // SAFETY: forwarded unchanged from our caller's contract.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        // SAFETY: forwarded unchanged from our caller's contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded unchanged from our caller's contract.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn allocs_during<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let before = ALLOCS.with(Cell::get);
    let out = f();
    let after = ALLOCS.with(Cell::get);
    (out, after - before)
}

/// A root with `fanout` derived facts, each of which has `fanout` derived
/// facts of its own: `fanout + fanout^2` facts downstream of the root.
fn two_level_tree(db: &AletheiaDB, fanout: usize) -> LineageRef {
    let root = db
        .create_node("Root", PropertyMapBuilder::new().build())
        .expect("root");
    let root_ref = db.node_lineage_ref(root).expect("root ref");
    for _ in 0..fanout {
        let mid = db
            .create_node_with_lineage("Fact", PropertyMapBuilder::new().build(), &[root_ref])
            .expect("mid");
        let mid_ref = db.node_lineage_ref(mid).expect("mid ref");
        for _ in 0..fanout {
            db.create_node_with_lineage("Fact", PropertyMapBuilder::new().build(), &[mid_ref])
                .expect("leaf");
        }
    }
    root_ref
}

#[test]
fn downstream_closure_allocations_do_not_grow_per_visited_fact() {
    let db = AletheiaDB::new().expect("db");
    let fanout = 40;
    let root_ref = two_level_tree(&db, fanout);
    let expected = fanout + fanout * fanout;

    let opts = LineageQueryOptions::new()
        .with_max_depth(3)
        .with_limit(expected + 10);
    // Warm any lazily-initialised per-thread state outside the count.
    let _ = db.downstream_lineage(root_ref, opts);

    let (view, allocs) = allocs_during(|| db.downstream_lineage(root_ref, opts));
    assert_eq!(view.count(), expected);
    assert!(!view.has_more);

    // 41 facts have children. Before buffer reuse every one of them cost two
    // allocations (a copy of its child list plus the neighbour vector): this
    // walk made 119. With reused buffers it makes 43, all of them buffer
    // doubling for 1,640 entries, the visited set, the frontier vectors and
    // the view.
    assert!(
        allocs < 64,
        "downstream closure over {expected} facts made {allocs} allocations; \
         expected them not to scale with the number of facts visited"
    );
}

#[test]
fn point_in_time_find_allocations_do_not_grow_per_candidate_node() {
    let db = AletheiaDB::new().expect("db");
    let candidates = 400;
    let create = |label: &str| {
        db.create_node(label, PropertyMapBuilder::new().insert("k", 1_i64).build())
            .expect("node")
    };
    for _ in 0..candidates {
        create("Person");
    }
    let company = create("Company");
    let now = time::now();
    // Warm any lazily-initialised per-thread state outside the count.
    let _ = db.find_nodes_at_time("Company", now, now);

    let (found, allocs) = allocs_during(|| db.find_nodes_at_time("Company", now, now));
    let found = found.expect("find").nodes;
    assert_eq!(found.iter().map(|n| n.id).collect::<Vec<_>>(), [company]);

    // The label test runs after the version lookup, so every node is a
    // candidate. Each lookup used to allocate a one-element list.
    assert!(
        allocs < 40,
        "a find over {candidates} candidate nodes made {allocs} allocations; \
         expected them not to scale with the number of candidates"
    );
}
