//! Ledger harness: current-state AQL `WHERE` with an equality conjunct
//! (`n.k = v AND <other predicate>`) on a production-shaped fixture.
//!
//! The query shape is the one an LLM caller writes when it narrows a lookup:
//! "people in city X older than 40", "the verified account with email E".
//! Each statement goes through the public [`AletheiaDB::execute_aql`] entry
//! point (the MCP `query` tool's default language) and re-parses and
//! re-plans on every call.
//!
//! The fixture is skewed on purpose, because the planner and the scans behave
//! differently on real data than on ten uniform nodes:
//!
//! - three labels (`Person` 85%, `Company` 10%, `Doc` 5%);
//! - property cardinality: `email` and `name` unique, `city` skewed over 20
//!   values (`city0` is the most common), `status` 5 values with one dominant
//!   (`active` 60%), `verified` a bool, `age` an int;
//! - null density: 30% of nodes never have a `city`, and every 13th node later
//!   stores an explicit `null` city;
//! - type mix: every 41st node stores `age` as a `Float` (`Int`/`Float`
//!   equality is exercised);
//! - version skew: every 50th node has 60 versions, the rest 1 to 8;
//! - deletions (every 97th node) and valid-time retractions (every 89th);
//! - a second namespace (`agent_a`, every 11th node) for scoping checks;
//! - degree skew: power-law `KNOWS` edges (hubs and leaves);
//! - opt-in equality indexes on `(Person, email)` and `(Person, city)`;
//!   `status` is not indexed, so its equality falls back to the label scan.
//!
//! Modes (`LEDGER_MODE`):
//!
//! - `run` (default): `LEDGER_QUERY_ITERS` rounds of the four workload
//!   statements inside `run_queries`, the function to profile with
//!   `--toggle-collect`. Prints the scan work counters.
//! - `verify`: compares every workload statement, sorted by node id, against
//!   an independent oracle (a Rust filter over every node's current state with
//!   openCypher three-valued `AND`) and prints the mismatch count.
//! - `dump`: prints a digest of the full sorted rows of every workload and
//!   edge-case statement (null, `Float`, `Int`/`Float`, several equalities,
//!   `NOT`, `OR`, `ORDER BY` with a tiebreaker, `LIMIT`, deleted, retracted
//!   and namespaced nodes) under three namespace scopes, plus the Cypher
//!   forms. Two builds that print the same digest returned the same results.
//! - `explain` (needs `--features cypher`): prints `EXPLAIN` and `PROFILE`
//!   for the workload statements through the shared planner.
//!
//! ```text
//! cargo build --profile bench --features cypher --example ledger_conjunctive_filter_workload
//! LEDGER_MODE=verify  target/release/examples/ledger_conjunctive_filter_workload
//! LEDGER_MODE=explain target/release/examples/ledger_conjunctive_filter_workload
//! valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger.cg \
//!     target/release/examples/ledger_conjunctive_filter_workload
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 5000), `LEDGER_QUERY_ITERS` (default 50),
//! `LEDGER_ONLY` (`0`..`3`: run one workload statement only), `LEDGER_SET`
//! (`and`, the default, or `order`: the same lookups with the indexed or more
//! selective equality written after an unindexed one).
//! Baselines and results: `docs/performance/ledger/conjunctive-filter.md`.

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
        .prefix("ledger-conj-")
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
fn statements(probe: usize) -> [String; 4] {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    [
        format!("MATCH (n:Person) WHERE n.city = '{city}' AND n.age > 40 RETURN n.name"),
        format!(
            "MATCH (n:Person) WHERE n.email = 'u{probe}@ex.org' AND n.verified = true \
             RETURN n.name"
        ),
        format!(
            "MATCH (n:Person) WHERE n.age >= {} AND n.status = 'pending' RETURN n.name",
            probe % 80
        ),
        format!("MATCH (n:Person) WHERE n.email = 'u{probe}@ex.org' RETURN n.name"),
    ]
}

