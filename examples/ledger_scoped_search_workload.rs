//! Ledger harness: similarity search inside a small part of a shared store.
//!
//! "What do *I* remember about this?" An agent keeps private memories in its
//! own namespace, next to a large knowledge base that all agents share. All of
//! them are in one vector index. The questions go through the MCP
//! `find_similar` and `hybrid_query` tools and through the Rust API.
//!
//! The fixture:
//!
//! - `LEDGER_NODES` nodes in `default`: 60% `Message`, 25% `Fact`, 10%
//!   `Person`, 4% `Project`, 1% `Policy`;
//! - 20 agents with a private namespace each. The sizes have a long tail: the
//!   first agent has `LEDGER_NODES / 10` memories and the last ones a few;
//! - `LEDGER_PROBE` nodes in the namespace `probe`, for the step outside the
//!   mix;
//! - embeddings of `LEDGER_DIMS` dimensions around 12 topic centers. Every 9th
//!   node has none;
//! - after the load, updates that pick a node as `n * u^3`, so a few nodes
//!   have many versions: new embeddings, embeddings set to `null`, late first
//!   embeddings, and also deleted and retracted nodes.
//!
//! One session (`LEDGER_ONLY` runs one step), top 10 each:
//!
//! | # | Question |
//! |---|---|
//! | q0 | `find_similar` in the namespace of one agent |
//! | q1 | the same search through `find_similar_in_scoped` (Rust API), from a memory of the agent |
//! | q2 | `find_similar` in the agent's namespace and `default` |
//! | q3 | `find_similar` without a namespace (`default`) |
//! | q4 | `hybrid_query` with `filter_label: "Policy"` (rare) |
//! | q5 | `hybrid_query` with `filter_label: "Message"` (common) |
//!
//! q6 is not in the mix: `find_similar` in the namespace `probe`. Change
//! `LEDGER_PROBE` to see where a scope is too large to score each member.
//!
//! Modes (`LEDGER_MODE`):
//!
//! - `run` (default): `LEDGER_QUERY_ITERS` sessions inside `run_queries`, the
//!   function to profile with `--toggle-collect`. Session `i` belongs to agent
//!   `i % 20`.
//! - `recall`: compares searches in every scope and for every label with a scan
//!   of the harness's own copy of the vectors. Prints recall, the answers that
//!   are shorter than they must be, and the wrong hits (outside the scope, or
//!   with the score of another vector). It also prints a digest of the hits.
//!
//! ```text
//! cargo build --profile bench --features mcp-server --example ledger_scoped_search_workload
//! B=target/release/examples/ledger_scoped_search_workload
//! LEDGER_MODE=recall $B
//! taskset -c 0 valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger.cg $B
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 5000), `LEDGER_DIMS` (default 128),
//! `LEDGER_QUERY_ITERS` (default 20), `LEDGER_PROBE` (default 0),
//! `LEDGER_K` (default 10), `LEDGER_ONLY`.
//! Baseline and results: `docs/performance/ledger/scoped-search.md`.

use aletheiadb::api::transaction::WriteRequestOptions;
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::temporal::time;
use aletheiadb::core::vector::cosine_similarity;
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::mcp::{AletheiaMcpServer, QueryLimitsConfig};
use aletheiadb::prelude::*;
use aletheiadb::{Namespace, NamespaceScope};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

const PROPERTY: &str = "embedding";
const PROBE: &str = "probe";
const TOPICS: u64 = 12;
const AGENTS: usize = 20;
const LABELS: [&str; 5] = ["Message", "Fact", "Person", "Project", "Policy"];
/// Steps in the mix. The step after them is the probe.
const STEPS: usize = 6;
/// Transactions must fit in the WAL ring.
const BATCH: usize = 200;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn unit(&mut self) -> f64 {
        (self.next() % 100_000) as f64 / 100_000.0
    }
}

