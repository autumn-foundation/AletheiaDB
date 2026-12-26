//! Allocation guard for the typed `apply_batch` entry point (Issue #3231, Bolt).
//!
//! `AletheiaMcpServer::apply_batch` is the typed method the autumn-web server
//! forwards an `ApplyBatchRequest` to. It must not cost more than the raw MCP
//! dispatch of the same operations: the request already holds the raw
//! operation values, so the typed entry has nothing to copy. Before this
//! guard, it serialized the whole request into a fresh `serde_json::Value`
//! tree (one allocation per string and per object in every operation) only to
//! deserialize it back.
//!
//! Counts allocations made on the calling thread only, so the database's
//! background WAL flusher does not disturb the count.

#![cfg(feature = "mcp-server")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

use aletheiadb::mcp::{AletheiaMcpServer, ApplyBatchRequest, QueryLimitsConfig};
use aletheiadb::{AletheiaDB, PropertyMap, PropertyMapBuilder, WriteOps};
use serde_json::json;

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

/// A star-shaped subgraph like `examples/bolt_batch_workload.rs` builds:
/// nodes with a handful of properties, then edges linking them by alias.
fn operations(nodes: usize) -> Vec<serde_json::Value> {
    let mut ops = Vec::new();
    for i in 0..nodes {
        ops.push(json!({
            "op": "create_node",
            "label": "Person",
            "properties": {
                "name": format!("Person-{i}"),
                "category": format!("cat_{}", i % 10),
                "age": i,
            },
            "ref": format!("n{i}"),
        }));
    }
    for i in 0..nodes {
        ops.push(json!({
            "op": "create_edge",
            "source_id": format!("$n{i}"),
            "target_id": format!("$n{}", (i + 1) % nodes),
            "label": "KNOWS",
        }));
    }
    ops
}

fn fresh_server() -> AletheiaMcpServer {
    AletheiaMcpServer::new(Arc::new(AletheiaDB::new().expect("create ephemeral db")))
}

/// The raw MCP arguments for `operations`, built without `json!`: the macro
/// serializes an interpolated `Vec<Value>` into a fresh copy.
fn raw_args(operations: Vec<serde_json::Value>) -> serde_json::Value {
    let mut args = serde_json::Map::new();
    args.insert(
        "operations".to_owned(),
        serde_json::Value::Array(operations),
    );
    serde_json::Value::Object(args)
}

/// Run `call` once to warm lazily built per-server state, then count the
/// allocations of a second call on the same server. The operations are built
/// before counting starts, so only the entry point's own work is counted.
fn steady_allocs<A>(
    build: impl Fn() -> A,
    call: impl Fn(&AletheiaMcpServer, A) -> String,
) -> usize {
    let server = fresh_server();
    let warm = call(&server, build());
    assert!(warm.contains("\"success\": true"), "warm-up failed: {warm}");
    let input = build();
    let (out, allocs) = allocs_during(|| call(&server, input));
    assert!(out.contains("\"success\": true"), "batch failed: {out}");
    allocs
}

#[test]
fn typed_apply_batch_allocates_no_more_than_raw_dispatch() {
    const NODES: usize = 40;

    let typed = steady_allocs(
        || ApplyBatchRequest {
            operations: operations(NODES),
        },
        |server, req| server.apply_batch(req),
    );
    let raw = steady_allocs(
        || raw_args(operations(NODES)),
        |server, args| server.dispatch_tool_json("apply_batch", args),
    );

    // Before the fix the typed entry copied every operation (about 900
    // allocations for this batch) on top of the raw path's work.
    assert!(
        typed <= raw,
        "typed apply_batch made {typed} allocations, raw dispatch {raw}: \
         the typed entry must not copy the request"
    );
}

#[test]
fn typed_apply_batch_matches_raw_dispatch() {
    let typed = fresh_server().apply_batch(ApplyBatchRequest {
        operations: operations(5),
    });
    let raw = fresh_server().dispatch_tool_json("apply_batch", raw_args(operations(5)));
    assert_eq!(typed, raw);
}

