//! Ledger harness: current-state AQL `RETURN COUNT(*)` ("how many ...?") on
//! a production-shaped fixture.
//!
//! "How many people live in city X", "how many accounts are pending", "how
//! many people does Y know": an LLM caller asks for a count when it wants one
//! number, not the rows. Each statement goes through the public
//! [`AletheiaDB::execute_aql`] entry point (the MCP `query` tool's default
//! language). `docs/query-language-design.md` lowers `RETURN COUNT(*)` to
//! `QueryOp::Count`: one row with a `count` column.
//!
//! The fixture is the one `ledger_conjunctive_filter_workload` and
//! `ledger_order_limit_workload` use:
//!
//! - three labels (`Person` 85%, `Company` 10%, `Doc` 5%);
//! - property cardinality: `email` and `name` unique, `city` skewed over 20
//!   values, `status` 5 values with one dominant (`active` 60%), `age` an
//!   int with 80 values;
//! - null density: 30% of nodes never have a `city`, every 13th node later
//!   stores an explicit `null` city;
//! - type mix: every 41st node stores `age` as a `Float`;
//! - version skew: every 50th node has 60 versions, the rest 1 to 8;
//! - deletions (every 97th node) and valid-time retractions (every 89th);
//! - a second namespace (`agent_a`, every 11th node) for scoping checks;
//! - power-law `KNOWS` edges; equality indexes on `(Person, email)` and
//!   `(Person, city)`.
//!
//! Modes (`LEDGER_MODE`):
//!
//! - `run` (default): `LEDGER_QUERY_ITERS` rounds of the four workload
//!   statements inside `run_queries`, the function to profile with
//!   `--toggle-collect`. Prints the rows the caller received.
//! - `verify`: for every workload statement, the answer must be one row whose
//!   `count` equals (a) an independent Rust count over every node's current
//!   state and (b) the number of rows the same statement returns with
//!   `RETURN n`. Prints the mismatch count.
//! - `dump`: prints a digest of the rows of every workload and edge-case
//!   statement (`COUNT(n)`, `COUNT(n.prop)` over nulls and absent keys, empty
//!   matches, `SKIP`/`LIMIT` after a count, `AS OF`, deleted, retracted and
//!   namespaced nodes) under three namespace scopes.
//! - `explain`: prints the physical plan of every workload statement.
//!
//! ```text
//! cargo build --profile bench --example ledger_count_workload
//! LEDGER_MODE=verify  target/release/examples/ledger_count_workload
//! LEDGER_MODE=explain target/release/examples/ledger_count_workload
//! valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger.cg \
//!     target/release/examples/ledger_count_workload
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 5000), `LEDGER_QUERY_ITERS` (default 20),
//! `LEDGER_ONLY` (`0`..`3`: run one workload statement only).
//! Baselines and results: `docs/performance/ledger/count.md`.

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::namespace::{Namespace, NamespaceScope};
use aletheiadb::core::temporal::time;
use aletheiadb::prelude::*;
use aletheiadb::query::QueryRow;
use aletheiadb::query::executor::EntityResult;

const STATUSES: [&str; 5] = ["active", "pending", "suspended", "closed", "review"];
const AGENT_NS: &str = "agent_a";

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn label_of(i: usize) -> &'static str {
    match i % 20 {
        0 | 1 => "Company",
        2 => "Doc",
        _ => "Person",
    }
}

fn versions_of(i: usize) -> usize {
    if i.is_multiple_of(50) { 60 } else { i % 8 }
}

/// Skewed city: `city0` gets the most nodes, `city19` the fewest.
fn city_of(i: usize) -> Option<String> {
    if i % 10 < 3 {
        return None;
    }
    let u = ((i.wrapping_mul(2_654_435_761)) % 10_000) as f64 / 10_000.0;
    Some(format!("city{}", (20.0 * u * u) as usize))
}

fn status_of(i: usize, v: usize) -> &'static str {
    let k = (i * 7 + v * 3) % 10;
    if k < 6 { STATUSES[0] } else { STATUSES[k - 5] }
}

