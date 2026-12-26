//! Deterministic workload for the MCP "what changed?" session, for
//! instruction-count and allocation-count profiling.
//!
//! An agent that comes back to a graph asks two questions. First, what changed
//! since I last looked? (`list_changes`, page by page.) Then, for the entities
//! it cares about, how did each one get here? (`get_node_history`, then
//! `diff_node_versions` on the last two versions, then `get_node_at_time` for
//! the state before the last write.) The other `bolt_*` harnesses drive the
//! engine below these tools: `bolt_changefeed_pull_workload.rs` and
//! `bolt_history_audit_workload.rs` stop at the Rust API, so they do not see
//! the cost of the response.
//!
//! The graph is a task tracker. Each task has a title, a status, an assignee,
//! a priority, and a short summary, and was written 3 to 12 times, each time
//! with provenance. The calls go through
//! `AletheiaMcpServer::dispatch_tool_json`.
//!
//! ```text
//! cargo build --profile bench --example bolt_mcp_history_workload --features mcp-server
//! B=target/release/examples/bolt_mcp_history_workload
//! # Read phase only. The calls run inline on the main thread.
//! valgrind --tool=callgrind --toggle-collect='*query_phase*' \
//!     --callgrind-out-file=/tmp/cg.out $B
//! # Allocations: subtract a run with BOLT_SESSIONS=0.
//! valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out $B
//! ```
//!
//! Env vars: `BOLT_NODES` (default 400), `BOLT_SESSIONS` (default 2; each one
//! reads the whole feed and looks into a tenth of the tasks), `BOLT_PAGE`
//! (default 100), `BOLT_EMBED_DIM` (default 0: no embedding; history prints
//! embeddings in full).
//!
//! `BOLT_DIGEST=1` also prints a digest of every response with the digits of
//! the times removed (they are wall-clock). Compare it between two builds to
//! prove that responses did not change. Leave it off when you count
//! allocations.
//!
//! Recorded on trunk `86ade96`, and after the change that prints these rows
//! from their types (`src/mcp/page.rs`). The digests are the same for both.
//!
//! | Counter | Before | After |
//! |---------|-------:|------:|
//! | callgrind `Ir`, read phase | 429,061,039 | 218,692,097 |
//! | DHAT blocks, read phase | 399,280 | 67,622 |

use aletheiadb::AletheiaDB;
use aletheiadb::api::transaction::WriteRequestOptions;
use aletheiadb::core::provenance::Provenance;
use aletheiadb::mcp::{AletheiaMcpServer, QueryLimitsConfig};
use aletheiadb::prelude::*;
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

const STATUSES: [&str; 5] = ["open", "assigned", "in_progress", "in_review", "done"];

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn versions_of(task: usize) -> usize {
    3 + task * 7 % 10
}

fn task_props(task: usize, version: usize, embed_dim: usize) -> PropertyMap {
    let builder = PropertyMapBuilder::new()
        .insert("title", format!("Task {task}: migrate service {}", task % 37))
        .insert("status", STATUSES[version % STATUSES.len()])
        .insert("assignee", format!("agent-{}", (task + version / 2) % 12))
        .insert("priority", ((task + version) % 4) as i64)
        .insert(
            "summary",
            format!(
                "Step {version}: checked the rollout of service {} and noted {} open questions for review.",
                task % 37,
                (task + version) % 6
            ),
        );
    if embed_dim == 0 {
        return builder.build();
    }
    let embedding: Vec<f32> = (0..embed_dim)
        .map(|d| ((task + version + d) % 17) as f32 / 17.0)
        .collect();
    builder.insert_vector("embedding", &embedding).build()
}

fn options(task: usize, version: usize) -> WriteRequestOptions {
    let provenance = Provenance::builder()
        .source(format!("agent-{}", (task + version) % 12))
        .confidence(0.5 + (version % 5) as f64 / 10.0)
        .correlation_id(format!("run-{version}"))
        .build()
        .expect("confidence is in range");
    WriteRequestOptions::new().with_provenance(provenance)
}

fn build_tasks(db: &AletheiaDB, nodes: usize, embed_dim: usize) -> Vec<NodeId> {
    let ids: Vec<NodeId> = (0..nodes)
        .map(|task| {
            db.create_node_with_options("Task", task_props(task, 0, embed_dim), options(task, 0))
                .expect("create task")
        })
        .collect();
    for version in 1..12 {
        for (task, &id) in ids.iter().enumerate() {
            if version < versions_of(task) {
                db.update_node_with_options(
                    id,
                    task_props(task, version, embed_dim),
                    options(task, version),
                )
                .expect("update task");
            }
        }
    }
    ids
}