/// A vector near the center of `topic`.
fn embedding(rng: &mut Rng, topic: u64, dims: usize) -> Vec<f32> {
    let mut center = Rng(0x9e37_79b9_7f4a_7c15 ^ (topic + 1));
    (0..dims)
        .map(|_| (center.unit() - 0.5 + 0.4 * (rng.unit() - 0.5)) as f32)
        .collect()
}

/// A live node, as the harness wrote it.
struct Item {
    id: NodeId,
    namespace: String,
    label: &'static str,
    vector: Option<Vec<f32>>,
    alive: bool,
}

struct Fixture {
    db: Arc<AletheiaDB>,
    server: AletheiaMcpServer,
    items: Vec<Item>,
    dims: usize,
    k: usize,
    _dir: tempfile::TempDir,
}

fn agent(i: usize) -> String {
    format!("agent-{i}")
}

/// Memories of agent `i`: `n / 10`, then a long tail, never under 3.
fn agent_size(nodes: usize, i: usize) -> usize {
    let size = nodes as f64 / 10.0 / ((i + 1) as f64).powf(1.5);
    (size as usize).max(3)
}

/// The label of node `i` of `default`, spread over the id range.
fn label_of(i: usize) -> &'static str {
    match i * 37 % 100 {
        0..60 => LABELS[0],
        60..85 => LABELS[1],
        85..95 => LABELS[2],
        95..99 => LABELS[3],
        _ => LABELS[4],
    }
}

fn props(i: usize, vector: Option<&[f32]>) -> PropertyMap {
    let props = PropertyMapBuilder::new()
        .insert("title", format!("Item {i}"))
        .insert("importance", (i % 5) as i64);
    match vector {
        Some(v) => props.insert_vector(PROPERTY, v),
        None => props,
    }
    .build()
}

fn build_fixture(nodes: usize, dims: usize, probe: usize, k: usize) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("ledger-scoped-")
        .tempdir()
        .expect("tempdir");
    let wal = WalConfigBuilder::new()
        .wal_dir(dir.path().join("wal"))
        .durability_mode(DurabilityMode::Async {
            flush_interval_ms: 1_000,
        })
        .build();
    let db = Arc::new(
        AletheiaDB::with_unified_config(AletheiaDBConfig::builder().wal(wal).build())
            .expect("create db"),
    );
    db.enable_vector_index(PROPERTY, HnswConfig::new(dims, DistanceMetric::Cosine))
        .expect("vector index");

    // (namespace, label) of every node to load. The nodes of the agents are
    // spread between those of the knowledge base.
    let mut plan: Vec<(String, &'static str)> = (0..nodes)
        .map(|i| ("default".to_owned(), label_of(i)))
        .collect();
    let private = (0..AGENTS)
        .map(|a| (agent(a), agent_size(nodes, a)))
        .chain([(PROBE.to_owned(), probe)]);
    for (namespace, size) in private {
        if size > 0 {
            db.create_namespace(&namespace, None).expect("namespace");
        }
        plan.extend((0..size).map(|_| (namespace.clone(), "Memory")));
    }
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for i in (1..plan.len()).rev() {
        plan.swap(i, rng.next() as usize % (i + 1));
    }

    let mut items: Vec<Item> = Vec::with_capacity(plan.len());
    for batch in plan.chunks(BATCH) {
        db.write(|tx| {
            for (namespace, label) in batch {
                let i = items.len();
                let vector =
                    (!i.is_multiple_of(9)).then(|| embedding(&mut rng, i as u64 % TOPICS, dims));
                let options = WriteRequestOptions::new()
                    .with_namespace(Namespace::new(namespace).expect("name"));
                let id =
                    tx.create_node_with_options(label, props(i, vector.as_deref()), options)?;
                items.push(Item {
                    id,
                    namespace: namespace.clone(),
                    label,
                    vector,
                    alive: true,
                });
            }
            Ok::<_, Error>(())
        })
        .expect("load");
    }

    // Later writes, 50 nodes a transaction.
    for _ in 0..items.len() / 100 {
        let mut touched = BTreeMap::new();
        for _ in 0..50 {
            let u = rng.unit();
            let i = ((items.len() as f64) * u * u * u) as usize;
            let vector = (!rng.next().is_multiple_of(20))
                .then(|| embedding(&mut rng, i as u64 % TOPICS, dims));
            touched.insert(i, vector);
        }
        let deleted = rng.next() as usize % items.len();
        let retracted = rng.next() as usize % items.len();
        db.write(|tx| {
            for (&i, vector) in &touched {
                if !items[i].alive {
                    continue;
                }
                let new = match vector {
                    Some(v) => PropertyMapBuilder::new().insert_vector(PROPERTY, v),
                    None => PropertyMapBuilder::new().insert(PROPERTY, PropertyValue::Null),
                };
                tx.update_node(items[i].id, new.build())?;
                items[i].vector.clone_from(vector);
            }
            Ok::<_, Error>(())
        })
        .expect("update");
        if items[deleted].alive {
            db.write(|tx| tx.delete_node(items[deleted].id))
                .expect("delete");
            items[deleted].alive = false;
        }
        if items[retracted].alive {
            db.retract_node(items[retracted].id, time::now())
                .expect("retract");
            items[retracted].alive = false;
        }
    }

    Fixture {
        // No time limit, so that the calls run on this thread.
        server: AletheiaMcpServer::new(Arc::clone(&db))
            .with_query_limits(QueryLimitsConfig::disabled()),
        db,
        items,
        dims,
        k,
        _dir: dir,
    }
}