fn age_value(i: usize, v: usize) -> PropertyValue {
    let age = ((i + v * 3) % 80) as i64;
    if i.is_multiple_of(41) {
        PropertyValue::Float(age as f64)
    } else {
        PropertyValue::Int(age)
    }
}

struct Fixture {
    db: AletheiaDB,
    ids: Vec<NodeId>,
    _dir: tempfile::TempDir,
}

fn build_fixture(node_count: usize) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("ledger-count-")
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
    db.create_namespace(AGENT_NS, None).expect("namespace");
    db.property_index("Person", "email")
        .enable()
        .expect("email index");
    db.property_index("Person", "city")
        .enable()
        .expect("city index");

    let mut ids = Vec::with_capacity(node_count);
    for i in 0..node_count {
        let mut props = PropertyMapBuilder::new()
            .insert("name", format!("N{i}"))
            .insert("email", format!("u{i}@ex.org"))
            .insert("status", status_of(i, 0))
            .insert("verified", i % 3 != 0)
            .insert("age", age_value(i, 0));
        if let Some(c) = city_of(i) {
            props = props.insert("city", c);
        }
        let id = if i.is_multiple_of(11) {
            db.create_node_in_namespace(label_of(i), props.build(), AGENT_NS)
        } else {
            db.create_node(label_of(i), props.build())
        };
        ids.push(id.expect("create node"));
    }

    // Updates in rounds so version counts are skewed per node.
    for v in 1..=60 {
        for (i, id) in ids.iter().enumerate() {
            if v > versions_of(i) {
                continue;
            }
            let mut props = PropertyMapBuilder::new()
                .insert("age", age_value(i, v))
                .insert("status", status_of(i, v));
            if v == 2 && i.is_multiple_of(13) {
                props = props.insert("city", PropertyValue::Null);
            }
            if v == 3 && i.is_multiple_of(7) {
                props = props.insert("verified", !i.is_multiple_of(3));
            }
            db.update_node_with_valid_time(*id, props.build(), None)
                .expect("update node");
        }
    }

    // Power-law out-edges: targets drawn as n * u^3 (hubs at low ids).
    let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
    for (i, src) in ids.iter().enumerate() {
        if i.is_multiple_of(97) || i.is_multiple_of(89) {
            continue;
        }
        for _ in 0..4 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let u = (rng % 10_000) as f64 / 10_000.0;
            let t = ((node_count as f64) * u * u * u) as usize;
            if t != i && !t.is_multiple_of(97) && !t.is_multiple_of(89) {
                db.create_edge(*src, ids[t], "KNOWS", PropertyMapBuilder::new().build())
                    .expect("create edge");
            }
        }
    }

    for (i, id) in ids.iter().enumerate() {
        if i.is_multiple_of(97) {
            db.delete_node_with_valid_time(*id, None)
                .expect("delete node");
        } else if i.is_multiple_of(89) {
            db.retract_node(*id, time::now()).expect("retract node");
        }
    }

    Fixture { db, ids, _dir: dir }
}

/// The four workload statements for one probe index.
///
/// 0. every `Person` ("how many people are there");
/// 1. an indexed `city` equality ("how many people live in city X");
/// 2. an unindexed `status` equality, 60% of nodes ("how many are active");
/// 3. one person's out-neighbours ("how many people does Y know").
fn statements(probe: usize) -> [String; 4] {
    let [a, b, c, d] = row_statements(probe);
    [a, b, c, d].map(|q| q.replace("RETURN n", "RETURN COUNT(*)"))
}

/// The workload statements with `RETURN n`: the rows a count counts.
fn row_statements(probe: usize) -> [String; 4] {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    [
        "MATCH (n:Person) RETURN n".to_owned(),
        format!("MATCH (n:Person) WHERE n.city = '{city}' RETURN n"),
        format!(
            "MATCH (n:Person) WHERE n.status = '{}' RETURN n",
            STATUSES[probe % 2]
        ),
        format!("MATCH (m:Person {{email: 'u{probe}@ex.org'}})-[:KNOWS]->(n) RETURN n"),
    ]
}

