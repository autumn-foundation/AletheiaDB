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
//! `LEDGER_ONLY` (`0`..`3`, and `4`, `5` in the `in` set: run one statement only), `LEDGER_SET`
//! (`and`, the default, or `order`: the same lookups with the indexed or more
//! selective equality written after an unindexed one, or `in`: batch lookups
//! with `IN` lists and `OR` chains, where `verify`, `dump` and `explain` cover
//! that set only). `LEDGER_ORDERED=1` adds an ordered index on
//! `(Person, age)`.
//! Baselines and results: `docs/performance/ledger/conjunctive-filter.md`, and
//! `docs/performance/ledger/in-list.md` for the `in` set.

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
    if env_usize("LEDGER_ORDERED", 0) == 1 {
        db.property_index("Person", "age")
            .ordered()
            .enable()
            .expect("age index");
    }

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

/// How many emails one batch lookup asks for.
const BATCH: usize = 20;

/// The emails of one batch lookup, as a list literal. The step is prime to the
/// node counts, so the ids are spread over the label. Some belong to a
/// `Company` or a deleted node and match no `Person`.
fn email_list(probe: usize, node_count: usize) -> String {
    let emails: Vec<String> = batch_nodes(probe, node_count)
        .map(|i| format!("'u{i}@ex.org'"))
        .collect();
    format!("[{}]", emails.join(", "))
}

fn batch_nodes(probe: usize, node_count: usize) -> impl Iterator<Item = usize> {
    (0..BATCH).map(move |j| (probe + j * 211) % node_count)
}

/// The `in` workload (`LEDGER_SET=in`): lookups of several entities at once.
/// A caller that holds a list of keys (the entities a document names, the ids
/// of another system) asks for all of them in one statement.
///
/// 0. a batch of 20 unique, indexed emails;
/// 1. an unindexed equality and three uncommon, indexed cities;
/// 2. three emails as an `OR` chain;
/// 3. two uncommon cities, the ten oldest people.
fn in_statements(probe: usize, node_count: usize) -> [String; 4] {
    [
        format!(
            "MATCH (n:Person) WHERE n.email IN {} RETURN n.name",
            email_list(probe, node_count)
        ),
        "MATCH (n:Person) WHERE n.status = 'active' AND n.city IN ['city15', 'city17', 'city19'] \
         RETURN n.name"
            .to_owned(),
        format!(
            "MATCH (n:Person) WHERE n.email = 'u{probe}@ex.org' OR n.email = 'u{}@ex.org' \
             OR n.email = 'u{}@ex.org' RETURN n.name",
            (probe + 211) % node_count,
            (probe + 422) % node_count
        ),
        "MATCH (n:Person) WHERE n.city IN ['city16', 'city18'] RETURN n.name, n.age \
         ORDER BY n.age DESC, n.name ASC LIMIT 10"
            .to_owned(),
    ]
}

/// Statement 4 of the `in` set: who the people of a batch know. It has two
/// variables in `RETURN`, so the multi-variable Cypher matcher runs it.
#[cfg(feature = "cypher")]
fn in_pattern_statement(probe: usize, node_count: usize) -> String {
    format!(
        "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.email IN {} RETURN a.name, b.name",
        email_list(probe, node_count)
    )
}

/// Statement 5 of the `in` set, outside the mix (`LEDGER_ONLY=5`): a list that
/// keeps most of the nodes that have a city.
fn in_wide_statement() -> String {
    let cities: Vec<String> = (0..20).map(|c| format!("'city{c}'")).collect();
    format!(
        "MATCH (n:Person) WHERE n.city IN [{}] RETURN n.name",
        cities.join(", ")
    )
}

/// The workload statements of the set named by `LEDGER_SET`.
fn workload_statements(set: &str, probe: usize, node_count: usize) -> [String; 4] {
    match set {
        "order" => order_statements(probe),
        "in" => in_statements(probe, node_count),
        _ => statements(probe),
    }
}