impl Fixture {
    /// The query vector for `probe`.
    fn question(&self, probe: usize) -> Vec<f32> {
        embedding(
            &mut Rng(probe as u64 * 7_919 + 13),
            probe as u64 % TOPICS,
            self.dims,
        )
    }

    fn call(&self, tool: &str, args: Value) -> usize {
        let response = self.server.dispatch_tool_json(tool, args);
        assert!(!response.contains("\"error\""), "{response}");
        response.len()
    }

    /// The live nodes with a vector for which `in_scope` holds.
    fn members(&self, in_scope: impl Fn(&Item) -> bool) -> impl Iterator<Item = &Item> {
        self.items
            .iter()
            .filter(move |i| i.alive && i.vector.is_some() && in_scope(i))
    }
}

/// One session's question.
struct Ask<'a> {
    fx: &'a Fixture,
    me: String,
    /// A memory of the agent, when it has one with a vector.
    memory: Option<NodeId>,
    question: Vec<f32>,
}

// One function for each step, not inlined, so that one profile has the
// inclusive cost of every step.
impl Ask<'_> {
    fn find(&self, namespace: Option<Value>) -> usize {
        let mut args = json!({
            "property_name": PROPERTY, "embedding": self.question, "k": self.fx.k,
        });
        if let Some(namespace) = namespace {
            args["namespace"] = namespace;
        }
        self.fx.call("find_similar", args)
    }

    fn hybrid(&self, label: &str) -> usize {
        self.fx.call(
            "hybrid_query",
            json!({"query_embedding": self.question, "filter_label": label, "top_k": self.fx.k}),
        )
    }

    #[inline(never)]
    fn q0_own(&self) -> usize {
        self.find(Some(json!(self.me)))
    }

    #[inline(never)]
    fn q1_from_memory(&self) -> usize {
        let Some(memory) = self.memory else { return 0 };
        let scope = NamespaceScope::Single(Namespace::new(&self.me).expect("name"));
        self.fx
            .db
            .find_similar_in_scoped(PROPERTY, memory, self.fx.k, &scope)
            .expect("find_similar_in_scoped")
            .len()
    }

    #[inline(never)]
    fn q2_own_and_shared(&self) -> usize {
        self.find(Some(json!([self.me, "default"])))
    }

    #[inline(never)]
    fn q3_shared(&self) -> usize {
        self.find(None)
    }

    #[inline(never)]
    fn q4_rare_label(&self) -> usize {
        self.hybrid("Policy")
    }

    #[inline(never)]
    fn q5_common_label(&self) -> usize {
        self.hybrid("Message")
    }

    #[inline(never)]
    fn q6_probe(&self) -> usize {
        self.find(Some(json!(PROBE)))
    }
}