/// A `traverse` page prints its rows from their types.
///
/// Each row used to be copied into a `serde_json::Value` tree first (57
/// allocations a row in `examples/bolt_mcp_traverse_workload.rs`). The two
/// calls below walk the same edges and differ only in the rows they print.
#[test]
fn traverse_prints_rows_without_a_value_tree() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let person = |i: i64| {
        PropertyMapBuilder::new()
            .insert("name", format!("Person {i}"))
            .insert("city", format!("City {i}"))
            .insert("age", i)
            .build()
    };
    let hub = db.create_node("Person", person(0)).expect("hub");
    for i in 1..=60 {
        let other = db.create_node("Person", person(i)).expect("node");
        db.create_edge(hub, other, "KNOWS", PropertyMap::new())
            .expect("edge");
    }
    // No timeout, so the call runs on this thread and its allocations count.
    let server = AletheiaMcpServer::new(db).with_query_limits(QueryLimitsConfig::disabled());
    let page = |limit: usize| {
        let args = json!({
            "start_node_id": hub.as_u64(), "edge_label": "KNOWS", "limit": limit,
        });
        let (text, allocs) = allocs_during(|| server.dispatch_tool_json("traverse", args));
        let body: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(body["count"], json!(limit), "{text}");
        allocs
    };
    page(50); // Warm up thread-locals and caches.
    let per_row = (page(50) - page(10)) / 40;
    assert!(per_row < 20, "{per_row} allocations per traverse row");
}

/// The history tools print their rows from their types too.
///
/// The rows used to be `serde_json::Value` trees that `json!` copied into a
/// second tree: 57 allocations a change and 45 a version here.
#[test]
fn history_tools_print_rows_without_a_value_tree() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let task = |version: usize| {
        PropertyMapBuilder::new()
            .insert("status", format!("status {version}"))
            .insert("assignee", format!("agent {version}"))
            .build()
    };
    let write = |versions: usize| {
        let id = db.create_node("Task", task(0)).expect("node");
        for version in 1..versions {
            db.write(|tx| tx.update_node(id, task(version)))
                .expect("update");
        }
        id.as_u64()
    };
    let (short, long) = (write(10), write(50));
    // No timeout, so the calls run on this thread and their allocations count.
    let server =
        AletheiaMcpServer::new(db.clone()).with_query_limits(QueryLimitsConfig::disabled());
    let per_row = |tool: &str, few: serde_json::Value, many: serde_json::Value, rows: &str| {
        let count = |args: serde_json::Value, expected: usize| {
            let (text, allocs) = allocs_during(|| server.dispatch_tool_json(tool, args));
            let body: serde_json::Value = serde_json::from_str(&text).expect("JSON");
            assert_eq!(
                body[rows].as_array().map(Vec::len),
                Some(expected),
                "{text}"
            );
            allocs
        };
        count(many.clone(), 50); // Warm up thread-locals and caches.
        (count(many, 50) - count(few, 10)) / 40
    };

    let feed =
        |limit: usize| json!({"tx_from": "0", "tx_to": "2100-01-01T00:00:00Z", "limit": limit});
    let per_change = per_row("list_changes", feed(10), feed(50), "changes");
    let history = |id: u64| json!({"node_id": id});
    let per_version = per_row(
        "get_node_history",
        history(short),
        history(long),
        "versions",
    );
    assert!(
        per_change < 16 && per_version < 25,
        "{per_change} allocations per change, {per_version} per version"
    );
}

/// The `query` tool prints its rows from the query result.
///
/// Each row used to go through three `serde_json::Value` trees. The two calls
/// match the same nodes and differ only in the rows they print.
#[test]
fn query_prints_rows_without_a_value_tree() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    for i in 0..60 {
        let props = PropertyMapBuilder::new()
            .insert("name", format!("Person {i}"))
            .insert("city", format!("City {i}"))
            .insert("age", i)
            .build();
        db.create_node("Person", props).expect("node");
    }
    // No timeout, so the call runs on this thread and its allocations count.
    let server = AletheiaMcpServer::new(db).with_query_limits(QueryLimitsConfig::disabled());
    let page = |limit: usize| {
        let args = json!({
            "language": "aql",
            "query": format!("MATCH (p:Person) RETURN p LIMIT {limit}"),
        });
        let (text, allocs) = allocs_during(|| server.dispatch_tool_json("query", args));
        let body: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(body["row_count"], json!(limit), "{text}");
        allocs
    };
    page(50); // Warm up thread-locals and caches.
    let per_row = (page(50) - page(10)) / 40;
    assert!(per_row < 8, "{per_row} allocations per query row");
}
