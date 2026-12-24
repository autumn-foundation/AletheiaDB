//! Ledger harness: single-variable Cypher aggregation (`count`, `avg`, `min`,
//! `max`, `count(DISTINCT ..)`, implicit `GROUP BY`) on a production-shaped
//! fixture.
//!
//! "How many people per city", "average age by status", "how many different
//! cities": a caller asks for a small summary of many rows. Each statement
//! goes through the public [`AletheiaDB::execute_cypher`] entry point and
//! lowers to `QueryOp::Aggregate`, whose iterator reads every matched row and
//! returns one row per group.
//!
//! The fixture is the one `ledger_order_limit_workload` uses:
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
//! - `run` (default): `LEDGER_QUERY_ITERS` rounds of the workload statements
//!   inside `run_queries`, the function to profile with `--toggle-collect`.
//! - `verify`: compares every workload statement, group by group, against an
//!   independent Rust aggregation over every node's current state and prints
//!   the mismatch count.
//! - `dump`: prints a digest of the rows, in order, of every workload and
//!   edge-case statement (null and absent keys, `Int`/`Float` keys that must
//!   share a group, one group per row, empty input, `DISTINCT` arguments,
//!   `collect`, `ORDER BY`/`LIMIT` over groups, `AS OF`, traversals, deleted,
//!   retracted and namespaced nodes) under three namespace scopes. Two builds
//!   that print the same digest returned the same rows in the same order.
//! - `explain`: prints `EXPLAIN` for the workload statements.
//!
//! ```text
//! cargo build --profile bench --features cypher --example ledger_aggregate_workload
//! LEDGER_MODE=verify  target/release/examples/ledger_aggregate_workload
//! LEDGER_MODE=explain target/release/examples/ledger_aggregate_workload
//! valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger.cg \
//!     target/release/examples/ledger_aggregate_workload
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 5000), `LEDGER_QUERY_ITERS` (default 20),
//! `LEDGER_ONLY` (`0`..`4`: run one workload statement only; `5` runs the
//! worst case for grouping, one group per row, which is not in the workload).
//! Baselines and results: `docs/performance/ledger/aggregate.md`.

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::namespace::{Namespace, NamespaceScope};
use aletheiadb::core::temporal::time;
use aletheiadb::prelude::*;
use aletheiadb::query::QueryRow;
use std::collections::{BTreeMap, BTreeSet};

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
        .prefix("ledger-agg-")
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

/// Statements in the workload mix. [`statements`] has one more, the worst
/// case, that only `LEDGER_ONLY=5` runs.
const WORKLOAD: usize = 5;

/// The workload statements for one probe index, then the worst case.
///
/// 0. people per city, the five biggest (about 21 groups, 40% null);
/// 1. people and average age per status (5 groups);
/// 2. a range filter, then two group keys (about 100 groups);
/// 3. how many different cities (one row, `DISTINCT` argument);
/// 4. the age summary of everyone (one row, no group key);
/// 5. the duplicate-email check: one group per row.
fn statements(probe: usize) -> [String; WORKLOAD + 1] {
    [
        "MATCH (n:Person) RETURN n.city AS city, count(*) AS people \
         ORDER BY people DESC, city ASC LIMIT 5"
            .to_owned(),
        "MATCH (n:Person) RETURN n.status AS status, count(*) AS people, avg(n.age) AS age"
            .to_owned(),
        format!(
            "MATCH (n:Person) WHERE n.age > {} RETURN n.city AS city, n.status AS status, \
             count(n) AS people",
            probe % 80
        ),
        "MATCH (n:Person) RETURN count(DISTINCT n.city) AS cities".to_owned(),
        "MATCH (n:Person) RETURN min(n.age) AS lo, max(n.age) AS hi, avg(n.age) AS age".to_owned(),
        "MATCH (n:Person) RETURN n.email AS email, count(*) AS people".to_owned(),
    ]
}

