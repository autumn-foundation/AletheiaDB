//! Ledger harness: multi-variable Cypher `MATCH` anchored on an indexed
//! property (`MATCH (a:Person {email: $e})-[:KNOWS]->(b) RETURN a.name, b.name`)
//! on a production-shaped fixture.
//!
//! The query shape is the one an LLM caller writes to answer "who does the
//! person with email E know?": a selective lookup on the first node and a
//! one-hop expansion, returning columns of both ends. Returning two variables
//! routes the statement to the multi-pattern evaluator
//! (`src/cypher/multi_pattern.rs`), not to the planner, so it does not get the
//! `PropertyScan` that a single-variable `MATCH` gets from the same index.
//! Each statement goes through the public [`AletheiaDB::execute_cypher`] entry
//! point and re-parses on every call.
//!
//! The fixture is skewed on purpose:
//!
//! - three labels (`Person` 85%, `Company` 10%, `Doc` 5%); every node has an
//!   `email`, so a `(Person, email)` probe must not return a `Company`;
//! - property cardinality: `email` and `name` unique, `city` skewed over 20
//!   values, `status` 5 values with one dominant, `verified` a bool, `age`
//!   an int (every 41st node stores it as a `Float`);
//! - null density: 30% of nodes never have a `city`, every 13th node later
//!   stores an explicit `null` city;
//! - version skew: every 50th node has 60 versions, the rest 1 to 8; every
//!   17th node changes its email in version 4 (the index must follow it);
//! - deletions (every 97th node) and valid-time retractions (every 89th);
//! - a second namespace (`agent_a`, every 11th node);
//! - degree skew: power-law `KNOWS` edges (hubs at low ids) plus self-loops
//!   on every 29th node;
//! - opt-in equality indexes on `(Person, email)` and `(Person, city)`.
//!
//! Modes (`LEDGER_MODE`):
//!
//! - `run` (default): `LEDGER_QUERY_ITERS` rounds of the six workload
//!   statements inside `run_queries`, the function to profile with
//!   `--toggle-collect`.
//! - `verify`: compares the `(a, b)` pairs of every workload statement
//!   against an independent oracle (current nodes and outgoing edges read
//!   through the Rust API, filtered in Rust) and prints the mismatch count.
//! - `dump`: prints a digest of the full rows of every workload and
//!   edge-case statement (string, int, float, bool and null literals, unknown
//!   values and labels, two labels, `OR`, `NOT`, conjuncts on both ends, two
//!   comma patterns, a repeated variable, self-loops, deleted, retracted,
//!   re-emailed and namespaced nodes, `ORDER BY` with a tiebreaker, `LIMIT`,
//!   `DISTINCT`). Rows of a statement without `ORDER BY` are sorted first,
//!   because adjacency order is not stable from run to run. Two builds that
//!   print the same digest returned the same rows (in the same order where
//!   the statement orders them).
//!
//! ```text
//! cargo build --profile bench --features cypher --example ledger_cypher_multivar_workload
//! LEDGER_MODE=verify target/release/examples/ledger_cypher_multivar_workload
//! valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger.cg \
//!     target/release/examples/ledger_cypher_multivar_workload
//! ```
//!
//! `LEDGER_SET=limit` runs another set of statements: a `LIMIT` without an
//! `ORDER BY`, which is how an LLM caller looks at a graph that it does not
//! know (`MATCH (a)-[r]->(b) RETURN a, r, b LIMIT 25`). See
//! [`limit_statements`]. In this set:
//!
//! - `verify` checks that the rows are the first rows, in the same order, of
//!   the same statement without `SKIP` and `LIMIT`;
//! - `dump` keeps the order of the rows, because the set compacts the
//!   adjacency index first, and then the order is stable;
//! - `matches` prints how many rows each statement matches without its
//!   `SKIP` and `LIMIT`;
//! - `LEDGER_BINDING_CAP` is the cap on intermediate bindings. The default is
//!   high, so that both builds do all the work. With `50000`, the default of
//!   the product, `run` also prints how many statements the cap refused.
//!
//! Env vars: `LEDGER_NODES` (default 5000), `LEDGER_QUERY_ITERS` (default 20),
//! `LEDGER_ONLY` (`0`..`5`: run one workload statement only; in the `limit`
//! set also `6` and `7`, two worst cases that are not in the workload).
//! Baselines and results: `docs/performance/ledger/cypher-multivar-anchor.md`
//! (first-node index) and `docs/performance/ledger/cypher-multivar-hops.md`
//! (the edge walk), and `docs/performance/ledger/cypher-multivar-limit.md`
//! (the `limit` set).

