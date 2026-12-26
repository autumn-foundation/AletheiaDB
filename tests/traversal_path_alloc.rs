//! Traversal rows build their path only when a reader sees it (Bolt).
//!
//! A query without `with_provenance()` drops every row's path at the top of
//! the plan, so a traversal under such a query must not allocate one path per
//! row. The guard counts allocations on the calling thread for the same
//! 2-hop traversal with and without provenance: each row without provenance
//! saves its path allocation.
//!
//! The differential proptest checks that the rows are otherwise the same:
//! the same entities in the same order, a full path with provenance and none
//! without.
//!
//! The same counter also guards two more operators (Ledger, last two tests): a
//! row that joins an existing group must not allocate a group key, and a
//! temporal join must not read a shared participant's history once per row.
//!
//! Counts allocations made on the calling thread only, so the database's
//! background WAL flusher does not disturb the count.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use aletheiadb::AletheiaDB;
use aletheiadb::api::transaction::WriteRequestOptions;
use aletheiadb::core::temporal::Timestamp;
use aletheiadb::core::{NodeId, PropertyMapBuilder};
use aletheiadb::query::executor::{EntityId, QueryRow};
use proptest::prelude::*;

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

/// `n` nodes; node `i` has an edge to each of the next `out_degree` nodes
/// (wrapping), and an edge per entry of `extra` (source, target) pair.
fn graph(n: usize, out_degree: usize, extra: &[(usize, usize)]) -> (AletheiaDB, Vec<NodeId>) {
    let db = AletheiaDB::new().expect("db");
    let ids: Vec<NodeId> = (0..n)
        .map(|i| {
            let props = PropertyMapBuilder::new().insert("i", i as i64).build();
            db.create_node("Person", props).expect("node")
        })
        .collect();
    for i in 0..n {
        for j in 1..=out_degree {
            db.create_edge(
                ids[i],
                ids[(i + j) % n],
                "KNOWS",
                PropertyMapBuilder::new().build(),
            )
            .expect("edge");
        }
    }
    for &(s, t) in extra {
        db.create_edge(
            ids[s % n],
            ids[t % n],
            "KNOWS",
            PropertyMapBuilder::new().build(),
        )
        .expect("extra edge");
    }
    (db, ids)
}

fn two_hops(db: &AletheiaDB, start: NodeId, provenance: bool) -> Vec<QueryRow> {
    let mut query = db.query().start(start).traverse("KNOWS").traverse("KNOWS");
    if provenance {
        query = query.with_provenance();
    }
    query
        .execute(db)
        .expect("execute")
        .collect::<Result<Vec<_>, _>>()
        .expect("rows")
}

#[test]
fn traversal_without_provenance_allocates_no_path_per_row() {
    let (db, ids) = graph(40, 4, &[]);
    // Warm up both shapes once so lazily built state is not counted.
    let _ = two_hops(&db, ids[0], true);
    let _ = two_hops(&db, ids[0], false);

    let (with_paths, allocs_with) = allocs_during(|| two_hops(&db, ids[1], true));
    let (without_paths, allocs_without) = allocs_during(|| two_hops(&db, ids[1], false));

    assert_eq!(
        with_paths.len(),
        16,
        "four second hops from each of four first hops"
    );
    assert_eq!(without_paths.len(), with_paths.len());
    // Every row with provenance carries a path; the inner traversal's rows
    // carry one too. Without provenance neither traversal builds any.
    assert!(with_paths.iter().all(|r| r.path.is_some()));
    assert!(without_paths.iter().all(|r| r.path.is_none()));
    let inner_rows = 4;
    let saved = allocs_with.saturating_sub(allocs_without);
    assert!(
        saved >= with_paths.len() + inner_rows,
        "without provenance a row must not allocate a path: \
         {allocs_with} allocations with provenance, {allocs_without} without"
    );
}

fn node_ids(rows: &[QueryRow]) -> Vec<Option<NodeId>> {
    rows.iter().map(|r| r.entity.node_id()).collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn traversal_rows_match_with_and_without_paths(
        n in 2usize..24,
        out_degree in 0usize..4,
        extra in proptest::collection::vec((0usize..24, 0usize..24), 0..16),
        start in 0usize..24,
    ) {
        let (db, ids) = graph(n, out_degree, &extra);
        // Compaction changes the order of a node's edges, and the background
        // worker can run it between the two reads. Settle the index first.
        db.compact_adjacency();
        let start = ids[start % n];
        let with_paths = two_hops(&db, start, true);
        let without_paths = two_hops(&db, start, false);

        prop_assert_eq!(node_ids(&with_paths), node_ids(&without_paths));
        for row in &without_paths {
            prop_assert!(row.path.is_none());
            prop_assert!(row.timestamp.is_none());
        }
        for row in &with_paths {
            let path = row.path.as_ref().expect("provenance row has a path");
            // [start, edge, node]: the outer hop starts at the inner row.
            prop_assert_eq!(path.len(), 3);
            let last = row.entity.node_id().map(EntityId::Node);
            prop_assert_eq!(path.last(), last.as_ref());
        }
    }
}

