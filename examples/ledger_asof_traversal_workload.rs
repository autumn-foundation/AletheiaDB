//! Ledger harness: AQL `AS OF` traversals on a production-shaped,
//! many-version graph.
//!
//! The query shape is the one an LLM caller uses to ask "who was connected to
//! X at time T": `AS OF '<t>' MATCH (n {id: X})-[:KNOWS]->(f) RETURN f.name`,
//! through the public [`AletheiaDB::execute_aql`] entry point (the MCP `query`
//! tool's default language). Each call re-parses and re-plans.
//!
//! The fixture is skewed on purpose, because a temporal hop behaves
//! differently on real data than on ten uniform nodes:
//!
//! - nodes: two labels (`Person` 90%, `Company` 10%); version skew (every 50th
//!   node has 60 versions, the rest 1 to 8); renames (every 25th node changes
//!   `name` on day 5); every 97th node is deleted on day 6 and has no edges;
//! - edges: power-law `KNOWS` targets (hubs at low ids, leaves at high ids),
//!   four per source, created on a spread of valid-time days 0 to 29;
//! - edge versions: every 5th edge changes `weight` three times after it is
//!   created; every 7th edge is retracted (valid time ends) 12 days after it
//!   is created; every 11th edge is deleted outright on the day after it is
//!   created, so only a read at an earlier transaction time sees it.
//!
//! Modes (`LEDGER_MODE`):
//!
//! - `run` (default): `LEDGER_QUERY_ITERS` iterations of three AQL `AS OF`
//!   traversals inside `run_queries`, the function to profile with
//!   `--toggle-collect`.
//! - `verify`: compares every statement's rows (far node id and its `name` at
//!   that day, sorted) with an independent model computed from the fixture's
//!   write schedule, at day boundaries around every kind of edge change.
//! - `dump`: prints a digest of every statement's full sorted rows at every
//!   day, for both the valid-time-only form and the bi-temporal form at every
//!   transaction-time mark. Two builds that print the same digest returned the
//!   same results.
//! - `write`: builds the fixture only. Every mode prints the build's WAL work
//!   counters first: write transactions, WAL entries, appends that found their
//!   stripe full and napped (`backpressure_naps`), and background flush cycles.
//! - `explain` (needs `--features cypher`): prints `EXPLAIN` and `PROFILE`
//!   for the same statements through the shared planner.
//!
//! ```text
//! cargo build --profile bench --features cypher --example ledger_asof_traversal_workload
//! LEDGER_MODE=verify  target/release/examples/ledger_asof_traversal_workload
//! valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger-trav.cg \
//!     target/release/examples/ledger_asof_traversal_workload
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 3000), `LEDGER_QUERY_ITERS` (default 200),
//! `LEDGER_ONLY` (run only statement 0, 1 or 2), `LEDGER_FLUSH_MS` (the Async
//! WAL flush interval, default 1000).
//! Baselines and results: `docs/performance/ledger/asof-traversal.md`.

use std::collections::HashMap;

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

/// The statements under test, for one valid-time day, one probe node and one
/// hub. `tx` adds a transaction time (the bi-temporal form).
fn statements(fx: &Fixture, d: i64, probe: usize, hub: usize, tx: Option<i64>) -> [String; 3] {
    let at = match tx {
        Some(tx) => format!("AS OF '{}', '{tx}'", day_micros(d)),
        None => format!("AS OF '{}'", day_micros(d)),
    };
    let p = fx.ids[probe].as_u64();
    let h = fx.ids[hub].as_u64();
    [
        format!("{at} MATCH (n {{id: {p}}})-[:KNOWS]->(f) RETURN f.name"),
        format!("{at} MATCH (n {{id: {h}}})<-[:KNOWS]-(f) RETURN f.name"),
        format!("{at} MATCH (n {{id: {p}}})-[:KNOWS]->(m)-[:KNOWS]->(f) RETURN f.name"),
    ]
}

/// A probe that has edges (every 97th node has none) and a hub (low ids).
fn probe_and_hub(i: usize, node_count: usize) -> (usize, usize) {
    let mut probe = (i * 37 + 11) % node_count;
    if probe.is_multiple_of(97) {
        probe += 1;
    }
    (probe, 1 + i % 24)
}

#[inline(never)]
/// The historical property-cache counters (engine-side work counters).
fn cache_counters(db: &AletheiaDB) -> aletheiadb::storage::historical::CacheMetrics {
    db.__test_historical_storage().read().cache_metrics()
}

