//! Ledger harness: current-state AQL `ORDER BY ... LIMIT` (top-N) on a
//! production-shaped fixture.
//!
//! The query shape is the one an LLM caller writes when it wants "the few
//! best" rows: "the ten oldest people", "the newest twenty accounts in city
//! X", "page 2 of the active accounts by email". Each statement goes through
//! the public [`AletheiaDB::execute_aql`] entry point (the MCP `query` tool's
//! default language) and re-parses and re-plans on every call. The plan is
//! `Limit(Sort(...))`: the sort sees every row that passed the filter, the
//! limit keeps a handful.
//!
//! The fixture is the one `ledger_conjunctive_filter_workload` uses, because
//! sorts behave differently on real data than on ten uniform nodes:
//!
//! - three labels (`Person` 85%, `Company` 10%, `Doc` 5%);
//! - property cardinality: `email` and `name` unique, `city` skewed over 20
//!   values, `status` 5 values with one dominant (`active` 60%), `age` an
//!   int with 80 values (so `ORDER BY n.age` has many ties);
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
//!   `--toggle-collect`.
//! - `verify`: compares every workload statement, row by row in order,
//!   against an independent oracle (a Rust filter and a total-order sort over
//!   every node's current state) and prints the mismatch count.
//! - `dump`: prints a digest of the ordered rows of every workload and
//!   edge-case statement (ties without a tiebreaker, nulls and absent keys
//!   in both directions, `Int`/`Float` keys, `SKIP` past the end, `LIMIT 0`,
//!   `LIMIT` larger than the input, several keys, deleted, retracted and
//!   namespaced nodes) under three namespace scopes, plus the Cypher forms.
//!   Two builds that print the same digest returned the same rows in the
//!   same order.
//! - `explain` (needs `--features cypher`): prints `EXPLAIN` and `PROFILE`
//!   for the workload statements.
//!
//! ```text
//! cargo build --profile bench --features cypher --example ledger_order_limit_workload
//! LEDGER_MODE=verify  target/release/examples/ledger_order_limit_workload
//! LEDGER_MODE=explain target/release/examples/ledger_order_limit_workload
//! valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger.cg \
//!     target/release/examples/ledger_order_limit_workload
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 5000), `LEDGER_QUERY_ITERS` (default 20),
//! `LEDGER_ONLY` (`0`..`3`: run one workload statement only), `LEDGER_SET`
//! (`limit`, the default, or `full`: the same modes over four `ORDER BY`
//! statements with no `LIMIT`, where the sort orders every row it reads).
//! Baselines and results: `docs/performance/ledger/order-limit.md` and, for
//! `LEDGER_SET=full`, `docs/performance/ledger/sort-keys.md`.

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
        .prefix("ledger-topn-")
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

/// The four workload statements for one probe index. Each has a total
/// order (the last key is unique), so the oracle can check row order.
///
/// 0. every `Person`, the ten oldest (80 ages, many ties, unique tiebreak);
/// 1. an indexed `city` equality, the ten oldest in that city;
/// 2. an unindexed `status` equality (60% of nodes), page 2 by `email`;
/// 3. a range filter, the first five by `name`.
fn statements(probe: usize) -> [String; 4] {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    [
        "MATCH (n:Person) RETURN n.name, n.age, n.email ORDER BY n.age DESC, n.email ASC \
         LIMIT 10"
            .to_owned(),
        format!(
            "MATCH (n:Person) WHERE n.city = '{city}' RETURN n.name, n.age, n.email \
             ORDER BY n.age DESC, n.email ASC LIMIT 10"
        ),
        format!(
            "MATCH (n:Person) WHERE n.status = '{}' RETURN n.email ORDER BY n.email ASC \
             SKIP 20 LIMIT 20",
            STATUSES[probe % 2]
        ),
        format!(
            "MATCH (n:Person) WHERE n.age > {} RETURN n.name, n.age ORDER BY n.name ASC LIMIT 5",
            probe % 80
        ),
    ]
}

