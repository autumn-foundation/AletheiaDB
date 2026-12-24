//! Cost of the timeout race around a cheap MCP read (Issue #4104).
//!
//! Every timed read runs on a worker thread that the caller waits for. This
//! bench calls `get_node_at_time` in process, so it leaves out the stdio, HTTP
//! and JSON-RPC cost, and compares:
//!
//! - `timed`: the default limits (30 s timeout), so each call uses a worker.
//! - `inline`: no limits, so the call runs on the caller's thread.
//!
//! Each runs with one caller and with four concurrent callers. The four-caller
//! case is the one a thread per call makes slower than one caller.
//!
//! ```text
//! cargo bench --bench mcp_timed_reads --features mcp-server
//! ```

use std::sync::Arc;
use std::time::Instant;

use aletheiadb::api::transaction::WriteOps;
use aletheiadb::core::temporal::time;
use aletheiadb::mcp::{AletheiaMcpServer, QueryLimitsConfig};
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use serde_json::json;

const NODES: usize = 800;
const UPDATES_PER_NODE: i64 = 4;

/// `NODES` nodes with a short history, and a valid time after the last write.
fn seed(db: &AletheiaDB) -> (Vec<u64>, String) {
    let ids: Vec<_> = (0..NODES)
        .map(|i| {
            let props = PropertyMapBuilder::new()
                .insert("name", format!("Person{i}"))
                .insert("age", 0i64)
                .build();
            db.create_node("Person", props).expect("create node")
        })
        .collect();
    for &id in &ids {
        for age in 1..=UPDATES_PER_NODE {
            let props = PropertyMapBuilder::new().insert("age", age).build();
            db.write(|tx| tx.update_node(id, props))
                .expect("update node");
        }
    }
    let now = time::now().wallclock().to_string();
    (ids.iter().map(|id| id.as_u64()).collect(), now)
}

/// Run `iters` reads, split between `callers` threads.
fn run(server: &AletheiaMcpServer, ids: &[u64], at: &str, callers: usize, iters: u64) {
    std::thread::scope(|scope| {
        for caller in 0..callers {
            scope.spawn(move || {
                let mine = (caller as u64..iters).step_by(callers);
                for i in mine {
                    let id = ids[i as usize % ids.len()];
                    let args = json!({"node_id": id, "valid_time": at});
                    let out = server.dispatch_tool_json("get_node_at_time", args);
                    assert!(!out.contains("\"error\""), "read failed: {out}");
                }
            });
        }
    });
}

fn timed_reads(c: &mut Criterion) {
    let db = Arc::new(AletheiaDB::new().expect("open database"));
    let (ids, at) = seed(&db);
    let timed = AletheiaMcpServer::new(Arc::clone(&db));
    let inline = AletheiaMcpServer::new(db).with_query_limits(QueryLimitsConfig::disabled());

    let mut group = c.benchmark_group("mcp_timed_reads");
    group.throughput(Throughput::Elements(1));
    for (arm, server) in [("timed", &timed), ("inline", &inline)] {
        for callers in [1, 4] {
            group.bench_function(BenchmarkId::new(arm, callers), |b| {
                b.iter_custom(|iters| {
                    let start = Instant::now();
                    run(server, &ids, &at, callers, iters);
                    start.elapsed()
                });
            });
        }
    }
    group.finish();
}

criterion_group!(benches, timed_reads);
criterion_main!(benches);
