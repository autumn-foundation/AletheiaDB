//! Ledger harness: AQL valid-time range reads (`BETWEEN ... AND ...`) on a
//! production-shaped, many-version fixture.
//!
//! The query shape is the one an LLM caller uses to ask "what did we
//! believe about X at any point during this window": `BETWEEN '<from>' AND
//! '<to>' MATCH (n:Label) WHERE ... RETURN ...`, through the public
//! [`AletheiaDB::execute_aql`] entry point. Each call re-parses and re-plans.
//! It lowers to `PhysicalOp::TemporalNodeRangeScan`.
//!
//! The fixture is the one `ledger_asof_property_workload` uses (two labels,
//! version skew with 60-version hubs, renames on day 5, 30% null `city`,
//! deletions on day 6, power-law `KNOWS` edges), written through valid-time
//! supersession so each node carries both believed and superseded versions.
//!
//! Modes (`LEDGER_MODE`):
//!
//! - `run` (default): `LEDGER_QUERY_ITERS` x 3 AQL `BETWEEN` statements inside
//!   `run_queries`, the function to profile with `--toggle-collect`. Prints the
//!   historical property-cache counters for the run.
//! - `verify`: compares every statement's `(node, version)` set against an
//!   independent oracle built from `get_node_at_time` at every valid instant
//!   where the fixture can change (the range start and every day boundary
//!   inside the range), filtered by label and predicate.
//! - `explain`: prints each statement's physical plan (`PhysicalPlan::explain`)
//!   from the shared planner, and the rows the range scan emits before the
//!   `WHERE` against the rows the statement returns.
//! - `dump`: prints a digest of every statement's full sorted rows (node,
//!   version, properties, row timestamp, columns) over many windows. Two builds
//!   that print the same digest returned the same results.
//!
//! ```text
//! cargo build --profile bench --example ledger_between_range_workload
//! LEDGER_MODE=verify target/release/examples/ledger_between_range_workload
//! LEDGER_MODE=explain target/release/examples/ledger_between_range_workload
//! valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger-between.cg \
//!     target/release/examples/ledger_between_range_workload
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 3000), `LEDGER_QUERY_ITERS` (default 50),
//! `LEDGER_ONLY` (`0`, `1` or `2`: run only that statement in `run` mode, to
//! attribute instructions to one statement).
//! Baselines and results: `docs/performance/ledger/between-range-scan.md`.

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

struct Fixture {
    db: AletheiaDB,
    ids: Vec<NodeId>,
    _dir: tempfile::TempDir,
}

fn build_fixture(node_count: usize) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("ledger-asof-")
        .tempdir()
        .expect("tempdir");
    let wal = WalConfigBuilder::new()
        .wal_dir(dir.path().join("wal"))
        .durability_mode(DurabilityMode::Async {
            flush_interval_ms: 1_000,
        })
        .build();
    let db = AletheiaDB::with_unified_config(AletheiaDBConfig::builder().wal(wal).build())
        .expect("create db");

    let mut ids = Vec::with_capacity(node_count);
    for i in 0..node_count {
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

    // Day-ordered updates so every node's valid-time chain is append-only.
    for d in 1..=LAST_DAY {
        for (i, id) in ids.iter().enumerate() {
            if d == DELETE_DAY && i.is_multiple_of(97) {
                db.delete_node_with_valid_time(*id, Some(day(d)))
                    .expect("delete node");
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
            }
        }
    }

    // Power-law out-edges: targets drawn as n * u^3 (hubs at low ids).
    let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
    for (i, src) in ids.iter().enumerate() {
        if i.is_multiple_of(97) {
            continue;
        }
        for _ in 0..4 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let u = (rng % 10_000) as f64 / 10_000.0;
            let t = ((node_count as f64) * u * u * u) as usize;
            if t != i && !t.is_multiple_of(97) {
                db.create_edge(*src, ids[t], "KNOWS", PropertyMapBuilder::new().build())
                    .expect("create edge");
            }
        }
    }

    Fixture { db, ids, _dir: dir }
}