/// The four `LEDGER_SET=full` statements: `ORDER BY` with no `LIMIT`, so the
/// sort orders every row that passed the filter. Each has a total order.
///
/// 0. every `Person`, oldest first (80 ages, many ties, unique tiebreak);
/// 1. an unindexed `status` equality, by the unique `email`;
/// 2. a range filter, by three keys (5 statuses, 80 ages, unique `name`);
/// 3. one hop from the people of one city, the neighbours oldest first.
fn full_statements(probe: usize) -> [String; 4] {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    [
        "MATCH (n:Person) RETURN n ORDER BY n.age DESC, n.email ASC".to_owned(),
        format!(
            "MATCH (n:Person) WHERE n.status = '{}' RETURN n.name, n.email ORDER BY n.email ASC",
            STATUSES[probe % 2]
        ),
        format!(
            "MATCH (n:Person) WHERE n.age > {} RETURN n \
             ORDER BY n.status ASC, n.age DESC, n.name ASC",
            probe % 80
        ),
        format!(
            "MATCH (n:Person)-[:KNOWS]->(f) WHERE n.city = '{city}' RETURN f \
             ORDER BY f.age DESC, f.email ASC"
        ),
    ]
}

/// Edge-case statements of `LEDGER_SET=full` for the equivalence digest.
/// Traversals sort by a total order, because neighbour order is not stable
/// from run to run.
fn full_edge_statements(probe: usize) -> Vec<String> {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let hop = format!("MATCH (n:Person)-[r:KNOWS]->(f) WHERE n.city = '{city}' RETURN f");
    let mut out: Vec<String> = full_statements(probe).into();
    out.extend([
        "MATCH (n:Person) RETURN n ORDER BY n.age ASC".to_owned(),
        "MATCH (n:Person) RETURN n ORDER BY n.missing ASC, n.age DESC".to_owned(),
        "MATCH (n:Person) RETURN n ORDER BY n.verified DESC, n.status ASC".to_owned(),
        "MATCH (n) RETURN n ORDER BY n.age DESC SKIP 7".to_owned(),
        "MATCH (n:Company) RETURN n.name ORDER BY n.age DESC, n.name ASC".to_owned(),
        "MATCH (n:Person) RETURN DISTINCT n.status ORDER BY n.status DESC".to_owned(),
        "MATCH (n:Person) RETURN n.status AS s, count(n) AS k ORDER BY k DESC, s ASC".to_owned(),
        "MATCH (n:Person) RETURN n ORDER BY confidence(n) DESC, n.email ASC".to_owned(),
        format!("MATCH (n:Person) WHERE n.email = 'u{probe}@ex.org' RETURN n ORDER BY n.age"),
        "MATCH (n:Person) WHERE n.email = 'nobody' RETURN n ORDER BY n.age".to_owned(),
        "MATCH (n:Nope) RETURN n ORDER BY n.age".to_owned(),
        format!("{hop} ORDER BY r.target DESC, r.id ASC"),
        format!("{hop} ORDER BY r.type ASC, r.source ASC, r.id DESC"),
        format!("{hop} ORDER BY f.age ASC, r.missing ASC, r.id ASC"),
    ]);
    out
}

/// Which statements a mode runs (`LEDGER_SET`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Set {
    Limit,
    Full,
}

impl Set {
    fn from_env() -> Self {
        match std::env::var("LEDGER_SET").as_deref() {
            Ok("full") => Set::Full,
            _ => Set::Limit,
        }
    }

    fn statements(self, probe: usize) -> [String; 4] {
        match self {
            Set::Limit => statements(probe),
            Set::Full => full_statements(probe),
        }
    }

    fn edge_statements(self, probe: usize) -> Vec<String> {
        match self {
            Set::Limit => edge_statements(probe),
            Set::Full => full_edge_statements(probe),
        }
    }

    fn oracle(self, fx: &Fixture, probe: usize) -> [Vec<u64>; 4] {
        match self {
            Set::Limit => oracle(fx, probe),
            Set::Full => full_oracle(fx, probe),
        }
    }
}