/// Edge-case statements for the equivalence digest.
fn edge_statements(probe: usize) -> Vec<String> {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let lo = probe % 80;
    let mut out: Vec<String> = statements(probe).into();
    out.extend([
        // `Int` and equal `Float` ages share a group; the first row names it.
        "MATCH (n:Person) RETURN n.age, count(*)".to_owned(),
        "MATCH (n) RETURN n.age, n.city, count(*), min(n.name), max(n.email)".to_owned(),
        "MATCH (n:Person) RETURN n.verified, n.status, sum(n.age), count(n.city)".to_owned(),
        "MATCH (n:Person) RETURN n.missing, count(*)".to_owned(),
        "MATCH (n:Person) RETURN n.missing, n.city, count(n.missing), sum(n.missing)".to_owned(),
        "MATCH (n:Person) RETURN n.city, n.city AS again, count(*)".to_owned(),
        "MATCH (n:Person) RETURN count(*), count(n), count(n.city), count(n.missing)".to_owned(),
        "MATCH (n:Person) RETURN count(DISTINCT n.age), sum(DISTINCT n.age), avg(DISTINCT n.age)"
            .to_owned(),
        "MATCH (n:Person) RETURN n.status, count(DISTINCT n.city), collect(DISTINCT n.verified)"
            .to_owned(),
        "MATCH (n:Doc) RETURN n.status, collect(n.name), collect(n.city)".to_owned(),
        "MATCH (n:Person) RETURN sum(n.name), avg(n.name), min(n.city), max(n.city)".to_owned(),
        "MATCH (n:Nope) RETURN n.city, count(*)".to_owned(),
        "MATCH (n:Nope) RETURN count(*), sum(n.age), min(n.age), collect(n.age)".to_owned(),
        format!("MATCH (n:Person) WHERE n.city = '{city}' RETURN n.status, count(*), avg(n.age)"),
        format!("MATCH (n:Person) WHERE n.email = 'u{probe}@ex.org' RETURN n.age, count(*)"),
        format!(
            "MATCH (n:Person) WHERE n.age > {lo} RETURN n.age, count(*) ORDER BY n.age LIMIT 7"
        ),
        "MATCH (n:Person) RETURN n.status, count(*) AS c ORDER BY c DESC SKIP 1 LIMIT 2".to_owned(),
        "MATCH (n:Person) RETURN DISTINCT count(*) AS c, n.verified".to_owned(),
        "MATCH (n:Person) AS OF TIMESTAMP '2100-01-01T00:00:00Z' RETURN n.city, count(*), avg(n.age)"
            .to_owned(),
        "MATCH (n:Person) AS OF TIMESTAMP '2000-01-01T00:00:00Z' RETURN n.city, count(*)".to_owned(),
    ]);
    out
}

/// Statements whose input order comes from adjacency lists, which are not in
/// the same order from run to run: the digest sorts their rows.
fn unordered_edge_statements(probe: usize) -> Vec<String> {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    vec![
        format!(
            "MATCH (:Person {{city: '{city}'}})-[:KNOWS]->(f) RETURN f.status, count(*), \
             max(f.name)"
        ),
        "MATCH (:Doc)-[:KNOWS]->(f:Person) RETURN f.city, count(DISTINCT f.status)".to_owned(),
    ]
}

/// Rows returned by the workload statements (a sink, and a cheap sanity
/// check that two builds did the same work).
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
            if only.map_or(k >= WORKLOAD, |o| o != k) {
                continue;
            }
            let rows = db
                .execute_cypher(&q)
                .and_then(|r| r.collect_all())
                .expect("execute_cypher");
            work.rows += rows.len() as u64;
        }
    }
    work
}

fn num(p: &PropertyMap, k: &str) -> Option<f64> {
    match p.get(k) {
        Some(PropertyValue::Int(i)) => Some(*i as f64),
        Some(PropertyValue::Float(f)) => Some(*f),
        _ => None,
    }
}

