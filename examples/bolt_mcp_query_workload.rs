//! Deterministic workload for the MCP `query` tool, for instruction-count and
//! allocation-count profiling.
//!
//! `query` is the tool an agent uses when no fixed tool fits: it sends a
//! Cypher or AQL statement and reads the rows. `bolt_cypher_workload.rs` and
//! `bolt_aql_workload.rs` stop at the engine, so they do not see the cost of
//! the response.
//!
//! The graph is a task tracker: people, tasks with a title, a status, a
//! priority and a short summary, `ASSIGNED_TO` edges from each task to a
//! person, and `BLOCKS` edges between tasks. One session of an agent asks:
//!
//! 1. which tasks have this status (AQL, whole nodes),
//! 2. the same in Cypher, most urgent first (whole nodes),
//! 3. what one person works on (Cypher, two hops from a selective anchor),
//! 4. a table of titles and assignees (Cypher, projected columns),
//! 5. which tasks block which (Cypher, both nodes and the edge of each row),
//! 6. how many tasks have each status (Cypher, aggregate).
//!
//! The calls go through `AletheiaMcpServer::dispatch_tool_json` with the
//! default limits, except that there is no timeout.
//!
//! ```text
//! cargo build --profile bench --example bolt_mcp_query_workload --features mcp-server,cypher
//! B=target/release/examples/bolt_mcp_query_workload
//! # Read phase only. The calls run inline on the main thread.
//! valgrind --tool=callgrind --toggle-collect='*query_phase*' \
//!     --callgrind-out-file=/tmp/cg.out $B
//! # Allocations: subtract a run with BOLT_SESSIONS=0.
//! valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out $B
//! ```
//!
//! Env vars: `BOLT_TASKS` (default 500), `BOLT_SESSIONS` (default 10),
//! `BOLT_LIMIT` (default 50, the `LIMIT` of the statements that return a
//! list), `BOLT_EMBED_DIM` (default 0: no embedding; `query` prints
//! embeddings in full), `BOLT_ONLY` (one statement by its number, 1 to 6).
//!
//! `BOLT_DIGEST=1` also prints a digest of every response. Compare it between
//! two builds to prove that responses did not change. Leave it off when you
//! count allocations.
//!
//! Recorded on trunk `2690852`, and after the change that prints the rows from
//! the query result (`src/mcp/server/query_rows.rs`). The digests are the same
//! for both.
//!
//! | Counter | Before | After |
//! |---------|-------:|------:|
//! | callgrind `Ir`, read phase | 167,122,332 | 73,974,684 |
//! | DHAT blocks, read phase | 188,685 | 45,454 |

use aletheiadb::AletheiaDB;
use aletheiadb::mcp::{AletheiaMcpServer, QueryLimitsConfig};
use aletheiadb::prelude::*;
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

const STATUSES: [&str; 5] = ["open", "assigned", "in_progress", "in_review", "done"];
const TASKS_PER_PERSON: usize = 10;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn task_props(task: usize, embed_dim: usize) -> PropertyMap {
    let builder = PropertyMapBuilder::new()
        .insert(
            "title",
            format!("Task {task}: migrate service {}", task % 37),
        )
        .insert("status", STATUSES[task % STATUSES.len()])
        .insert("priority", (task * 7 % 4) as i64)
        .insert("estimate_days", (task % 9) as f64 * 0.5)
        .insert(
            "summary",
            format!(
                "Checked the rollout of service {} and noted {} open questions for review.",
                task % 37,
                task % 6
            ),
        );
    if embed_dim == 0 {
        return builder.build();
    }
    let embedding: Vec<f32> = (0..embed_dim)
        .map(|d| ((task + d) % 17) as f32 / 17.0)
        .collect();
    builder.insert_vector("embedding", &embedding).build()
}

