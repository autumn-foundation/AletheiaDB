//! ⛏️ PROSPECT APPARATUS (2026-12-14). NON-PRODUCTION. NEVER MERGES.
//!
//! Assay: would a prepared-plan cache pay for AQL? Pre-registration:
//! `prospect/2026-12-14-aql-plan-cache/PREREGISTRATION.md` (commit 4266770).
//!
//! Arms: C = `execute_aql(text)`; P = `execute_query(parsed.clone())`;
//! PP = `__prospect_execute_planned(plan.clone())`; MCP = `dispatch_tool_json`
//! (`query`, aql, default limits). Fixture copied from
//! `examples/ledger_asof_traversal_workload.rs` (stub: copy, not shared).
//!
//! ```text
//! cargo build --profile bench --features mcp-server --example prospect_aql_plan_cache_assay
//! target/release/examples/prospect_aql_plan_cache_assay > runs.tsv
//! ```
//! Env: PROSPECT_NODES (3000), PROSPECT_ITERS (200), PROSPECT_RUNS (7).
#![allow(clippy::all, clippy::pedantic, clippy::nursery, missing_docs)]

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use aletheiadb::mcp::{AletheiaMcpServer, QueryLimitsConfig};
use aletheiadb::query::{PhysicalPlan, Query, QueryResults, parse_query};
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::temporal::time;
use aletheiadb::prelude::*;
use aletheiadb::storage::wal::DurabilityMode;

const DAY_SECS: i64 = 86_400;
/// 2020-01-01T00:00:00Z.
const BASE_SECS: i64 = 1_577_836_800;
/// Valid-time day on which every 25th node is renamed.
const RENAME_DAY: i64 = 5;
/// Valid-time day on which every 97th node is deleted.
const DELETE_DAY: i64 = 6;
/// Last day the fixture writes on (60-version nodes run to day 60).
const LAST_DAY: i64 = 61;
/// Edges are created on days `0..EDGE_CREATE_DAYS`.
const EDGE_CREATE_DAYS: i64 = 30;
/// A retracted edge stops being valid this many days after it is created.
const RETRACT_AFTER: i64 = 12;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn day(d: i64) -> Timestamp {
    time::from_secs(BASE_SECS + d * DAY_SECS)
}

fn day_micros(d: i64) -> i64 {
    (BASE_SECS + d * DAY_SECS) * 1_000_000
}

fn label_of(i: usize) -> &'static str {
    if i % 10 == 9 { "Company" } else { "Person" }
}

fn versions_of(i: usize) -> usize {
    if i.is_multiple_of(50) { 60 } else { i % 8 }
}

/// The node's `name` at valid-time day `d`.
fn name_at(i: usize, d: i64) -> String {
    if i.is_multiple_of(25) && d >= RENAME_DAY {
        format!("R{i}")
    } else {
        format!("N{i}")
    }
}

/// One edge's write schedule, which is also the verify model.
struct EdgeSpec {
    src: usize,
    tgt: usize,
    /// Valid-time day it starts.
    create: i64,
    /// Valid-time days its `weight` changes.
    updates: Vec<i64>,
    /// Valid-time day a retraction ends it.
    retract: Option<i64>,
    /// Day (of the write loop) on which it is deleted outright.
    delete: Option<i64>,
}

impl EdgeSpec {
    /// Whether a valid-time-only `AS OF day(d)` read (current transaction
    /// time) sees this edge.
    fn visible_now_at(&self, d: i64) -> bool {
        self.delete.is_none() && self.create <= d && self.retract.is_none_or(|r| d < r)
    }
}