fn text(p: &PropertyMap, k: &str) -> Option<String> {
    match p.get(k) {
        Some(PropertyValue::String(s)) => Some(s.as_ref().to_owned()),
        _ => None,
    }
}

/// One answer column in a form both sides can build. Numbers are compared as
/// `f64`; every age is a whole number, so sums and averages are exact.
fn show_text(v: Option<&str>) -> String {
    v.map_or_else(|| "null".to_owned(), |s| format!("'{s}'"))
}

fn show_value(v: &PropertyValue) -> String {
    match v {
        PropertyValue::Null => "null".to_owned(),
        PropertyValue::Int(i) => format!("{:?}", *i as f64),
        PropertyValue::Float(f) => format!("{f:?}"),
        PropertyValue::String(s) => show_text(Some(s)),
        other => format!("{other:?}"),
    }
}

fn avg_of(ages: &[f64]) -> f64 {
    ages.iter().sum::<f64>() / ages.len() as f64
}

/// Independent oracle: the answer to every statement, from every live
/// `Person` (unscoped `execute_cypher` reads every namespace). Statement 0
/// keeps its order; the others are sorted.
fn oracle(fx: &Fixture, probe: usize) -> [Vec<String>; WORKLOAD + 1] {
    let lo = (probe % 80) as f64;
    let mut by_city: BTreeMap<Option<String>, usize> = BTreeMap::new();
    let mut by_status: BTreeMap<Option<String>, Vec<f64>> = BTreeMap::new();
    let mut by_both: BTreeMap<(Option<String>, Option<String>), usize> = BTreeMap::new();
    let mut by_email: BTreeMap<Option<String>, usize> = BTreeMap::new();
    let mut cities: BTreeSet<String> = BTreeSet::new();
    let mut ages: Vec<f64> = Vec::new();
    for (i, id) in fx.ids.iter().enumerate() {
        let Ok(n) = fx.db.get_node(*id) else { continue };
        if label_of(i) != "Person" {
            continue;
        }
        let p = &n.properties;
        let (city, status) = (text(p, "city"), text(p, "status"));
        let age = num(p, "age").expect("every fixture node has an age");
        *by_city.entry(city.clone()).or_default() += 1;
        by_status.entry(status.clone()).or_default().push(age);
        *by_email.entry(text(p, "email")).or_default() += 1;
        cities.extend(city.clone());
        ages.push(age);
        if age > lo {
            *by_both.entry((city, status)).or_default() += 1;
        }
    }
    let mut top: Vec<(Option<String>, usize)> = by_city.into_iter().collect();
    // `city ASC` puts null last.
    top.sort_by(|a, b| {
        (b.1.cmp(&a.1))
            .then_with(|| a.0.is_none().cmp(&b.0.is_none()))
            .then_with(|| a.0.cmp(&b.0))
    });
    let n = |c: usize| format!("{:?}", c as f64);
    let mut out = [
        top.iter()
            .take(5)
            .map(|(c, k)| format!("{}|{}", show_text(c.as_deref()), n(*k)))
            .collect(),
        by_status
            .iter()
            .map(|(s, a)| format!("{}|{}|{:?}", show_text(s.as_deref()), n(a.len()), avg_of(a)))
            .collect(),
        by_both
            .iter()
            .map(|((c, s), k)| {
                format!(
                    "{}|{}|{}",
                    show_text(c.as_deref()),
                    show_text(s.as_deref()),
                    n(*k)
                )
            })
            .collect(),
        vec![n(cities.len())],
        vec![format!(
            "{:?}|{:?}|{:?}",
            ages.iter().copied().fold(f64::INFINITY, f64::min),
            ages.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            avg_of(&ages)
        )],
        by_email
            .iter()
            .map(|(e, k)| format!("{}|{}", show_text(e.as_deref()), n(*k)))
            .collect::<Vec<String>>(),
    ];
    for rows in &mut out[1..] {
        rows.sort_unstable();
    }
    out
}

