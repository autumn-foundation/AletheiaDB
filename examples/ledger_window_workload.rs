//! Ledger harness: AQL temporal aggregation windows (`WINDOW`) on a
//! production-shaped fixture.
//!
//! "What was the monthly recurring revenue at the start of each month?" and
//! "how many accounts changed plan each week?" are the two kinds of question
//! `docs/query-language-design.md` gives for `WINDOW`. Each statement goes
//! through the public [`AletheiaDB::execute_aql`] entry point (the MCP `query`
//! tool's default language).
//!
//! The fixture, for `LEDGER_NODES` = N accounts:
//!
//! - 1 to 12 versions per account, every 50th has 120. Every update writes one
//!   property of a seven-property map;
//! - valid time is explicit (2023-2024) and on midnight UTC, so versions start
//!   exactly on window boundaries. Accounts start up to 200 days in, so the
//!   first windows of a range have no sample for them;
//! - `region` has 8 values, `email` is unique, both indexed. `mrr` is a string
//!   ("trial") for 1 account in 9, `seats` is absent for 3 in 10, `score` is a
//!   float with an exact binary value (a sum does not depend on scan order);
//! - after the transaction-time pin: 1 account in 17 gets a same-instant
//!   correction, 1 in 19 a backfill between two versions, 1 in 23 is retracted;
//! - every 13th account is in a second namespace (`agent_a`).
//!
//! Modes (`LEDGER_MODE`):
//!
//! - `run` (default): `LEDGER_QUERY_ITERS` rounds of the four workload
//!   statements inside `run_queries`, the function to profile with
//!   `--toggle-collect`.
//! - `verify`: compares every workload answer with an independent client-side
//!   loop of one `get_node_at_time` per account and window (the round trips
//!   the design document says `WINDOW` replaces). Prints the mismatch count.
//! - `dump`: prints a digest of the rows of every workload and edge-case
//!   statement under three namespace scopes.
//! - `explain`: prints the physical plan of every workload statement.
//!
//! ```text
//! cargo build --profile bench --example ledger_window_workload
//! LEDGER_MODE=verify target/release/examples/ledger_window_workload
//! valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger.cg \
//!     target/release/examples/ledger_window_workload
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 2000), `LEDGER_QUERY_ITERS` (default 5),
//! `LEDGER_ONLY` (`0`..`3`: run one workload statement only; `4`: the worst
//! case, one window per query, which is outside the mix).
//! Baselines and results: `docs/performance/ledger/window.md`.

use aletheiadb::api::transaction::WriteRequestOptions;
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::namespace::{Namespace, NamespaceScope};
use aletheiadb::core::temporal::{Timestamp, time};
use aletheiadb::prelude::*;
use aletheiadb::query::QueryRow;
use aletheiadb::query::temporal_window::{format_rfc3339, parse_boundary_micros};
use std::collections::BTreeSet;

const AGENT_NS: &str = "agent_a";
const DAY: i64 = 86_400_000_000;
/// 2023-01-01T00:00:00Z in microseconds.
const START: i64 = 1_672_531_200_000_000;
const PLANS: [&str; 4] = ["free", "team", "business", "enterprise"];
const REGIONS: usize = 8;
/// The statement outside the workload mix.
const WORST_CASE: usize = 4;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn at(d: usize) -> WriteRequestOptions {
    WriteRequestOptions::new().with_valid_from(Timestamp::from(START + DAY * d as i64))
}

/// The days on which account `i` gets a version, first to last.
fn version_days(i: usize) -> Vec<usize> {
    let versions = if i.is_multiple_of(50) {
        120
    } else {
        1 + i % 12
    };
    let first = (i * 37) % 200;
    let step = (700 - first) / versions;
    (0..versions).map(|v| first + v * step).collect()
}

struct Fixture {
    db: AletheiaDB,
    accounts: Vec<NodeId>,
    /// A transaction time between the first writes and the corrections.
    pin: i64,
    _dir: tempfile::TempDir,
}

fn mrr(i: usize, v: usize) -> PropertyValue {
    if i % 9 == 4 {
        PropertyValue::from("trial")
    } else {
        PropertyValue::Int(((i * 13 + v * 29) % 900) as i64)
    }
}

