//! Ledger harness: AQL temporal joins (`ALIGN`) on a production-shaped
//! fixture.
//!
//! "What was each customer's tier at the moment each of their orders was
//! placed?" is the question `docs/guides/temporal-joins.md` opens with. Each
//! statement goes through the public [`AletheiaDB::execute_aql`] entry point
//! (the MCP `query` tool's default language).
//!
//! The fixture, for `LEDGER_NODES` = N purchases:
//!
//! - N `Purchase` nodes with 1 to 4 versions (placed, paid, shipped, closed),
//!   N/10 `Customer`, N/10 `Product` and N/200 `Supplier` nodes;
//! - customers have 1 to 12 versions, every 50th has 60; products 1 to 6;
//!   suppliers 4 to 27. Many updates write one property of a six-property map;
//! - degree skew: `PLACED_BY` targets are drawn as `n * u^3`, so the first
//!   customers have hundreds of orders and most have a few or none;
//!   `SUPPLIED_BY` as `n * u^2`;
//! - valid time is explicit (2023-2024). A customer can start after its first
//!   order (absent, so `null`), 1 customer in 17 has a same-instant
//!   correction recorded after the transaction-time pin, 1 in 23 is retracted
//!   in the range, 1 edge in 19 is closed in the range;
//! - every 11th purchase and every 13th customer is in a second namespace
//!   (`agent_a`);
//! - `Account` nodes with parallel `REFERS` edges and self-loops, for the
//!   equivalence digest only.
//!
//! Modes (`LEDGER_MODE`):
//!
//! - `run` (default): `LEDGER_QUERY_ITERS` rounds of the four workload
//!   statements inside `run_queries`, the function to profile with
//!   `--toggle-collect`.
//! - `verify`: compares every workload answer with an independent client-side
//!   loop over `get_node_history`, `get_node_at_time` and `get_edge_at_time`
//!   (the loop the guide says `ALIGN` replaces). Prints the mismatch count.
//! - `dump`: prints a digest of the rows of every workload and edge-case
//!   statement under three namespace scopes.
//! - `explain`: prints the physical plan of every workload statement.
//!
//! ```text
//! cargo build --profile bench --example ledger_temporal_join_workload
//! LEDGER_MODE=verify target/release/examples/ledger_temporal_join_workload
//! valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger.cg \
//!     target/release/examples/ledger_temporal_join_workload
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 2000), `LEDGER_QUERY_ITERS` (default 5),
//! `LEDGER_ONLY` (`0`..`3`: run one workload statement only).
//! Baselines and results: `docs/performance/ledger/temporal-join.md`.

use aletheiadb::api::transaction::WriteRequestOptions;
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::graph::Node;
use aletheiadb::core::namespace::{Namespace, NamespaceScope};
use aletheiadb::core::temporal::{Timestamp, time};
use aletheiadb::prelude::*;
use aletheiadb::query::QueryRow;
use aletheiadb::query::temporal_window::{format_rfc3339, parse_boundary_micros};
use std::collections::BTreeMap;

const AGENT_NS: &str = "agent_a";
const DAY: i64 = 86_400_000_000;
/// 2023-01-01T00:00:00Z in microseconds.
const START: i64 = 1_672_531_200_000_000;
const PURCHASE_STATES: [&str; 4] = ["placed", "paid", "shipped", "closed"];

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn day(d: usize) -> Timestamp {
    Timestamp::from(START + DAY * d as i64)
}

fn at(d: usize) -> WriteRequestOptions {
    WriteRequestOptions::new().with_valid_from(day(d))
}

fn customer_versions(i: usize) -> usize {
    if i.is_multiple_of(50) { 60 } else { 1 + i % 12 }
}

struct Rng(u64);

impl Rng {
    /// The next value in `[0, 1)`.
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % 10_000) as f64 / 10_000.0
    }
}

struct Fixture {
    db: AletheiaDB,
    /// `(purchase, customer, edge)` for every order.
    orders: Vec<(NodeId, NodeId, EdgeId)>,
    /// `(product, supplier, edge)`.
    supplies: Vec<(NodeId, NodeId, EdgeId)>,
    customers: usize,
    /// A transaction time between the first writes and the corrections.
    pin: i64,
    _dir: tempfile::TempDir,
}