use std::collections::BTreeSet;

use aletheiadb::config::{AletheiaDBConfig, HistoricalConfigBuilder, WalConfigBuilder};
use aletheiadb::core::graph::Node;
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

/// The node's email after every update (every 17th node with 4+ versions
/// moves to a new address in version 4).
fn email_of(i: usize) -> String {
    if i.is_multiple_of(17) && versions_of(i) >= 4 {
        format!("moved{i}@ex.org")
    } else {
        format!("u{i}@ex.org")
    }
}

struct Fixture {
    db: AletheiaDB,
    ids: Vec<NodeId>,
    _dir: tempfile::TempDir,
}

fn build_fixture(node_count: usize, binding_cap: Option<usize>) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("ledger-cymv-")
        .tempdir()
        .expect("tempdir");
    let wal = WalConfigBuilder::new()
        .wal_dir(dir.path().join("wal"))
        .durability_mode(DurabilityMode::Async {
            flush_interval_ms: 1_000,
        })
        .build();
    let mut config = AletheiaDBConfig::builder().wal(wal);
    if let Some(cap) = binding_cap {
        config = config.historical(
            HistoricalConfigBuilder::new()
                .max_schema_as_of_entities(cap)
                .build(),
        );
    }
    let db = AletheiaDB::with_unified_config(config.build()).expect("create db");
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
            if v == 4 && i.is_multiple_of(17) {
                props = props.insert("email", email_of(i));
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
        if i.is_multiple_of(29) {
            db.create_edge(*src, *src, "KNOWS", PropertyMapBuilder::new().build())
                .expect("self-loop");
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

/// The six workload statements for one probe index. q5 (friend of a
/// friend) was added by the shared-binding edge walk run
/// (`docs/performance/ledger/cypher-multivar-hops.md`).
fn statements(probe: usize, node_count: usize) -> [String; 6] {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let email = email_of(probe);
    let other = email_of((probe * 7 + 5) % node_count);
    [
        format!("MATCH (a:Person {{email: '{email}'}})-[:KNOWS]->(b:Person) RETURN a.name, b.name"),
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.email = '{email}' \
             RETURN a.name, b.name ORDER BY b.name"
        ),
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b) WHERE a.city = '{city}' AND b.age > 40 \
             RETURN a.name, b.name ORDER BY a.name, b.name LIMIT 20"
        ),
        format!(
            "MATCH (a:Person {{email: '{email}'}}), (b:Person {{email: '{other}'}}) \
             RETURN a.name, b.name"
        ),
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age = {} \
             RETURN a.name, b.name ORDER BY a.name, b.name LIMIT 10",
            probe % 80
        ),
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c) WHERE a.city = '{city}' AND c.age > 40 \
             RETURN a.name, c.name ORDER BY a.name, c.name LIMIT 20"
        ),
    ]
}

/// A statement of the `limit` set: the part before `SKIP` and `LIMIT`, and
/// the two numbers.
struct LimitStatement {
    base: String,
    skip: usize,
    limit: usize,
}

impl LimitStatement {
    fn text(&self) -> String {
        let skip = match self.skip {
            0 => String::new(),
            n => format!(" SKIP {n}"),
        };
        format!("{}{skip} LIMIT {}", self.base, self.limit)
    }
}

/// How many of [`limit_statements`] are in the workload. The rest are worst
/// cases, which run only with `LEDGER_ONLY`.
const LIMIT_WORKLOAD: usize = 6;