/// The statements under test for one window start and one probe index:
/// a week window with a property filter, the full history with a rename
/// filter, and a one-day window over the small label.
fn statements(a: i64, probe: usize) -> [(String, Stmt); 3] {
    [
        (
            format!(
                "BETWEEN '{}' AND '{}' MATCH (n:Person) WHERE n.age = {} RETURN n.name",
                day_micros(a),
                day_micros(a + 7),
                probe % 80
            ),
            Stmt {
                label: "Person",
                from: a,
                to: a + 7,
                key: Some(("age", PropertyValue::from((probe % 80) as i64))),
            },
        ),
        (
            format!(
                "BETWEEN '{}' AND '{}' MATCH (n:Person) WHERE n.name = 'R{probe}' RETURN n.age",
                day_micros(0),
                day_micros(LAST_DAY + 1)
            ),
            Stmt {
                label: "Person",
                from: 0,
                to: LAST_DAY + 1,
                key: Some(("name", PropertyValue::from(format!("R{probe}")))),
            },
        ),
        (
            format!(
                "BETWEEN '{}' AND '{}' MATCH (n:Company) RETURN n.name",
                day_micros(a),
                day_micros(a + 1)
            ),
            Stmt {
                label: "Company",
                from: a,
                to: a + 1,
                key: None,
            },
        ),
    ]
}

/// What a statement asks, for the oracle.
struct Stmt {
    label: &'static str,
    from: i64,
    to: i64,
    key: Option<(&'static str, PropertyValue)>,
}

/// The window start and probe used by iteration `i` of `run_queries`.
fn window_of(i: usize, node_count: usize) -> (i64, usize) {
    ((i as i64 * 7) % (LAST_DAY - 6), (i * 25) % node_count)
}

/// The historical property-cache counters (engine-side work counters).
#[inline(never)]
fn cache_counters(db: &AletheiaDB) -> aletheiadb::storage::historical::CacheMetrics {
    db.__test_historical_storage().read().cache_metrics()
}

// Not inlined, so `--toggle-collect='*run_queries*'` always finds it.
#[inline(never)]
fn run_queries(db: &AletheiaDB, node_count: usize, iters: usize, only: Option<usize>) -> u64 {
    let mut sink = 0_u64;
    for i in 0..iters {
        let (a, probe) = window_of(i, node_count);
        for (k, (q, _)) in statements(a, probe).into_iter().enumerate() {
            if only.is_some_and(|o| o != k) {
                continue;
            }
            let rows = db
                .execute_aql(&q)
                .and_then(|r| r.collect_all())
                .expect("execute_aql");
            sink = sink.wrapping_add(rows.len() as u64);
        }
    }
    sink
}

/// Sorted `(node, version)` pairs of a result set.
fn versions_of_rows(rows: &[aletheiadb::query::QueryRow]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = rows
        .iter()
        .filter_map(|r| match &r.entity {
            aletheiadb::query::executor::EntityResult::Node(n) => {
                Some((n.id.as_u64(), n.current_version.as_u64()))
            }
            _ => None,
        })
        .collect();
    out.sort_unstable();
    out
}

/// The oracle: the union, over every valid instant at which the fixture can
/// change inside `[from, to)`, of `get_node_at_time(id, instant, now)`,
/// filtered by label and predicate, deduplicated by version.
fn oracle(fx: &Fixture, s: &Stmt, now: Timestamp) -> Vec<(u64, u64)> {
    let mut out = std::collections::BTreeSet::new();
    for id in &fx.ids {
        for d in s.from..s.to {
            let Ok(n) = fx.db.get_node_at_time(*id, day(d), now) else {
                continue;
            };
            if n.label.to_string() != s.label {
                continue;
            }
            if let Some((key, value)) = &s.key
                && n.properties.get(key) != Some(value)
            {
                continue;
            }
            out.insert((id.as_u64(), n.current_version.as_u64()));
        }
    }
    out.into_iter().collect()
}

fn verify(fx: &Fixture, node_count: usize) {
    let now = time::now();
    let (mut checked, mut mismatched, mut rows_total) = (0_usize, 0_usize, 0_usize);
    let probes: Vec<usize> = (0..node_count)
        .step_by(125)
        .chain([1, 9, 97, 194])
        .collect();
    for a in [
        0,
        1,
        RENAME_DAY - 1,
        RENAME_DAY,
        DELETE_DAY - 1,
        DELETE_DAY,
        30,
        LAST_DAY - 7,
    ] {
        for &probe in &probes {
            for (q, s) in statements(a, probe) {
                let got = versions_of_rows(
                    &fx.db
                        .execute_aql(&q)
                        .and_then(|r| r.collect_all())
                        .expect("execute_aql"),
                );
                let want = oracle(fx, &s, now);
                checked += 1;
                rows_total += want.len();
                if got != want {
                    mismatched += 1;
                    if mismatched <= 5 {
                        println!("MISMATCH {q}\n  aql   ={got:?}\n  oracle={want:?}");
                    }
                }
            }
        }
    }
    println!(
        "verify: queries={checked} oracle_rows={rows_total} mismatched_queries={mismatched} \
         nodes={node_count}"
    );
}

/// Sorted `key=value` pairs of a property map, independent of map order.
fn props_line(props: &PropertyMap) -> String {
    let mut kv: Vec<String> = props.iter().map(|(k, v)| format!("{k:?}={v:?}")).collect();
    kv.sort_unstable();
    kv.join(",")
}

/// A result row: entity id, version, label, properties, row timestamp and
/// projected columns.
fn row_line(r: &aletheiadb::query::QueryRow) -> String {
    let entity = match &r.entity {
        aletheiadb::query::executor::EntityResult::Node(n) => format!(
            "n{} v{} {:?} {}",
            n.id.as_u64(),
            n.current_version.as_u64(),
            n.label,
            props_line(&n.properties)
        ),
        other => format!("{other:?}"),
    };
    format!("{entity} {:?} {:?}", r.timestamp, r.columns)
}

fn dump(fx: &Fixture, node_count: usize) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    let (mut statements_run, mut rows_total) = (0_usize, 0_usize);
    for a in 0..=(LAST_DAY - 7) {
        for probe in (0..node_count).step_by(50) {
            for (q, _) in statements(a, probe) {
                let rows = fx
                    .db
                    .execute_aql(&q)
                    .and_then(|r| r.collect_all())
                    .expect("execute_aql");
                let mut lines: Vec<String> = rows.iter().map(row_line).collect();
                lines.sort_unstable();
                rows_total += lines.len();
                statements_run += 1;
                (q, lines).hash(&mut h);
            }
        }
    }
    println!(
        "dump: statements={statements_run} rows={rows_total} digest={:016x}",
        h.finish()
    );
}