/// Edge-case statements for the equivalence digest.
fn edge_statements(probe: usize) -> Vec<String> {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let mut out: Vec<String> = statements(probe).into();
    out.extend([
        "MATCH (n:Person) RETURN COUNT(n)".to_owned(),
        "MATCH (n:Person) RETURN COUNT(n.city)".to_owned(),
        "MATCH (n:Person) RETURN COUNT(n.missing)".to_owned(),
        "MATCH (n:Person) WHERE n.city = null RETURN COUNT(*)".to_owned(),
        "MATCH (n:Person) WHERE n.city IS NULL RETURN COUNT(*)".to_owned(),
        format!("MATCH (n:Person) WHERE n.city = '{city}' RETURN COUNT(n.city)"),
        format!(
            "MATCH (n:Person) WHERE n.age > {} RETURN COUNT(*)",
            probe % 80
        ),
        format!(
            "MATCH (n:Person) WHERE n.age = {}.0 RETURN COUNT(*)",
            probe % 80
        ),
        format!("MATCH (n:Person) WHERE n.email = 'u{probe}@ex.org' RETURN COUNT(*)"),
        "MATCH (n:Person) WHERE n.email = 'nobody' RETURN COUNT(*)".to_owned(),
        "MATCH (n:Nope) RETURN COUNT(*)".to_owned(),
        "MATCH (n:Company) RETURN COUNT(*)".to_owned(),
        "MATCH (n) RETURN COUNT(*)".to_owned(),
        "MATCH (n:Person) RETURN COUNT(*) LIMIT 5".to_owned(),
        "MATCH (n:Person) RETURN COUNT(*) SKIP 1".to_owned(),
        "MATCH (n:Person) RETURN DISTINCT COUNT(*)".to_owned(),
        "MATCH (n:Person) RETURN COUNT(*) ORDER BY n.age".to_owned(),
        format!("MATCH (n:Person)-[:KNOWS]->(f) WHERE n.city = '{city}' RETURN COUNT(*)"),
        "MATCH (n:Person)-[:KNOWS*1..2]->(f:Person) WHERE n.email = 'u3@ex.org' RETURN COUNT(*)"
            .to_owned(),
        "AS OF '2000-01-01T00:00:00Z' MATCH (n:Person) RETURN COUNT(*)".to_owned(),
        "AS OF '2100-01-01T00:00:00Z' MATCH (n:Person) RETURN COUNT(*)".to_owned(),
        format!(
            "AS OF '2100-01-01T00:00:00Z' MATCH (n:Person) WHERE n.city = '{city}' RETURN COUNT(*)"
        ),
        // The row forms the counts count.
        format!("MATCH (n:Person) WHERE n.age > {} RETURN n", probe % 80),
        "MATCH (n:Person) WHERE n.city IS NULL RETURN n.name".to_owned(),
    ]);
    out
}

/// Rows returned by the workload statements (what the caller had to read).
#[derive(Debug, Default, Clone, Copy)]
struct Work {
    rows: u64,
}

// Not inlined, so `--toggle-collect='*run_queries*'` always finds it.
#[inline(never)]
fn run_queries(db: &AletheiaDB, node_count: usize, iters: usize, only: Option<usize>) -> Work {
    let mut work = Work::default();
    for i in 0..iters {
        let probe = (i * 37 + 3) % node_count;
        for (k, q) in statements(probe).into_iter().enumerate() {
            if only.is_some_and(|o| o != k) {
                continue;
            }
            let rows = db
                .execute_aql(&q)
                .and_then(|r| r.collect_all())
                .expect("execute_aql");
            work.rows += rows.len() as u64;
        }
    }
    work
}

fn text(p: &PropertyMap, k: &str) -> Option<String> {
    match p.get(k) {
        Some(PropertyValue::String(s)) => Some(s.as_ref().to_owned()),
        _ => None,
    }
}