/// The `limit` set: an agent looks at a graph that it does not know.
///
/// 0. who knows whom;
/// 1. any relationship, with both nodes;
/// 2. a hop with a filter on each end;
/// 3. page 2 of a two-hop path;
/// 4. two comma patterns that share a node;
/// 5. a hop from one person (the index already makes this one cheap);
/// 6. worst case: no row passes the filter, so the limit never fills;
/// 7. worst case: the limit is larger than the result.
fn limit_statements(probe: usize) -> Vec<LimitStatement> {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let email = email_of(probe);
    let page = |base: String, skip, limit| LimitStatement { base, skip, limit };
    vec![
        page(
            "MATCH (a:Person)-[:KNOWS]->(b) RETURN a.name, b.name".to_owned(),
            0,
            25,
        ),
        page("MATCH (a)-[r]->(b) RETURN a, r, b".to_owned(), 0, 25),
        page(
            format!(
                "MATCH (a:Person)-[:KNOWS]->(b) WHERE a.status = 'active' AND b.city = '{city}' \
                 RETURN a.name, b.name"
            ),
            0,
            10,
        ),
        page(
            "MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c) RETURN a.name, b.name, c.name".to_owned(),
            20,
            20,
        ),
        page(
            "MATCH (a:Person)-[:KNOWS]->(b), (b)-[:KNOWS]->(c:Company) RETURN a.name, c.name"
                .to_owned(),
            0,
            10,
        ),
        page(
            format!("MATCH (a:Person {{email: '{email}'}})-[:KNOWS]->(b) RETURN a.name, b.name"),
            0,
            10,
        ),
        page(
            "MATCH (a:Person)-[:KNOWS]->(b) WHERE b.age > 1000 RETURN a.name, b.name".to_owned(),
            0,
            10,
        ),
        page(
            "MATCH (a:Person)-[:KNOWS]->(b) RETURN a.name, b.name".to_owned(),
            0,
            1_000_000,
        ),
    ]
}

/// More shapes of the `limit` set for `verify` and `dump`: each direction, a
/// node without a label, an unknown label, a self-loop, a Cartesian product,
/// an inline property, `LIMIT 0`, and a page at and past the end.
fn limit_edge_statements(probe: usize) -> Vec<LimitStatement> {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let k = probe % 12;
    let mut out = limit_statements(probe);
    for (base, skip, limit) in [
        (
            "MATCH (a:Company)<-[:KNOWS]-(b) RETURN a, b".to_owned(),
            k,
            7,
        ),
        (
            "MATCH (a:Doc)-[r:KNOWS]-(b) RETURN a, r, b".to_owned(),
            k,
            9,
        ),
        (
            "MATCH (a)-[:KNOWS]->(a) RETURN a.name, a.age".to_owned(),
            k,
            5,
        ),
        ("MATCH (a:Nope)-[:KNOWS]->(b) RETURN a, b".to_owned(), 0, 5),
        (
            "MATCH (a:Company), (b:Doc) RETURN a.name, b.name".to_owned(),
            k * 9,
            30,
        ),
        (
            format!("MATCH (a {{city: '{city}'}})-[:KNOWS]->(b) RETURN a.name, b.age"),
            k,
            11,
        ),
        (
            format!(
                "MATCH (a:Doc)-[:KNOWS]->(b) WHERE b.age < {k} OR a.city IS NULL RETURN a, b.age"
            ),
            0,
            12,
        ),
        (
            "MATCH (a:Person)-[:KNOWS]->(b) RETURN a, b".to_owned(),
            k,
            0,
        ),
        (
            "MATCH (a:Doc)-[:KNOWS]->(b) RETURN a, b".to_owned(),
            100_000,
            5,
        ),
        (
            "MATCH (a:Doc)-[:KNOWS]->(b) RETURN DISTINCT b.city, a.status".to_owned(),
            1,
            6,
        ),
    ] {
        out.push(LimitStatement { base, skip, limit });
    }
    out
}