/// A `GROUP BY` allocates per group, not per row: a row that joins an
/// existing group builds its key in a reused buffer and shares the text of
/// the property (it was one `Vec` and one `String` per row).
#[cfg(feature = "cypher")]
#[test]
fn grouped_aggregation_allocates_no_key_per_row() {
    let people = |n: usize| {
        let db = AletheiaDB::new().expect("db");
        for i in 0..n {
            let props = PropertyMapBuilder::new()
                .insert("city", format!("city{}", i % 4))
                .insert("age", (i % 80) as i64)
                .build();
            db.create_node("Person", props).expect("node");
        }
        db
    };
    let count_by_city = |db: &AletheiaDB| {
        let rows = db
            .execute_cypher("MATCH (n:Person) RETURN n.city, count(*), avg(n.age)")
            .and_then(|r| r.collect_all())
            .expect("execute");
        assert_eq!(rows.len(), 4, "four cities");
    };
    let (small, large) = (people(100), people(1_100));
    // Warm up so lazily built state is not counted.
    count_by_city(&small);
    count_by_city(&large);

    let ((), allocs_small) = allocs_during(|| count_by_city(&small));
    let ((), allocs_large) = allocs_during(|| count_by_city(&large));
    let extra = allocs_large.saturating_sub(allocs_small);
    // The scan's id list grows by doubling, so a few are expected.
    assert!(
        extra < 100,
        "1,000 more rows in the same 4 groups must not allocate per row: \
         {allocs_small} allocations for 100 rows, {allocs_large} for 1,100"
    );
}

/// `ALIGN` reads a customer's history once per query, not once per order: 40
/// more orders of a customer with 60 versions must not allocate for each
/// version again (reading a history copies one label per version).
#[test]
fn temporal_join_reads_a_shared_participant_once() {
    const VERSIONS: i64 = 60;
    const FEW: usize = 5;
    const MANY: usize = 45;
    let day = |d: i64| {
        let start = 1_672_531_200_000_000; // 2023-01-01T00:00:00Z
        WriteRequestOptions::new().with_valid_from(Timestamp::from(start + d * 86_400_000_000))
    };
    let shop = |orders: usize| {
        let db = AletheiaDB::new().expect("db");
        let tier = |v: i64| PropertyMapBuilder::new().insert("tier", v).build();
        let customer = db
            .create_node_with_options("Customer", tier(0), day(0))
            .expect("customer");
        for v in 1..VERSIONS {
            db.update_node_with_options(customer, tier(v), day(v))
                .expect("tier change");
        }
        for i in 0..orders {
            let props = PropertyMapBuilder::new().insert("total", i as i64).build();
            let order = db
                .create_node_with_options("Purchase", props, day(70 + i as i64))
                .expect("order");
            let none = PropertyMapBuilder::new().build();
            db.create_edge_with_options(order, customer, "PLACED_BY", none, day(0))
                .expect("edge");
        }
        db
    };
    let align = |db: &AletheiaDB, orders: usize| {
        let rows = db
            .execute_aql(
                "MATCH (o:Purchase)-[:PLACED_BY]->(c:Customer) ALIGN EVENTS DRIVER o \
                 OVER VALID_TIME FROM '2023-01-01T00:00:00Z' TO '2024-01-01T00:00:00Z' \
                 RETURN o.total, c.tier",
            )
            .and_then(|r| r.collect_all())
            .expect("execute");
        assert_eq!(rows.len(), orders, "one event per order");
    };
    let (few, many) = (shop(FEW), shop(MANY));
    // Warm up so lazily built state is not counted.
    align(&few, FEW);
    align(&many, MANY);

    let ((), allocs_few) = allocs_during(|| align(&few, FEW));
    let ((), allocs_many) = allocs_during(|| align(&many, MANY));
    let per_order = allocs_many.saturating_sub(allocs_few) / (MANY - FEW);
    assert!(
        per_order < VERSIONS as usize,
        "an order must not read all {VERSIONS} customer versions again: {per_order} allocations \
         per order ({allocs_few} for {FEW} orders, {allocs_many} for {MANY})"
    );
}
