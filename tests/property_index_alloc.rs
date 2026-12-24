//! Allocation regression tests for the property index (Issue #3821).
//!
//! `DashMap::iter()` allocates one guard for each shard. The shard count
//! changes with the CPU count. These tests make sure that the property-index
//! hot paths do not iterate a `DashMap` or a `DashSet`:
//!
//! - An indexed lookup allocates only its result `Vec`.
//! - A write that does not move a bucket entry allocates the same as a write
//!   with no index at all.
//! - A Cypher string filter that no index answers scans without allocating
//!   for each node.
//!
//! The counting allocator is local to this test binary. It counts only on the
//! thread that arms it, so background threads do not change the result. The
//! tests run one at a time, so a lock that another test holds cannot make a
//! measured thread park and allocate.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{Mutex, MutexGuard, PoisonError};

use aletheiadb::PropertyMapBuilder;
use aletheiadb::core::id::NodeId;
use aletheiadb::core::property::PropertyValue;
use aletheiadb::core::temporal::time;
use aletheiadb::storage::current::CurrentStorage;

thread_local! {
    static MEASURING: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<usize> = const { Cell::new(0) };
}

struct CountingAllocator;

// SAFETY: Each call goes to the system allocator without change. The
// bookkeeping uses `Cell<Copy>` thread-locals with const initializers, which
// do not allocate. For this reason, the allocator cannot call itself again.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwards the caller's layout unchanged; the caller upholds `GlobalAlloc::alloc`'s contract.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && MEASURING.try_with(Cell::get).unwrap_or(false) {
            COUNT.with(|c| c.set(c.get() + 1));
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwards the caller's arguments unchanged; the caller upholds `GlobalAlloc::dealloc`'s contract.
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Make the tests run one at a time.
fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The minimum `DashMap` shard count. A per-shard scan adds at least this
/// number of allocations.
const MIN_SHARDS: usize = 4;

/// Count the heap allocations that `f` makes on this thread.
fn count_allocs<R>(f: impl FnOnce() -> R) -> (usize, R) {
    COUNT.with(|c| c.set(0));
    MEASURING.with(|m| m.set(true));
    let out = f();
    MEASURING.with(|m| m.set(false));
    (COUNT.with(Cell::get), out)
}

/// A store with `n` `Person` nodes. Node `i` has `category = i % 4` and
/// `tag = "t{i % 4}"`.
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
    let _serial = serial();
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
fn indexed_string_lookup_allocates_only_the_result_vec() {
    let _serial = serial();
    let store = person_store(200);
    store
        .enable_property_index("Person", "tag")
        .expect("enable");
    let value = PropertyValue::from("t2");
    let _ = store.find_nodes_by_property("Person", "tag", &value);

    let (allocs, hits) = count_allocs(|| store.find_nodes_by_property("Person", "tag", &value));

    assert_eq!(hits.len(), 50);
    // `ValueKey::Str` holds an `Arc<str>`, so the key does not allocate.
    assert_eq!(allocs, 1, "a string lookup must allocate only its result");
}

#[test]
fn indexed_lookup_miss_does_not_allocate() {
    let _serial = serial();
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
    let _serial = serial();
    // Two identical stores. Only `indexed` has an index, on a different label.
    let plain = person_store(50);
    let indexed = person_store(50);
    indexed
        .enable_property_index("Person", "category")
        .expect("enable");
    // Fill both stores before measuring. The label membership index has its
    // own shards, and a single insert leaves most of them unallocated.
    let _ = other_create_allocs(&plain, 512);
    let _ = other_create_allocs(&indexed, 512);

    let (plain_creates, plain_ids) = other_create_allocs(&plain, 32);
    let (indexed_creates, indexed_ids) = other_create_allocs(&indexed, 32);
    assert_eq!(
        indexed_creates, plain_creates,
        "an index on another label must not add allocations to a create"
    );
    // Equality cannot see a scan that both stores do. Most creates do not
    // resize a map, so the smallest count must be below the shard count.
    let min = plain_creates.iter().copied().min().unwrap_or(0);
    assert!(min < MIN_SHARDS, "a create scans shards: {min} allocations");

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

#[test]
fn update_and_delete_on_indexed_label_cost_the_same_as_no_index() {
    let _serial = serial();
    // Two identical stores. Only `indexed` has an index on `Person.category`.
    let plain = person_store(64);
    let indexed = person_store(64);
    indexed
        .enable_property_index("Person", "category")
        .expect("enable");
    let ids: Vec<NodeId> = (0..64).map(NodeId::new).map(|id| id.expect("id")).collect();

    // A same-value update moves no bucket entry, so it adds no allocation.
    let updates = |store: &CurrentStorage| -> Vec<usize> {
        ids.iter()
            .map(|&id| {
                let node = store.get_node(id).expect("get_node");
                count_allocs(|| store.update_node_direct(node, time::now())).0
            })
            .collect()
    };
    assert_eq!(
        updates(&indexed),
        updates(&plain),
        "a same-value update must not add allocations"
    );

    // A delete that leaves its bucket not empty adds no allocation.
    let deletes = |store: &CurrentStorage| -> Vec<usize> {
        ids.iter()
            .take(32)
            .map(|&id| count_allocs(|| store.delete_node(id).map(drop)).0)
            .collect()
    };
    assert_eq!(
        deletes(&indexed),
        deletes(&plain),
        "a delete on an indexed label must not add allocations"
    );
}

/// The allocations of one `query` over `n` `Person` nodes with no index, each
/// with an edge to itself. The query must return one row.
#[cfg(feature = "cypher")]
fn cypher_scan_allocs(n: usize, query: &str) -> usize {
    let db = aletheiadb::AletheiaDB::new().expect("db");
    for i in 0..n {
        let props = PropertyMapBuilder::new()
            .insert("tag", format!("t{i}"))
            .build();
        let id = db.create_node("Person", props).expect("create_node");
        db.create_edge(id, id, "SELF", PropertyMapBuilder::new().build())
            .expect("create_edge");
    }
    let run = || {
        db.execute_cypher(query)
            .and_then(aletheiadb::query::executor::QueryResults::collect_all)
            .expect("query")
            .len()
    };
    // Warm up the thread-locals and the interner.
    let _ = run();
    let (allocs, rows) = count_allocs(run);
    assert_eq!(rows, 1, "{query}");
    allocs
}

/// The scan tests one string literal against every node. The literal must be
/// built once for the statement, not once for each node.
#[cfg(feature = "cypher")]
#[test]
fn unindexed_cypher_string_filter_does_not_allocate_per_node() {
    let _serial = serial();
    for query in [
        "MATCH (a:Person)-[:SELF]->(b) WHERE a.tag = 't3' RETURN a.tag, b.tag",
        "MATCH (a:Person {tag: 't3'})-[:SELF]->(b) RETURN a.tag, b.tag",
    ] {
        let small = cypher_scan_allocs(100, query);
        let large = cypher_scan_allocs(500, query);
        // 400 more nodes. A `Vec` that grows with the scan would add only a
        // few allocations, so the bound leaves room for that.
        assert!(
            large < small + 50,
            "the scan allocates for each node: {small} allocations over 100 nodes, \
             {large} over 500 for {query}"
        );
    }
}