/// Edge-case statements for the equivalence digest.
fn edge_statements(probe: usize, node_count: usize) -> Vec<String> {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let email = email_of(probe);
    let old = format!("u{probe}@ex.org");
    let mut out: Vec<String> = statements(probe, node_count).into();
    out.extend([
        // The pre-update email of a re-emailed node must not match.
        format!("MATCH (a:Person {{email: '{old}'}})-[:KNOWS]->(b) RETURN a, b"),
        format!("MATCH (a:Person)-[r:KNOWS]->(b) WHERE a.email = '{old}' RETURN a, r, b"),
        // Literal on the left, two labels, wrong label, unknown label/value.
        format!("MATCH (a:Person)-[:KNOWS]->(b) WHERE '{email}' = a.email RETURN a, b"),
        format!("MATCH (a:Company {{email: '{email}'}})-[:KNOWS]->(b) RETURN a, b"),
        format!("MATCH (a:Person:Company {{email: '{email}'}})-[:KNOWS]->(b) RETURN a, b"),
        format!("MATCH (a:Nope {{email: '{email}'}})-[:KNOWS]->(b) RETURN a, b"),
        "MATCH (a:Person {email: 'nobody'})-[:KNOWS]->(b) RETURN a, b".to_owned(),
        format!("MATCH (a {{email: '{email}'}})-[:KNOWS]->(b) RETURN a, b"),
        // Non-string literals on an indexed key: int/float/bool/null.
        "MATCH (a:Person {email: 5})-[:KNOWS]->(b) RETURN a, b".to_owned(),
        "MATCH (a:Person)-[:KNOWS]->(b) WHERE a.email = true RETURN a, b".to_owned(),
        "MATCH (a:Person)-[:KNOWS]->(b) WHERE a.city = null RETURN a, b".to_owned(),
        format!("MATCH (a:Person)-[:KNOWS]->(b) WHERE a.age = {}.0 RETURN a, b", probe % 80),
        format!("MATCH (a:Person)-[:KNOWS]->(b) WHERE a.age = {} RETURN a, b", probe % 80),
        "MATCH (a:Person)-[:KNOWS]->(b) WHERE a.verified = false AND a.city = 'city3' \
         RETURN a, b"
            .to_owned(),
        // Several conjuncts, OR, NOT, both ends constrained.
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b) WHERE a.city = '{city}' AND a.status = 'active' \
             RETURN a.name, b.name"
        ),
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b) WHERE a.city = '{city}' AND a.email = '{email}' \
             RETURN a, b"
        ),
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b) WHERE a.email = '{email}' OR a.city = '{city}' \
             RETURN a.name, b.name"
        ),
        format!("MATCH (a:Person)-[:KNOWS]->(b) WHERE NOT a.email = '{email}' AND a.city = '{city}' RETURN a, b"),
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE b.email = '{email}' \
             RETURN a.name, b.name"
        ),
        format!(
            "MATCH (a:Person)<-[:KNOWS]-(b:Person) WHERE a.city = '{city}' \
             RETURN a.name, b.name ORDER BY b.name, a.name"
        ),
        format!("MATCH (a:Person)-[:KNOWS]-(b) WHERE a.email = '{email}' RETURN a, b"),
        format!("MATCH (a:Person {{city: '{city}'}})-[:KNOWS]->(a) RETURN a.name, a.city"),
        format!("MATCH (a:Person {{city: '{city}', status: 'active'}})-[:KNOWS]->(b) RETURN a, b"),
        // Two patterns, the second reusing the first variable.
        format!(
            "MATCH (a:Person {{email: '{email}'}}), (a)-[:KNOWS]->(b:Person {{city: '{city}'}}) \
             RETURN a.name, b.name"
        ),
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b), (b)-[:KNOWS]->(c:Person {{city: '{city}'}}) \
             WHERE a.email = '{email}' RETURN a.name, c.name"
        ),
        // Projection shapes.
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b) WHERE a.city = '{city}' RETURN DISTINCT b.city, a.city"
        ),
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b) WHERE a.city = '{city}' RETURN a.name, b.age \
             ORDER BY b.age DESC, a.name ASC, b.name ASC SKIP 3 LIMIT 9"
        ),
    ]);
    out
}

/// Rows returned by the workload statements (a sink, and a cheap sanity
/// check that two builds did the same work).
#[derive(Debug, Default, Clone, Copy)]
struct Work {
    rows: u64,
    /// Statements that the cap on intermediate bindings refused.
    refused: u64,
}

// Not inlined, so `--toggle-collect='*run_queries*'` always finds it.
#[inline(never)]
fn run_queries(
    db: &AletheiaDB,
    node_count: usize,
    iters: usize,
    only: Option<usize>,
    limit_set: bool,
) -> Work {
    let mut work = Work::default();
    for i in 0..iters {
        let probe = (i * 37 + 3) % node_count;
        let (queries, in_workload): (Vec<String>, usize) = if limit_set {
            let all = limit_statements(probe);
            (
                all.iter().map(LimitStatement::text).collect(),
                LIMIT_WORKLOAD,
            )
        } else {
            (statements(probe, node_count).into(), usize::MAX)
        };
        for (k, q) in queries.into_iter().enumerate() {
            if only.map_or(k >= in_workload, |o| o != k) {
                continue;
            }
            match db.execute_cypher(&q).and_then(|r| r.collect_all()) {
                Ok(rows) => work.rows += rows.len() as u64,
                Err(e) if limit_set && e.to_string().contains("intermediate bindings") => {
                    work.refused += 1;
                }
                Err(e) => panic!("{q}: {e}"),
            }
        }
    }
    work
}

