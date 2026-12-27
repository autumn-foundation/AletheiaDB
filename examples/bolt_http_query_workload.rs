//! Deterministic workload for the HTTP `POST /query` endpoint, for
//! instruction-count and allocation-count profiling.
//!
//! `bolt_mcp_query_workload.rs` measures the MCP server. This one measures the
//! JSON API that a web application calls. A request goes through the full
//! router (middleware, authentication, limits, handler), without a socket.
//!
//! The graph is a task tracker: people, tasks with a title, a status, a
//! priority and a short summary, `ASSIGNED_TO` edges from each task to a
//! person, and `BLOCKS` edges between tasks. One session of the application
//! asks for:
//!
//! 1. the board of one status (`find_node`),
//! 2. one task (`get_node`),
//! 3. everything next to one person (`find_neighbors`),
//! 4. the tasks that the user pinned (`bulk_get_nodes`),
//! 5. the tasks of one status, by title (`execute_query`, AQL),
//! 6. the tasks of one person (`execute_query`, one hop),
//! 7. a dashboard of two lists (`bulk_execute_query`).
//!
//! ```text
//! cargo build --profile bench --example bolt_http_query_workload --features http-server
//! B=target/release/examples/bolt_http_query_workload
//! # The handlers run on the blocking pool, so a toggle on one function does not
//! # see all of the work. Subtract a run with BOLT_SESSIONS=0 (setup only).
//! valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out $B
//! BOLT_SESSIONS=0 valgrind --tool=callgrind --callgrind-out-file=/tmp/cg0.out $B
//! valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out $B
//! BOLT_SESSIONS=0 valgrind --tool=dhat --dhat-out-file=/tmp/dhat0.out $B
//! ```
//!
//! Env vars: `BOLT_TASKS` (default 500), `BOLT_SESSIONS` (default 40),
//! `BOLT_LIMIT` (default 50, the page size of a list), `BOLT_EMBED_DIM`
//! (default 0: no embedding), `BOLT_ONLY` (one request by its number, 1 to 7).
//!
//! `BOLT_DIGEST=1` also checks that every response is a success and prints a
//! digest of the bodies. Compare it between two builds to prove that responses
//! did not change. Leave it off when you count allocations.

use aletheiadb::AletheiaDB;
use aletheiadb::auth::AuthMode;
use aletheiadb::http::{AppState, ServerConfig, build_test_client};
use aletheiadb::prelude::*;
use autumn_web::test::TestClient;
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

/// Returns the ids of the people and of the tasks.
fn build_tracker(db: &AletheiaDB, tasks: usize, embed_dim: usize) -> (Vec<NodeId>, Vec<NodeId>) {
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
    (people, ids)
}

/// The requests of one session. Each session asks about another status, person
/// and task.
fn session_requests(
    session: usize,
    people: &[NodeId],
    tasks: &[NodeId],
    limit: usize,
) -> Vec<Value> {
    let status = STATUSES[session % STATUSES.len()];
    let person = session * 7 % people.len();
    let task = |offset: usize| tasks[(session * 31 + offset * 17) % tasks.len()].as_u64();
    let by_status = format!(
        "MATCH (t:Task) WHERE t.status = '{status}' RETURN t ORDER BY t.title LIMIT {limit}"
    );
    let of_person = format!(
        "MATCH (p:Person {{email: 'person{person}@example.com'}})<-[:ASSIGNED_TO]-(t:Task) \
         RETURN t ORDER BY t.title"
    );
    vec![
        json!({
            "operation": "find_node",
            "label": "Task",
            "properties": {"status": status},
            "limit": limit,
        }),
        json!({"operation": "get_node", "node_id": task(0)}),
        json!({"operation": "find_neighbors", "node_id": people[person].as_u64()}),
        json!({
            "operation": "bulk_get_nodes",
            "node_ids": (0..20).map(task).collect::<Vec<_>>(),
        }),
        json!({"operation": "execute_query", "query": by_status}),
        json!({"operation": "execute_query", "query": of_person}),
        json!({
            "operation": "bulk_execute_query",
            "queries": [{"query": of_person}, {"query": by_status}],
        }),
    ]
}

async fn query_phase(client: &TestClient, requests: &[Value]) -> Vec<Vec<u8>> {
    let mut bodies = Vec::with_capacity(requests.len());
    for request in requests {
        bodies.push(client.post("/query").json(request).send().await.body);
    }
    bodies
}

fn main() {
    let tasks = env_usize("BOLT_TASKS", 500);
    let sessions = env_usize("BOLT_SESSIONS", 40);
    let limit = env_usize("BOLT_LIMIT", 50);
    let embed_dim = env_usize("BOLT_EMBED_DIM", 0);
    let only = env_usize("BOLT_ONLY", 0);

    let db = Arc::new(AletheiaDB::new().expect("create ephemeral db"));
    let (people, task_ids) = build_tracker(&db, tasks, embed_dim);
    let config = ServerConfig::builder()
        .auth_mode(AuthMode::Anonymous)
        .build();
    let client = build_test_client(AppState::new(db), &config).expect("build router");

    let requests: Vec<Value> = (0..sessions)
        .flat_map(|session| {
            let calls = session_requests(session, &people, &task_ids, limit);
            calls
                .into_iter()
                .enumerate()
                .filter(move |(i, _)| only == 0 || i + 1 == only)
                .map(|(_, request)| request)
        })
        .collect();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    let bodies = runtime.block_on(query_phase(&client, &requests));
    let bytes: usize = bodies.iter().map(Vec::len).sum();
    println!("requests={} bytes={bytes}", requests.len());

    if env_usize("BOLT_DIGEST", 0) == 1 {
        let mut hasher = DefaultHasher::new();
        for body in &bodies {
            let parsed: Value = serde_json::from_slice(body).expect("response is JSON");
            assert_eq!(parsed["success"], true, "{parsed}");
            body.hash(&mut hasher);
        }
        println!("digest={:016x}", hasher.finish());
    }
}