/// Edge-case statements of the `in` set for the equivalence digest.
fn in_edge_statements(probe: usize, node_count: usize) -> Vec<String> {
    let emails = email_list(probe, node_count);
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let age = probe % 80;
    let mut out: Vec<String> = in_statements(probe, node_count).into();
    out.push(in_wide_statement());
    let wheres = [
        "n.email IN []".to_owned(),
        "n.email IN [null]".to_owned(),
        "n.email IN ['nobody', 'noone']".to_owned(),
        format!("n.email IN ['u{probe}@ex.org', 'u{probe}@ex.org', null]"),
        format!("n.email IN ['u{probe}@ex.org', 7, 7.5, true]"),
        format!("NOT n.email IN {emails}"),
        format!("NOT n.city IN ['{city}', null]"),
        format!("n.city IN ['{city}', 'city0'] AND n.age > 40"),
        format!("n.city IN ['{city}', 'city3'] AND n.email IN {emails}"),
        format!("n.city = '{city}' AND n.email IN {emails}"),
        format!("n.email IN {emails} AND n.city = '{city}'"),
        format!("n.city IN ['{city}', 'city0', null] AND n.city IS NOT NULL"),
        "n.city IN ['city0', null] OR n.city IS NULL".to_owned(),
        format!("n.city = '{city}' OR n.city = 'city1' OR n.city IN ['city2', 'city3']"),
        format!("n.city = '{city}' OR n.city = null"),
        format!("n.city = '{city}' OR n.email = 'u{probe}@ex.org'"),
        format!("(n.city = '{city}' OR n.city = 'city4') AND n.verified = true"),
        format!("n.age IN [{age}, {}.0, 12.5]", (age + 1) % 80),
        format!("n.age = {age} OR n.age = {age}.0"),
        format!(
            "n.age IN [{age}, {}] AND n.city IN ['{city}', 'city0']",
            age + 5
        ),
        format!("n.age > 70 AND n.city IN ['{city}', 'city0']"),
    ];
    for w in wheres {
        out.push(format!("MATCH (n:Person) WHERE {w} RETURN n"));
        // The first rows of the scan: a changed row order shows here.
        out.push(format!("MATCH (n:Person) WHERE {w} RETURN n LIMIT 5"));
        out.push(format!("MATCH (n:Company) WHERE {w} RETURN count(n) AS c"));
        out.push(format!(
            "MATCH (n:Person) WHERE {w} RETURN n ORDER BY n.age DESC LIMIT 6"
        ));
    }
    out.push(format!("MATCH (n) WHERE n.email IN {emails} RETURN n"));
    out
}