fn build_tracker(db: &AletheiaDB, tasks: usize, embed_dim: usize) {
    let people: Vec<NodeId> = (0..tasks.div_ceil(TASKS_PER_PERSON))
        .map(|person| {
            let props = PropertyMapBuilder::new()
                .insert("name", format!("Person {person}"))
                .insert("email", format!("person{person}@example.com"))
                .insert("team", format!("team-{}", person % 7))
                .build();
            db.create_node("Person", props).expect("create person")
        })
        .collect();
    let ids: Vec<NodeId> = (0..tasks)
        .map(|task| {
            db.create_node("Task", task_props(task, embed_dim))
                .expect("create task")
        })
        .collect();
    for (task, &id) in ids.iter().enumerate() {
        let since = |day: usize| {
            PropertyMapBuilder::new()
                .insert("since_day", day as i64)
                .build()
        };
        db.create_edge(id, people[task % people.len()], "ASSIGNED_TO", since(task))
            .expect("assign task");
        db.create_edge(id, ids[(task * 13 + 1) % tasks], "BLOCKS", since(task / 2))
            .expect("block task");
    }
}

/// The calls of one session. Each session asks about another status, person
/// and priority. Every list has a total order, so a digest is stable.
fn session_requests(session: usize, people: usize, limit: usize) -> Vec<Value> {
    let status = STATUSES[session % STATUSES.len()];
    let person = session * 7 % people;
    let priority = session % 4;
    // A statement that returns several variables runs only without a namespace
    // scope.
    let cypher = |query: String| json!({"language": "cypher", "query": query, "namespace": "all"});
    vec![
        json!({
            "language": "aql",
            "query": format!(
                "MATCH (t:Task) WHERE t.status = '{status}' RETURN t ORDER BY t.title LIMIT {limit}"
            ),
        }),
        cypher(format!(
            "MATCH (t:Task) WHERE t.status = '{status}' \
             RETURN t ORDER BY t.priority DESC, t.title LIMIT {limit}"
        )),
        cypher(format!(
            "MATCH (p:Person {{email: 'person{person}@example.com'}})<-[:ASSIGNED_TO]-(t:Task) \
             RETURN p, t ORDER BY t.title"
        )),
        cypher(format!(
            "MATCH (t:Task)-[:ASSIGNED_TO]->(p:Person) WHERE t.priority = {priority} \
             RETURN t.title, t.status, p.name ORDER BY t.title LIMIT {limit}"
        )),
        cypher(format!(
            "MATCH (a:Task)-[r:BLOCKS]->(b:Task) WHERE a.status = '{status}' \
             RETURN a, r, b ORDER BY a.title LIMIT {limit}"
        )),
        cypher(
            "MATCH (t:Task) RETURN t.status AS status, count(*) AS tasks ORDER BY status"
                .to_string(),
        ),
    ]
}

#[inline(never)]
fn query_phase(server: &AletheiaMcpServer, requests: Vec<Value>) -> Vec<String> {
    requests
        .into_iter()
        .map(|args| server.dispatch_tool_json("query", args))
        .collect()
}

fn main() {
    let tasks = env_usize("BOLT_TASKS", 500);
    let sessions = env_usize("BOLT_SESSIONS", 10);
    let limit = env_usize("BOLT_LIMIT", 50);
    let embed_dim = env_usize("BOLT_EMBED_DIM", 0);
    let only = env_usize("BOLT_ONLY", 0);

    let db = Arc::new(AletheiaDB::new().expect("create ephemeral db"));
    build_tracker(&db, tasks, embed_dim);
    // No timeout, so each call runs on this thread and callgrind's
    // `--toggle-collect` sees it. The other limits, such as the response-byte
    // cap, keep their defaults.
    let limits = QueryLimitsConfig {
        default_timeout_ms: 0,
        max_timeout_ms: 0,
        ..QueryLimitsConfig::default()
    };
    let server = AletheiaMcpServer::new(db).with_query_limits(limits);

    let people = tasks.div_ceil(TASKS_PER_PERSON);
    let requests: Vec<Value> = (0..sessions)
        .flat_map(|session| {
            let calls = session_requests(session, people, limit);
            calls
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
            rows += body["rows"].as_array().expect("rows").len();
            response.hash(&mut hasher);
        }
        println!("rows={rows} digest={:016x}", hasher.finish());
    }
}
