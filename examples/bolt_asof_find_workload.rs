//! Deterministic workload for the point-in-time find path
//! (`find_nodes_at_time` / `find_nodes_by_property_at` / `schema_as_of`),
//! the engine behind the MCP `find_nodes_at_time` and bi-temporal `get_schema`
//! tools.
//!
//! ```text
//! cargo build --profile bench --example bolt_asof_find_workload
//! valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
//!     --toggle-collect='*query_phase*' \
//!     target/release/examples/bolt_asof_find_workload
//! callgrind_annotate /tmp/cg.out
//!
//! valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
//!     target/release/examples/bolt_asof_find_workload
//! ```
//!
//! Env vars: `BOLT_NODES` (default 2000), `BOLT_UPDATES` (default 2, extra
//! versions per node), `BOLT_FIND_ITERS` (default 20).
//!
//! Recorded numbers (defaults). `Ir` counts `query_phase` only and is the
//! median of 8 runs (the runs of one binary spread over 2-4%, mostly from
//! `realloc` moving or not moving a growing result list); DHAT query blocks
//! are the whole run minus a `BOLT_FIND_ITERS=0` run.
//!
//! | Revision | Query phase Ir | DHAT total blocks | DHAT query blocks |
//! |----------|---------------:|------------------:|------------------:|
//! | baseline (trunk `0f73102`) | 114,689,072 | 245,390 | 123,036 |
//! | point lookups keep the visible version inline | 96,636,171 (-15.7%) | 125,414 (-48.9%) | 3,147 (-97.4%) |
//!
//! At the baseline, `HistoricalStorage::find_node_version_at_time` is 61.5% of
//! `Ir`. Each of its 120,000 calls puts one `VersionId` in a heap `Vec`.

use aletheiadb::core::property::PropertyValue;
use aletheiadb::core::temporal::time;
use aletheiadb::prelude::*;
use std::sync::Arc;

/// Updates per setup transaction.
const WRITES_PER_TX: usize = 500;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let nodes = env_usize("BOLT_NODES", 2_000);
    let updates = env_usize("BOLT_UPDATES", 2);
    let iters = env_usize("BOLT_FIND_ITERS", 20);

    let db = AletheiaDB::new().expect("create ephemeral db");
    let mut ids = Vec::with_capacity(nodes);
    for i in 0..nodes {
        let label = if i % 4 == 0 { "Company" } else { "Person" };
        let props = PropertyMapBuilder::new()
            .insert("name", format!("Entity{i}"))
            .insert("age", (i % 80) as i64)
            .insert("category", format!("cat_{}", i % 10))
            .build();
        ids.push(db.create_node(label, props).expect("create_node"));
    }
    let checkpoint = time::now();
    for round in 0..updates {
        // One transaction must fit one WAL stripe (1,024 entries, Issue #4106).
        for (chunk_index, chunk) in ids.chunks(WRITES_PER_TX).enumerate() {
            let first = chunk_index * WRITES_PER_TX;
            db.write(|tx| {
                for (offset, id) in chunk.iter().enumerate() {
                    let props = PropertyMapBuilder::new()
                        .insert("age", ((first + offset + round + 1) % 80) as i64)
                        .build();
                    tx.update_node(*id, props)?;
                }
                Ok::<_, Error>(())
            })
            .expect("update round");
        }
    }
    let now = time::now();

    let sink = query_phase(&db, checkpoint, now, iters);
    println!("sink={sink} nodes={nodes} updates={updates} iters={iters}");
}

/// The measured reads, out of line so `--toggle-collect='*query_phase*'`
/// counts them without the setup writes.
#[inline(never)]
fn query_phase(db: &AletheiaDB, checkpoint: Timestamp, now: Timestamp, iters: usize) -> usize {
    let mut sink = 0usize;
    for i in 0..iters {
        let at = if i % 2 == 0 { checkpoint } else { now };
        sink += db
            .find_nodes_at_time("Person", at, at)
            .expect("find")
            .nodes
            .len();
        let v = PropertyValue::String(Arc::from(format!("cat_{}", i % 10).as_str()));
        sink += db
            .find_nodes_by_property_at("Person", "category", &v, at, at)
            .expect("find prop")
            .nodes
            .len();
        let s = db.schema_as_of(at, at).expect("schema");
        sink += s.node_labels.len();
    }
    sink
}
