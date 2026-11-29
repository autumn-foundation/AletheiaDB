//! Regression test for Issue #3830.
//!
//! `insert_node` and `remove_node` must not allocate to find the enabled
//! property indexes. The old registry was a `DashMap`; its iterator allocated
//! one `Arc` for each shard (16 on a 4-vCPU box) on each call.
//!
//! A counting global allocator (this test binary only) counts allocations on
//! the test thread while a flag is set. The test compares a store with an
//! enabled index against a store with no index. An update that does not
//! change the value must add zero allocations. A remove may add only the
//! value key that finds the bucket.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use aletheiadb::core::graph::Node;
use aletheiadb::core::id::{NodeId, VersionId};
use aletheiadb::core::interning::{GLOBAL_INTERNER, InternedString};
use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::index::CurrentIndexes;

thread_local! {
    static MEASURING: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

struct CountingAllocator;

// SAFETY: each call goes to the system allocator unchanged. The thread-local
// counters are `Cell<Copy>` values. They do not allocate, so the allocator
// is not entered again while it counts.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && MEASURING.try_with(Cell::get).unwrap_or(false) {
            ALLOCS.with(|a| a.set(a.get() + 1));
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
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

const NODES: u64 = 64;

fn intern(s: &str) -> InternedString {
    GLOBAL_INTERNER.intern(s).expect("intern")
}

fn person(id: u64) -> Node {
    Node::new(
        NodeId::new(id).expect("id"),
        intern("Person"),
        PropertyMapBuilder::new()
            .insert("category", "a")
            .insert("name", "n")
            .build(),
        VersionId::new(1).expect("version"),
    )
}

/// Make a store with `NODES` nodes. If `indexed`, enable four indexes: one on
/// the node label and three on other labels.
fn store(indexed: bool) -> CurrentIndexes {
    let indexes = CurrentIndexes::new();
    if indexed {
        assert!(indexes.enable_property_index(intern("Person"), intern("category")));
        for label in ["Company", "City", "Product"] {
            assert!(indexes.enable_property_index(intern(label), intern("category")));
        }
    }
    for id in 1..=NODES {
        indexes.insert_node(person(id));
    }
    indexes
}

/// Update each node in place with the same value. Return the allocations.
fn update_allocs(indexes: &CurrentIndexes) -> usize {
    let nodes: Vec<Node> = (1..=NODES).map(person).collect();
    count_allocs(|| {
        for node in nodes {
            indexes.insert_node(node);
        }
    })
}

/// Remove each node. Return the allocations.
fn remove_allocs(indexes: &CurrentIndexes) -> usize {
    count_allocs(|| {
        for id in 1..=NODES {
            let removed = indexes.remove_node(NodeId::new(id).expect("id"));
            assert!(removed.is_some());
            drop(removed);
        }
    })
}

#[test]
fn in_place_update_with_an_index_adds_no_allocations() {
    // Warm up the thread-locals and lazy statics outside the count.
    let _ = count_allocs(|| {});
    let plain = store(false);
    let indexed = store(true);
    let _ = update_allocs(&plain);
    let _ = update_allocs(&indexed);

    let base = update_allocs(&plain);
    let with_index = update_allocs(&indexed);
    assert_eq!(
        with_index,
        base,
        "index upkeep allocated {} times for {NODES} updates",
        with_index.saturating_sub(base)
    );
}

/// A remove builds one `ValueKey` for each indexed key of the node, to find
/// its bucket. A string value key is one `Box<str>`. No other allocation is
/// permitted.
#[test]
fn remove_with_an_index_allocates_only_the_value_key() {
    let _ = count_allocs(|| {});
    let plain = store(false);
    let indexed = store(true);

    let base = remove_allocs(&plain);
    let with_index = remove_allocs(&indexed);
    let value_keys = usize::try_from(NODES).expect("small");
    assert_eq!(
        with_index,
        base + value_keys,
        "index upkeep allocated {} times for {NODES} removes",
        with_index.saturating_sub(base)
    );
}
