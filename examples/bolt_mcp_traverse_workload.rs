//! Deterministic workload for the MCP `traverse` tool, for instruction-count
//! and allocation-count profiling.
//!
//! `traverse` is how an agent walks the graph: "who does this person know, and
//! who do they know?". The other `bolt_*` harnesses do not reach it.
//! `bolt_adjacency_iterator_workload.rs` drives the query builder, which has
//! its own traversal operator; the tool has a separate depth-first walk in
//! `src/mcp/server.rs` and renders each node as JSON.
//!
//! The graph is a `KNOWS` network in which a few nodes have most of the
//! incoming edges. Each node has a name, an age, a city, a short bio, and an
//! embedding (elided in responses, as by default). For each of
//! `BOLT_START_NODES` start nodes the session makes one call of each shape in
//! [`CALLS`], through `AletheiaMcpServer::dispatch_tool_json`.
//!
//! ```text
//! cargo build --profile bench --example bolt_mcp_traverse_workload --features mcp-server
//! B=target/release/examples/bolt_mcp_traverse_workload
//! # Read phase only. The calls run inline on the main thread.
//! valgrind --tool=callgrind --toggle-collect='*query_phase*' \
//!     --callgrind-out-file=/tmp/cg.out $B
//! # Allocations: subtract a run with BOLT_START_NODES=0.
//! valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out $B
//! ```
//!
//! Env vars: `BOLT_NODES` (default 2000), `BOLT_OUT_DEGREE` (default 8),
//! `BOLT_START_NODES` (default 50), `BOLT_CALL` (index into [`CALLS`]; default
//! is every shape).
//!
//! `BOLT_DIGEST=1` also prints a digest of every response with the times
//! removed (they are wall-clock). Compare it between two builds to prove that
//! responses did not change. It parses each response, so leave it off when you
//! count allocations.
//!
//! Recorded on trunk `2e07c31`, and after the change that prints rows from
//! their types (`src/mcp/page.rs`). The digest is the same for both.
//!
//! | Counter | Before | After |
//! |---------|-------:|------:|
//! | callgrind `Ir`, read phase | 772,683,819 | 460,822,456 |
//! | DHAT blocks, read phase | 859,473 | 364,237 |
//!
//! Under valgrind, background adjacency compaction can finish at a different
//! point of the session, which changes neighbor order and moves `Ir` by about
//! 0.5% between runs.

use aletheiadb::AletheiaDB;
use aletheiadb::mcp::{AletheiaMcpServer, QueryLimitsConfig};
use aletheiadb::prelude::*;
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// One call shape. `None` leaves the argument out.
struct Call {
    name: &'static str,
    direction: &'static str,
    depth: usize,
    limit: Option<usize>,
    offset: Option<usize>,
    /// Read as of the time just after the graph was built.
    as_of: bool,
}

const fn call(name: &'static str, direction: &'static str, depth: usize) -> Call {
    Call {
        name,
        direction,
        depth,
        limit: None,
        offset: None,
        as_of: false,
    }
}

/// The calls that a session makes from each start node.
const CALLS: &[Call] = &[
    call("one_hop", "outgoing", 1),
    call("one_hop_both", "both", 1),
    call("two_hop", "outgoing", 2),
    Call {
        limit: Some(25),
        offset: Some(25),
        ..call("two_hop_page_2", "outgoing", 2)
    },
    Call {
        as_of: true,
        ..call("two_hop_as_of", "outgoing", 2)
    },
    call("three_hop", "outgoing", 3),
    Call {
        limit: Some(10),
        ..call("three_hop_small_page", "outgoing", 3)
    },
];

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// A fixed linear congruential generator, so every run builds the same graph.
struct Lcg(u64);

impl Lcg {
    fn next_below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % bound
    }
}

fn person(i: usize) -> PropertyMap {
    let embedding: Vec<f32> = (0..32).map(|d| ((i + d) % 17) as f32 / 17.0).collect();
    PropertyMapBuilder::new()
        .insert("name", format!("Person {i}"))
        .insert("age", (18 + i % 60) as i64)
        .insert("city", format!("City {}", i % 40))
        .insert(
            "bio",
            format!(
                "Works on project {} and writes about topic {}.",
                i % 90,
                i % 13
            ),
        )
        .insert_vector("embedding", &embedding)
        .build()
}