/// The rows of `query`, rendered, in the order the engine returned them.
fn lines_of(db: &AletheiaDB, query: &str) -> Vec<String> {
    db.execute_cypher(query)
        .and_then(|r| r.collect_all())
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .iter()
        .map(row_line)
        .collect()
}

/// `verify` and `dump` of the `limit` set.
fn check_limit_set(fx: &Fixture, node_count: usize) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    let (mut checked, mut rows, mut mismatched) = (0_usize, 0_usize, 0_usize);
    for probe in (0..node_count).step_by((node_count / 6).max(1)) {
        for statement in limit_edge_statements(probe + 1) {
            let text = statement.text();
            let got = lines_of(&fx.db, &text);
            let want: Vec<String> = lines_of(&fx.db, &statement.base)
                .into_iter()
                .skip(statement.skip)
                .take(statement.limit)
                .collect();
            checked += 1;
            rows += got.len();
            if got != want {
                mismatched += 1;
                println!("MISMATCH {text}");
            }
            (&text, &got).hash(&mut h);
        }
    }
    println!(
        "limit set: statements={checked} rows={rows} mismatched={mismatched} digest={:016x} \
         nodes={node_count}",
        h.finish()
    );
}

/// Sorted `key=value` pairs of a property map, independent of map order.
fn props_line(props: &PropertyMap) -> String {
    let mut kv: Vec<String> = props.iter().map(|(k, v)| format!("{k:?}={v:?}")).collect();
    kv.sort_unstable();
    kv.join(",")
}

fn entity_line(e: &EntityResult) -> String {
    match e {
        EntityResult::Node(n) => format!(
            "n{} v{} {}",
            n.id.as_u64(),
            n.current_version.as_u64(),
            props_line(&n.properties)
        ),
        EntityResult::Edge(e) => format!(
            "e{} {}->{} v{}",
            e.id.as_u64(),
            e.source.as_u64(),
            e.target.as_u64(),
            e.current_version.as_u64()
        ),
        other => format!("{other:?}"),
    }
}

/// A result row without wall-clock fields: entity, bindings and columns.
fn row_line(r: &QueryRow) -> String {
    let bindings = r.bindings.as_ref().map(|b| {
        b.iter()
            .map(|(k, e)| format!("{k}={}", entity_line(e)))
            .collect::<Vec<_>>()
            .join(" ")
    });
    format!("{} {bindings:?} {:?}", entity_line(&r.entity), r.columns)
}

/// `(a, b)` node-id pairs from a row's bindings, for the oracle check.
fn pairs_of(rows: &[QueryRow]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = rows
        .iter()
        .filter_map(|r| {
            let cols = r.columns.as_ref()?;
            let a = cols.first()?.1.as_str()?.to_owned();
            let b = cols.get(1)?.1.as_str()?.to_owned();
            Some((a, b))
        })
        .collect();
    out.sort_unstable();
    out
}