/// Independent oracle: the four counts, from every live node's current state
/// (unscoped `execute_aql` reads every namespace).
fn oracle(fx: &Fixture, probe: usize) -> [i64; 4] {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let status = STATUSES[probe % 2];
    let mut counts = [0_i64; 4];
    for (i, id) in fx.ids.iter().enumerate() {
        let Ok(n) = fx.db.get_node(*id) else { continue };
        if label_of(i) != "Person" {
            continue;
        }
        let p = &n.properties;
        counts[0] += 1;
        if text(p, "city").as_deref() == Some(city.as_str()) {
            counts[1] += 1;
        }
        if text(p, "status").as_deref() == Some(status) {
            counts[2] += 1;
        }
    }
    if let Some(src) = fx.ids.get(probe)
        && fx.db.get_node(*src).is_ok()
        && label_of(probe) == "Person"
    {
        for e in fx.db.get_outgoing_edges(*src) {
            let Ok(edge) = fx.db.get_edge(e) else {
                continue;
            };
            if fx.db.get_node(edge.target).is_ok() {
                counts[3] += 1;
            }
        }
    }
    counts
}

/// The `count` column of a one-row answer, or `None` for any other shape.
fn count_of(rows: &[QueryRow]) -> Option<i64> {
    let [row] = rows else { return None };
    row.columns
        .as_ref()?
        .iter()
        .find(|(k, _)| k == "count")
        .and_then(|(_, v)| match v {
            PropertyValue::Int(i) => Some(*i),
            _ => None,
        })
}

fn verify(fx: &Fixture, node_count: usize) {
    let mut checked = 0_usize;
    let mut mismatched = 0_usize;
    // `RETURN n` row counts that disagree with the oracle: a broken oracle
    // or fixture, not a broken count.
    let mut rows_disagree = 0_usize;
    let probes: Vec<usize> = (0..node_count)
        .step_by((node_count / 60).max(1))
        .chain([1, 11, 13, 41, 89, 97, 194])
        .filter(|p| *p < node_count)
        .collect();
    for &probe in &probes {
        let want = oracle(fx, probe);
        for (k, (q, rq)) in statements(probe)
            .iter()
            .zip(row_statements(probe).iter())
            .enumerate()
        {
            let rows = fx
                .db
                .execute_aql(q)
                .and_then(|r| r.collect_all())
                .expect("execute_aql");
            let row_count = fx
                .db
                .execute_aql(rq)
                .and_then(|r| r.collect_all())
                .expect("execute_aql rows")
                .len() as i64;
            let got = count_of(&rows);
            checked += 1;
            if row_count != want[k] {
                rows_disagree += 1;
                if std::env::var("LEDGER_DEBUG").is_ok() {
                    println!("ROWS {rq} rows={row_count} oracle={}", want[k]);
                }
            }
            if got != Some(want[k]) || row_count != want[k] {
                mismatched += 1;
                if mismatched <= 5 {
                    println!(
                        "MISMATCH {q}\n  answer rows={} count={got:?} oracle={} \
                         `RETURN n` rows={row_count}",
                        rows.len(),
                        want[k]
                    );
                }
            }
        }
    }
    println!(
        "verify: queries={checked} mismatched_queries={mismatched} \
         row_oracle_disagreements={rows_disagree} nodes={node_count}"
    );
}

/// Sorted `key=value` pairs of a property map, independent of map order.
fn props_line(props: &PropertyMap) -> String {
    let mut kv: Vec<String> = props.iter().map(|(k, v)| format!("{k:?}={v:?}")).collect();
    kv.sort_unstable();
    kv.join(",")
}

/// A result row without wall-clock fields: entity id, version, properties
/// and projected columns.
fn row_line(r: &QueryRow) -> String {
    let entity = match &r.entity {
        EntityResult::Node(n) => format!(
            "n{} v{} {}",
            n.id.as_u64(),
            n.current_version.as_u64(),
            props_line(&n.properties)
        ),
        other => format!("{other:?}"),
    };
    let mut cols: Vec<String> = r
        .columns
        .iter()
        .flatten()
        .map(|(k, v)| format!("{k}={v:?}"))
        .collect();
    cols.sort_unstable();
    format!("{entity} {cols:?}")
}