fn build_fixture(n: usize) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("ledger-window-")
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
    for key in ["email", "region"] {
        db.property_index("Account", key).enable().expect("index");
    }

    let accounts: Vec<NodeId> = (0..n)
        .map(|i| {
            let days = version_days(i);
            let mut props = PropertyMapBuilder::new()
                .insert("name", format!("Account {i}"))
                .insert("email", format!("a{i}@ex.org"))
                .insert("region", format!("r{}", i % REGIONS))
                .insert("plan", PLANS[i % 4])
                .insert("mrr", mrr(i, 0))
                .insert("score", (i % 40) as f64 * 0.25);
            if i % 10 >= 3 {
                props = props.insert("seats", (i % 60) as i64);
            }
            let mut opts = at(days[0]);
            if i.is_multiple_of(13) {
                opts = opts.with_namespace(Namespace::new(AGENT_NS).expect("namespace name"));
            }
            let id = db
                .create_node_with_options("Account", props.build(), opts)
                .expect("create node");
            for (v, d) in days.iter().enumerate().skip(1) {
                let b = PropertyMapBuilder::new();
                let update = match v % 4 {
                    // One update in four writes the plan it already has.
                    0 => b.insert("plan", PLANS[(i + v / 8) % 4]),
                    1 => b.insert("score", ((i + v) % 40) as f64 * 0.25),
                    _ => b.insert("mrr", mrr(i, v)),
                };
                db.update_node_with_options(id, update.build(), at(*d))
                    .expect("update node");
            }
            id
        })
        .collect();

    // Corrections, backfills and closures, all recorded after the pin.
    let pin = time::now().wallclock();
    std::thread::sleep(std::time::Duration::from_millis(2));
    for (i, id) in accounts.iter().enumerate() {
        let days = version_days(i);
        let fixed = || PropertyMapBuilder::new().insert("mrr", 5_000_i64).build();
        if i % 17 == 5 {
            db.update_node_with_options(*id, fixed(), at(days[days.len() - 1]))
                .expect("correct node");
        }
        if i % 19 == 3 && days.len() > 2 {
            db.update_node_with_options(*id, fixed(), at(days[1] + 1))
                .expect("backfill node");
        }
        if i % 23 == 7 {
            db.retract_node(*id, Timestamp::from(START + 705 * DAY))
                .expect("retract node");
        }
    }

    Fixture {
        db,
        accounts,
        pin,
        _dir: dir,
    }
}

/// `count` whole days from `from` as an `OVER` clause.
fn over(from: usize, days: usize) -> String {
    format!(
        "OVER VALID_TIME FROM '{}' TO '{}'",
        format_rfc3339(START + DAY * from as i64),
        format_rfc3339(START + DAY * (from + days) as i64)
    )
}

/// The statements for one probe index.
///
/// 0. revenue at the start of each month, over all accounts, two years;
/// 1. plan changes and writes per week, over all accounts, one year;
/// 2. a daily chart of one region over a quarter;
/// 3. a daily chart of one account over a year;
/// 4. one window: nothing to save (outside the mix, see [`WORST_CASE`]).
fn statements(probe: usize, n: usize) -> [String; 5] {
    let from = (probe * 31) % 300;
    let account = (probe * probe) % n;
    [
        format!(
            "MATCH (a:Account) WINDOW 1 month {} \
             RETURN COUNT(*) AS accounts, SUM(a.mrr) AS revenue, AVG(a.mrr) AS mean",
            over(0, 731)
        ),
        format!(
            "MATCH (a:Account) WINDOW 1 week {} \
             RETURN CHANGES(a.plan) AS plan_changes, CHANGES(*) AS writes",
            over(from, 365)
        ),
        format!(
            "MATCH (a:Account {{region: 'r{}'}}) WINDOW 1 day {} \
             RETURN AVG(a.mrr) AS mean, MAX(a.mrr) AS peak, COUNT(a.mrr) AS paying",
            probe % REGIONS,
            over(from, 90)
        ),
        format!(
            "MATCH (a:Account {{email: 'a{account}@ex.org'}}) WINDOW 1 day {} \
             RETURN MIN(a.mrr) AS lo, MAX(a.mrr) AS hi, CHANGES(a.mrr) AS changes",
            over(from, 365)
        ),
        format!(
            "MATCH (a:Account) WINDOW 1 year {} RETURN COUNT(*) AS accounts",
            over(from, 365)
        ),
    ]
}