fn build_graph(db: &AletheiaDB, nodes: usize, out_degree: usize) -> Vec<NodeId> {
    let mut rng = Lcg(42);
    let mut ids: Vec<NodeId> = Vec::with_capacity(nodes);
    // One transaction must fit in the WAL ring, so write in batches.
    while ids.len() < nodes {
        let batch = ids.len()..(ids.len() + 200).min(nodes);
        db.write(|tx| {
            for i in batch.clone() {
                ids.push(tx.create_node("Person", person(i))?);
            }
            Ok::<_, Error>(())
        })
        .expect("create nodes");
    }

    for sources in ids.chunks(50) {
        db.write(|tx| {
            for &source in sources {
                for _ in 0..out_degree {
                    // The product of two draws favors low indexes: the hubs.
                    let target = rng.next_below(nodes) * rng.next_below(nodes) / nodes;
                    let props = PropertyMapBuilder::new()
                        .insert("since", 1990 + rng.next_below(35) as i64)
                        .build();
                    tx.create_edge(source, ids[target], "KNOWS", props)?;
                }
            }
            Ok::<_, Error>(())
        })
        .expect("create edges");
    }
    ids
}

/// Whether a line of a pretty-printed response holds a wall-clock time.
fn is_time_line(line: &str) -> bool {
    [
        "\"as_of_valid_time\"",
        "\"as_of_transaction_time\"",
        "\"valid_from\"",
        "\"transaction_from\"",
    ]
    .iter()
    .any(|key| line.trim_start().starts_with(key))
}

#[inline(never)]
fn query_phase(server: &AletheiaMcpServer, requests: Vec<Value>) -> Vec<String> {
    requests
        .into_iter()
        .map(|args| server.dispatch_tool_json("traverse", args))
        .collect()
}

fn main() {
    let nodes = env_usize("BOLT_NODES", 2000);
    let out_degree = env_usize("BOLT_OUT_DEGREE", 8);
    let start_nodes = env_usize("BOLT_START_NODES", 50);
    let only = env_usize("BOLT_CALL", usize::MAX);

    let db = Arc::new(AletheiaDB::new().expect("create ephemeral db"));
    let ids = build_graph(&db, nodes, out_degree);
    let built_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_micros()
        .to_string();
    // No timeout, so each call runs on this thread and callgrind's
    // `--toggle-collect` sees it.
    let server = AletheiaMcpServer::new(db).with_query_limits(QueryLimitsConfig::disabled());

    let mut requests = Vec::new();
    for i in 0..start_nodes {
        let start = ids[(i * 37) % ids.len()].as_u64();
        for (index, call) in CALLS.iter().enumerate() {
            if only != usize::MAX && only != index {
                continue;
            }
            let mut args = json!({
                "start_node_id": start,
                "edge_label": "KNOWS",
                "direction": call.direction,
                "depth": call.depth,
            });
            if let Some(limit) = call.limit {
                args["limit"] = json!(limit);
            }
            if let Some(offset) = call.offset {
                args["offset"] = json!(offset);
            }
            if call.as_of {
                args["as_of_valid_time"] = json!(built_at);
            }
            requests.push(args);
        }
    }

    let calls = requests.len();
    let responses = query_phase(&server, requests);

    let bytes: usize = responses.iter().map(String::len).sum();
    let shape = CALLS.get(only).map_or("all", |call| call.name);
    println!("calls={calls} shape={shape} bytes={bytes}");

    if env_usize("BOLT_DIGEST", 0) == 1 {
        let mut hasher = DefaultHasher::new();
        let mut rows = 0;
        for response in &responses {
            // Hash the text, not a re-rendered value, so that a change in key
            // order or number format shows. Only the lines with times go.
            for line in response.lines().filter(|line| !is_time_line(line)) {
                line.hash(&mut hasher);
            }
            let value: Value = serde_json::from_str(response).expect("response is JSON");
            rows += value["results"].as_array().expect("results").len();
        }
        println!("rows={rows} digest={:016x}", hasher.finish());
    }
}
