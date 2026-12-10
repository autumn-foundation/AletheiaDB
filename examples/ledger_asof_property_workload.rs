//! Ledger harness: AQL `AS OF` + property-equality `WHERE` on a
//! production-shaped, many-version fixture.
//!
//! The query shape is the one an LLM caller uses to ask "what did we know
//! about X at time T": `AS OF '<t>' MATCH (n:Label) WHERE n.key = <v> RETURN
//! ...`, through the public [`AletheiaDB::execute_aql`] entry point (the MCP
//! `query` tool's default language). Each call re-parses and re-plans.
//!
//! The fixture is skewed on purpose, because the planner and the temporal
//! scan behave differently on real data than on ten uniform nodes:
//!
//! - two labels (`Person` 90%, `Company` 10%);
//! - version skew: every 50th node has 60 versions, the rest 1 to 8;
//! - renames: every 25th node changes `name` on day 5, so a name matches
//!   before the rename and not after (and the new name the other way round);
//! - null density: 30% of nodes never have a `city`;
//! - deletions: every 97th node is deleted on day 6 (valid time), so it is
//!   gone from current state but present `AS OF` earlier;
//! - degree skew: power-law `KNOWS` edges (hubs and leaves).
//!
//! Modes (`LEDGER_MODE`):
//!
//! - `run` (default): `LEDGER_QUERY_ITERS` AQL `AS OF` lookups inside
//!   `run_queries`, the function to profile with `--toggle-collect`.
//! - `verify`: compares every AQL `AS OF` result set, sorted by node id,
//!   against the independent oracle [`AletheiaDB::find_nodes_by_property_at`]
//!   at every day boundary of the fixture, and prints the mismatch count.
//! - `dump`: prints a digest of every point-in-time read the fixture can
//!   answer: `get_node_at_time` for every node at every valid-time day and
//!   every transaction-time mark taken after a day's writes, plus every AQL
//!   statement's full sorted rows at every day. Two builds that print the same
//!   digest returned the same results.
//! - `explain` (needs `--features cypher`): prints `EXPLAIN` and `PROFILE`
//!   for the same statements through the shared planner.
//!
//! ```text
//! cargo build --profile bench --features cypher --example ledger_asof_property_workload
//! LEDGER_MODE=verify  target/release/examples/ledger_asof_property_workload
//! LEDGER_MODE=explain target/release/examples/ledger_asof_property_workload
//! valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger.cg \
//!     target/release/examples/ledger_asof_property_workload
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 3000), `LEDGER_QUERY_ITERS` (default 200).
//! Baselines and results: `docs/performance/ledger/asof-property-scan.md`.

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
    /// Transaction-time marks: before any write, then after every 10th day's
    /// writes, for reads at past transaction times.
    tx_marks: Vec<Timestamp>,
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

    let mut tx_marks = vec![time::now()];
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
        if d % 10 == 0 {
            tx_marks.push(time::now());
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

    Fixture {
        db,
        ids,
        tx_marks,
        _dir: dir,
    }
}

/// The statements under test, for one valid-time day and one probe index.
fn statements(d: i64, probe: usize) -> [String; 3] {
    let t = day_micros(d);
    [
        format!("AS OF '{t}' MATCH (n:Person) WHERE n.name = 'N{probe}' RETURN n.age"),
        format!("AS OF '{t}' MATCH (n:Person) WHERE n.name = 'R{probe}' RETURN n.age"),
        format!(
            "AS OF '{t}' MATCH (n:Person) WHERE n.age = {} RETURN n.name",
            probe % 80
        ),
    ]
}

#[inline(never)]
/// The historical property-cache counters (engine-side work counters).
fn cache_counters(db: &AletheiaDB) -> aletheiadb::storage::historical::CacheMetrics {
    db.__test_historical_storage().read().cache_metrics()
}

// Not inlined, so `--toggle-collect='*run_queries*'` always finds it.
#[inline(never)]
fn run_queries(db: &AletheiaDB, node_count: usize, iters: usize) -> u64 {
    let mut sink = 0_u64;
    for i in 0..iters {
        let d = (i as i64 * 7) % (LAST_DAY + 1);
        let probe = (i * 25) % node_count;
        for q in statements(d, probe) {
            let rows = db
                .execute_aql(&q)
                .and_then(|r| r.collect_all())
                .expect("execute_aql");
            sink = sink.wrapping_add(rows.len() as u64);
        }
    }
    sink
}

fn node_ids_of(rows: &[aletheiadb::query::QueryRow]) -> Vec<u64> {
    let mut out: Vec<u64> = rows
        .iter()
        .filter_map(|r| match &r.entity {
            aletheiadb::query::executor::EntityResult::Node(n) => Some(n.id.as_u64()),
            _ => None,
        })
        .collect();
    out.sort_unstable();
    out
}

