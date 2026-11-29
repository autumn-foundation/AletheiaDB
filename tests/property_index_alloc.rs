//! Allocation regression tests for the property index (Issue #3821).
//!
//! `DashMap::iter()` allocates one guard for each shard. The shard count
//! changes with the CPU count. These tests make sure that the property-index
//! hot paths do not iterate a `DashMap` or a `DashSet`:
//!
//! - An indexed lookup allocates only its result `Vec`.
//! - A write to a label without an index allocates the same as a write with
//!   no index at all.
//!
//! The counting allocator is local to this test binary. It counts only on the
//! thread that arms it, so background threads do not change the result.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use aletheiadb::PropertyMapBuilder;
use aletheiadb::core::id::NodeId;
use aletheiadb::core::property::PropertyValue;
use aletheiadb::storage::current::CurrentStorage;

thread_local! {
    static MEASURING: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<usize> = const { Cell::new(0) };
}

struct CountingAllocator;

// SAFETY: Each call goes to the system allocator without change. The
// bookkeeping uses `Cell<Copy>` thread-locals with const initializers, which
// do not allocate. Thus the allocator cannot call itself again.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && MEASURING.try_with(Cell::get).unwrap_or(false) {
            COUNT.with(|c| c.set(c.get() + 1));
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Count the heap allocations that `f` makes on this thread.
fn count_allocs<R>(f: impl FnOnce() -> R) -> (usize, R) {
    COUNT.with(|c| c.set(0));
    MEASURING.with(|m| m.set(true));
    let out = f();
    MEASURING.with(|m| m.set(false));
    (COUNT.with(Cell::get), out)
}

/// A store with `n` `Person` nodes. The `category` value is `i % 4`.
fn person_store(n: i64) -> CurrentStorage {
    let store = CurrentStorage::new();
    for i in 0..n {
        store
            .create_node(
                "Person",
                PropertyMapBuilder::new()
                    .insert("category", i % 4)
                    .insert("tag", format!("t{}", i % 4))
                    .build(),
            )
            .expect("create_node");
    }
    store
}

#[test]
fn indexed_int_lookup_allocates_only_the_result_vec() {
    let store = person_store(200);
    store
        .enable_property_index("Person", "category")
        .expect("enable");
    let value = PropertyValue::Int(1);
    // Warm up the thread-locals and the interner.
    let _ = store.find_nodes_by_property("Person", "category", &value);

    let (allocs, hits) =
        count_allocs(|| store.find_nodes_by_property("Person", "category", &value));

    assert_eq!(hits.len(), 50);
    assert_eq!(allocs, 1, "an indexed lookup must allocate only its result");
}

#[test]
fn indexed_string_lookup_allocates_key_and_result_only() {
    let store = person_store(200);
    store
        .enable_property_index("Person", "tag")
        .expect("enable");
    let value = PropertyValue::from("t2");
    let _ = store.find_nodes_by_property("Person", "tag", &value);

    let (allocs, hits) = count_allocs(|| store.find_nodes_by_property("Person", "tag", &value));

    assert_eq!(hits.len(), 50);
    // One `Box<str>` for the lookup key and one result `Vec`. No key clone.
    assert_eq!(allocs, 2, "a string lookup must not clone its key");
}

#[test]
fn indexed_lookup_miss_does_not_allocate() {
    let store = person_store(200);
    store
        .enable_property_index("Person", "category")
        .expect("enable");
    let value = PropertyValue::Int(99);
    let _ = store.find_nodes_by_property("Person", "category", &value);

    let (allocs, hits) =
        count_allocs(|| store.find_nodes_by_property("Person", "category", &value));

    assert!(hits.is_empty());
    assert_eq!(allocs, 0, "a lookup miss must not allocate");
}

/// Create `n` `Other` nodes and return the allocations that each create made.
fn other_create_allocs(store: &CurrentStorage, n: usize) -> (Vec<usize>, Vec<NodeId>) {
    let mut counts = Vec::with_capacity(n);
    let mut ids = Vec::with_capacity(n);
    for i in 0..n {
        let props = PropertyMapBuilder::new()
            .insert("category", i64::try_from(i).expect("small"))
            .build();
        let (allocs, id) = count_allocs(|| store.create_node("Other", props));
        counts.push(allocs);
        ids.push(id.expect("create_node"));
    }
    (counts, ids)
}

#[test]
fn write_to_unindexed_label_costs_the_same_as_no_index() {
    // Two identical stores. Only `indexed` has an index, on a different label.
    let plain = person_store(50);
    let indexed = person_store(50);
    indexed
        .enable_property_index("Person", "category")
        .expect("enable");
    // Warm up both stores the same way.
    let _ = other_create_allocs(&plain, 1);
    let _ = other_create_allocs(&indexed, 1);

    let (plain_creates, plain_ids) = other_create_allocs(&plain, 32);
    let (indexed_creates, indexed_ids) = other_create_allocs(&indexed, 32);
    assert_eq!(
        indexed_creates, plain_creates,
        "an index on another label must not add allocations to a create"
    );

    let plain_deletes: Vec<usize> = plain_ids
        .iter()
        .map(|&id| count_allocs(|| plain.delete_node(id).map(drop)).0)
        .collect();
    let indexed_deletes: Vec<usize> = indexed_ids
        .iter()
        .map(|&id| count_allocs(|| indexed.delete_node(id).map(drop)).0)
        .collect();
    assert_eq!(
        indexed_deletes, plain_deletes,
        "an index on another label must not add allocations to a delete"
    );
}