/// Edge-case statements for the equivalence digest. Several have ties with
/// no tiebreaker: their order is the input order, which a stable sort keeps.
/// One sorts by a key its `RETURN` list leaves out: AQL then ignores that key
/// (a bug this run found), and the digest pins today's rows, whatever they
/// are. None sorts by `city`: a stored `null` next to strings makes the
/// comparator not a total order, and the sort can panic (#4075's root cause).
fn edge_statements(probe: usize) -> Vec<String> {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let mut out: Vec<String> = statements(probe).into();
    out.extend([
        "MATCH (n:Person) RETURN n ORDER BY n.age DESC LIMIT 10".to_owned(),
        "MATCH (n:Person) RETURN n ORDER BY n.age ASC LIMIT 10".to_owned(),
        "MATCH (n:Person) RETURN n.name, n.age ORDER BY n.age DESC, n.email ASC LIMIT 10"
            .to_owned(),
        "MATCH (n:Person) RETURN n ORDER BY n.missing ASC LIMIT 4".to_owned(),
        "MATCH (n:Person) RETURN n ORDER BY n.missing DESC SKIP 3 LIMIT 4".to_owned(),
        "MATCH (n:Person) RETURN n ORDER BY n.status ASC, n.age DESC LIMIT 12".to_owned(),
        "MATCH (n:Person) RETURN n ORDER BY n.verified DESC, n.status ASC, n.age ASC LIMIT 9"
            .to_owned(),
        "MATCH (n:Person) RETURN n ORDER BY n.age DESC LIMIT 0".to_owned(),
        "MATCH (n:Person) RETURN n ORDER BY n.age DESC SKIP 100000 LIMIT 5".to_owned(),
        "MATCH (n:Person) RETURN n ORDER BY n.age DESC SKIP 7".to_owned(),
        format!("MATCH (n:Person) WHERE n.city = '{city}' RETURN n ORDER BY n.age ASC LIMIT 100000"),
        format!("MATCH (n:Person) WHERE n.city = '{city}' RETURN n ORDER BY n.status DESC SKIP 2 LIMIT 3"),
        format!("MATCH (n:Person) WHERE n.email = 'u{probe}@ex.org' RETURN n ORDER BY n.age LIMIT 1"),
        "MATCH (n:Person) WHERE n.email = 'nobody' RETURN n ORDER BY n.age LIMIT 3".to_owned(),
        "MATCH (n:Company) RETURN n.name ORDER BY n.age DESC, n.name ASC LIMIT 6".to_owned(),
        "MATCH (n:Doc) RETURN n ORDER BY n.age ASC LIMIT 1000".to_owned(),
        "MATCH (n:Nope) RETURN n ORDER BY n.age LIMIT 3".to_owned(),
        "MATCH (n) RETURN n ORDER BY n.age DESC LIMIT 25".to_owned(),
        "MATCH (n:Person) RETURN DISTINCT n.status ORDER BY n.status ASC LIMIT 3".to_owned(),
        format!(
            "MATCH (n:Person)-[:KNOWS]->(f:Person) WHERE n.city = '{city}' RETURN f \
             ORDER BY f.age DESC LIMIT 10"
        ),
        "MATCH (n:Person) RETURN n.city AS c, count(n) AS k ORDER BY k DESC LIMIT 3".to_owned(),
        format!(
            "MATCH (n:Person) WHERE n.age > {} RETURN n ORDER BY n.age DESC, n.name ASC \
             SKIP 5 LIMIT 5",
            probe % 80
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
    set: Set,
    node_count: usize,
    iters: usize,
    only: Option<usize>,
) -> Work {
    let mut work = Work::default();
    for i in 0..iters {
        let probe = (i * 37 + 3) % node_count;
        for (k, q) in set.statements(probe).into_iter().enumerate() {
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

fn node_ids_in_order(rows: &[QueryRow]) -> Vec<u64> {
    rows.iter()
        .filter_map(|r| match &r.entity {
            EntityResult::Node(n) => Some(n.id.as_u64()),
            _ => None,
        })
        .collect()
}

/// A number for ordering, or `None` for null / absent / not a number.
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

/// Independent oracle for the four workload statements: every live `Person`
/// (unscoped `execute_aql` reads every namespace), filtered and sorted in
/// Rust by a total order, then skipped and limited. Every node in the
/// fixture has a number `age`, a `name` and an `email`, so no key is null.
fn oracle(fx: &Fixture, probe: usize) -> [Vec<u64>; 4] {
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let status = STATUSES[probe % 2];
    let lo = (probe % 80) as f64;
    // (id, age, email, name) per query.
    let mut sets: [Vec<(u64, f64, String, String)>; 4] = Default::default();
    for (i, id) in fx.ids.iter().enumerate() {
        let Ok(n) = fx.db.get_node(*id) else { continue };
        if label_of(i) != "Person" {
            continue;
        }
        let p = &n.properties;
        let (Some(age), Some(email), Some(name)) =
            (num(p, "age"), text(p, "email"), text(p, "name"))
        else {
            panic!("fixture node {i} lacks age/email/name");
        };
        let row = (id.as_u64(), age, email, name);
        sets[0].push(row.clone());
        if text(p, "city").as_deref() == Some(city.as_str()) {
            sets[1].push(row.clone());
        }
        if text(p, "status").as_deref() == Some(status) {
            sets[2].push(row.clone());
        }
        if age > lo {
            sets[3].push(row);
        }
    }
    let by_age_desc_email = |a: &(u64, f64, String, String), b: &(u64, f64, String, String)| {
        b.1.total_cmp(&a.1).then_with(|| a.2.cmp(&b.2))
    };
    sets[0].sort_by(by_age_desc_email);
    sets[1].sort_by(by_age_desc_email);
    sets[2].sort_by(|a, b| a.2.cmp(&b.2));
    sets[3].sort_by(|a, b| a.3.cmp(&b.3));
    let page = |v: &[(u64, f64, String, String)], skip: usize, take: usize| -> Vec<u64> {
        v.iter().skip(skip).take(take).map(|r| r.0).collect()
    };
    [
        page(&sets[0], 0, 10),
        page(&sets[1], 0, 10),
        page(&sets[2], 20, 20),
        page(&sets[3], 0, 5),
    ]
}

/// Independent oracle for [`full_statements`]: every live node, filtered in
/// Rust and sorted by a total order. The one-hop statement returns one row
/// for each distinct `(source, target)` pair.
fn full_oracle(fx: &Fixture, probe: usize) -> [Vec<u64>; 4] {
    struct Row {
        id: u64,
        age: f64,
        email: String,
        name: String,
        status: String,
    }
    let city = city_of(probe | 3).unwrap_or_else(|| "city0".to_owned());
    let row = |id: NodeId, p: &PropertyMap| Row {
        id: id.as_u64(),
        age: num(p, "age").expect("age"),
        email: text(p, "email").expect("email"),
        name: text(p, "name").expect("name"),
        status: text(p, "status").expect("status"),
    };
    let mut sets: [Vec<Row>; 4] = Default::default();
    for (i, id) in fx.ids.iter().enumerate() {
        let Ok(n) = fx.db.get_node(*id) else { continue };
        if label_of(i) != "Person" {
            continue;
        }
        let r = row(*id, &n.properties);
        if r.status == STATUSES[probe % 2] {
            sets[1].push(row(*id, &n.properties));
        }
        if r.age > (probe % 80) as f64 {
            sets[2].push(row(*id, &n.properties));
        }
        if text(&n.properties, "city").as_deref() == Some(city.as_str()) {
            let mut targets: Vec<NodeId> = fx
                .db
                .get_outgoing_edges(*id)
                .into_iter()
                .filter_map(|e| fx.db.get_edge(e).ok())
                .map(|e| e.target)
                .collect();
            targets.sort_unstable();
            targets.dedup();
            for t in targets {
                let n = fx.db.get_node(t).expect("edge target");
                sets[3].push(row(t, &n.properties));
            }
        }
        sets[0].push(r);
    }
    let oldest = |a: &Row, b: &Row| b.age.total_cmp(&a.age).then_with(|| a.email.cmp(&b.email));
    sets[0].sort_by(oldest);
    sets[1].sort_by(|a, b| a.email.cmp(&b.email));
    sets[2].sort_by(|a, b| {
        a.status
            .cmp(&b.status)
            .then_with(|| b.age.total_cmp(&a.age))
            .then_with(|| a.name.cmp(&b.name))
    });
    sets[3].sort_by(oldest);
    sets.map(|rows| rows.iter().map(|r| r.id).collect())
}

fn verify(fx: &Fixture, set: Set, node_count: usize) {
    let mut checked = 0_usize;
    let mut mismatched = 0_usize;
    let mut rows_total = 0_usize;
    let probes: Vec<usize> = (0..node_count)
        .step_by((node_count / 60).max(1))
        .chain([1, 11, 13, 41, 89, 97, 194])
        .filter(|p| *p < node_count)
        .collect();
    for &probe in &probes {
        for (q, want) in set
            .statements(probe)
            .iter()
            .zip(set.oracle(fx, probe).iter())
        {
            let got = node_ids_in_order(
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
                    let show = |ids: &[u64]| -> Vec<String> {
                        ids.iter()
                            .map(|id| {
                                fx.db.get_node(NodeId::new(*id).expect("id")).map_or_else(
                                    |_| format!("{id}:gone"),
                                    |n| {
                                        format!(
                                            "{id}:{:?}/{:?}",
                                            n.properties.get("age"),
                                            n.properties.get("email")
                                        )
                                    },
                                )
                            })
                            .collect()
                    };
                    println!(
                        "MISMATCH {q}\n  aql   ={:?}\n  oracle={:?}",
                        show(&got[..got.len().min(20)]),
                        show(&want[..want.len().min(20)])
                    );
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
    let mut cols: Vec<String> = r
        .columns
        .iter()
        .flatten()
        .map(|(k, v)| format!("{k}={v:?}"))
        .collect();
    cols.sort_unstable();
    format!("{entity} {cols:?}")
}

fn dump(fx: &Fixture, set: Set, node_count: usize) {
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
        for q in set.edge_statements(probe) {
            for (name, scope) in &scopes {
                let res = match scope {
                    None => fx.db.execute_aql(&q),
                    Some(s) => fx.db.execute_aql_scoped(&q, s.clone()),
                }
                .and_then(|r| r.collect_all());
                let lines: Vec<String> = match res {
                    // Ordered statements: row order is part of the result.
                    Ok(rows) => rows.iter().map(row_line).collect(),
                    Err(e) => {
                        errors += 1;
                        vec![format!("err {e}")]
                    }
                };
                if verbose {
                    println!("{name} {q}\n  {}", lines.join("\n  "));
                }
                rows_total += lines.len();
                statements_run += 1;
                (name, &q, lines).hash(&mut h);
            }
            #[cfg(feature = "cypher")]
            {
                let res = fx.db.execute_cypher(&q).and_then(|r| r.collect_all());
                let lines: Vec<String> = match res {
                    Ok(rows) => rows.iter().map(row_line).collect(),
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
fn explain(fx: &Fixture, set: Set) {
    for q in set.statements(3) {
        for prefix in ["EXPLAIN", "PROFILE"] {
            let rows = match fx
                .db
                .execute_cypher(&format!("{prefix} {q}"))
                .and_then(|r| r.collect_all())
            {
                Ok(rows) => rows,
                // Cypher cannot EXPLAIN the two-variable statement of `full`.
                Err(e) => {
                    println!("-- {prefix} {q}\n{e}\n");
                    continue;
                }
            };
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
fn explain(_fx: &Fixture, _set: Set) {
    println!("explain mode needs --features cypher");
}

fn main() {
    let node_count = env_usize("LEDGER_NODES", 5_000);
    let iters = env_usize("LEDGER_QUERY_ITERS", 20);
    let mode = std::env::var("LEDGER_MODE").unwrap_or_else(|_| "run".to_owned());
    let set = Set::from_env();
    let fx = build_fixture(node_count);
    match mode.as_str() {
        "verify" => verify(&fx, set, node_count),
        "dump" => dump(&fx, set, node_count),
        "explain" => explain(&fx, set),
        _ => {
            let only = std::env::var("LEDGER_ONLY")
                .ok()
                .and_then(|s| s.parse().ok());
            let work = run_queries(&fx.db, set, node_count, iters, only);
            println!("rows={} nodes={node_count} iters={iters}", work.rows);
        }
    }
}