fn edge_specs(node_count: usize) -> Vec<EdgeSpec> {
    // Power-law out-edges: targets drawn as n * u^3 (hubs at low ids).
    let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut out = Vec::new();
    for i in 0..node_count {
        if i.is_multiple_of(97) {
            continue;
        }
        for _ in 0..4 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let u = (rng % 10_000) as f64 / 10_000.0;
            let t = ((node_count as f64) * u * u * u) as usize;
            if t == i || t.is_multiple_of(97) {
                continue;
            }
            let k = out.len();
            let create = (k as i64 * 13) % EDGE_CREATE_DAYS;
            let updates = if k.is_multiple_of(5) {
                vec![create + 3, create + 6, create + 9]
            } else {
                Vec::new()
            };
            let retract = k.is_multiple_of(7).then_some(create + RETRACT_AFTER);
            let delete =
                (k % 11 == 3 && updates.is_empty() && retract.is_none()).then_some(create + 1);
            out.push(EdgeSpec {
                src: i,
                tgt: t,
                create,
                updates,
                retract,
                delete,
            });
        }
    }
    out
}

struct Fixture {
    db: AletheiaDB,
    ids: Vec<NodeId>,
    edges: Vec<EdgeSpec>,
    /// Transaction-time marks: after day 0's writes, then after every 5th
    /// day's writes, for reads at past transaction times.
    tx_marks: Vec<Timestamp>,
    /// Write transactions the build committed.
    writes: usize,
    _dir: tempfile::TempDir,
}

fn build_fixture(node_count: usize, flush_ms: u64) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("ledger-trav-")
        .tempdir()
        .expect("tempdir");
    let wal = WalConfigBuilder::new()
        .wal_dir(dir.path().join("wal"))
        .durability_mode(DurabilityMode::Async {
            flush_interval_ms: flush_ms,
        })
        .build();
    let db = AletheiaDB::with_unified_config(AletheiaDBConfig::builder().wal(wal).build())
        .expect("create db");

    let mut writes = 0_usize;
    let mut ids = Vec::with_capacity(node_count);
    for i in 0..node_count {
        writes += 1;
        let mut props = PropertyMapBuilder::new()
            .insert("name", format!("N{i}"))
            .insert("age", (i % 80) as i64);
        if i % 10 >= 3 {
            props = props.insert("city", format!("city{}", i % 20));
        }
        ids.push(
            db.create_node_with_valid_time(label_of(i), props.build(), Some(day(0)))
                .expect("create node"),
        );
    }

    let edges = edge_specs(node_count);
    let mut edge_ids: Vec<Option<EdgeId>> = vec![None; edges.len()];
    let mut tx_marks = Vec::new();

    // Day-ordered writes so every valid-time chain is append-only.
    for d in 0..=LAST_DAY {
        for (i, id) in ids.iter().enumerate() {
            if d == 0 {
                break;
            }
            if d == DELETE_DAY && i.is_multiple_of(97) {
                db.delete_node_with_valid_time(*id, Some(day(d)))
                    .expect("delete node");
                writes += 1;
                continue;
            }
            if i.is_multiple_of(97) && d > DELETE_DAY {
                continue;
            }
            let mut props = PropertyMapBuilder::new();
            let mut touched = false;
            if (d as usize) <= versions_of(i) {
                props = props.insert("age", ((i + d as usize) % 80) as i64);
                touched = true;
            }
            if d == RENAME_DAY && i.is_multiple_of(25) {
                props = props.insert("name", format!("R{i}"));
                touched = true;
            }
            if touched {
                db.update_node_with_valid_time(*id, props.build(), Some(day(d)))
                    .expect("update node");
                writes += 1;
            }
        }
        for (k, e) in edges.iter().enumerate() {
            if e.create == d {
                let props = PropertyMapBuilder::new()
                    .insert("weight", (k % 10) as i64)
                    .build();
                edge_ids[k] = Some(
                    db.create_edge_with_valid_time(
                        ids[e.src],
                        ids[e.tgt],
                        "KNOWS",
                        props,
                        Some(day(d)),
                    )
                    .expect("create edge"),
                );
                writes += 1;
            }
            let Some(eid) = edge_ids[k] else { continue };
            if let Some(n) = e.updates.iter().position(|&u| u == d) {
                let props = PropertyMapBuilder::new()
                    .insert("weight", ((k + n + 1) % 10) as i64)
                    .build();
                db.update_edge_with_valid_time(eid, props, Some(day(d)))
                    .expect("update edge");
                writes += 1;
            }
            if e.retract == Some(d) {
                db.retract_edge(eid, day(d)).expect("retract edge");
                writes += 1;
            }
            if e.delete == Some(d) {
                db.delete_edge_with_valid_time(eid, None)
                    .expect("delete edge");
                writes += 1;
            }
        }
        if d % 5 == 0 {
            tx_marks.push(time::now());
        }
    }

    Fixture {
        db,
        ids,
        edges,
        tx_marks,
        writes,
        _dir: dir,
    }
}


