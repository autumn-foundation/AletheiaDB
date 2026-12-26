//! Cost of one cursor page by its depth in the scan (Issue #3360).
//!
//! A cursor page starts at the last id of the page before it, so a page deep in
//! a scan must cost about as much as an early one. The bench pages `NODES`
//! nodes, 100 at a time, and compares a page near the start with one in the
//! middle and the one before the last, for `list_nodes` and for the `query`
//! tool. The `skip` arm reads the same middle page of `query` with `SKIP`.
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

fn seed(db: &AletheiaDB) {
    for batch in 0..NODES / 1_000 {
        db.write(|tx| {
            for i in 0..1_000 {
                let props = PropertyMapBuilder::new()
                    .insert("name", format!("Person{}", batch * 1_000 + i))
                    .build();
                tx.create_node("Person", props)?;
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

criterion_group!(benches, cursor_paging);
criterion_main!(benches);