/// Creates a node at `days[0]` and writes `key` once more at each later day.
fn create_with_history(
    db: &AletheiaDB,
    label: &str,
    first: PropertyMap,
    days: &[usize],
    update: impl Fn(usize) -> PropertyMap,
    namespace: Option<&str>,
) -> NodeId {
    let mut opts = at(days[0]);
    if let Some(ns) = namespace {
        opts = opts.with_namespace(Namespace::new(ns).expect("namespace name"));
    }
    let id = db
        .create_node_with_options(label, first, opts)
        .expect("create node");
    for (v, d) in days.iter().enumerate().skip(1) {
        db.update_node_with_options(id, update(v), at(*d))
            .expect("update node");
    }
    id
}

fn build_fixture(n: usize) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("ledger-tjoin-")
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
    for (label, key) in [("Customer", "email"), ("Purchase", "ref")] {
        db.property_index(label, key).enable().expect("index");
    }

    let (n_customers, n_suppliers) = ((n / 10).max(10), (n / 200).max(4));
    let n_products = (n / 10).max(10);

    let customers: Vec<NodeId> = (0..n_customers)
        .map(|i| {
            let versions = customer_versions(i);
            // Every 7th customer record starts in March, after some orders.
            let first = if i % 7 == 3 { 60 } else { 0 };
            let step = (700 - first) / versions;
            let days: Vec<usize> = (0..versions).map(|v| first + v * step).collect();
            let mut props = PropertyMapBuilder::new()
                .insert("name", format!("Customer {i}"))
                .insert("email", format!("c{i}@ex.org"))
                .insert("country", ["DE", "FR", "US", "JP"][i % 4])
                .insert("tier", 0_i64)
                .insert("credit", (i % 90) as i64 * 100);
            if i % 10 >= 3 {
                props = props.insert("segment", format!("seg{}", i % 6));
            }
            let update = |v: usize| {
                let b = PropertyMapBuilder::new();
                match v % 3 {
                    0 => b.insert("credit", (v * 50) as i64).build(),
                    _ => b.insert("tier", (v % 5) as i64).build(),
                }
            };
            let ns = i.is_multiple_of(13).then_some(AGENT_NS);
            create_with_history(&db, "Customer", props.build(), &days, update, ns)
        })
        .collect();

    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut orders = Vec::with_capacity(n);
    for i in 0..n {
        let placed = (i * 37) % 640;
        let days: Vec<usize> = (0..=(i % 4)).map(|v| placed + v * 5).collect();
        let props = PropertyMapBuilder::new()
            .insert("ref", format!("PO-{i}"))
            .insert("total", ((i * 13) % 5_000) as i64)
            .insert("currency", "EUR")
            .insert("status", PURCHASE_STATES[0])
            .build();
        let update = |v: usize| {
            PropertyMapBuilder::new()
                .insert("status", PURCHASE_STATES[v])
                .build()
        };
        let ns = i.is_multiple_of(11).then_some(AGENT_NS);
        let order = create_with_history(&db, "Purchase", props, &days, update, ns);
        let u = rng.unit();
        let customer = customers[(n_customers as f64 * u * u * u) as usize];
        let edge = db
            .create_edge_with_options(
                order,
                customer,
                "PLACED_BY",
                PropertyMapBuilder::new().build(),
                at(placed),
            )
            .expect("create edge");
        orders.push((order, customer, edge));
    }

    let suppliers: Vec<NodeId> = (0..n_suppliers)
        .map(|i| {
            let days: Vec<usize> = (0..4 + i % 24).map(|v| v * 25).collect();
            let props = PropertyMapBuilder::new()
                .insert("name", format!("Supplier {i}"))
                .insert("rating", 3_i64)
                .insert("region", format!("r{}", i % 5))
                .build();
            let update = |v: usize| {
                PropertyMapBuilder::new()
                    .insert("rating", (v % 6) as i64)
                    .build()
            };
            create_with_history(&db, "Supplier", props, &days, update, None)
        })
        .collect();
    let supplies: Vec<(NodeId, NodeId, EdgeId)> = (0..n_products)
        .map(|i| {
            let days: Vec<usize> = (0..=(i % 6)).map(|v| i % 30 + v * 100).collect();
            let props = PropertyMapBuilder::new()
                .insert("sku", format!("SKU-{i}"))
                .insert("price", (i % 400) as i64)
                .build();
            let update = |v: usize| {
                PropertyMapBuilder::new()
                    .insert("price", (i % 400 + v * 10) as i64)
                    .build()
            };
            let product = create_with_history(&db, "Product", props, &days, update, None);
            let u = rng.unit();
            let supplier = suppliers[(n_suppliers as f64 * u * u) as usize];
            let none = PropertyMapBuilder::new().build();
            let edge = db
                .create_edge_with_options(product, supplier, "SUPPLIED_BY", none, at(i % 30))
                .expect("create edge");
            (product, supplier, edge)
        })
        .collect();

    // Self-loops and parallel edges, read by the digest only.
    let accounts: Vec<NodeId> = (0..12)
        .map(|i: usize| {
            let days: Vec<usize> = (0..=i % 5).map(|v| i + v * 40).collect();
            let level = |v: usize| {
                PropertyMapBuilder::new()
                    .insert("level", (i * 10 + v) as i64)
                    .build()
            };
            create_with_history(&db, "Account", level(0), &days, level, None)
        })
        .collect();
    for (a, b) in [
        (0, 0),
        (0, 0),
        (1, 0),
        (1, 0),
        (2, 0),
        (0, 2),
        (4, 4),
        (5, 4),
    ] {
        let none = PropertyMapBuilder::new().build();
        db.create_edge_with_options(accounts[a], accounts[b], "REFERS", none, at(a * 7))
            .expect("create edge");
    }

    // Corrections and closures, all recorded after the pin.
    let pin = time::now().wallclock();
    std::thread::sleep(std::time::Duration::from_millis(2));
    for (i, id) in customers.iter().enumerate() {
        if i % 17 == 5 {
            let first = if i % 7 == 3 { 60 } else { 0 };
            let step = (700 - first) / customer_versions(i);
            let last = first + (customer_versions(i) - 1) * step;
            let fixed = PropertyMapBuilder::new().insert("tier", 9_i64).build();
            db.update_node_with_options(*id, fixed, at(last))
                .expect("correct node");
        }
        if i % 23 == 7 {
            db.retract_node_detach(*id, day(705)).expect("retract node");
        }
    }
    for (i, (_, _, edge)) in orders.iter().enumerate() {
        if i.is_multiple_of(19) && db.get_edge(*edge).is_ok() {
            db.retract_edge(*edge, day((i * 37) % 640 + 7))
                .expect("retract edge");
        }
    }

    Fixture {
        db,
        orders,
        supplies,
        customers: n_customers,
        pin,
        _dir: dir,
    }
}