const CLASSES: [&str; 6] = [
    "cur_point",
    "cur_1hop",
    "asof_1hop",
    "asof_hub_in",
    "asof_2hop",
    "label_where_limit",
];

/// Statement for class `c`, iteration `i` (probe/hub/day rotate as in the
/// Ledger harness).
fn statement(fx: &Fixture, n: usize, c: usize, i: usize) -> String {
    let mut probe = (i * 37 + 11) % n;
    if probe.is_multiple_of(97) {
        probe += 1;
    }
    let hub = 1 + i % 24;
    let d = (i as i64 * 7) % (LAST_DAY + 1);
    let p = fx.ids[probe].as_u64();
    let h = fx.ids[hub].as_u64();
    let at = format!("AS OF '{}'", day_micros(d));
    match c {
        0 => format!("MATCH (n {{id: {p}}}) RETURN n.name"),
        1 => format!("MATCH (n {{id: {p}}})-[:KNOWS]->(f) RETURN f.name"),
        2 => format!("{at} MATCH (n {{id: {p}}})-[:KNOWS]->(f) RETURN f.name"),
        3 => format!("{at} MATCH (n {{id: {h}}})<-[:KNOWS]-(f) RETURN f.name"),
        4 => format!("{at} MATCH (n {{id: {p}}})-[:KNOWS]->(m)-[:KNOWS]->(f) RETURN f.name"),
        _ => format!(
            "MATCH (n:Person) WHERE n.age = {} RETURN n.name LIMIT 10",
            i % 80
        ),
    }
}

fn digest(r: aletheiadb::core::error::Result<QueryResults>) -> u64 {
    let mut h = DefaultHasher::new();
    match r {
        Ok(rows) => {
            for row in rows {
                format!("{row:?}").hash(&mut h);
            }
        }
        Err(e) => format!("ERR {e}").hash(&mut h),
    }
    h.finish()
}

struct Prepared {
    text: String,
    query: Query,
    plan: PhysicalPlan,
}