/// Runs `q` under `scope` and returns its rows as sorted lines (the row
/// multiset: none of these statements orders its rows).
fn result_lines(
    fx: &Fixture,
    q: &str,
    scope: Option<&NamespaceScope>,
) -> std::result::Result<Vec<String>, String> {
    let res = match scope {
        None => fx.db.execute_aql(q),
        Some(s) => fx.db.execute_aql_scoped(q, s.clone()),
    }
    .and_then(|r| r.collect_all());
    match res {
        Ok(rows) => {
            let mut lines: Vec<String> = rows.iter().map(row_line).collect();
            lines.sort_unstable();
            Ok(lines)
        }
        Err(e) => Err(format!("err {e}")),
    }
}

/// Prints two digests: one over the `COUNT` statements and one over the row
/// statements (a count fix must leave the second unchanged). For every
/// statement that ends in `RETURN COUNT(*)`, also checks under each scope
/// that the count is one row equal to the number of rows `RETURN n` returns.
fn dump(fx: &Fixture, node_count: usize) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut count_h = DefaultHasher::new();
    let mut rows_h = DefaultHasher::new();
    let mut statements_run = 0_usize;
    let mut rows_total = 0_usize;
    let mut errors = 0_usize;
    let mut counts_checked = 0_usize;
    let mut count_mismatches = 0_usize;
    let agent = Namespace::new(AGENT_NS).expect("ns");
    let scopes = [
        ("default", None),
        ("agent", Some(NamespaceScope::Single(agent))),
        ("all", Some(NamespaceScope::All)),
    ];
    let verbose = std::env::var("LEDGER_DUMP_VERBOSE").is_ok();
    for probe in (0..node_count).step_by((node_count / 40).max(1)) {
        for q in edge_statements(probe) {
            for (name, scope) in &scopes {
                let lines = result_lines(fx, &q, scope.as_ref()).unwrap_or_else(|e| {
                    errors += 1;
                    vec![e]
                });
                if verbose {
                    println!("{name} {q}\n  {}", lines.join("\n  "));
                }
                if let Some(head) = q.strip_suffix("RETURN COUNT(*)") {
                    let rows = result_lines(fx, &format!("{head}RETURN n"), scope.as_ref())
                        .map_or(0, |l| l.len());
                    let want = format!("Null [\"count=Int({rows})\"]");
                    counts_checked += 1;
                    if lines != [want] {
                        count_mismatches += 1;
                    }
                }
                rows_total += lines.len();
                statements_run += 1;
                let h = if q.contains("COUNT(") {
                    &mut count_h
                } else {
                    &mut rows_h
                };
                (name, &q, lines).hash(h);
            }
        }
    }
    println!(
        "dump: statements={statements_run} rows={rows_total} errors={errors} \
         count_checks={counts_checked} count_mismatches={count_mismatches} \
         count_digest={:016x} rows_digest={:016x}",
        count_h.finish(),
        rows_h.finish()
    );
}

/// The physical plan of every workload statement. The
/// plan comes from a planner without statistics: its shape, not its costs.
fn explain() {
    use aletheiadb::query::planner::{QueryPlanner, Statistics};
    use aletheiadb::storage::CurrentStorage;
    use std::sync::Arc;
    let planner = QueryPlanner::new(Arc::new(Statistics::new()), Arc::new(CurrentStorage::new()));
    for q in statements(3) {
        let query = aletheiadb::query::parse_query(&q).expect("parse");
        println!("-- {q}");
        match planner.plan(query) {
            Ok(plan) => println!("{}", plan.explain()),
            Err(e) => println!("err {e}"),
        }
    }
}

fn main() {
    let node_count = env_usize("LEDGER_NODES", 5_000);
    let iters = env_usize("LEDGER_QUERY_ITERS", 20);
    let mode = std::env::var("LEDGER_MODE").unwrap_or_else(|_| "run".to_owned());
    let fx = build_fixture(node_count);
    match mode.as_str() {
        "verify" => verify(&fx, node_count),
        "dump" => dump(&fx, node_count),
        "explain" => explain(),
        _ => {
            let only = std::env::var("LEDGER_ONLY")
                .ok()
                .and_then(|s| s.parse().ok());
            let work = run_queries(&fx.db, node_count, iters, only);
            println!("rows={} nodes={node_count} iters={iters}", work.rows);
        }
    }
}