/// The alignment range of one round: a quarter that moves with `probe`.
fn range(probe: usize) -> (i64, i64) {
    let from = (probe * 31) % 600;
    (START + DAY * from as i64, START + DAY * (from + 91) as i64)
}

fn over(probe: usize) -> String {
    let (from, to) = range(probe);
    format!(
        "OVER VALID_TIME FROM '{}' TO '{}'",
        format_rfc3339(from),
        format_rfc3339(to)
    )
}

/// The four workload statements for one probe index.
///
/// 0. every order event of a quarter with the customer's tier (the guide's
///    first example);
/// 1. product price with supplier rating over a quarter (its second example);
/// 2. one customer's order events with the tier at each;
/// 3. one order's events with the customer's tier: no entity repeats.
fn statements(probe: usize, n_customers: usize, n_orders: usize) -> [String; 4] {
    let over = over(probe);
    let customer = (probe * probe) % n_customers;
    let order = probe % n_orders;
    [
        format!(
            "MATCH (o:Purchase)-[:PLACED_BY]->(c:Customer) ALIGN EVENTS DRIVER o {over} \
             RETURN o, c, o.total AS total, c.tier AS tier"
        ),
        format!(
            "MATCH (p:Product)-[:SUPPLIED_BY]->(s:Supplier) ALIGN OVERLAP {over} \
             RETURN p, s, p.price AS price, s.rating AS rating"
        ),
        format!(
            "MATCH (c:Customer {{email: 'c{customer}@ex.org'}})<-[:PLACED_BY]-(o:Purchase) \
             ALIGN EVENTS DRIVER o {over} \
             RETURN o, c, o.total AS total, c.tier AS tier"
        ),
        format!(
            "MATCH (o:Purchase {{ref: 'PO-{order}'}})-[:PLACED_BY]->(c:Customer) \
             ALIGN EVENTS DRIVER o {over} \
             RETURN o, c, o.total AS total, c.tier AS tier"
        ),
    ]
}