/// The same statement without its `WHERE`: the rows the range scan emits.
fn unfiltered(q: &str) -> String {
    match (q.find(" WHERE "), q.find(" RETURN ")) {
        (Some(w), Some(r)) => format!("{}{}", &q[..w], &q[r..]),
        _ => q.to_owned(),
    }
}

/// Rows a statement returns.
fn row_count(db: &AletheiaDB, q: &str) -> usize {
    db.execute_aql(q)
        .and_then(|r| r.collect_all())
        .expect("execute_aql")
        .len()
}

fn explain(fx: &Fixture, node_count: usize, iters: usize) {
    use aletheiadb::query::planner::{QueryPlanner, Statistics};
    use aletheiadb::storage::CurrentStorage;
    use std::sync::Arc;
    let planner = QueryPlanner::new(Arc::new(Statistics::new()), Arc::new(CurrentStorage::new()));
    let (a, probe) = window_of(1, node_count);
    for (q, _) in statements(a, probe) {
        let plan = planner
            .plan(aletheiadb::query::parse_query(&q).expect("parse"))
            .expect("plan");
        println!("-- {q}\n{}", plan.explain());
    }
    // Work counter: rows the range scan emits (the statement without its
    // WHERE) against rows the statement returns, over the `run` workload.
    let (mut scanned, mut returned) = (0_usize, 0_usize);
    for i in 0..iters {
        let (a, probe) = window_of(i, node_count);
        for (q, _) in statements(a, probe) {
            scanned += row_count(&fx.db, &unfiltered(&q));
            returned += row_count(&fx.db, &q);
        }
    }
    println!(
        "range-scan rows over {iters} iters: scanned={scanned} returned={returned} kept={:.2}%",
        returned as f64 * 100.0 / scanned.max(1) as f64
    );
}

fn main() {
    let node_count = env_usize("LEDGER_NODES", 3_000);
    let iters = env_usize("LEDGER_QUERY_ITERS", 50);
    let mode = std::env::var("LEDGER_MODE").unwrap_or_else(|_| "run".to_owned());
    let fx = build_fixture(node_count);
    match mode.as_str() {
        "verify" => verify(&fx, node_count),
        "dump" => dump(&fx, node_count),
        "explain" => explain(&fx, node_count, iters),
        _ => {
            let before = cache_counters(&fx.db);
            let only = std::env::var("LEDGER_ONLY")
                .ok()
                .and_then(|s| s.parse().ok());
            let sink = run_queries(&fx.db, node_count, iters, only);
            let after = cache_counters(&fx.db);
            println!("sink={sink} nodes={node_count} iters={iters}");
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