// Not inlined, so `--toggle-collect='*run_queries*'` always finds it.
#[inline(never)]
fn run_queries(fx: &Fixture, iters: usize, only: Option<usize>, own: &[Option<NodeId>]) -> usize {
    let mut bytes = 0;
    for i in 0..iters {
        let ask = Ask {
            fx,
            me: agent(i % AGENTS),
            memory: own[i % AGENTS],
            question: fx.question(i * 37 + 3),
        };
        for step in 0..=STEPS {
            if only.map_or(step == STEPS, |o| o != step) {
                continue;
            }
            bytes += match step {
                0 => ask.q0_own(),
                1 => ask.q1_from_memory(),
                2 => ask.q2_own_and_shared(),
                3 => ask.q3_shared(),
                4 => ask.q4_rare_label(),
                5 => ask.q5_common_label(),
                _ => ask.q6_probe(),
            };
        }
    }
    bytes
}

/// Totals over the searches of one kind of scope.
#[derive(Default)]
struct Recall {
    searches: usize,
    expected: usize,
    found: usize,
    worst: Option<(usize, usize)>,
    short: usize,
    wrong: usize,
    max_score_error: f32,
}

impl Recall {
    fn add(&mut self, question: &[f32], k: usize, hits: &[(NodeId, f32)], members: &[&Item]) {
        let mut truth: Vec<(f32, NodeId)> = members
            .iter()
            .map(|m| {
                let v = m.vector.as_deref().expect("member has a vector");
                (cosine_similarity(question, v).expect("dims"), m.id)
            })
            .collect();
        truth.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let scores: BTreeMap<NodeId, f32> = truth.iter().map(|&(s, id)| (id, s)).collect();
        truth.truncate(k);
        let found = truth
            .iter()
            .filter(|(_, id)| hits.iter().any(|(h, _)| h == id))
            .count();
        for (id, score) in hits {
            match scores.get(id) {
                Some(s) if (s - score).abs() < 1e-4 => {
                    self.max_score_error = self.max_score_error.max((s - score).abs());
                }
                _ => self.wrong += 1,
            }
        }
        if !hits.is_sorted_by(|a, b| a.1 >= b.1) {
            self.wrong += 1;
        }
        self.searches += 1;
        self.expected += truth.len();
        self.found += found;
        self.short += usize::from(hits.len() < truth.len());
        if self.worst.is_none_or(|(f, e)| found * e < f * truth.len()) {
            self.worst = Some((found, truth.len()));
        }
    }

    fn print(&self, name: &str) {
        let (f, e) = self.worst.unwrap_or_default();
        println!(
            "{name:<16} searches={} recall={:.4} worst={f}/{e} short={} wrong={} score_error={:e}",
            self.searches,
            self.found as f64 / self.expected.max(1) as f64,
            self.short,
            self.wrong,
            self.max_score_error
        );
    }
}

/// Hits of a tool call.
fn tool_hits(fx: &Fixture, tool: &str, args: Value) -> Vec<(NodeId, f32)> {
    let response = fx.server.dispatch_tool_json(tool, args);
    let body: Value = serde_json::from_str(&response).expect("JSON");
    body["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"))
        .iter()
        .map(|r| {
            let node = r.get("node").unwrap_or(r);
            let score = r.get("score").or_else(|| r.get("similarity_score"));
            (
                NodeId::new(node["id"].as_u64().expect("id")).expect("valid id"),
                score.and_then(Value::as_f64).expect("score") as f32,
            )
        })
        .collect()
}