/// Edge-case statements for the equivalence digest.
fn edge_statements(fx: &Fixture, probe: usize) -> Vec<String> {
    let mut out: Vec<String> = statements(probe, fx.customers, fx.orders.len()).into();
    let over = over(probe);
    let all = "OVER VALID_TIME FROM '2022-06-01T00:00:00Z' TO '2025-06-01T00:00:00Z'";
    let pin = format_rfc3339(fx.pin);
    out.extend([
        // The driver is the shared far node, and gets no edge gate.
        format!(
            "MATCH (o:Purchase)-[:PLACED_BY]->(c:Customer) ALIGN EVENTS DRIVER c {over} \
             RETURN o, c, c.tier AS tier, o.status AS status"
        ),
        format!(
            "MATCH (o:Purchase)-[:PLACED_BY]->(c:Customer) ALIGN OVERLAP {over} \
             RETURN o, c, c.tier AS tier, c.segment AS segment, c.missing AS missing"
        ),
        format!(
            "MATCH (o:Purchase)-[:PLACED_BY]->(c:Customer) ALIGN EVENTS DRIVER o {over} \
             AS OF SYSTEM_TIME '{pin}' RETURN o, c, c.tier AS tier"
        ),
        format!(
            "MATCH (s:Supplier)<-[:SUPPLIED_BY]-(p:Product) ALIGN OVERLAP {over} \
             RETURN p, s, s.rating AS rating"
        ),
        format!("MATCH (c:Customer) ALIGN EVENTS DRIVER c {over} RETURN c, c.tier AS tier"),
        // Self-loops and parallel edges: one node in both roles of a row.
        format!(
            "MATCH (a:Account)-[:REFERS]->(b:Account) ALIGN EVENTS DRIVER a {all} \
             RETURN a, b, a.level AS al, b.level AS bl"
        ),
        format!(
            "MATCH (a:Account)-[:REFERS]->(b:Account) ALIGN OVERLAP {all} \
             RETURN a, b, a.level AS al, b.level AS bl"
        ),
        format!("MATCH (a:Nope)-[:PLACED_BY]->(b:Customer) ALIGN OVERLAP {over} RETURN a, b"),
        // Bound at the pin: edges and customers closed later are participants.
        format!(
            "AS OF '{}', '{pin}' MATCH (o:Purchase)-[:PLACED_BY]->(c:Customer) \
             ALIGN EVENTS DRIVER o {all} RETURN o, c, c.tier AS tier",
            format_rfc3339(range(probe).0)
        ),
        format!(
            "AS OF '{}', '{pin}' MATCH (o:Purchase)-[:PLACED_BY]->(c:Customer) \
             ALIGN OVERLAP {all} RETURN o, c, c.tier AS tier",
            format_rfc3339(range(probe).0)
        ),
        // A pin before any write: every participant is absent.
        format!(
            "MATCH (o:Purchase)-[:PLACED_BY]->(c:Customer) ALIGN EVENTS DRIVER o {over} \
             AS OF SYSTEM_TIME '2023-01-01T00:00:00Z' RETURN o, c, c.tier AS tier"
        ),
    ]);
    out
}

// Not inlined, so `--toggle-collect='*run_queries*'` always finds it.
#[inline(never)]
fn run_queries(fx: &Fixture, iters: usize, only: Option<usize>) -> usize {
    let mut rows = 0;
    for i in 0..iters {
        for (k, q) in statements(i * 37 + 3, fx.customers, fx.orders.len())
            .iter()
            .enumerate()
        {
            if only.is_some_and(|o| o != k) {
                continue;
            }
            rows += fx
                .db
                .execute_aql(q)
                .and_then(|r| r.collect_all())
                .expect("execute_aql")
                .len();
        }
    }
    rows
}