fn verify(fx: &Fixture, node_count: usize) {
    let now = time::now();
    let mut checked = 0_usize;
    let mut mismatched = 0_usize;
    let mut rows_total = 0_usize;
    let probes: Vec<usize> = (0..node_count).step_by(25).chain([1, 9, 97, 194]).collect();
    for d in [
        0,
        1,
        2,
        RENAME_DAY - 1,
        RENAME_DAY,
        DELETE_DAY - 1,
        DELETE_DAY,
        30,
        LAST_DAY,
    ] {
        for &probe in &probes {
            let oracle_inputs = [
                ("name", PropertyValue::from(format!("N{probe}"))),
                ("name", PropertyValue::from(format!("R{probe}"))),
                ("age", PropertyValue::from((probe % 80) as i64)),
            ];
            for (q, (key, value)) in statements(d, probe).iter().zip(oracle_inputs.iter()) {
                let got = node_ids_of(
                    &fx.db
                        .execute_aql(q)
                        .and_then(|r| r.collect_all())
                        .expect("execute_aql"),
                );
                let mut want: Vec<u64> = fx
                    .db
                    .find_nodes_by_property_at("Person", key, value, day(d), now)
                    .expect("oracle")
                    .nodes
                    .iter()
                    .map(|n| n.id.as_u64())
                    .collect();
                want.sort_unstable();
                checked += 1;
                rows_total += want.len();
                if got != want {
                    mismatched += 1;
                    if mismatched <= 5 {
                        println!("MISMATCH day={d} {q}\n  aql   ={got:?}\n  oracle={want:?}");
                    }
                }
            }
        }
    }
    println!(
        "verify: queries={checked} oracle_rows={rows_total} mismatched_queries={mismatched} \
         nodes={node_count} first_id={:?}",
        fx.ids.first()
    );
}

/// Sorted `key=value` pairs of a property map, independent of map order.
fn props_line(props: &PropertyMap) -> String {
    let mut kv: Vec<String> = props.iter().map(|(k, v)| format!("{k:?}={v:?}")).collect();
    kv.sort_unstable();
    kv.join(",")
}

/// A result row without its wall-clock fields: entity id, version,
/// properties and projected columns.
fn row_line(r: &aletheiadb::query::QueryRow) -> String {
    let entity = match &r.entity {
        aletheiadb::query::executor::EntityResult::Node(n) => format!(
            "n{} v{} {}",
            n.id.as_u64(),
            n.current_version.as_u64(),
            props_line(&n.properties)
        ),
        other => format!("{other:?}"),
    };
    format!("{entity} {:?}", r.columns)
}

fn dump(fx: &Fixture, node_count: usize) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let now = time::now();
    let mut marks = fx.tx_marks.clone();
    marks.push(now);
    let mut h = DefaultHasher::new();
    let (mut reads, mut found) = (0_usize, 0_usize);
    for (m, &tt) in marks.iter().enumerate() {
        for d in 0..=LAST_DAY {
            for id in &fx.ids {
                let line = match fx.db.get_node_at_time(*id, day(d), tt) {
                    Ok(n) => {
                        found += 1;
                        format!(
                            "{m} {d} {} v{} {:?} {}",
                            id.as_u64(),
                            n.current_version.as_u64(),
                            n.label,
                            props_line(&n.properties)
                        )
                    }
                    Err(e) => format!("{m} {d} {} err {e}", id.as_u64()),
                };
                line.hash(&mut h);
                reads += 1;
            }
        }
    }
    let mut statements_run = 0_usize;
    let mut rows_total = 0_usize;
    for d in 0..=LAST_DAY {
        for probe in (0..node_count).step_by(25) {
            for q in statements(d, probe) {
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
        "dump: point_reads={reads} found={found} tx_marks={} statements={statements_run} \
         rows={rows_total} digest={:016x}",
        marks.len(),
        h.finish()
    );
}

#[cfg(feature = "cypher")]
fn explain(fx: &Fixture) {
    let t = day_micros(RENAME_DAY - 1);
    for q in [
        format!("FOR VALID_TIME AS OF '{t}' MATCH (n:Person) WHERE n.name = 'N25' RETURN n.age"),
        format!("FOR VALID_TIME AS OF '{t}' MATCH (n:Person) WHERE n.age = 25 RETURN n.name"),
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
    let mode = std::env::var("LEDGER_MODE").unwrap_or_else(|_| "run".to_owned());
    let fx = build_fixture(node_count);
    match mode.as_str() {
        "verify" => verify(&fx, node_count),
        "dump" => dump(&fx, node_count),
        "explain" => explain(&fx),
        _ => {
            let before = cache_counters(&fx.db);
            let sink = run_queries(&fx.db, node_count, iters);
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