/// Edge-case statements for the equivalence digest.
fn edge_statements(fx: &Fixture, probe: usize) -> Vec<String> {
    let mut out: Vec<String> = statements(probe, fx.accounts.len()).into();
    let from = (probe * 31) % 300;
    let pin = format_rfc3339(fx.pin);
    let every = "RETURN COUNT(*), COUNT(a.mrr), SUM(a.mrr), AVG(a.score), SUM(a.score), \
                 MIN(a.seats), MAX(a.score), CHANGES(*), CHANGES(a), CHANGES(a.mrr), \
                 CHANGES(a.score), CHANGES(a.missing), MIN(a.missing), COUNT(a.plan)";
    out.extend([
        // Before, across and after the whole history, every aggregate at once.
        format!(
            "MATCH (a:Account) WINDOW 5 days OVER VALID_TIME FROM '2022-06-01' TO '2025-06-01' {every}"
        ),
        // The last window is cut short by the range end.
        format!(
            "MATCH (a:Account) WINDOW 7 days {} {every}",
            over(from, 100)
        ),
        // A range that starts and ends one microsecond off midnight.
        format!(
            "MATCH (a:Account) WINDOW 1 week OVER VALID_TIME FROM {} TO {} {every}",
            START + DAY * from as i64 - 1,
            START + DAY * (from + 200) as i64 + 1
        ),
        format!(
            "MATCH (a:Account) WINDOW 1 month {} AS OF SYSTEM_TIME '{pin}' {every}",
            over(0, 731)
        ),
        // A pin before any write: no account has a version.
        format!(
            "MATCH (a:Account) WINDOW 1 month {} AS OF SYSTEM_TIME '2023-01-01' {every}",
            over(0, 731)
        ),
        // Bound at the pin: accounts retracted later are matched.
        format!(
            "AS OF '{}', '{pin}' MATCH (a:Account) WINDOW 1 week {} {every}",
            format_rfc3339(START + DAY * 690),
            over(300, 431)
        ),
        format!(
            "MATCH (a:Account {{region: 'r{}'}}) WINDOW 6 hours {} {every}",
            probe % REGIONS,
            over(from, 40)
        ),
        format!("MATCH (a:Nope) WINDOW 1 month {} {every}", over(from, 365)),
        format!("MATCH (a:Account) WINDOW 1 quarter {} {every}", over(0, 0)),
    ]);
    out
}