fn int_col(row: &QueryRow, name: &str) -> Option<i64> {
    match row.columns.iter().flatten().find(|(k, _)| k == name) {
        Some((_, PropertyValue::Int(i))) => Some(*i),
        _ => None,
    }
}

fn micros_col(row: &QueryRow, name: &str) -> i64 {
    match row.columns.iter().flatten().find(|(k, _)| k == name) {
        Some((_, PropertyValue::String(s))) => parse_boundary_micros(s).expect("rfc3339"),
        other => panic!("no {name} column: {other:?}"),
    }
}

fn int_prop(node: &Node, key: &str) -> Option<i64> {
    match node.properties.get(key) {
        Some(PropertyValue::Int(i)) => Some(*i),
        _ => None,
    }
}

/// `(instant, purchase, total, tier)` of the client-side loop for `orders`.
type EventRow = (i64, u64, Option<i64>, Option<i64>);

fn event_oracle(fx: &Fixture, orders: &[(NodeId, NodeId, EdgeId)], probe: usize) -> Vec<EventRow> {
    let (from, to) = range(probe);
    let now = time::now();
    let mut out = Vec::new();
    for (order, customer, edge) in orders {
        // `MATCH` binds at the current state.
        if fx.db.get_edge(*edge).is_err() {
            continue;
        }
        let mut instants: Vec<i64> = fx
            .db
            .get_node_history(*order)
            .expect("history")
            .versions
            .iter()
            .map(|v| v.temporal.valid_time().start().wallclock())
            .filter(|t| (from..to).contains(t))
            .collect();
        instants.sort_unstable();
        instants.dedup();
        for t in instants {
            let vt = Timestamp::from(t);
            let o = fx.db.get_node_at_time(*order, vt, now).expect("driver");
            let tier = fx
                .db
                .get_edge_at_time(*edge, vt, now)
                .and_then(|_| fx.db.get_node_at_time(*customer, vt, now))
                .ok()
                .and_then(|c| int_prop(&c, "tier"));
            out.push((t, order.as_u64(), int_prop(&o, "total"), tier));
        }
    }
    out.sort_unstable();
    out
}

/// `(product, day) -> (price, rating)` for every day both held.
type DailyStates = BTreeMap<(u64, i64), (Option<i64>, Option<i64>)>;

fn overlap_oracle(fx: &Fixture, probe: usize) -> DailyStates {
    let (from, to) = range(probe);
    let now = time::now();
    let mut out = BTreeMap::new();
    for (product, supplier, edge) in &fx.supplies {
        for d in 0..(to - from) / DAY {
            let t = from + d * DAY;
            let vt = Timestamp::from(t);
            if let (Ok(p), Ok(s), Ok(_)) = (
                fx.db.get_node_at_time(*product, vt, now),
                fx.db.get_node_at_time(*supplier, vt, now),
                fx.db.get_edge_at_time(*edge, vt, now),
            ) {
                out.insert(
                    (product.as_u64(), t),
                    (int_prop(&p, "price"), int_prop(&s, "rating")),
                );
            }
        }
    }
    out
}