/// Cypher patterns with two variables for the equivalence digest.
#[cfg(feature = "cypher")]
fn in_pattern_edge_statements(probe: usize, node_count: usize) -> Vec<String> {
    let emails = email_list(probe, node_count);
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let age = probe % 80;
    [
        format!("a.email IN {emails}"),
        "a.email IN []".to_owned(),
        "a.email IN [null]".to_owned(),
        format!("NOT a.email IN {emails}"),
        format!("a.email IN {emails} AND b.age > 40"),
        format!("a.city IN ['{city}', null, 'city17'] AND a.verified = true"),
        format!("a.city = '{city}' AND a.email IN {emails}"),
        format!("a.age IN [{age}, {}.0] AND a.city = '{city}'", age + 1),
        format!(
            "a.email = 'u{probe}@ex.org' OR a.email = 'u{}@ex.org'",
            probe + 1
        ),
        format!("a.email IN {emails} AND b.city IN ['{city}', 'city0']"),
        format!("a.email IN {emails} AND a.age = b.age"),
        format!("a.email IN {emails} AND a.name STARTS WITH 'N1'"),
    ]
    .into_iter()
    .map(|w| format!("MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE {w} RETURN a.name, b.name"))
    .collect()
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
        if set == "in" {
            #[cfg(feature = "cypher")]
            if only.is_none_or(|o| o == 4) {
                let q = in_pattern_statement(probe, node_count);
                let rows = db
                    .execute_cypher(&q)
                    .and_then(|r| r.collect_all())
                    .expect("execute_cypher");
                work.rows += rows.len() as u64;
            }
            if only == Some(5) {
                let rows = db
                    .execute_aql(&in_wide_statement())
                    .and_then(|r| r.collect_all())
                    .expect("execute_aql");
                work.rows += rows.len() as u64;
            }
        }
        for (k, q) in workload_statements(set, probe, node_count)
            .into_iter()
            .enumerate()
        {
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

/// Independent oracle for the `in` set: every live `Person`, filtered in Rust.
/// The wide statement is last.
fn in_oracle(fx: &Fixture, probe: usize, node_count: usize) -> [Vec<u64>; 5] {
    let emails: Vec<String> = batch_nodes(probe, node_count)
        .map(|i| format!("u{i}@ex.org"))
        .collect();
    let has = |p: &PropertyMap, k: &str, list: &[&str]| {
        list.iter().any(|lit| eq_str(p, k, lit) == Some(true))
    };
    let batch: Vec<&str> = emails.iter().map(String::as_str).collect();
    let mut out: [Vec<u64>; 5] = Default::default();
    let mut oldest: Vec<(i64, String, u64)> = Vec::new();
    for (i, id) in fx.ids.iter().enumerate() {
        let Ok(n) = fx.db.get_node(*id) else { continue };
        if label_of(i) != "Person" {
            continue;
        }
        let p = &n.properties;
        if has(p, "email", &batch) {
            out[0].push(id.as_u64());
        }
        if has(p, "status", &["active"]) && has(p, "city", &["city15", "city17", "city19"]) {
            out[1].push(id.as_u64());
        }
        if has(p, "email", &batch[..3]) {
            out[2].push(id.as_u64());
        }
        if has(p, "city", &["city16", "city18"]) {
            let age = match p.get("age") {
                Some(PropertyValue::Int(a)) => *a,
                Some(PropertyValue::Float(a)) => *a as i64,
                _ => unreachable!("every person has an age"),
            };
            oldest.push((-age, format!("N{i}"), id.as_u64()));
        }
        if matches!(p.get("city"), Some(PropertyValue::String(_))) {
            out[4].push(id.as_u64());
        }
    }
    oldest.sort();
    out[3] = oldest.into_iter().take(10).map(|(_, _, id)| id).collect();
    for v in &mut out {
        v.sort_unstable();
    }
    out
}

fn verify(fx: &Fixture, set: &str, node_count: usize) {
    let mut checked = 0_usize;
    let mut mismatched = 0_usize;
    let mut rows_total = 0_usize;
    let probes: Vec<usize> = (0..node_count)
        .step_by((node_count / 60).max(1))
        .chain([1, 11, 13, 41, 89, 97, 194])
        .filter(|p| *p < node_count)
        .collect();
    for &probe in &probes {
        let cases: Vec<(String, Vec<u64>)> = if set == "in" {
            in_statements(probe, node_count)
                .into_iter()
                .chain([in_wide_statement()])
                .zip(in_oracle(fx, probe, node_count))
                .collect()
        } else {
            statements(probe)
                .into_iter()
                .zip(oracle(fx, probe))
                .chain(
                    order_statements(probe)
                        .into_iter()
                        .zip(order_oracle(fx, probe)),
                )
                .collect()
        };
        for (q, want) in &cases {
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

fn dump(fx: &Fixture, set: &str, node_count: usize) {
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
        #[cfg(feature = "cypher")]
        if set == "in" {
            for q in in_pattern_edge_statements(probe, node_count) {
                let rows = fx
                    .db
                    .execute_cypher(&q)
                    .and_then(|r| r.collect_all())
                    .expect("execute_cypher");
                rows_total += rows.len();
                statements_run += 1;
                (&q, rows_digest_line(&rows, false)).hash(&mut h);
            }
        }
        let edge_set = if set == "in" {
            in_edge_statements(probe, node_count)
        } else {
            edge_statements(probe)
        };
        for q in edge_set {
            // The `in` set also pins the order of unsorted rows (by id).
            let ordered = set == "in" || q.contains("ORDER BY");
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
fn explain(fx: &Fixture, set: &str, node_count: usize) {
    let all: Vec<String> = if set == "in" {
        in_statements(3, node_count)
            .into_iter()
            .chain([in_wide_statement()])
            .collect()
    } else {
        statements(3)
            .into_iter()
            .chain(order_statements(3))
            .collect()
    };
    for q in all {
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
fn explain(_fx: &Fixture, _set: &str, _node_count: usize) {
    println!("explain mode needs --features cypher");
}

fn main() {
    let node_count = env_usize("LEDGER_NODES", 5_000);
    let iters = env_usize("LEDGER_QUERY_ITERS", 50);
    let mode = std::env::var("LEDGER_MODE").unwrap_or_else(|_| "run".to_owned());
    let set = std::env::var("LEDGER_SET").unwrap_or_else(|_| "and".to_owned());
    let fx = build_fixture(node_count);
    match mode.as_str() {
        "verify" => verify(&fx, &set, node_count),
        "dump" => dump(&fx, &set, node_count),
        "explain" => explain(&fx, &set, node_count),
        _ => {
            let only = std::env::var("LEDGER_ONLY")
                .ok()
                .and_then(|s| s.parse().ok());
            let work = run_queries(&fx.db, &set, node_count, iters, only);
            println!(
                "rows={} set={set} nodes={node_count} iters={iters}",
                work.rows
            );
        }
    }
}
