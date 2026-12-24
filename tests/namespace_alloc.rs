//! Allocation regression tests for the namespace read helpers (Issue #3349).
//!
//! Every write checks its property map for engine-reserved keys, and the
//! write and read paths resolve an entity's namespace from its properties.
//! An entity in the `default` namespace carries no reserved key, so these
//! checks must not allocate for it:
//!
//! - `Node::namespace` / `Edge::namespace` on a default entity.
//! - `Node::user_properties` on a map with no reserved key (the reserved-key
//!   scan must not copy each key into a `String`).
//!
//! The counting allocator is local to this test binary. It counts only on the
//! thread that arms it, so background threads do not change the result.
//!
//! The tests are `#[serial]`, because they share the global interner. The first
//! thread in the process to wait for one of its locks allocates the lock
//! library's wait table (2 allocations). If two tests used the interner at the
//! same time, a measured call could be that thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use aletheiadb::PropertyMapBuilder;
use aletheiadb::core::graph::{Edge, Node};
use aletheiadb::core::id::{EdgeId, NodeId, VersionId};
use aletheiadb::core::interning::GLOBAL_INTERNER;
use aletheiadb::core::namespace::Namespace;
use serial_test::serial;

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

/// Count the heap allocations that `f` makes on this thread.
fn count_allocs<R>(f: impl FnOnce() -> R) -> (usize, R) {
    COUNT.with(|c| c.set(0));
    MEASURING.with(|m| m.set(true));
    let out = f();
    MEASURING.with(|m| m.set(false));
    (COUNT.with(Cell::get), out)
}

/// A default-namespace node with four user properties.
fn default_node() -> Node {
    let props = PropertyMapBuilder::new()
        .insert("name", "Ada")
        .insert("age", 36_i64)
        .insert("city", "London")
        .insert("score", 0.5_f64)
        .build();
    let label = GLOBAL_INTERNER.intern("Person").expect("intern label");
    Node::new(
        NodeId::new(1).expect("node id"),
        label,
        props,
        VersionId::new(1).expect("version id"),
    )
}

#[test]
#[serial]
fn default_namespace_does_not_allocate() {
    let (allocs, ns) = count_allocs(Namespace::default);
    assert_eq!(ns.as_str(), Namespace::DEFAULT);
    assert_eq!(allocs, 0, "Namespace::default() allocated {allocs} times");
}

#[test]
#[serial]
fn default_node_namespace_does_not_allocate() {
    let node = default_node();
    let (allocs, ns) = count_allocs(|| node.namespace());
    assert!(ns.is_default());
    assert_eq!(allocs, 0, "Node::namespace() allocated {allocs} times");
}

#[test]
#[serial]
fn default_edge_namespace_does_not_allocate() {
    let label = GLOBAL_INTERNER.intern("KNOWS").expect("intern label");
    let edge = Edge::new(
        EdgeId::new(1).expect("edge id"),
        label,
        NodeId::new(1).expect("source id"),
        NodeId::new(2).expect("target id"),
        PropertyMapBuilder::new().insert("since", 2020_i64).build(),
        VersionId::new(3).expect("version id"),
    );
    let (allocs, ns) = count_allocs(|| edge.namespace());
    assert!(ns.is_default());
    assert_eq!(allocs, 0, "Edge::namespace() allocated {allocs} times");
}

#[test]
#[serial]
fn user_properties_without_reserved_keys_does_not_allocate() {
    let node = default_node();
    let (allocs, props) = count_allocs(|| node.user_properties());
    assert_eq!(props.len(), 4);
    assert_eq!(
        allocs, 0,
        "Node::user_properties() allocated {allocs} times"
    );
}

#[test]
#[serial]
fn user_properties_still_elides_a_reserved_key() {
    // Behavior guard: the allocation-free scan must still find a reserved key.
    let props = PropertyMapBuilder::new()
        .insert("name", "Ada")
        .insert("__aletheia_ns", "agent:planner")
        .build();
    let label = GLOBAL_INTERNER.intern("Person").expect("intern label");
    let node = Node::new(
        NodeId::new(2).expect("node id"),
        label,
        props,
        VersionId::new(2).expect("version id"),
    );
    let user = node.user_properties();
    assert_eq!(user.len(), 1);
    assert!(user.get("__aletheia_ns").is_none());
    assert_eq!(node.namespace().as_str(), "agent:planner");
}