/// The `order` workload (`LEDGER_SET=order`): the same lookups with the
/// indexed or more selective equality written second. An LLM caller writes
/// conjuncts in whatever order the question came in.
///
/// 0. unindexed `status` first, unique indexed `email` second;
/// 1. unindexed `verified` first, indexed `city` second;
/// 2. both indexed, the low-cardinality `city` first, unique `email` second;
/// 3. three conjuncts, the only indexed one last.
fn order_statements(probe: usize) -> [String; 4] {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    [
        format!(
            "MATCH (n:Person) WHERE n.status = 'pending' AND n.email = 'u{probe}@ex.org' \
             RETURN n.name"
        ),
        format!("MATCH (n:Person) WHERE n.verified = true AND n.city = '{city}' RETURN n.name"),
        format!(
            "MATCH (n:Person) WHERE n.city = '{city}' AND n.email = 'u{probe}@ex.org' \
             RETURN n.name"
        ),
        format!(
            "MATCH (n:Person) WHERE n.status = 'active' AND n.verified = true \
             AND n.email = 'u{probe}@ex.org' RETURN n.name"
        ),
    ]
}

/// The workload statements of the set named by `LEDGER_SET`.
fn workload_statements(set: &str, probe: usize) -> [String; 4] {
    if set == "order" {
        order_statements(probe)
    } else {
        statements(probe)
    }
}

/// Edge-case statements for the equivalence digest.
fn edge_statements(probe: usize) -> Vec<String> {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let mut out: Vec<String> = statements(probe).into();
    out.extend(order_statements(probe));
    out.extend([
        "MATCH (n:Person) WHERE n.status = 'pending' AND n.email = 'nobody' RETURN n".to_owned(),
        "MATCH (n:Person) WHERE n.verified = true AND n.city = null RETURN n".to_owned(),
        format!("MATCH (n:Person) WHERE n.city = '{city}' AND n.city = 'city0' RETURN n"),
        format!(
            "MATCH (n:Person) WHERE n.age = {}.0 AND n.email = 'u{probe}@ex.org' RETURN n",
            probe % 80
        ),
        format!(
            "MATCH (n:Person) WHERE n.city = '{city}' AND n.email = 'u{probe}@ex.org' \
             AND n.status = 'active' RETURN n"
        ),
        format!(
            "MATCH (n:Person) WHERE n.status = 'active' AND n.city = '{city}' \
             AND NOT n.verified = true RETURN n"
        ),
        format!(
            "MATCH (n:Company) WHERE n.status = 'active' AND n.email = 'u{probe}@ex.org' RETURN n"
        ),
        format!(
            "MATCH (n:Person) WHERE n.verified = true AND n.city = '{city}' RETURN n.name, n.age \
             ORDER BY n.age DESC, n.name ASC LIMIT 7"
        ),
    ]);
    out.extend([
        format!("MATCH (n:Person) WHERE n.city = '{city}' AND n.age > 40 AND n.verified = false RETURN n"),
        format!("MATCH (n:Person) WHERE n.age > 40 AND n.city = '{city}' RETURN n"),
        format!("MATCH (n:Person) WHERE n.city = '{city}' AND n.status = 'active' RETURN n"),
        format!("MATCH (n:Person) WHERE n.status = 'active' AND n.city = '{city}' RETURN n"),
        format!("MATCH (n:Person) WHERE n.city = '{city}' AND NOT n.status = 'active' RETURN n"),
        format!(
            "MATCH (n:Person) WHERE n.city = '{city}' AND (n.age < 10 OR n.verified = false) \
             RETURN n"
        ),
        "MATCH (n:Person) WHERE n.city = null AND n.age > 10 RETURN n".to_owned(),
        format!("MATCH (n:Person) WHERE n.city = '{city}' AND n.missing > 1 RETURN n"),
        format!("MATCH (n:Person) WHERE n.city = '{city}' AND n.city IS NOT NULL RETURN n"),
        "MATCH (n:Person) WHERE n.city IS NULL AND n.status = 'pending' RETURN n".to_owned(),
        format!("MATCH (n:Person) WHERE n.age = {}.0 AND n.verified = true RETURN n", probe % 80),
        format!("MATCH (n:Person) WHERE n.age = {} AND n.verified = true RETURN n", probe % 80),
        "MATCH (n:Person) WHERE n.age = 0 AND n.age = 0.0 RETURN n".to_owned(),
        format!("MATCH (n:Person) WHERE n.email = 'u{probe}@ex.org' AND n.email = 'u{probe}@ex.org' RETURN n"),
        "MATCH (n:Person) WHERE n.email = 'nobody' AND n.age > 1 RETURN n".to_owned(),
        "MATCH (n:Company) WHERE n.status = 'active' AND n.age < 40 RETURN n".to_owned(),
        "MATCH (n:Nope) WHERE n.status = 'active' AND n.age < 40 RETURN n".to_owned(),
        format!(
            "MATCH (n:Person) WHERE n.city = '{city}' AND n.age > 5 RETURN n.name, n.age \
             ORDER BY n.age DESC, n.name ASC LIMIT 7"
        ),
        "MATCH (n:Person) WHERE n.status = 'pending' AND n.verified = true RETURN n \
         ORDER BY n.email ASC LIMIT 5"
            .to_owned(),
        format!(
            "MATCH (n:Person) WHERE n.city = '{city}' AND n.age > 5 RETURN count(n) AS c"
        ),
    ]);
    out
}

