//! Cost of one cursor page by its depth in the scan (Issue #3360).
//!
//! A cursor page starts at the last id of the page before it, so a page deep in
//! a scan must cost about as much as an early one. The bench pages `NODES`
//! nodes, 100 at a time, and compares a page near the start with one in the
//! middle and the one before the last, for `list_nodes` and for the `query`
//! tool. The `skip` arm reads the same middle page of `query` with `SKIP`.
//!
//! The `mcp_parallel_cursors` group reads every row, `SCAN_PAGE` at a time, by
//! 1, 2 or 4 parallel cursors with one thread each. `HOP` is the read-heavy
//! query: one hop from each node.
//!
//! ```text
//! cargo bench --bench mcp_cursor_paging --features mcp-server
//! ```

use std::sync::Arc;

use aletheiadb::api::transaction::WriteOps;
use aletheiadb::mcp::AletheiaMcpServer;
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use serde_json::{Value, json};

const NODES: usize = 40_000;
const PAGE: usize = 100;
const PAGES: usize = NODES / PAGE;
const QUERY: &str = "MATCH (n:Person) RETURN n";
const HOP: &str = "MATCH (n:Person)-[:KNOWS]->(m) RETURN m";
const SCAN_PAGE: usize = 1_000;

fn seed(db: &AletheiaDB) {
    for batch in 0..NODES / 1_000 {
        db.write(|tx| {
            let mut previous = None;
            for i in 0..1_000 {
                let props = PropertyMapBuilder::new()
                    .insert("name", format!("Person{}", batch * 1_000 + i))
                    .build();
                let node = tx.create_node("Person", props)?;
                if let Some(previous) = previous.replace(node) {
                    tx.create_edge(previous, node, "KNOWS", Default::default())?;
                }
            }
            Ok::<_, aletheiadb::Error>(())
        })
        .expect("create nodes");
    }
}

fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let page: Value =
        serde_json::from_str(&server.dispatch_tool_json(tool, args)).expect("tool output is JSON");
    assert!(page.get("error").is_none(), "{tool}: {page}");
    page
}

/// The token of each page after the first.
fn tokens(server: &AletheiaMcpServer, tool: &str, first: Value) -> Vec<String> {
    let mut page = call(server, tool, first);
    let mut tokens = Vec::with_capacity(PAGES);
    while let Some(token) = page["cursor"].as_str() {
        tokens.push(token.to_owned());
        page = call(server, tool, json!({"cursor": token}));
    }
    assert_eq!(tokens.len(), PAGES - 1);
    tokens
}

fn cursor_paging(c: &mut Criterion) {
    let db = Arc::new(AletheiaDB::new().expect("open database"));
    seed(&db);
    // A long TTL: the tokens are made once and read by every sample.
    let server =
        AletheiaMcpServer::new(db).with_cursor_config(std::time::Duration::from_secs(3_600), 1_000);

    let mut group = c.benchmark_group("mcp_cursor_paging");
    group.sample_size(20);
    let scans = [
        ("list_nodes", json!({"label": "Person"})),
        ("query", json!({"language": "aql", "query": QUERY})),
    ];
    for (tool, mut first) in scans {
        first["use_cursor"] = json!(true);
        first["limit"] = json!(PAGE);
        let tokens = tokens(&server, tool, first);
        for (depth, index) in [
            ("early", 0),
            ("middle", tokens.len() / 2),
            ("late", tokens.len() - 2),
        ] {
            let token = &tokens[index];
            group.bench_function(BenchmarkId::new(tool, depth), |b| {
                b.iter(|| call(&server, tool, json!({"cursor": token})));
            });
        }
    }
    let skip = format!("{QUERY} SKIP {} LIMIT {PAGE}", NODES / 2);
    group.bench_function(BenchmarkId::new("skip", "middle"), |b| {
        b.iter(|| call(&server, "query", json!({"language": "aql", "query": skip})));
    });
    group.finish();
}

/// Read a whole scan by `parallel` cursors, one thread each. Returns the rows.
fn read_all(server: &AletheiaMcpServer, tool: &str, first: &Value, parallel: usize) -> u64 {
    let mut first = first.clone();
    first["parallel"] = json!(parallel);
    first["limit"] = json!(SCAN_PAGE);
    let opened = call(server, tool, first);
    let cursors = opened["cursors"].as_array().expect("cursors");
    assert_eq!(cursors.len(), parallel);
    std::thread::scope(|scope| {
        let readers: Vec<_> = cursors
            .iter()
            .map(|cursor| {
                scope.spawn(move || {
                    let mut rows = 0;
                    let mut cursor = cursor.clone();
                    while cursor.is_string() {
                        let page = call(server, tool, json!({"cursor": cursor}));
                        let count = page.get("count").or_else(|| page.get("row_count"));
                        rows += count.and_then(Value::as_u64).expect("row count");
                        cursor = page["cursor"].clone();
                    }
                    rows
                })
            })
            .collect();
        readers
            .into_iter()
            .map(|reader| reader.join().expect("reader"))
            .sum()
    })
}

fn parallel_cursors(c: &mut Criterion) {
    let db = Arc::new(AletheiaDB::new().expect("open database"));
    seed(&db);
    let server = AletheiaMcpServer::new(db);

    let mut group = c.benchmark_group("mcp_parallel_cursors");
    group.sample_size(10);
    let hops = NODES - NODES / 1_000;
    let scans = [
        (
            "list_nodes",
            "list_nodes",
            json!({"label": "Person"}),
            NODES,
        ),
        (
            "query",
            "query",
            json!({"language": "aql", "query": QUERY}),
            NODES,
        ),
        (
            "query_hop",
            "query",
            json!({"language": "aql", "query": HOP}),
            hops,
        ),
    ];
    for (name, tool, first, rows) in scans {
        for parallel in [1, 2, 4] {
            group.bench_function(BenchmarkId::new(name, parallel), |b| {
                b.iter(|| {
                    let read = read_all(&server, tool, &first, parallel);
                    assert_eq!(read, rows as u64, "{name} by {parallel}");
                });
            });
        }
    }
    group.finish();
}

criterion_group!(benches, cursor_paging, parallel_cursors);
criterion_main!(benches);