/// Independent oracle for workload statements 0, 1 and 3: the current node
/// with label `Person` and the probe's email, its live outgoing `KNOWS`
/// targets with label `Person` (each edge once), as `(a.name, b.name)`.
fn oracle(fx: &Fixture, probe: usize, node_count: usize) -> [Vec<(String, String)>; 2] {
    let live_person = |i: usize| -> Option<Node> {
        let n = fx.db.get_node(fx.ids[i]).ok()?;
        (label_of(i) == "Person").then_some(n)
    };
    let name = |n: &Node| -> String {
        n.properties
            .get("name")
            .and_then(PropertyValue::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let by_email = |email: &str| -> Vec<Node> {
        (0..node_count)
            .filter_map(&live_person)
            .filter(|n| n.properties.get("email").and_then(PropertyValue::as_str) == Some(email))
            .collect()
    };
    let mut hop = Vec::new();
    for a in by_email(&email_of(probe)) {
        for edge_id in fx.db.get_outgoing_edges(a.id) {
            let Ok(edge) = fx.db.get_edge(edge_id) else {
                continue;
            };
            let Some(t) = fx.ids.iter().position(|id| *id == edge.target) else {
                continue;
            };
            if let Some(b) = live_person(t) {
                hop.push((name(&a), name(&b)));
            }
        }
    }
    hop.sort_unstable();
    let other = email_of((probe * 7 + 5) % node_count);
    let mut cross = Vec::new();
    for a in by_email(&email_of(probe)) {
        for b in by_email(&other) {
            cross.push((name(&a), name(&b)));
        }
    }
    cross.sort_unstable();
    [hop, cross]
}

fn verify(fx: &Fixture, node_count: usize) {
    let mut checked = 0_usize;
    let mut mismatched = 0_usize;
    let mut rows_total = 0_usize;
    let probes: Vec<usize> = (0..node_count)
        .step_by((node_count / 60).max(1))
        .chain([1, 3, 11, 13, 17, 41, 58, 87, 89, 97, 194])
        .filter(|p| *p < node_count)
        .collect();
    for &probe in &probes {
        let [hop, cross] = oracle(fx, probe, node_count);
        let qs = statements(probe, node_count);
        for (q, want) in [(&qs[0], &hop), (&qs[1], &hop), (&qs[3], &cross)] {
            let got = pairs_of(
                &fx.db
                    .execute_cypher(q)
                    .and_then(|r| r.collect_all())
                    .expect("execute_cypher"),
            );
            checked += 1;
            rows_total += want.len();
            if &got != want {
                mismatched += 1;
                if mismatched <= 5 {
                    println!("MISMATCH {q}\n  cypher={got:?}\n  oracle={want:?}");
                }
            }
        }
    }
    println!(
        "verify: queries={checked} oracle_rows={rows_total} mismatched_queries={mismatched} \
         nodes={node_count}"
    );
}

fn dump(fx: &Fixture, node_count: usize) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    let mut statements_run = 0_usize;
    let mut rows_total = 0_usize;
    let mut errors = BTreeSet::new();
    let probes = (0..node_count)
        .step_by((node_count / 40).max(1))
        .chain([17, 34, 58, 89, 97]);
    for probe in probes.filter(|p| *p < node_count) {
        for q in edge_statements(probe, node_count) {
            let mut lines: Vec<String> =
                match fx.db.execute_cypher(&q).and_then(|r| r.collect_all()) {
                    Ok(rows) => rows.iter().map(row_line).collect(),
                    Err(e) => {
                        errors.insert(format!("{e}"));
                        vec![format!("err {e}")]
                    }
                };
            // Adjacency order differs run to run, so rows without `ORDER BY`
            // are compared as a sorted multiset. Every `ORDER BY` here ends
            // with a tiebreaker, or ties render the same line.
            if !q.contains("ORDER BY") {
                lines.sort_unstable();
            }
            rows_total += lines.len();
            statements_run += 1;
            (&q, lines).hash(&mut h);
        }
    }
    println!(
        "dump: statements={statements_run} rows={rows_total} error_kinds={} digest={:016x}",
        errors.len(),
        h.finish()
    );
    for e in errors {
        println!("  error: {e}");
    }
}

fn main() {
    let node_count = env_usize("LEDGER_NODES", 5_000);
    let iters = env_usize("LEDGER_QUERY_ITERS", 20);
    let mode = std::env::var("LEDGER_MODE").unwrap_or_else(|_| "run".to_owned());
    let limit_set = std::env::var("LEDGER_SET").is_ok_and(|s| s == "limit");
    let binding_cap = limit_set.then(|| env_usize("LEDGER_BINDING_CAP", 100_000_000));
    let fx = build_fixture(node_count, binding_cap);
    if limit_set {
        fx.db.compact_adjacency();
    }
    match mode.as_str() {
        "verify" | "dump" if limit_set => check_limit_set(&fx, node_count),
        "matches" if limit_set => {
            for (k, statement) in limit_statements(3).iter().enumerate() {
                let rows = lines_of(&fx.db, &statement.base).len();
                println!(
                    "{k}: matches={rows} needed={}",
                    statement.skip + statement.limit
                );
            }
        }
        "verify" => verify(&fx, node_count),
        "dump" => dump(&fx, node_count),
        _ => {
            let only = std::env::var("LEDGER_ONLY")
                .ok()
                .and_then(|s| s.parse().ok());
            let work = run_queries(&fx.db, node_count, iters, only, limit_set);
            println!(
                "rows={} refused={} nodes={node_count} iters={iters}",
                work.rows, work.refused
            );
        }
    }
}