/// Rows returned by the workload statements (a sink, and a cheap sanity
/// check that two builds did the same work).
#[derive(Debug, Default, Clone, Copy)]
struct Work {
    rows: u64,
}

// Not inlined, so `--toggle-collect='*run_queries*'` always finds it.
#[inline(never)]
fn run_queries(
    db: &AletheiaDB,
    set: &str,
    node_count: usize,
    iters: usize,
    only: Option<usize>,
) -> Work {
    let mut work = Work::default();
    for i in 0..iters {
        let probe = (i * 37 + 3) % node_count;
        for (k, q) in workload_statements(set, probe).into_iter().enumerate() {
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

fn node_ids_of(rows: &[QueryRow]) -> Vec<u64> {
    let mut out: Vec<u64> = rows
        .iter()
        .filter_map(|r| match &r.entity {
            EntityResult::Node(n) => Some(n.id.as_u64()),
            _ => None,
        })
        .collect();
    out.sort_unstable();
    out
}

/// openCypher comparison of a stored value with a literal: `None` is null.
fn cmp_num(v: &PropertyValue, lit: f64) -> Option<std::cmp::Ordering> {
    match v {
        PropertyValue::Int(i) => (*i as f64).partial_cmp(&lit),
        PropertyValue::Float(f) => f.partial_cmp(&lit),
        _ => None,
    }
}

fn eq_str(p: &PropertyMap, k: &str, lit: &str) -> Option<bool> {
    match p.get(k) {
        Some(PropertyValue::String(s)) => Some(s.as_ref() == lit),
        Some(PropertyValue::Null) | None => None,
        Some(_) => Some(false),
    }
}

fn and3(a: Option<bool>, b: Option<bool>) -> bool {
    a == Some(true) && b == Some(true)
}

/// Independent oracle for the four workload statements: every live `Person`
/// (unscoped `execute_aql` reads every namespace), filtered in Rust with
/// three-valued `AND`.
fn oracle(fx: &Fixture, probe: usize) -> [Vec<u64>; 4] {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let email = format!("u{probe}@ex.org");
    let lo = (probe % 80) as f64;
    let mut out: [Vec<u64>; 4] = Default::default();
    for (i, id) in fx.ids.iter().enumerate() {
        let Ok(n) = fx.db.get_node(*id) else { continue };
        if label_of(i) != "Person" {
            continue;
        }
        let p = &n.properties;
        let age = p.get("age");
        if and3(
            eq_str(p, "city", &city),
            age.and_then(|a| cmp_num(a, 40.0)).map(|o| o.is_gt()),
        ) {
            out[0].push(id.as_u64());
        }
        let verified = match p.get("verified") {
            Some(PropertyValue::Bool(b)) => Some(*b),
            _ => None,
        };
        if and3(eq_str(p, "email", &email), verified) {
            out[1].push(id.as_u64());
        }
        if and3(
            age.and_then(|a| cmp_num(a, lo)).map(|o| o.is_ge()),
            eq_str(p, "status", "pending"),
        ) {
            out[2].push(id.as_u64());
        }
        if eq_str(p, "email", &email) == Some(true) {
            out[3].push(id.as_u64());
        }
    }
    for v in &mut out {
        v.sort_unstable();
    }
    out
}

/// Independent oracle for the `order` set, in the same style as [`oracle`].
fn order_oracle(fx: &Fixture, probe: usize) -> [Vec<u64>; 4] {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let email = format!("u{probe}@ex.org");
    let mut out: [Vec<u64>; 4] = Default::default();
    for (i, id) in fx.ids.iter().enumerate() {
        let Ok(n) = fx.db.get_node(*id) else { continue };
        if label_of(i) != "Person" {
            continue;
        }
        let p = &n.properties;
        let verified = match p.get("verified") {
            Some(PropertyValue::Bool(b)) => Some(*b),
            Some(PropertyValue::Null) | None => None,
            Some(_) => Some(false),
        };
        let email_eq = eq_str(p, "email", &email);
        if and3(eq_str(p, "status", "pending"), email_eq) {
            out[0].push(id.as_u64());
        }
        if and3(verified, eq_str(p, "city", &city)) {
            out[1].push(id.as_u64());
        }
        if and3(eq_str(p, "city", &city), email_eq) {
            out[2].push(id.as_u64());
        }
        if and3(eq_str(p, "status", "active"), verified) && email_eq == Some(true) {
            out[3].push(id.as_u64());
        }
    }
    for v in &mut out {
        v.sort_unstable();
    }
    out
}

fn verify(fx: &Fixture, node_count: usize) {
    let mut checked = 0_usize;
    let mut mismatched = 0_usize;
    let mut rows_total = 0_usize;
    let probes: Vec<usize> = (0..node_count)
        .step_by((node_count / 60).max(1))
        .chain([1, 11, 13, 41, 89, 97, 194])
        .filter(|p| *p < node_count)
        .collect();
    for &probe in &probes {
        let sets = [
            (statements(probe), oracle(fx, probe)),
            (order_statements(probe), order_oracle(fx, probe)),
        ];
        for (q, want) in sets.iter().flat_map(|(qs, ws)| qs.iter().zip(ws.iter())) {
            let got = node_ids_of(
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
                    println!("MISMATCH {q}\n  aql   ={got:?}\n  oracle={want:?}");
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
    format!("{entity} {:?}", r.columns)
}

fn rows_digest_line(rows: &[QueryRow], ordered: bool) -> Vec<String> {
    let mut lines: Vec<String> = rows.iter().map(row_line).collect();
    if !ordered {
        lines.sort_unstable();
    }
    lines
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
    for probe in (0..node_count).step_by((node_count / 40).max(1)) {
        for q in edge_statements(probe) {
            let ordered = q.contains("ORDER BY");
            for (name, scope) in &scopes {
                let res = match scope {
                    None => fx.db.execute_aql(&q),
                    Some(s) => fx.db.execute_aql_scoped(&q, s.clone()),
                }
                .and_then(|r| r.collect_all());
                let lines = match res {
                    Ok(rows) => rows_digest_line(&rows, ordered),
                    Err(e) => {
                        errors += 1;
                        vec![format!("err {e}")]
                    }
                };
                rows_total += lines.len();
                statements_run += 1;
                (name, &q, lines).hash(&mut h);
            }
            #[cfg(feature = "cypher")]
            {
                let res = fx.db.execute_cypher(&q).and_then(|r| r.collect_all());
                let lines = match res {
                    Ok(rows) => rows_digest_line(&rows, ordered),
                    Err(e) => {
                        errors += 1;
                        vec![format!("err {e}")]
                    }
                };
                rows_total += lines.len();
                statements_run += 1;
                ("cypher", &q, lines).hash(&mut h);
            }
        }
    }
    println!(
        "dump: statements={statements_run} rows={rows_total} errors={errors} digest={:016x}",
        h.finish()
    );
}

#[cfg(feature = "cypher")]
fn explain(fx: &Fixture) {
    for q in statements(3).into_iter().chain(order_statements(3)) {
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
    let node_count = env_usize("LEDGER_NODES", 5_000);
    let iters = env_usize("LEDGER_QUERY_ITERS", 50);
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
            let set = std::env::var("LEDGER_SET").unwrap_or_else(|_| "and".to_owned());
            let work = run_queries(&fx.db, &set, node_count, iters, only);
            println!(
                "rows={} set={set} nodes={node_count} iters={iters}",
                work.rows
            );
        }
    }
}