// Not inlined, so `--toggle-collect='*run_queries*'` always finds it.
#[inline(never)]
fn run_queries(fx: &Fixture, node_count: usize, iters: usize, only: Option<usize>) -> u64 {
    let mut sink = 0_u64;
    for i in 0..iters {
        let d = (i as i64 * 7) % (LAST_DAY + 1);
        let (probe, hub) = probe_and_hub(i, node_count);
        for (s, q) in statements(fx, d, probe, hub, None).iter().enumerate() {
            if only.is_some_and(|o| o != s) {
                continue;
            }
            let rows = fx
                .db
                .execute_aql(q)
                .and_then(|r| r.collect_all())
                .expect("execute_aql");
            sink = sink.wrapping_add(rows.len() as u64);
        }
    }
    sink
}

/// `(far node id, name)` of every row, sorted.
fn rows_of(rows: &[aletheiadb::query::QueryRow]) -> Vec<(u64, String)> {
    let mut out: Vec<(u64, String)> = rows
        .iter()
        .filter_map(|r| match &r.entity {
            aletheiadb::query::executor::EntityResult::Node(n) => Some((
                n.id.as_u64(),
                n.properties
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("<none>")
                    .to_owned(),
            )),
            _ => None,
        })
        .collect();
    out.sort_unstable();
    out
}

/// The model's rows for the three statements at valid-time day `d` and the
/// current transaction time.
fn model(
    fx: &Fixture,
    out_by_src: &HashMap<usize, Vec<usize>>,
    d: i64,
    probe: usize,
    hub: usize,
) -> [Vec<(u64, String)>; 3] {
    let row = |i: usize| (fx.ids[i].as_u64(), name_at(i, d));
    // One hop binds each reachable node once (node-distinct reachability,
    // see `TraversalIterator`), so parallel edges give one row.
    let out_at = |src: usize| -> Vec<usize> {
        let mut far: Vec<usize> = out_by_src
            .get(&src)
            .map(|ks| {
                ks.iter()
                    .filter(|&&k| fx.edges[k].visible_now_at(d))
                    .map(|&k| fx.edges[k].tgt)
                    .collect()
            })
            .unwrap_or_default();
        far.sort_unstable();
        far.dedup();
        far
    };
    let mut s0: Vec<_> = out_at(probe).into_iter().map(row).collect();
    let mut s1: Vec<usize> = fx
        .edges
        .iter()
        .filter(|e| e.tgt == hub && e.visible_now_at(d))
        .map(|e| e.src)
        .collect();
    s1.sort_unstable();
    s1.dedup();
    let mut s1: Vec<_> = s1.into_iter().map(row).collect();
    let mut s2: Vec<_> = out_at(probe)
        .into_iter()
        .flat_map(&out_at)
        .map(row)
        .collect();
    s0.sort_unstable();
    s1.sort_unstable();
    s2.sort_unstable();
    [s0, s1, s2]
}

fn verify(fx: &Fixture, node_count: usize) {
    let mut out_by_src: HashMap<usize, Vec<usize>> = HashMap::new();
    for (k, e) in fx.edges.iter().enumerate() {
        out_by_src.entry(e.src).or_default().push(k);
    }
    let mut checked = 0_usize;
    let mut mismatched = 0_usize;
    let mut rows_total = 0_usize;
    let mut days: Vec<i64> = vec![
        0,
        1,
        2,
        RENAME_DAY - 1,
        RENAME_DAY,
        DELETE_DAY,
        RETRACT_AFTER,
        RETRACT_AFTER + 1,
        EDGE_CREATE_DAYS - 1,
        EDGE_CREATE_DAYS + RETRACT_AFTER,
        LAST_DAY,
    ];
    days.extend((3..EDGE_CREATE_DAYS).step_by(4));
    for d in days {
        for i in (0..node_count).step_by(7) {
            let (probe, hub) = probe_and_hub(i, node_count);
            let want = model(fx, &out_by_src, d, probe, hub);
            for (q, want) in statements(fx, d, probe, hub, None).iter().zip(want.iter()) {
                let got = rows_of(
                    &fx.db
                        .execute_aql(q)
                        .and_then(|r| r.collect_all())
                        .expect("execute_aql"),
                );
                checked += 1;
                rows_total += want.len();
                if &got != want {
                    mismatched += 1;
                    if mismatched <= 5 {
                        println!("MISMATCH day={d} {q}\n  aql  ={got:?}\n  model={want:?}");
                    }
                }
            }
        }
    }
    println!(
        "verify: queries={checked} model_rows={rows_total} mismatched_queries={mismatched} \
         nodes={node_count} edges={}",
        fx.edges.len()
    );
}

/// A result row without its wall-clock fields: entity id, version,
/// properties and projected columns.
fn row_line(r: &aletheiadb::query::QueryRow) -> String {
    let entity = match &r.entity {
        aletheiadb::query::executor::EntityResult::Node(n) => {
            let mut kv: Vec<String> = n
                .properties
                .iter()
                .map(|(k, v)| format!("{k:?}={v:?}"))
                .collect();
            kv.sort_unstable();
            format!(
                "n{} v{} {}",
                n.id.as_u64(),
                n.current_version.as_u64(),
                kv.join(",")
            )
        }
        other => format!("{other:?}"),
    };
    format!("{entity} {:?}", r.columns)
}