fn main() {
    let n = env_usize("PROSPECT_NODES", 3000);
    let iters = env_usize("PROSPECT_ITERS", 200);
    let runs = env_usize("PROSPECT_RUNS", 7);
    // Re-charter 2: repeat each class's statements this many times per arm.
    let repeat = env_usize("PROSPECT_REPEAT", 1);
    let fx = build_fixture(n, 100);
    eprintln!("fixture built: {} writes, {} edges", fx.writes, fx.edges.len());
    let _ = &fx.tx_marks;

    // Prepare every statement (untimed): the ideal, 100%-hit cache.
    let mut prepared: Vec<Vec<Prepared>> = Vec::new();
    for c in 0..CLASSES.len() {
        let mut v = Vec::with_capacity(iters);
        for i in 0..iters {
            let text = statement(&fx, n, c, i);
            let query = parse_query(&text).expect("parse");
            let plan = fx.db.__prospect_plan(query.clone()).expect("plan");
            v.push(Prepared { text, query, plan });
        }
        prepared.push(v);
    }

    // Re-charter 1: callgrind mode, one (class, arm) per process.
    if let (Ok(cls), Ok(arm)) = (std::env::var("PROSPECT_CLASS"), std::env::var("PROSPECT_ARM")) {
        let c = CLASSES.iter().position(|x| *x == cls).expect("class");
        let v = &prepared[c];
        let db = Arc::new(fx.db);
        let sink = match arm.as_str() {
            "C" => measured_c(&db, v),
            "P" => measured_p(&db, v),
            "PP" => measured_pp(&db, v),
            "MCP" => {
                let mcp = AletheiaMcpServer::new(Arc::clone(&db))
                    .with_query_limits(QueryLimitsConfig::disabled());
                measured_mcp(&mcp, v)
            }
            _ => panic!("arm"),
        };
        eprintln!("class={cls} arm={arm} sink={sink}");
        return;
    }

    // Validity: identical digests across C/P/PP, and warm-up.
    let mut nonempty = vec![0usize; CLASSES.len()];
    for (c, v) in prepared.iter().enumerate() {
        for p in v {
            let a = digest(fx.db.execute_aql(&p.text));
            let b = digest(fx.db.execute_query(p.query.clone()));
            let cc = digest(fx.db.__prospect_execute_planned(p.plan.clone()));
            if a != b || a != cc {
                eprintln!("INVALID: digest mismatch class={} {}", CLASSES[c], p.text);
                std::process::exit(2);
            }
            let rows = fx.db.execute_aql(&p.text).map(|r| r.count()).unwrap_or(0);
            if rows > 0 {
                nonempty[c] += 1;
            }
        }
    }
    for (c, k) in nonempty.iter().enumerate() {
        eprintln!("class {} statements with >=1 row: {k}/{iters}", CLASSES[c]);
    }

    let db = Arc::new(fx.db);
    let mcp = AletheiaMcpServer::new(Arc::clone(&db));
    // MCP warm-up + sanity.
    let probe = mcp.dispatch_tool_json(
        "query",
        serde_json::json!({"language": "aql", "query": prepared[2][0].text}),
    );
    eprintln!("mcp sample: {}", &probe[..probe.len().min(200)]);

    println!("run\tclass\tarm\tns_total\tstatements");
    let mut sink = 0u64;
    for run in 0..runs {
        for (c, v) in prepared.iter().enumerate() {
            let mut t = [0u128; 3];
            for (i, p) in std::iter::repeat_n(v.iter(), repeat).flatten().enumerate() {
                for k in 0..3 {
                    let arm = (i + k + run) % 3;
                    let start = Instant::now();
                    let d = match arm {
                        0 => digest(db.execute_aql(&p.text)),
                        1 => digest(db.execute_query(p.query.clone())),
                        _ => digest(db.__prospect_execute_planned(p.plan.clone())),
                    };
                    t[arm] += start.elapsed().as_nanos();
                    sink ^= d;
                }
            }
            for (arm, name) in ["C", "P", "PP"].iter().enumerate() {
                println!("{run}\t{}\t{name}\t{}\t{}", CLASSES[c], t[arm], v.len() * repeat);
            }
            let start = Instant::now();
            for p in std::iter::repeat_n(v.iter(), repeat).flatten() {
                let out = mcp.dispatch_tool_json(
                    "query",
                    serde_json::json!({"language": "aql", "query": p.text}),
                );
                sink ^= out.len() as u64;
            }
            println!(
                "{run}\t{}\tMCP\t{}\t{}",
                CLASSES[c],
                start.elapsed().as_nanos(),
                v.len() * repeat
            );
        }
    }
    eprintln!("sink={sink}");
}

#[inline(never)]
fn measured_c(db: &AletheiaDB, v: &[Prepared]) -> u64 {
    v.iter().fold(0, |a, p| a ^ digest(db.execute_aql(&p.text)))
}
#[inline(never)]
fn measured_p(db: &AletheiaDB, v: &[Prepared]) -> u64 {
    v.iter().fold(0, |a, p| a ^ digest(db.execute_query(p.query.clone())))
}
#[inline(never)]
fn measured_pp(db: &AletheiaDB, v: &[Prepared]) -> u64 {
    v.iter().fold(0, |a, p| a ^ digest(db.__prospect_execute_planned(p.plan.clone())))
}
#[inline(never)]
fn measured_mcp(mcp: &AletheiaMcpServer, v: &[Prepared]) -> u64 {
    v.iter().fold(0, |a, p| {
        let out = mcp.dispatch_tool_json(
            "query",
            serde_json::json!({"language": "aql", "query": p.text}),
        );
        a ^ out.len() as u64
    })
}
