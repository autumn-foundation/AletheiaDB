//! Deterministic workload for the calls that open an MCP session, for
//! instruction-count and allocation-count profiling.
//!
//! An agent that connects to a graph it does not know orients itself first.
//! What is in here? (`get_schema`.) How far back does it go?
//! (`temporal_extent` with `by_label`, `database_stats`.) What did it look like
//! before the last round of work? (`get_schema` with `as_of_transaction_time`.)
//! What changed since then? (one page of `list_changes`.) None of the answers
//! grows with the graph, and every session asks again. The other
//! `bolt_mcp_*` harnesses start after this point.
//!
//! The graph is a project tracker: tasks, people, services, documents, and
//! decisions, each label with its own properties, some of them optional, and
//! three edge types. One node in five was updated twice. The calls go through
//! `AletheiaMcpServer::dispatch_tool_json`.
//!
//! ```text
//! cargo build --profile bench --example bolt_mcp_orient_workload --features mcp-server
//! B=target/release/examples/bolt_mcp_orient_workload
//! # Read phase only. The calls run inline on the main thread.
//! valgrind --tool=callgrind --toggle-collect='*query_phase*' \
//!     --callgrind-out-file=/tmp/cg.out $B
//! # Allocations: subtract a run with BOLT_SESSIONS=0.
//! valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out $B
//! ```
//!
//! Env vars: `BOLT_NODES` (default 4000), `BOLT_SESSIONS` (default 5),
//! `BOLT_ONLY` (default: all; one tool name keeps only the calls of that tool,
//! and `get_schema_as_of` names the past one).
//!
//! `BOLT_DIGEST=1` also prints a digest of every response without its digits
//! of time. Compare it between two builds to prove that responses did not
//! change. Leave it off when you count allocations.
//!
//! Recorded on trunk `6135eb0` (with its build repaired), and after the change
//! that reads each entity of a schema in place. The digests are the same.
//!
//! | Counter, read phase | Before | After |
//! |---------------------|-------:|------:|
//! | callgrind `Ir`, 4,000 nodes | 93,684,155 | 68,535,715 |
//! | callgrind `Ir`, 16,000 nodes | 476,632,756 | 234,846,022 |
//! | DHAT bytes allocated, 4,000 nodes | 7,939,835 | 3,052,991 |

use aletheiadb::AletheiaDB;
use aletheiadb::core::temporal::time;
use aletheiadb::mcp::{AletheiaMcpServer, QueryLimitsConfig};
use aletheiadb::prelude::*;
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

/// Writes per transaction.
const BATCH: usize = 200;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// Half the nodes are tasks; the rest are split over four other labels.
fn node(i: usize, version: usize) -> (&'static str, PropertyMap) {
    let builder = PropertyMapBuilder::new();
    match i % 10 {
        0..=4 => {
            let task = builder
                .insert("title", format!("Task {i}"))
                .insert("status", ["open", "in_progress", "done"][(i + version) % 3])
                .insert("priority", ((i + version) % 4) as i64)
                .insert("estimate_hours", (i % 40) as f64 / 2.0)
                .insert("blocked", i.is_multiple_of(7));
            // One task in three has a due date.
            let task = if i.is_multiple_of(3) {
                task.insert("due", format!("2026-{:02}-{:02}", i % 12 + 1, i % 28 + 1))
            } else {
                task
            };
            ("Task", task.build())
        }
        5 | 6 => (
            "Document",
            builder
                .insert("title", format!("Document {i}"))
                .insert("url", format!("https://docs.example/{i}"))
                .insert("revision", version as i64)
                .build(),
        ),
        7 => (
            "Person",
            builder
                .insert("name", format!("Person {i}"))
                .insert("email", format!("p{i}@example.com"))
                .insert("team", format!("team-{}", i % 9))
                .insert("level", (version + i % 5) as i64)
                .build(),
        ),
        8 => (
            "Service",
            builder
                .insert("name", format!("service-{i}"))
                .insert("tier", ((i + version) % 3) as i64)
                .insert("language", ["rust", "python", "go"][i % 3])
                .build(),
        ),
        _ => (
            "Decision",
            builder
                .insert("summary", format!("Decision {i}"))
                .insert("confidence", 0.5 + (version % 5) as f64 / 10.0)
                .insert("accepted", i.is_multiple_of(2))
                .build(),
        ),
    }
}

fn update_some(db: &AletheiaDB, ids: &[NodeId], version: usize, first: usize, step: usize) {
    let picked: Vec<usize> = (first..ids.len()).step_by(step).collect();
    for batch in picked.chunks(BATCH) {
        db.write(|tx| {
            for &i in batch {
                tx.update_node(ids[i], node(i, version).1)?;
            }
            Ok::<_, Error>(())
        })
        .expect("update nodes");
    }
}

