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
//! An index save converts every version in memory. A delta must convert straight to
//! its entries, with no property map in between.
//!
//! Counts allocations made on the calling thread only, so the database's
//! background WAL flusher does not disturb the count.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use aletheiadb::core::PropertyMapBuilder;
use aletheiadb::core::lineage::{LineageQueryOptions, LineageRef};
use aletheiadb::core::temporal::time;
use aletheiadb::{AletheiaDB, WriteOps};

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

/// An embedding history of `updates` vectors for one of `docs` documents, most
/// of it past the in-memory window, so in the spill file. Returns the
/// allocations of one read of that document's history.
fn embedding_history_allocs(docs: usize, updates: usize) -> usize {
    use aletheiadb::core::temporal::TimeRange;
    use aletheiadb::index::vector::temporal::{SnapshotStrategy, TemporalVectorConfig};
    use aletheiadb::index::vector::{DistanceMetric, HnswConfig};

    let vector = |seed: usize| [1.0, seed as f32, 0.5, (seed % 7) as f32];
    let doc = |seed: usize| {
        PropertyMapBuilder::new()
            .insert_vector("embedding", &vector(seed))
            .build()
    };
    let db = AletheiaDB::new().expect("db");
    let hnsw = HnswConfig::new(4, DistanceMetric::Cosine);
    db.enable_vector_index("embedding", hnsw.clone())
        .expect("vector index");
    let config = TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
        ..TemporalVectorConfig::default_with_hnsw(hnsw)
    };
    db.enable_temporal_vector_index("embedding", config)
        .expect("temporal vector index");

    let ids: Vec<_> = db
        .write(|tx| {
            (0..docs)
                .map(|i| tx.create_node("Doc", doc(i)))
                .collect::<Result<_, aletheiadb::Error>>()
        })
        .expect("load");
    for seed in 0..updates {
        db.update_node_with_valid_time(ids[0], doc(1_000 + seed), None)
            .expect("re-embed");
    }

    let all_time = TimeRange::new(0.into(), i64::MAX.into()).expect("range");
    let (evolution, allocs) = allocs_during(|| {
        db.semantic_evolution_in("embedding", ids[0], all_time)
            .expect("evolution")
    });
    assert!(
        evolution.len() >= updates,
        "every re-embed has a snapshot, got {}",
        evolution.len()
    );
    allocs
}

#[test]
fn an_embedding_history_does_not_load_the_other_nodes() {
    let few = embedding_history_allocs(10, 100);
    let many = embedding_history_allocs(500, 100);
    assert!(
        many < few + 50,
        "one node's history made {many} allocations with 500 documents and {few} with 10: \
         it loads the vectors of the other documents"
    );
}

/// One allocation holds the entries of a converted delta. A second would be a copy
/// that the save throws away, once for each version of the database.
#[test]
fn a_delta_converts_to_its_file_form_with_one_allocation() {
    use aletheiadb::core::GLOBAL_INTERNER;
    use aletheiadb::core::id::{EdgeId, NodeId, VersionId};
    use aletheiadb::core::temporal::BiTemporalInterval;
    use aletheiadb::core::version::{EdgeVersion, NodeVersion};
    use aletheiadb::storage::index_persistence::temporal::{
        convert_edge_version, convert_node_version,
    };

    let properties = |revision: i64| {
        PropertyMapBuilder::new()
            .insert("weight", revision)
            .insert("score", revision as f64 / 2.0)
            .insert("active", revision % 2 == 0)
            .insert("text", format!("revision {revision}"))
            .build()
    };
    let label = GLOBAL_INTERNER.intern("Fact").expect("label");
    let temporal = BiTemporalInterval::current(time::now());
    let version = |id| VersionId::new(id).expect("version id");
    let node = |id| NodeId::new(id).expect("node id");
    let node_delta = NodeVersion::new_delta(
        version(2),
        node(1),
        temporal,
        label,
        &properties(1),
        &properties(2),
        version(1),
    );
    let edge_delta = EdgeVersion::new_delta(
        version(4),
        EdgeId::new(1).expect("edge id"),
        temporal,
        label,
        node(1),
        node(2),
        &properties(1),
        &properties(2),
        version(3),
    );
    // The first conversion puts the text in the string table of the process.
    convert_node_version(&node_delta).expect("convert");

    let (entry, allocs) = allocs_during(|| convert_node_version(&node_delta).expect("convert"));
    assert_eq!((entry.properties.entries.len(), allocs), (4, 1));
    let (entry, allocs) = allocs_during(|| convert_edge_version(&edge_delta).expect("convert"));
    assert_eq!((entry.properties.entries.len(), allocs), (4, 1));
}