fn verify(fx: &Fixture, node_count: usize) {
    let mut checked = 0_usize;
    let mut mismatched = 0_usize;
    let mut rows_total = 0_usize;
    for probe in (0..node_count).step_by((node_count / 60).max(1)) {
        let want = oracle(fx, probe);
        for (k, q) in statements(probe).iter().enumerate() {
            let mut got: Vec<String> = fx
                .db
                .execute_cypher(q)
                .and_then(|r| r.collect_all())
                .expect("execute_cypher")
                .iter()
                .map(|r| {
                    let cols: Vec<String> = r
                        .columns
                        .iter()
                        .flatten()
                        .map(|(_, v)| show_value(v))
                        .collect();
                    cols.join("|")
                })
                .collect();
            if k != 0 {
                got.sort_unstable();
            }
            checked += 1;
            rows_total += got.len();
            if got != want[k] {
                mismatched += 1;
                if mismatched <= 5 {
                    println!("MISMATCH {q}\n  cypher={got:?}\n  oracle={:?}", want[k]);
                }
            }
        }
    }
    println!(
        "verify: queries={checked} rows={rows_total} mismatched_queries={mismatched} \
         nodes={node_count}"
    );
}

/// An aggregate row: its columns in `RETURN` order. The entity is part of
/// the line because a computed row must have none.
fn row_line(r: &QueryRow) -> String {
    format!("{:?} {:?}", r.entity, r.columns)
}

fn dump(fx: &Fixture, node_count: usize) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    let mut statements_run = 0_usize;
    let mut rows_total = 0_usize;
    let mut errors = 0_usize;
    let agent = Namespace::new(AGENT_NS).expect("ns");
    let scopes = [
        ("default", None),
        ("agent", Some(NamespaceScope::Single(agent))),
        ("all", Some(NamespaceScope::All)),
    ];
    let verbose = std::env::var("LEDGER_DUMP_VERBOSE").is_ok();
    for probe in (0..node_count).step_by((node_count / 40).max(1)) {
        let ordered = edge_statements(probe).into_iter().map(|q| (q, true));
        let unordered = unordered_edge_statements(probe)
            .into_iter()
            .map(|q| (q, false));
        for (q, ordered) in ordered.chain(unordered) {
            for (name, scope) in &scopes {
                let res = match scope {
                    None => fx.db.execute_cypher(&q),
                    Some(s) => fx.db.execute_cypher_scoped(&q, s.clone()),
                }
                .and_then(|r| r.collect_all());
                let mut lines: Vec<String> = match res {
                    Ok(rows) => rows.iter().map(row_line).collect(),
                    Err(e) => {
                        errors += 1;
                        vec![format!("err {e}")]
                    }
                };
                if !ordered {
                    lines.sort_unstable();
                }
                if verbose {
                    println!("{name} {q}\n  {}", lines.join("\n  "));
                }
                rows_total += lines.len();
                statements_run += 1;
                (name, &q, lines).hash(&mut h);
            }
        }
    }
    println!(
        "dump: statements={statements_run} rows={rows_total} errors={errors} digest={:016x}",
        h.finish()
    );
}

fn explain(fx: &Fixture) {
    for q in statements(3) {
        let rows = fx
            .db
            .execute_cypher(&format!("EXPLAIN {q}"))
            .and_then(|r| r.collect_all())
            .expect("explain");
        for (_, v) in rows.iter().flat_map(|r| r.columns.iter().flatten()) {
            println!("-- {q}\n{}", v.as_str().unwrap_or_default());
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
        "explain" => explain(&fx),
        _ => {
            let only = std::env::var("LEDGER_ONLY")
                .ok()
                .and_then(|s| s.parse().ok());
            let work = run_queries(&fx.db, node_count, iters, only);
            println!("rows={} nodes={node_count} iters={iters}", work.rows);
        }
    }
}