// Not inlined, so `--toggle-collect='*run_queries*'` always finds it.
#[inline(never)]
fn run_queries(fx: &Fixture, iters: usize, only: Option<usize>) -> usize {
    let mut rows = 0;
    for i in 0..iters {
        for (k, q) in statements(i * 37 + 3, fx.accounts.len()).iter().enumerate() {
            if only.map_or(k == WORST_CASE, |o| o != k) {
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

fn col<'a>(row: &'a QueryRow, name: &str) -> &'a PropertyValue {
    let found = row.columns.iter().flatten().find(|(k, _)| k == name);
    &found.unwrap_or_else(|| panic!("no {name} column")).1
}

fn micros_col(row: &QueryRow, name: &str) -> i64 {
    match col(row, name) {
        PropertyValue::String(s) => parse_boundary_micros(s).expect("rfc3339"),
        other => panic!("{name} is not a time: {other:?}"),
    }
}

/// An account as the client-side loop sees it.
struct ClientView {
    id: NodeId,
    /// The valid times at which a version starts.
    starts: BTreeSet<i64>,
}

impl ClientView {
    fn new(fx: &Fixture, id: NodeId) -> Self {
        let history = fx.db.get_node_history(id).expect("history");
        let starts = history
            .versions
            .iter()
            .map(|v| v.temporal.valid_time().start().wallclock())
            .collect();
        ClientView { id, starts }
    }

    /// The value of `key` at valid time `t`; the outer `None` is "no account".
    fn value_at(&self, fx: &Fixture, t: i64, key: &str) -> Option<Option<PropertyValue>> {
        let node = fx
            .db
            .get_node_at_time(self.id, Timestamp::from(t), time::now())
            .ok()?;
        Some(node.properties.get(key).cloned())
    }

    /// Versions that start in `[from, to)` and change `key`, and all of them.
    fn changes(&self, fx: &Fixture, from: i64, to: i64, key: &str) -> (i64, i64) {
        let starts = self.starts.range(from..to);
        let changed = starts.clone().filter(|t| {
            let now = self.value_at(fx, **t, key).flatten();
            now != self.value_at(fx, **t - 1, key).flatten()
        });
        (changed.count() as i64, starts.count() as i64)
    }
}

/// The aggregates of statement `k` for the window `[from, to)`, computed from
/// one point-in-time read per account.
fn oracle(
    fx: &Fixture,
    k: usize,
    matched: &[&ClientView],
    from: i64,
    to: i64,
) -> Vec<PropertyValue> {
    if k == 1 {
        let (mut changed, mut all) = (0, 0);
        for a in matched {
            let (c, w) = a.changes(fx, from, to, "plan");
            changed += c;
            all += w;
        }
        return vec![PropertyValue::Int(changed), PropertyValue::Int(all)];
    }
    let samples: Vec<Option<PropertyValue>> = matched
        .iter()
        .filter_map(|a| a.value_at(fx, from, "mrr"))
        .collect();
    let ints: Vec<i64> = samples
        .iter()
        .filter_map(|v| match v {
            Some(PropertyValue::Int(i)) => Some(*i),
            _ => None,
        })
        .collect();
    let or_null = |v: Option<i64>| v.map_or(PropertyValue::Null, PropertyValue::Int);
    let sum = (!ints.is_empty()).then(|| ints.iter().sum::<i64>());
    let mean = sum.map_or(PropertyValue::Null, |s| {
        PropertyValue::Float(s as f64 / ints.len() as f64)
    });
    let max = or_null(ints.iter().copied().max());
    match k {
        0 => vec![PropertyValue::Int(samples.len() as i64), or_null(sum), mean],
        2 => vec![mean, max, PropertyValue::Int(ints.len() as i64)],
        3 => {
            let changes = matched.iter().map(|a| a.changes(fx, from, to, "mrr").0);
            let changes = PropertyValue::Int(changes.sum());
            vec![or_null(ints.iter().copied().min()), max, changes]
        }
        _ => vec![PropertyValue::Int(samples.len() as i64)],
    }
}

fn verify(fx: &Fixture) {
    // `MATCH` binds at the current state, so retracted accounts are left out.
    let views: Vec<(usize, ClientView)> = fx
        .accounts
        .iter()
        .enumerate()
        .filter(|(_, id)| fx.db.get_node(**id).is_ok())
        .map(|(i, id)| (i, ClientView::new(fx, *id)))
        .collect();
    let (mut checked, mut mismatched, mut windows) = (0_usize, 0_usize, 0_usize);
    for probe in (0..env_usize("LEDGER_VERIFY_PROBES", 8)).map(|i| i * 37 + 3) {
        for (k, q) in statements(probe, fx.accounts.len()).iter().enumerate() {
            let matched: Vec<&ClientView> = views
                .iter()
                .filter(|(i, _)| match k {
                    2 => i % REGIONS == probe % REGIONS,
                    3 => *i == (probe * probe) % fx.accounts.len(),
                    _ => true,
                })
                .map(|(_, v)| v)
                .collect();
            let rows = fx
                .db
                .execute_aql(q)
                .and_then(|r| r.collect_all())
                .expect("execute_aql");
            let ok = rows.iter().all(|r| {
                let (from, to) = (micros_col(r, "window_start"), micros_col(r, "window_end"));
                let got = r.columns.iter().flatten().skip(2).map(|(_, v)| v.clone());
                got.collect::<Vec<_>>() == oracle(fx, k, &matched, from, to)
            });
            checked += 1;
            windows += rows.len();
            if !ok || rows.is_empty() {
                mismatched += 1;
                println!("MISMATCH q{k} probe={probe} rows={}", rows.len());
            }
        }
    }
    println!(
        "verify: queries={checked} mismatched_queries={mismatched} compared_windows={windows}"
    );
}

/// Prints a digest over the rows of every statement under three scopes, in
/// row order (`WINDOW` returns its windows in time order).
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
                let lines: Vec<String> = match res {
                    Ok(rows) => rows.iter().map(|r| format!("{:?}", r.columns)).collect(),
                    Err(e) => {
                        errors += 1;
                        vec![format!("err {e}")]
                    }
                };
                if verbose {
                    let mid = &lines[lines.len() / 2];
                    println!("{name} q{k} {probe} rows={} {mid}", lines.len());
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
    for q in statements(3, fx.accounts.len()) {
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
            println!("rows={rows} accounts={n} iters={iters}");
        }
    }
}