/// Builds the graph. Returns a time before the last round of updates.
fn build_graph(db: &AletheiaDB, nodes: usize) -> Timestamp {
    let mut ids = Vec::with_capacity(nodes);
    for start in (0..nodes).step_by(BATCH) {
        db.write(|tx| {
            for i in start..(start + BATCH).min(nodes) {
                let (label, props) = node(i, 0);
                ids.push(tx.create_node(label, props)?);
            }
            Ok::<_, Error>(())
        })
        .expect("create nodes");
    }
    for start in (0..nodes).step_by(BATCH) {
        db.write(|tx| {
            for i in start..(start + BATCH).min(nodes) {
                let next = ids[(i * 7 + 1) % nodes];
                let since = PropertyMapBuilder::new()
                    .insert("since", 2000 + (i % 27) as i64)
                    .build();
                tx.create_edge(ids[i], next, "RELATES_TO", since)?;
                if i % 2 == 0 {
                    let other = ids[(i * 13 + 5) % nodes];
                    let role = PropertyMapBuilder::new()
                        .insert("role", "owner")
                        .insert("weight", (i % 10) as f64)
                        .build();
                    tx.create_edge(ids[i], other, "ASSIGNED_TO", role)?;
                }
                if i % 5 == 0 {
                    let other = ids[(i * 3 + 11) % nodes];
                    tx.create_edge(ids[i], other, "MENTIONS", PropertyMap::new())?;
                }
            }
            Ok::<_, Error>(())
        })
        .expect("create edges");
    }
    update_some(db, &ids, 1, 0, 5);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let before = time::now();
    std::thread::sleep(std::time::Duration::from_millis(5));
    update_some(db, &ids, 2, 0, 5);
    before
}

fn session(before: Timestamp) -> Vec<(&'static str, &'static str, Value)> {
    let before = before.wallclock().to_string();
    vec![
        ("get_schema", "get_schema", json!({})),
        (
            "temporal_extent",
            "temporal_extent",
            json!({"by_label": true}),
        ),
        ("database_stats", "database_stats", json!({})),
        (
            "get_schema_as_of",
            "get_schema",
            json!({"as_of_transaction_time": before}),
        ),
        (
            "list_changes",
            "list_changes",
            json!({"tx_from": before, "tx_to": "2100-01-01T00:00:00Z", "limit": 50}),
        ),
    ]
}

#[inline(never)]
fn query_phase(server: &AletheiaMcpServer, requests: Vec<(&'static str, Value)>) -> Vec<String> {
    requests
        .into_iter()
        .map(|(tool, args)| server.dispatch_tool_json(tool, args))
        .collect()
}

/// The response with times and the background state of the log left out.
fn stable(value: &mut Value) {
    const DROP: [&str; 10] = [
        "earliest",
        "latest",
        "start",
        "end",
        "next_cursor",
        "as_of",
        "wal",
        "transaction_time",
        "valid_time",
        "storage",
    ];
    match value {
        Value::Object(map) => {
            map.retain(|key, _| !DROP.contains(&key.as_str()) && !key.contains("time"));
            map.values_mut().for_each(stable);
        }
        Value::Array(items) => items.iter_mut().for_each(stable),
        _ => {}
    }
}

fn main() {
    let nodes = env_usize("BOLT_NODES", 4000);
    let sessions = env_usize("BOLT_SESSIONS", 5);
    let only = std::env::var("BOLT_ONLY").ok();

    let db = Arc::new(AletheiaDB::new().expect("create ephemeral db"));
    let before = build_graph(&db, nodes);
    // No timeout, so each call runs on this thread and callgrind's
    // `--toggle-collect` sees it.
    let server = AletheiaMcpServer::new(db).with_query_limits(QueryLimitsConfig::disabled());

    let requests: Vec<(&'static str, Value)> = (0..sessions)
        .flat_map(|_| session(before))
        .filter(|(name, ..)| only.as_deref().is_none_or(|only| only == *name))
        .map(|(_, tool, args)| (tool, args))
        .collect();
    let calls = requests.len();
    let responses = query_phase(&server, requests);
    let bytes: usize = responses.iter().map(String::len).sum();
    println!("calls={calls} bytes={bytes}");

    if env_usize("BOLT_DIGEST", 0) == 1 {
        let mut hasher = DefaultHasher::new();
        for response in &responses {
            let mut value: Value = serde_json::from_str(response).expect("response is JSON");
            assert!(value.get("error").is_none(), "{response}");
            stable(&mut value);
            value.to_string().hash(&mut hasher);
        }
        println!("digest={:016x}", hasher.finish());
    }
}