fn dump(fx: &Fixture, node_count: usize) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    let mut statements_run = 0_usize;
    let mut rows_total = 0_usize;
    let mut txs: Vec<Option<i64>> = vec![None];
    txs.extend(fx.tx_marks.iter().map(|t| Some(t.wallclock())));
    for (m, tx) in txs.iter().enumerate() {
        for d in 0..=LAST_DAY {
            for i in (0..node_count).step_by(13) {
                let (probe, hub) = probe_and_hub(i, node_count);
                for q in statements(fx, d, probe, hub, *tx) {
                    let rows = fx
                        .db
                        .execute_aql(&q)
                        .and_then(|r| r.collect_all())
                        .expect("execute_aql");
                    let mut lines: Vec<String> = rows.iter().map(row_line).collect();
                    lines.sort_unstable();
                    rows_total += lines.len();
                    statements_run += 1;
                    // The mark index, not the wall-clock value, keeps the
                    // digest stable across runs.
                    let q = match tx {
                        Some(tx) => q.replacen(&tx.to_string(), "tx", 1),
                        None => q,
                    };
                    (m, q, lines).hash(&mut h);
                }
            }
        }
    }
    println!(
        "dump: tx_marks={} statements={statements_run} rows={rows_total} digest={:016x}",
        fx.tx_marks.len(),
        h.finish()
    );
}

#[cfg(feature = "cypher")]
fn explain(fx: &Fixture) {
    let t = day_micros(EDGE_CREATE_DAYS);
    let p = fx.ids[11].as_u64();
    let h = fx.ids[1].as_u64();
    for q in [
        format!("FOR VALID_TIME AS OF '{t}' MATCH (n {{id: {p}}})-[:KNOWS]->(f) RETURN f.name"),
        format!("FOR VALID_TIME AS OF '{t}' MATCH (n {{id: {h}}})<-[:KNOWS]-(f) RETURN f.name"),
    ] {
        for prefix in ["EXPLAIN", "PROFILE"] {
            let rows = fx
                .db
                .execute_cypher(&format!("{prefix} {q}"))
                .and_then(|r| r.collect_all())
                .expect("explain");
            for row in rows {
                if let Some(cols) = &row.columns {
                    for (_, v) in cols {
                        println!("-- {prefix} {q}\n{}", v.as_str().unwrap_or_default());
                    }
                }
            }
        }
    }
}

#[cfg(not(feature = "cypher"))]
fn explain(_fx: &Fixture) {
    println!("explain mode needs --features cypher");
}

fn main() {
    let node_count = env_usize("LEDGER_NODES", 3_000);
    let iters = env_usize("LEDGER_QUERY_ITERS", 200);
    let only = std::env::var("LEDGER_ONLY")
        .ok()
        .and_then(|s| s.parse().ok());
    let mode = std::env::var("LEDGER_MODE").unwrap_or_else(|_| "run".to_owned());
    let flush_ms = env_usize("LEDGER_FLUSH_MS", 1_000) as u64;
    let started = std::time::Instant::now();
    let fx = build_fixture(node_count, flush_ms);
    let build_ms = started.elapsed().as_millis();
    let (wal_entries, naps, flush_cycles) = fx.db.__test_wal_counters();
    // Work counters first; wall time is context only (shared machine).
    println!(
        "build: writes={} wal_entries={wal_entries} backpressure_naps={naps} \
         naps_per_write={:.2} flush_cycles={flush_cycles} flush_ms={flush_ms} wall_ms={build_ms}",
        fx.writes,
        naps as f64 / fx.writes as f64,
    );
    match mode.as_str() {
        "verify" => verify(&fx, node_count),
        "dump" => dump(&fx, node_count),
        "explain" => explain(&fx),
        "write" => {}
        _ => {
            let before = cache_counters(&fx.db);
            let sink = run_queries(&fx, node_count, iters, only);
            let after = cache_counters(&fx.db);
            println!(
                "sink={sink} nodes={node_count} edges={} iters={iters}",
                fx.edges.len()
            );
            println!(
                "historical property cache during run_queries: primary_hits={} \
                 anchor_hits={} full_reconstructions={} partial_hits={}",
                after.primary_cache_hits - before.primary_cache_hits,
                after.anchor_cache_hits - before.anchor_cache_hits,
                after.full_reconstructions - before.full_reconstructions,
                after.partial_cache_hits - before.partial_cache_hits,
            );
        }
    }
}