fn recall(fx: &Fixture) {
    let mut hasher = DefaultHasher::new();
    let mut scopes: Vec<Vec<String>> = (0..AGENTS).map(|a| vec![agent(a)]).collect();
    scopes.push(vec!["default".to_owned()]);
    scopes.push(vec![agent(0), agent(5)]);
    scopes.push(vec![agent(3), "default".to_owned()]);

    let mut small = Recall::default();
    let mut large = Recall::default();
    for scope in &scopes {
        let members: Vec<&Item> = fx.members(|i| scope.contains(&i.namespace)).collect();
        for probe in 0..12 {
            for k in [1, 10, 50] {
                let question = fx.question(probe);
                let hits = tool_hits(
                    fx,
                    "find_similar",
                    json!({"property_name": PROPERTY, "embedding": question, "k": k,
                           "namespace": scope}),
                );
                hits.iter().for_each(|(id, _)| id.hash(&mut hasher));
                let kind = if scope.iter().any(|n| n == "default") {
                    &mut large
                } else {
                    &mut small
                };
                kind.add(&question, k, &hits, &members);
            }
        }
    }
    small.print("agent scopes");
    large.print("default scopes");

    for label in LABELS.iter().copied().chain(["Memory", "NoSuchLabel"]) {
        let mut total = Recall::default();
        let members: Vec<&Item> = fx
            .members(|i| i.label == label && i.namespace == "default")
            .collect();
        for probe in 0..12 {
            for k in [1, 10, 50] {
                let question = fx.question(probe);
                let hits = tool_hits(
                    fx,
                    "hybrid_query",
                    json!({"query_embedding": question, "filter_label": label, "top_k": k}),
                );
                hits.iter().for_each(|(id, _)| id.hash(&mut hasher));
                total.add(&question, k, &hits, &members);
            }
        }
        total.print(label);
    }

    // From a memory: the memory itself is never a hit.
    let mut from_node = Recall::default();
    for a in 0..AGENTS {
        let me = agent(a);
        let scope = NamespaceScope::Single(Namespace::new(&me).expect("name"));
        for item in fx.members(|i| i.namespace == me).take(5) {
            let members: Vec<&Item> = fx
                .members(|i| i.namespace == me && i.id != item.id)
                .collect();
            let hits = fx
                .db
                .find_similar_in_scoped(PROPERTY, item.id, 10, &scope)
                .expect("find_similar_in_scoped");
            hits.iter().for_each(|(id, _)| id.hash(&mut hasher));
            let vector = item.vector.as_deref().expect("vector");
            from_node.add(vector, 10, &hits, &members);
        }
    }
    from_node.print("from a memory");
    println!("digest={:016x}", hasher.finish());
}

fn main() {
    let nodes = env_usize("LEDGER_NODES", 5_000);
    let dims = env_usize("LEDGER_DIMS", 128);
    let iters = env_usize("LEDGER_QUERY_ITERS", 20);
    let k = env_usize("LEDGER_K", 10);
    let only = std::env::var("LEDGER_ONLY")
        .ok()
        .and_then(|s| s.parse().ok());
    let fx = build_fixture(nodes, dims, env_usize("LEDGER_PROBE", 0), k);
    println!(
        "nodes={} vectors={} agents={AGENTS}",
        fx.items.iter().filter(|i| i.alive).count(),
        fx.members(|_| true).count()
    );
    match std::env::var("LEDGER_MODE").as_deref() {
        Ok("recall") => recall(&fx),
        _ => {
            let own: Vec<Option<NodeId>> = (0..AGENTS)
                .map(|a| {
                    let me = agent(a);
                    fx.members(|i| i.namespace == me).next().map(|i| i.id)
                })
                .collect();
            println!("bytes={}", run_queries(&fx, iters, only, &own));
        }
    }
}
