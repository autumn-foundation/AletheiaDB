//! Deterministic workload for the MCP `list_nodes` tool, for instruction-count
//! and allocation-count profiling.
//!
//! `list_nodes` is how an agent browses a knowledge base by type. A call
//! without a `namespace` reads the `default` namespace, so almost every call
//! takes the scoped path. `bolt_namespace_workload.rs` lists the one label it
//! has, so it does not see what a rare label costs.
//!
//! The graph is the memory of an assistant. Most of the nodes in `default` are
//! messages, then facts, people, projects and a few policies. Five agents each
//! keep notes in their own namespace. One session of an agent asks for:
//!
//! 1. the policies (1% of `default`),
//! 2. the projects (4%),
//! 3. the people, first page (10%),
//! 4. the people, second page,
//! 5. the facts about one topic (label and property),
//! 6. the facts, first page (25%),
//! 7. the messages, first page (60%),
//! 8. its own notes (explicit namespace).
//!
//! ```text
//! cargo build --profile bench --example bolt_mcp_list_nodes_workload --features mcp-server
//! B=target/release/examples/bolt_mcp_list_nodes_workload
//! # Read phase only. The calls run inline on the main thread.
//! valgrind --tool=callgrind --toggle-collect='*query_phase*' \
//!     --callgrind-out-file=/tmp/cg.out $B
//! # Allocations: subtract a run with BOLT_SESSIONS=0.
//! valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out $B
//! ```
//!
//! Env vars: `BOLT_NODES` (default 10000, the nodes in `default`),
//! `BOLT_SESSIONS` (default 10), `BOLT_LIMIT` (default 20, the page size),
//! `BOLT_ONLY` (one call by its number, 1 to 8).
//!
//! `BOLT_DIGEST=1` also prints a digest of every response without its times.
//! Compare it between two builds to prove that responses did not change. Leave
//! it off when you count allocations.
//!
//! Recorded on trunk `423847c`, and after the change that reads the label index
//! when it is cheaper than the namespace (`CurrentIndexes::label_candidates_in`).
//! The digest is `194539895b17f455` for both.
//!
//! | Counter | Before | After |
//! |---------|-------:|------:|
//! | callgrind `Ir`, read phase | 159,668,551 | 82,690,365 |
//! | the same, call 1 only | 22,170,036 | 4,194,870 |
//! | DHAT bytes, read phase | 26,887,730 | 10,865,954 |

use aletheiadb::AletheiaDB;
use aletheiadb::mcp::AletheiaMcpServer;
use aletheiadb::prelude::*;
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

const AGENTS: usize = 5;
const TOPICS: usize = 50;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// The label of node `i`: of each 100 nodes, 60 are messages, 25 facts,
/// 10 people, 4 projects and 1 a policy, spread over the id range.
fn label_of(i: usize) -> &'static str {
    match i * 37 % 100 {
        0..60 => "Message",
        60..85 => "Fact",
        85..95 => "Person",
        95..99 => "Project",
        _ => "Policy",
    }
}

fn props(i: usize) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert("title", format!("Item {i}"))
        .insert("topic", format!("topic-{}", i / 100 % TOPICS))
        .insert("importance", (i % 5) as i64)
        .insert(
            "text",
            format!(
                "Service {} moved to region {} after the review of week {}.",
                i % 37,
                i % 6,
                i % 52
            ),
        )
        .build()
}

fn build_memory(db: &AletheiaDB, nodes: usize) {
    // One transaction must fit in the WAL ring, so write in batches.
    for start in (0..nodes).step_by(200) {
        db.write(|tx| {
            for i in start..(start + 200).min(nodes) {
                tx.create_node(label_of(i), props(i))?;
            }
            Ok::<_, Error>(())
        })
        .expect("create nodes");
    }
    for agent in 0..AGENTS {
        for i in 0..nodes / 100 {
            db.create_node_in_namespace("Note", props(i), format!("agent-{agent}"))
                .expect("create note");
        }
    }
}

/// The calls of one session. Each session asks about another topic and agent.
fn session_requests(session: usize, limit: usize) -> Vec<Value> {
    let page =
        |label: &str, offset: usize| json!({"label": label, "limit": limit, "offset": offset});
    vec![
        page("Policy", 0),
        page("Project", 0),
        page("Person", 0),
        page("Person", limit),
        json!({
            "label": "Fact",
            "property_key": "topic",
            "property_value": format!("topic-{}", session % TOPICS),
            "limit": limit,
        }),
        page("Fact", 0),
        page("Message", 0),
        json!({
            "label": "Note",
            "limit": limit,
            "namespace": format!("agent-{}", session % AGENTS),
        }),
    ]
}

/// Whether a line of a pretty-printed response holds a wall-clock time.
fn is_time_line(line: &str) -> bool {
    ["\"valid_from\"", "\"transaction_from\""]
        .iter()
        .any(|key| line.trim_start().starts_with(key))
}

#[inline(never)]
fn query_phase(server: &AletheiaMcpServer, requests: Vec<Value>) -> Vec<String> {
    requests
        .into_iter()
        .map(|args| server.dispatch_tool_json("list_nodes", args))
        .collect()
}

fn main() {
    let nodes = env_usize("BOLT_NODES", 10_000);
    let sessions = env_usize("BOLT_SESSIONS", 10);
    let limit = env_usize("BOLT_LIMIT", 20);
    let only = env_usize("BOLT_ONLY", 0);

    let db = Arc::new(AletheiaDB::new().expect("create ephemeral db"));
    build_memory(&db, nodes);
    let server = AletheiaMcpServer::new(db);

    let requests: Vec<Value> = (0..sessions)
        .flat_map(|session| {
            session_requests(session, limit)
                .into_iter()
                .enumerate()
                .filter(move |(i, _)| only == 0 || i + 1 == only)
                .map(|(_, args)| args)
        })
        .collect();

    let calls = requests.len();
    let responses = query_phase(&server, requests);
    let bytes: usize = responses.iter().map(String::len).sum();
    println!("calls={calls} bytes={bytes}");

    if env_usize("BOLT_DIGEST", 0) == 1 {
        let mut hasher = DefaultHasher::new();
        let mut rows = 0;
        for response in &responses {
            let body: Value = serde_json::from_str(response).expect("response is JSON");
            assert!(body.get("error").is_none(), "{response}");
            rows += body["nodes"].as_array().expect("nodes").len();
            for line in response.lines().filter(|line| !is_time_line(line)) {
                line.hash(&mut hasher);
            }
        }
        println!("rows={rows} digest={:016x}", hasher.finish());
    }
}