fn parse(response: &str) -> Value {
    serde_json::from_str(response).expect("response is JSON")
}

/// The calls of one session after the feed, for the tasks it looks into.
fn drill_down_requests(db: &AletheiaDB, ids: &[NodeId]) -> Vec<(&'static str, Value)> {
    let mut requests = Vec::new();
    for &id in ids {
        let history = db.get_node_history(id).expect("history");
        let [.., previous, last] = history.versions.as_slice() else {
            panic!("every task has at least three versions");
        };
        let before_last = previous.temporal.valid_time().start().wallclock();
        requests.push(("get_node_history", json!({"node_id": id.as_u64()})));
        requests.push((
            "diff_node_versions",
            json!({
                "node_id": id.as_u64(),
                "from_version": previous.version_id.as_u64(),
                "to_version": last.version_id.as_u64(),
            }),
        ));
        requests.push((
            "get_node_at_time",
            json!({"node_id": id.as_u64(), "valid_time": before_last.to_string()}),
        ));
    }
    requests
}

/// The cursors that walk the whole feed, found before the measured phase so
/// that the harness's own parsing does not count.
fn feed_requests(server: &AletheiaMcpServer, page: usize) -> Vec<(&'static str, Value)> {
    let mut requests = Vec::new();
    let mut args = json!({
        "tx_from": "0",
        "tx_to": "2100-01-01T00:00:00Z",
        "limit": page,
    });
    loop {
        let response = parse(&server.dispatch_tool_json("list_changes", args.clone()));
        requests.push(("list_changes", args.clone()));
        match &response["next_cursor"] {
            Value::Null => return requests,
            cursor => args["cursor"] = cursor.clone(),
        }
    }
}

#[inline(never)]
fn query_phase(server: &AletheiaMcpServer, requests: Vec<(&'static str, Value)>) -> Vec<String> {
    requests
        .into_iter()
        .map(|(tool, args)| server.dispatch_tool_json(tool, args))
        .collect()
}

/// A response line with the digits of a wall-clock value replaced.
fn without_times(line: &str) -> String {
    const TIME_KEYS: [&str; 9] = [
        "\"start\"",
        "\"end\"",
        "\"next_cursor\"",
        "\"transaction_time\"",
        "\"valid_time\"",
        "\"transaction_from\"",
        "\"transaction_to\"",
        "\"valid_from\"",
        "\"valid_to\"",
    ];
    if TIME_KEYS
        .iter()
        .any(|key| line.trim_start().starts_with(key))
    {
        line.replace(|c: char| c.is_ascii_digit(), "0")
    } else {
        line.to_owned()
    }
}

fn main() {
    let nodes = env_usize("BOLT_NODES", 400);
    let sessions = env_usize("BOLT_SESSIONS", 2);
    let page = env_usize("BOLT_PAGE", 100);
    let embed_dim = env_usize("BOLT_EMBED_DIM", 0);

    let db = Arc::new(AletheiaDB::new().expect("create ephemeral db"));
    let ids = build_tasks(&db, nodes, embed_dim);
    // No timeout, so each call runs on this thread and callgrind's
    // `--toggle-collect` sees it.
    let server =
        AletheiaMcpServer::new(db.clone()).with_query_limits(QueryLimitsConfig::disabled());

    let feed = feed_requests(&server, page);
    let mut requests = Vec::new();
    for session in 0..sessions {
        requests.extend(feed.iter().cloned());
        let looked_into: Vec<NodeId> = ids.iter().copied().skip(session).step_by(10).collect();
        requests.extend(drill_down_requests(&db, &looked_into));
    }

    let calls = requests.len();
    let responses = query_phase(&server, requests);
    let bytes: usize = responses.iter().map(String::len).sum();
    println!("calls={calls} bytes={bytes}");

    if env_usize("BOLT_DIGEST", 0) == 1 {
        let mut hasher = DefaultHasher::new();
        for response in &responses {
            assert!(parse(response).get("error").is_none(), "{response}");
            for line in response.lines() {
                without_times(line).hash(&mut hasher);
            }
        }
        println!("digest={:016x}", hasher.finish());
    }
}