fn verify(fx: &Fixture) {
    let (mut checked, mut mismatched, mut compared) = (0_usize, 0_usize, 0_usize);
    for probe in (0..20).map(|i| i * 37 + 3) {
        for (k, q) in statements(probe, fx.customers, fx.orders.len())
            .iter()
            .enumerate()
        {
            let rows = fx
                .db
                .execute_aql(q)
                .and_then(|r| r.collect_all())
                .expect("execute_aql");
            let ok = if k == 1 {
                // An overlap row stands for every day it covers.
                let mut got = BTreeMap::new();
                for r in &rows {
                    let (mut t, end) = (micros_col(r, "overlap_from"), micros_col(r, "overlap_to"));
                    let id = int_col(r, "p").expect("product id") as u64;
                    while t < end {
                        got.insert((id, t), (int_col(r, "price"), int_col(r, "rating")));
                        t += DAY;
                    }
                }
                compared += got.len();
                got == overlap_oracle(fx, probe)
            } else {
                let wanted: Vec<_> = match k {
                    0 => fx.orders.clone(),
                    2 => {
                        let email = format!("c{}@ex.org", (probe * probe) % fx.customers);
                        let hit = fx.db.find_nodes_by_property(
                            "Customer",
                            "email",
                            &PropertyValue::from(email.as_str()),
                        );
                        let of_customer = |o: &&(NodeId, NodeId, EdgeId)| hit.contains(&o.1);
                        fx.orders.iter().filter(of_customer).copied().collect()
                    }
                    _ => vec![fx.orders[probe % fx.orders.len()]],
                };
                let mut got: Vec<EventRow> = rows
                    .iter()
                    .map(|r| {
                        (
                            micros_col(r, "align_valid_time"),
                            int_col(r, "o").expect("order id") as u64,
                            int_col(r, "total"),
                            int_col(r, "tier"),
                        )
                    })
                    .collect();
                got.sort_unstable();
                compared += got.len();
                got == event_oracle(fx, &wanted, probe)
            };
            checked += 1;
            if !ok {
                mismatched += 1;
                println!("MISMATCH q{k} probe={probe} rows={}", rows.len());
            }
        }
    }
    println!("verify: queries={checked} mismatched_queries={mismatched} compared_rows={compared}");
}

/// Prints a digest over the rows of every statement under three scopes. The
/// rows of one statement are sorted: `MATCH` gives no order between matches.
fn dump(fx: &Fixture) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let agent = Namespace::new(AGENT_NS).expect("ns");
    let scopes = [
        ("unscoped", None),
        ("default", Some(NamespaceScope::default())),
        ("agent", Some(NamespaceScope::Single(agent))),
    ];
    let mut h = DefaultHasher::new();
    let (mut run, mut total, mut errors) = (0_usize, 0_usize, 0_usize);
    let verbose = std::env::var("LEDGER_DUMP_VERBOSE").is_ok();
    for probe in (0..12).map(|i| i * 41 + 3) {
        for (k, q) in edge_statements(fx, probe).iter().enumerate() {
            for (name, scope) in &scopes {
                let res = match scope {
                    None => fx.db.execute_aql(q),
                    Some(s) => fx.db.execute_aql_scoped(q, s.clone()),
                }
                .and_then(|r| r.collect_all());
                let mut lines: Vec<String> = match res {
                    Ok(rows) => rows.iter().map(|r| format!("{:?}", r.columns)).collect(),
                    Err(e) => {
                        errors += 1;
                        vec![format!("err {e}")]
                    }
                };
                lines.sort_unstable();
                if verbose {
                    println!("{name} q{k} {probe} rows={}", lines.len());
                }
                run += 1;
                total += lines.len();
                // Not the text: it holds the pin, a wall-clock time.
                (name, k, probe, lines).hash(&mut h);
            }
        }
    }
    println!(
        "dump: statements={run} rows={total} errors={errors} digest={:016x}",
        h.finish()
    );
}

/// The physical plan of every workload statement, from a planner without
/// statistics: its shape, not its costs.
fn explain(fx: &Fixture) {
    use aletheiadb::query::planner::{QueryPlanner, Statistics};
    use aletheiadb::storage::CurrentStorage;
    use std::sync::Arc;
    let planner = QueryPlanner::new(Arc::new(Statistics::new()), Arc::new(CurrentStorage::new()));
    for q in statements(3, fx.customers, fx.orders.len()) {
        let query = aletheiadb::query::parse_query(&q).expect("parse");
        println!("-- {q}");
        match planner.plan(query) {
            Ok(plan) => println!("{}", plan.explain()),
            Err(e) => println!("err {e}"),
        }
    }
}

fn main() {
    let n = env_usize("LEDGER_NODES", 2_000);
    let iters = env_usize("LEDGER_QUERY_ITERS", 5);
    let mode = std::env::var("LEDGER_MODE").unwrap_or_else(|_| "run".to_owned());
    let fx = build_fixture(n);
    match mode.as_str() {
        "verify" => verify(&fx),
        "dump" => dump(&fx),
        "explain" => explain(&fx),
        _ => {
            let only = std::env::var("LEDGER_ONLY")
                .ok()
                .and_then(|s| s.parse().ok());
            let rows = run_queries(&fx, iters, only);
            println!("rows={rows} orders={n} iters={iters}");
        }
    }
}
