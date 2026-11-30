//! Regression test for Issue #3830.
//!
//! `insert_node` and `remove_node` must not allocate to find the enabled
//! property indexes. The old registry was a `DashMap`. Its iterator allocated
//! one `Arc` for each shard on each call. A 4-CPU computer has 16 shards.
//!
//! A counting global allocator (this test binary only) counts allocations on
//! the test thread while a flag is set. Each test compares a store with
//! enabled indexes against a store with no index. The index maintenance must
//! add zero allocations.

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
// counters are `Cell<Copy>` values. They do not allocate. Thus the counter
// does not call the allocator again.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller obeys the `GlobalAlloc` contract for `layout`.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && MEASURING.try_with(Cell::get).unwrap_or(false) {
            ALLOCS.with(|a| a.set(a.get() + 1));
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller obeys the `GlobalAlloc` contract for `ptr` and
        // `layout`.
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

/// Do a create, an update, and a remove on a scratch store outside the count.
/// This moves one-time allocations (thread-locals, lazy statics, interners)
/// out of the first measured store. Nextest runs each test in its own
/// process, so each test must call this.
fn warm_up() {
    let _ = count_allocs(|| {});
    let scratch = store(true);
    let _ = update_allocs(&scratch);
    let _ = remove_allocs(&scratch);
}

#[test]
fn in_place_update_with_an_index_adds_no_allocations() {
    warm_up();
    let plain = store(false);
    let indexed = store(true);
    let _ = update_allocs(&plain);
    let _ = update_allocs(&indexed);

    let base = update_allocs(&plain);
    let with_index = update_allocs(&indexed);
    assert_eq!(
        with_index,
        base,
        "index maintenance allocated {} times for {NODES} updates",
        with_index.saturating_sub(base)
    );
}

#[test]
fn remove_with_an_index_adds_no_allocations() {
    warm_up();
    let plain = store(false);
    let indexed = store(true);

    let base = remove_allocs(&plain);
    let with_index = remove_allocs(&indexed);
    assert_eq!(
        with_index,
        base,
        "index maintenance allocated {} times for {NODES} removes",
        with_index.saturating_sub(base)
    );
}

/// A create reads only the keys for its own label. Indexes on other labels
/// must add no allocations.
#[test]
fn create_with_indexes_on_other_labels_adds_no_allocations() {
    warm_up();
    let create_allocs = |indexes: &CurrentIndexes| {
        let nodes: Vec<Node> = (1..=NODES).map(person).collect();
        count_allocs(|| {
            for node in nodes {
                indexes.insert_node(node);
            }
        })
    };

    let plain = CurrentIndexes::new();
    let other = CurrentIndexes::new();
    for label in ["Company", "City", "Product"] {
        assert!(other.enable_property_index(intern(label), intern("category")));
    }

    let base = create_allocs(&plain);
    let with_index = create_allocs(&other);
    assert_eq!(
        with_index,
        base,
        "index maintenance allocated {} times for {NODES} creates",
        with_index.saturating_sub(base)
    );
}
